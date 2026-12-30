//! Pure host-side FLV tag splitter used for size and combined recording segmentation.
//!
//! The production recorder pipes FFmpeg/mesio live FLV to stdout; this module
//! parses that tag stream incrementally and writes keyframe-aligned parts. It
//! performs no process, thread or store work: callers supply the input reader
//! and an [`SplitObserver`] that receives part lifecycle events.
//!
//! Contract (see `docs/plans/size-segmentation.md`):
//!
//! * A part is opened only when it has media: video streams wait for the first
//!   video keyframe (audio frames before it are pre-rolled into the first
//!   part); audio-only streams start at the first audio media tag.
//! * Rotation is considered only before admitting a video keyframe (or an
//!   audio media tag for audio-only streams) and only when the current part
//!   already has media and either its FLV byte count or its optional media
//!   duration has reached the target. Both thresholds wait for a safe cut.
//! * Keyframe detection uses FLV container bits only (legacy VideoTagHeader and
//!   Enhanced-FLV frame/packet type). The latest video configuration, enhanced
//!   colour metadata and audio configuration are replayed as a prefix in every
//!   part; mid-stream updates go into the current part and become the prefix
//!   for later parts.
//! * Every part gets a fixed-size `onMetaData` placeholder (default 1024 B)
//!   that is patched at close with duration/filesize and observed track flags.
//!   The header flags are patched from observed tag types at close. The
//!   placeholder is a valid file after a crash.
//! * Tag payloads are streamed in 64 KiB chunks and never accumulated for
//!   media tags. Script tags are skipped without buffering. Only small config
//!   tags (bounded), a bounded audio pre-roll and the metadata reserve are
//!   retained in memory.
//! * Timestamps: only the 32-bit tag timestamp is rewritten (payload bytes,
//!   including composition-time offsets, are untouched). Values are relative to
//!   the part's start tag; backwards jumps within 1.5 s clamp to the previous
//!   output timestamp; larger backwards jumps (reconnects/resets) continue
//!   from the previous output timestamp via a per-part offset. Forward gaps and
//!   32-bit timestamp wrap are preserved.
//! * A truncated final tag at EOF is discarded (the part file is rolled back to
//!   the start of that tag) and the preceding complete tags are closed as a
//!   partial final part. A part that never admitted its first media tag leaves
//!   no file and no observer event.

use crate::ffmpeg_recorder::{segment_output_path, OutputContainer};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

pub(crate) struct CutRequest(Mutex<Option<bool>>);

impl CutRequest {
    pub(crate) fn new() -> Self {
        Self(Mutex::new(Some(false)))
    }

    pub(crate) fn request(&self) -> bool {
        if let Some(pending) = self.0.lock().unwrap_or_else(|err| err.into_inner()).as_mut() {
            *pending = true;
            return true;
        }
        false
    }

    fn take(&self) -> bool {
        self.0.lock().unwrap_or_else(|err| err.into_inner())
            .as_mut().is_some_and(std::mem::take)
    }

    fn finish(&self) {
        *self.0.lock().unwrap_or_else(|err| err.into_inner()) = None;
    }
}

/// FLV file header length (`FLV` + version + flags + data offset).
pub const FLV_HEADER_LEN: usize = 9;
/// FLV tag header length (type + data size + timestamp + stream id).
pub const FLV_TAG_HEADER_LEN: usize = 11;
/// Length of the trailing `PreviousTagSize` field of every tag.
pub const FLV_PREVIOUS_TAG_SIZE_LEN: usize = 4;
/// Default fixed `onMetaData` payload reserve per part.
pub const METADATA_RESERVE: usize = 1024;
/// Hard cap for retained config/prefix payloads (video sequence header,
/// enhanced colour metadata and audio config together).
pub const MAX_PREFIX_BYTES: usize = 1024 * 1024;
/// Hard cap for audio frames pre-rolled before the first video keyframe.
pub const MAX_PREROLL_BYTES: usize = 8 * 1024 * 1024;
/// Hard cap for the number of pre-rolled audio tags.
pub const MAX_PREROLL_TAGS: usize = 4096;
/// Backwards timestamp jumps up to this many milliseconds are clamped to the
/// previous output timestamp; larger jumps are treated as discontinuities.
pub const BACKWARD_TOLERANCE_MS: u64 = 1500;
/// Payload streaming chunk size.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;
/// Offset of the `onMetaData` tag payload in a part:
/// 9-byte header + 4-byte PreviousTagSize0 + 11-byte tag header.
const METADATA_PAYLOAD_OFFSET: u64 = (FLV_HEADER_LEN + 4 + FLV_TAG_HEADER_LEN) as u64;
/// Largest value representable in the 32-bit FLV timestamp field.
const MAX_TIMESTAMP_MS: u64 = 0xFFFF_FFFF;

/// Where and how parts are written.
#[derive(Debug, Clone)]
pub struct SplitPlan {
    /// Collision-free base path (`<base>.<ext>`); never created as-is.
    pub output: PathBuf,
    /// Final container; parts are named `<base>_partNNN.<ext>`.
    pub container: OutputContainer,
    /// Hidden sibling directory holding intermediate FLV parts for non-FLV
    /// containers. Must already exist when the splitter runs; unused for FLV.
    pub intermediate_dir: PathBuf,
    /// Fixed `onMetaData` payload size in bytes.
    pub metadata_reserve: usize,
    /// Cap for retained config/prefix payloads.
    pub max_prefix_bytes: usize,
    /// Cap for pre-rolled audio bytes.
    pub max_preroll_bytes: usize,
    /// Cap for pre-rolled audio tag count.
    pub max_preroll_tags: usize,
}

impl SplitPlan {
    /// Plan with production caps. `intermediate_dir` is only used for
    /// non-FLV containers and must be created by the caller.
    pub fn new(output: PathBuf, container: OutputContainer, intermediate_dir: PathBuf) -> Self {
        Self {
            output,
            container,
            intermediate_dir,
            metadata_reserve: METADATA_RESERVE,
            max_prefix_bytes: MAX_PREFIX_BYTES,
            max_preroll_bytes: MAX_PREROLL_BYTES,
            max_preroll_tags: MAX_PREROLL_TAGS,
        }
    }

    /// Reject plans that could never produce a valid placeholder metadata tag.
    ///
    /// The minimum reserve is derived from the encoder itself with both codec
    /// properties populated: a fixed constant such as 128 bytes was too small
    /// once `videocodecid` and `audiocodecid` were included, so a stream could
    /// fail only when its first part was created.
    pub fn validate(&self) -> Result<(), String> {
        let minimum = minimum_metadata_reserve();
        if self.metadata_reserve < minimum {
            return Err(format!(
                "FLV 分段元数据预留过小（至少需要 {minimum} 字节）"
            ));
        }
        if self.metadata_reserve > u16::MAX as usize {
            return Err("FLV 分段元数据预留过大".into());
        }
        if self.max_prefix_bytes == 0 || self.max_preroll_bytes == 0 || self.max_preroll_tags == 0 {
            return Err("FLV 分段缓冲上限必须大于 0".into());
        }
        Ok(())
    }

    /// Final path of part `index`: `<base>_partNNN.<ext>`.
    pub fn final_path(&self, index: u32) -> PathBuf {
        segment_output_path(&self.output, self.container, index)
    }

    /// Path the splitter actually writes for part `index`: the final FLV file
    /// itself for FLV targets, otherwise an intermediate under
    /// `intermediate_dir`.
    pub fn work_path(&self, index: u32) -> PathBuf {
        let final_path = self.final_path(index);
        if self.container == OutputContainer::Flv {
            return final_path;
        }
        let name = final_path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("part{index:03}.flv"));
        let stem = name
            .strip_suffix(&format!(".{}", self.container.extension()))
            .unwrap_or(&name);
        self.intermediate_dir.join(format!("{stem}.flv"))
    }
}

/// Smallest `onMetaData` reserve that fits every value [`build_metadata`] can
/// encode (largest timestamps/filesize and both codec ids present).
pub fn minimum_metadata_reserve() -> usize {
    encode_on_metadata(
        MAX_TIMESTAMP_MS,
        u64::MAX,
        0x05,
        Some(u32::MAX),
        Some(u32::MAX),
        "",
    )
    .len()
}

/// Rotation policy. `target_bytes` is compared with the current part's FLV
/// byte count (header, metadata, prefix and tags) before admitting the next
/// rotation-eligible media tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitPolicy {
    pub target_bytes: u64,
}

impl SplitPolicy {
    pub fn new(target_bytes: u64) -> Result<Self, String> {
        if target_bytes == 0 {
            return Err("按大小分段的阈值必须大于 0 字节".into());
        }
        Ok(Self { target_bytes })
    }
}

/// A media-bearing part that was closed. For FLV targets `flv_path` is the
/// final file; for other targets it is the intermediate FLV that the caller
/// must remux to `final_path` before publishing a Closed update.
#[derive(Debug, Clone)]
pub struct ClosedPart {
    pub index: u32,
    pub final_path: PathBuf,
    pub flv_path: PathBuf,
    /// FLV bytes of the closed part (including header, metadata and prefix).
    pub flv_bytes: u64,
    /// Last relative tag timestamp in milliseconds (`onMetaData.duration`).
    pub duration_ms: u64,
    /// True when the part ended because the source stream ended (or was
    /// truncated) rather than because a threshold rotation occurred.
    pub partial: bool,
}

/// Receives part lifecycle events from [`run`]. Returning an error aborts the
/// splitter (used to detect a dead downstream pump).
pub trait SplitObserver {
    /// The part's first media tag was fully written. Called once per part,
    /// after the file exists with a complete first GOP-opener, so an empty or
    /// failed part never registers. `media_start_unix_ms` is the wall-clock
    /// time of the part's relative timestamp 0: the callback time minus the
    /// output timestamp of the first announced media tag. For the first video
    /// part that is earlier than the keyframe callback by any pre-rolled audio
    /// duration, so a row's `opened_at` and the danmaku XML anchor describe the
    /// actual start of the part's media timeline, not the keyframe arrival.
    fn part_opened(
        &mut self,
        index: u32,
        final_path: &Path,
        media_start_unix_ms: i64,
    ) -> Result<(), String>;
    /// A media-bearing part was closed and its placeholder metadata patched.
    fn part_closed(&mut self, closed: &ClosedPart) -> Result<(), String>;
    /// Progress hint: FLV bytes written so far for the part being written.
    /// The default implementation ignores it (useful for tests/loggers).
    fn part_progress(&mut self, _index: u32, _bytes: u64) {}
}

/// Counters and outcome of one [`run`] call. `error` is `Some` when the
/// splitter stopped because of a malformed stream or an I/O failure.
#[derive(Debug, Default, Clone)]
pub struct SplitSummary {
    pub parts_started: u32,
    pub parts_closed: u32,
    pub bytes_written: u64,
    pub keyframes: u64,
    pub rotations: u64,
    pub ignored_script_tags: u64,
    pub ignored_unknown_tags: u64,
    pub ignored_video_before_keyframe: u64,
    pub preroll_dropped_tags: u64,
    pub preroll_dropped_bytes: u64,
    pub config_too_large: u64,
    pub clamped_tags: u64,
    pub discontinuities: u64,
    pub truncated_tail: bool,
    pub error: Option<String>,
}

enum ReadFill {
    Full,
    Eof,
    Truncated,
}

fn read_fill(reader: &mut impl Read, buf: &mut [u8]) -> std::io::Result<ReadFill> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(if filled == buf.len() {
        ReadFill::Full
    } else if filled == 0 {
        ReadFill::Eof
    } else {
        ReadFill::Truncated
    })
}

fn read_error(err: std::io::Error) -> String {
    format!("读取录制管道失败：{err}")
}

fn write_error(err: std::io::Error) -> String {
    format!("写入 FLV 分段失败：{err}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagKind {
    Ignore,
    VideoConfig { codec: Option<u32> },
    VideoMetadata { codec: Option<u32> },
    AudioConfig { codec: Option<u32> },
    VideoKeyframe { codec: Option<u32> },
    VideoInter { codec: Option<u32> },
    AudioFrame { codec: Option<u32> },
}

/// Classify a video/audio tag from at most its first 5 payload bytes.
fn classify_video(first: &[u8], data_size: u32) -> TagKind {
    if first.is_empty() || data_size == 0 {
        return TagKind::Ignore;
    }
    let byte0 = first[0];
    if byte0 & 0x80 != 0 {
        // Enhanced-FLV: bit 7 set, bits 6..4 frame type, bits 3..0 packet type,
        // followed by a 4-byte FourCC.
        let frame_type = (byte0 >> 4) & 0x07;
        let packet_type = byte0 & 0x0F;
        let codec = if first.len() >= 5 {
            Some(u32::from_be_bytes([first[1], first[2], first[3], first[4]]))
        } else {
            None
        };
        return match (frame_type, packet_type) {
            // SequenceStart (frame type 5 is a command/control frame).
            (1..=4, 0) => TagKind::VideoConfig { codec },
            (_, 2) => TagKind::Ignore, // SequenceEnd
            // Colour-info/stream metadata (frame type 5 + packet type 4).
            (_, 4) => TagKind::VideoMetadata { codec },
            (1, 1 | 3) => TagKind::VideoKeyframe { codec },
            // Enhanced frame type 4 ("generated keyframe" in some FFmpeg
            // builds) is deliberately treated as inter, not a split anchor:
            // FFmpeg does not emit it for these streams, and an unknown frame
            // type must never open a part that cannot be decoded on its own.
            (2..=4, 1 | 3) => TagKind::VideoInter { codec },
            // Command frames (frame type 5) with other packet types and
            // reserved packet types never open or rotate a part.
            _ => TagKind::Ignore,
        };
    }
    // Legacy VideoTagHeader: high nibble frame type, low nibble codec id,
    // followed by AVCPacketType for AVC/HEVC-family codecs.
    let frame_type = byte0 >> 4;
    let codec = Some(u32::from(byte0 & 0x0F));
    if frame_type == 5 {
        return TagKind::Ignore; // video info/command frame
    }
    if first.len() < 2 {
        return TagKind::Ignore;
    }
    match first[1] {
        0 => TagKind::VideoConfig { codec },
        2 => TagKind::Ignore, // end of sequence
        1 if frame_type == 1 => TagKind::VideoKeyframe { codec },
        1 => TagKind::VideoInter { codec },
        _ => TagKind::Ignore,
    }
}

fn classify_audio(first: &[u8], data_size: u32) -> TagKind {
    if first.is_empty() || data_size == 0 {
        return TagKind::Ignore;
    }
    // Legacy SoundFormat in the high nibble (AAC = 10, whose bit pattern also
    // has bit 7 set, so it must not be mistaken for an Enhanced-FLV header).
    let sound_format = first[0] >> 4;
    let codec = Some(u32::from(sound_format));
    if sound_format == 10 {
        // AAC: second byte is AACPacketType (0 sequence header, 1 raw).
        if first.len() < 2 {
            return TagKind::Ignore;
        }
        return match first[1] {
            0 => TagKind::AudioConfig { codec },
            1 => TagKind::AudioFrame { codec },
            _ => TagKind::Ignore,
        };
    }
    // Non-AAC audio carries no separate config tag in this scope.
    TagKind::AudioFrame { codec }
}

fn classify(tag_type: u8, first: &[u8], data_size: u32) -> TagKind {
    match tag_type {
        9 => classify_video(first, data_size),
        8 => classify_audio(first, data_size),
        _ => TagKind::Ignore,
    }
}

fn write_tag_header(
    writer: &mut impl Write,
    tag_type: u8,
    timestamp_ms: u32,
    data_size: u32,
) -> std::io::Result<()> {
    debug_assert!(data_size <= 0x00FF_FFFF);
    let mut header = [0u8; FLV_TAG_HEADER_LEN];
    header[0] = tag_type & 0x1F;
    header[1] = ((data_size >> 16) & 0xFF) as u8;
    header[2] = ((data_size >> 8) & 0xFF) as u8;
    header[3] = (data_size & 0xFF) as u8;
    header[4] = ((timestamp_ms >> 16) & 0xFF) as u8;
    header[5] = ((timestamp_ms >> 8) & 0xFF) as u8;
    header[6] = (timestamp_ms & 0xFF) as u8;
    header[7] = ((timestamp_ms >> 24) & 0xFF) as u8;
    // StreamID is always 0 for a file/pipe FLV stream.
    writer.write_all(&header)
}

#[derive(Clone, Copy)]
enum AmfValue<'a> {
    Number(f64),
    Bool(bool),
    Str(&'a str),
}

fn encode_on_metadata(
    duration_ms: u64,
    filesize: u64,
    flags: u8,
    video_codec: Option<u32>,
    audio_codec: Option<u32>,
    padding: &str,
) -> Vec<u8> {
    let mut props: Vec<(&str, AmfValue)> = Vec::new();
    props.push(("duration", AmfValue::Number(duration_ms as f64 / 1000.0)));
    props.push(("filesize", AmfValue::Number(filesize as f64)));
    props.push(("hasVideo", AmfValue::Bool(flags & 0x01 != 0)));
    props.push(("hasAudio", AmfValue::Bool(flags & 0x04 != 0)));
    if let Some(codec) = video_codec {
        props.push(("videocodecid", AmfValue::Number(codec as f64)));
    }
    if let Some(codec) = audio_codec {
        props.push(("audiocodecid", AmfValue::Number(codec as f64)));
    }
    props.push(("padding", AmfValue::Str(padding)));
    let mut out = Vec::with_capacity(256 + padding.len());
    // "onMetaData" AMF0 string.
    out.push(0x02);
    let key = b"onMetaData";
    out.extend_from_slice(&(key.len() as u16).to_be_bytes());
    out.extend_from_slice(key);
    // ECMA array.
    out.push(0x08);
    out.extend_from_slice(&(props.len() as u32).to_be_bytes());
    for (name, value) in props {
        out.extend_from_slice(&(name.len() as u16).to_be_bytes());
        out.extend_from_slice(name.as_bytes());
        match value {
            AmfValue::Number(number) => {
                out.push(0x00);
                out.extend_from_slice(&number.to_be_bytes());
            }
            AmfValue::Bool(value) => {
                out.push(0x01);
                out.push(u8::from(value));
            }
            AmfValue::Str(value) => {
                out.push(0x02);
                out.extend_from_slice(&(value.len() as u16).to_be_bytes());
                out.extend_from_slice(value.as_bytes());
            }
        }
    }
    out.extend_from_slice(&[0x00, 0x00, 0x09]);
    out
}

/// Build an `onMetaData` payload of exactly `reserve` bytes. The padding key
/// is inert and guarantees the placeholder and the patched metadata never
/// change the file size.
fn build_metadata(
    duration_ms: u64,
    filesize: u64,
    flags: u8,
    video_codec: Option<u32>,
    audio_codec: Option<u32>,
    reserve: usize,
) -> Result<Vec<u8>, String> {
    let baseline = encode_on_metadata(
        duration_ms,
        filesize,
        flags,
        video_codec,
        audio_codec,
        "",
    );
    if baseline.len() > reserve {
        return Err(format!(
            "FLV 分段元数据预留 {reserve} 字节不足（至少需要 {} 字节）",
            baseline.len()
        ));
    }
    let padding_len = reserve - baseline.len();
    if padding_len > u16::MAX as usize {
        return Err("FLV 分段元数据预留过大，无法用 AMF 字符串填充".into());
    }
    let padding = "x".repeat(padding_len);
    let payload = encode_on_metadata(
        duration_ms,
        filesize,
        flags,
        video_codec,
        audio_codec,
        &padding,
    );
    if payload.len() != reserve {
        return Err("FLV 分段元数据填充长度计算不一致".into());
    }
    Ok(payload)
}

#[derive(Default, Clone)]
struct Prefix {
    video: Option<Vec<u8>>,
    video_meta: Option<Vec<u8>>,
    audio: Option<Vec<u8>>,
    video_codec: Option<u32>,
    audio_codec: Option<u32>,
}

impl Prefix {
    fn total_bytes(&self) -> usize {
        self.video.as_ref().map_or(0, Vec::len)
            + self.video_meta.as_ref().map_or(0, Vec::len)
            + self.audio.as_ref().map_or(0, Vec::len)
    }

    fn tags(&self) -> Vec<(u8, &[u8])> {
        let mut tags = Vec::new();
        if let Some(payload) = &self.video {
            tags.push((9u8, payload.as_slice()));
        }
        if let Some(payload) = &self.video_meta {
            tags.push((9u8, payload.as_slice()));
        }
        if let Some(payload) = &self.audio {
            tags.push((8u8, payload.as_slice()));
        }
        tags
    }
}

#[derive(Debug)]
struct FinishedPart {
    bytes: u64,
    duration_ms: u64,
    clamped_tags: u64,
    discontinuities: u64,
}

#[derive(Debug, Clone, Copy)]
struct TimestampCalc {
    out_ms: u64,
    discontinuity: bool,
    clamped: bool,
}

/// Rotation follows one media track and is independent of the 32-bit
/// timestamps written into the output FLV. Codec/config tags do not move it.
#[derive(Debug, Clone, Copy)]
struct MediaClock {
    source_ms: u32,
    elapsed_ms: u64,
}

impl MediaClock {
    fn advance(self, source_ms: u32) -> Self {
        let delta = i64::from(source_ms.wrapping_sub(self.source_ms) as i32);
        if delta >= 0 {
            return Self {
                source_ms,
                elapsed_ms: self.elapsed_ms.saturating_add(delta as u64),
            };
        }
        if -delta > BACKWARD_TOLERANCE_MS as i64 {
            // Reconnect/reset: keep the elapsed duration and re-anchor.
            return Self { source_ms, ..self };
        }
        // Small backwards jitter leaves the high-water mark intact.
        self
    }
}

#[derive(Debug)]
struct PartWriter {
    index: u32,
    final_path: PathBuf,
    work_path: PathBuf,
    writer: BufWriter<File>,
    bytes_written: u64,
    tags_written: u64,
    media_tags: u64,
    has_video: bool,
    has_audio: bool,
    last_rel_ms: u64,
    media_clock: Option<MediaClock>,
    start_source: u32,
    last_source: u32,
    have_source: bool,
    prev_out: u64,
    clamped_tags: u64,
    discontinuities: u64,
    metadata_reserve: usize,
    video_codec: Option<u32>,
    audio_codec: Option<u32>,
}

impl PartWriter {
    #[allow(clippy::too_many_arguments)]
    fn create(
        plan: &SplitPlan,
        index: u32,
        start_source: u32,
        prefix: &Prefix,
        expected_flags: u8,
    ) -> Result<Self, String> {
        let final_path = plan.final_path(index);
        let work_path = plan.work_path(index);
        // Build the placeholder before creating the file. A bad reserve or
        // codec-aware metadata must never leave an unregistered part file.
        let placeholder = build_metadata(
            0,
            0,
            expected_flags,
            prefix.video_codec,
            prefix.audio_codec,
            plan.metadata_reserve,
        )?;
        let meta_size = u32::try_from(placeholder.len())
            .map_err(|_| "FLV 元数据过大".to_string())?;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&work_path)
            .map_err(|err| {
                format!(
                    "无法创建 FLV 分段文件 {}：{err}",
                    work_path.display()
                )
            })?;
        let created = (|| -> Result<Self, String> {
            let mut writer = BufWriter::with_capacity(64 * 1024, file);
            // Header: flags are a placeholder (`expected_flags`) patched at close
            // from the tag types actually observed.
            let mut header = [0u8; FLV_HEADER_LEN];
            header[0] = b'F';
            header[1] = b'L';
            header[2] = b'V';
            header[3] = 1;
            header[4] = expected_flags;
            header[5..9].copy_from_slice(&(FLV_HEADER_LEN as u32).to_be_bytes());
            writer.write_all(&header).map_err(write_error)?;
            writer.write_all(&0u32.to_be_bytes()).map_err(write_error)?;
            let mut bytes_written = (FLV_HEADER_LEN + 4) as u64;
            // Placeholder metadata (duration/filesize 0), exactly reserve bytes.
            write_tag_header(&mut writer, 18, 0, meta_size).map_err(write_error)?;
            writer.write_all(&placeholder).map_err(write_error)?;
            writer
                .write_all(&(FLV_TAG_HEADER_LEN as u32 + meta_size).to_be_bytes())
                .map_err(write_error)?;
            bytes_written += (FLV_TAG_HEADER_LEN + placeholder.len() + 4) as u64;
            let mut part = Self {
                index,
                final_path: final_path.clone(),
                work_path: work_path.clone(),
                writer,
                bytes_written,
                tags_written: 0,
                media_tags: 0,
                has_video: false,
                has_audio: false,
                last_rel_ms: 0,
                media_clock: None,
                start_source,
                last_source: start_source,
                have_source: false,
                prev_out: 0,
                clamped_tags: 0,
                discontinuities: 0,
                metadata_reserve: plan.metadata_reserve,
                video_codec: prefix.video_codec,
                audio_codec: prefix.audio_codec,
            };
            // Prefix tags are written with timestamp 0; they are not media tags.
            for (tag_type, payload) in prefix.tags() {
                let data_size = u32::try_from(payload.len())
                    .map_err(|_| "FLV 配置标签过大".to_string())?;
                write_tag_header(&mut part.writer, tag_type, 0, data_size).map_err(write_error)?;
                part.writer.write_all(payload).map_err(write_error)?;
                part.writer
                    .write_all(&(FLV_TAG_HEADER_LEN as u32 + data_size).to_be_bytes())
                    .map_err(write_error)?;
                part.bytes_written += (FLV_TAG_HEADER_LEN + payload.len() + 4) as u64;
                part.tags_written += 1;
                if tag_type == 9 {
                    part.has_video = true;
                } else if tag_type == 8 {
                    part.has_audio = true;
                }
            }
            Ok(part)
        })();
        if created.is_err() {
            // Every handle is closed when the closure returns; a failed create
            // must not leave a partial `<base>_partNNN.flv` behind that no row
            // or event references.
            let _ = std::fs::remove_file(&work_path);
        }
        created
    }

    fn final_path(&self) -> &Path {
        &self.final_path
    }

    fn work_path(&self) -> &Path {
        &self.work_path
    }

    fn media_tags(&self) -> u64 {
        self.media_tags
    }

    fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    fn advance_media_clock(&mut self, source_ms: u32) {
        self.media_clock = Some(self.media_clock.map_or(
            MediaClock { source_ms, elapsed_ms: 0 },
            |clock| clock.advance(source_ms),
        ));
    }

    fn timestamp_for(&self, source_ts: u32) -> TimestampCalc {
        if !self.have_source {
            // First tag written to the part: relative to the part's start tag.
            let delta = (source_ts.wrapping_sub(self.start_source) as i32) as i64;
            if delta < 0 {
                return TimestampCalc {
                    out_ms: 0,
                    discontinuity: false,
                    clamped: true,
                };
            }
            if delta as u64 > MAX_TIMESTAMP_MS {
                return TimestampCalc {
                    out_ms: MAX_TIMESTAMP_MS,
                    discontinuity: false,
                    clamped: true,
                };
            }
            return TimestampCalc {
                out_ms: delta as u64,
                discontinuity: false,
                clamped: false,
            };
        }
        // Wrapping 32-bit difference: forward gaps and a 32-bit wrap are
        // positive (`diff` up to ~24.8 days); backwards jumps are negative.
        let diff = (source_ts.wrapping_sub(self.last_source) as i32) as i64;
        if diff < 0 {
            if -diff > BACKWARD_TOLERANCE_MS as i64 {
                // Discontinuity (reconnect/reset): continue from the previous
                // output timestamp, then follow subsequent forward deltas.
                return TimestampCalc {
                    out_ms: self.prev_out.saturating_add(1).min(MAX_TIMESTAMP_MS),
                    discontinuity: true,
                    clamped: false,
                };
            }
            // Small out-of-order jitter: clamp to the previous output value.
            return TimestampCalc {
                out_ms: self.prev_out.min(MAX_TIMESTAMP_MS),
                discontinuity: false,
                clamped: true,
            };
        }
        let next = self.prev_out as i64 + diff;
        if next as u64 > MAX_TIMESTAMP_MS {
            return TimestampCalc {
                out_ms: MAX_TIMESTAMP_MS,
                discontinuity: false,
                clamped: true,
            };
        }
        TimestampCalc {
            out_ms: next as u64,
            discontinuity: false,
            clamped: false,
        }
    }

    fn commit_timestamp(&mut self, source_ts: u32, calc: TimestampCalc) {
        if calc.discontinuity {
            self.discontinuities += 1;
        }
        if calc.clamped {
            self.clamped_tags += 1;
        }
        self.prev_out = calc.out_ms;
        self.last_source = source_ts;
        self.have_source = true;
    }

    fn begin_tag(
        &mut self,
        tag_type: u8,
        out_ms: u64,
        data_size: u32,
    ) -> Result<(), String> {
        write_tag_header(&mut self.writer, tag_type, out_ms as u32, data_size)
            .map_err(write_error)?;
        self.bytes_written += FLV_TAG_HEADER_LEN as u64;
        Ok(())
    }

    fn write_payload(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.writer.write_all(bytes).map_err(write_error)?;
        self.bytes_written += bytes.len() as u64;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_tag(
        &mut self,
        tag_type: u8,
        data_size: u32,
        out_ms: u64,
        source_ts: u32,
        calc: TimestampCalc,
        is_config: bool,
        codec: Option<u32>,
    ) -> Result<(), String> {
        self.writer
            .write_all(&(FLV_TAG_HEADER_LEN as u32 + data_size).to_be_bytes())
            .map_err(write_error)?;
        self.bytes_written += 4;
        self.tags_written += 1;
        if !is_config {
            self.media_tags += 1;
        }
        if tag_type == 9 {
            self.has_video = true;
            if codec.is_some() {
                self.video_codec = codec;
            }
        } else if tag_type == 8 {
            self.has_audio = true;
            if codec.is_some() {
                self.audio_codec = codec;
            }
        }
        self.last_rel_ms = self.last_rel_ms.max(out_ms);
        self.commit_timestamp(source_ts, calc);
        Ok(())
    }

    /// Roll the file and byte counter back to before an incomplete tag.
    fn rollback_to(&mut self, mark: u64) {
        let _ = self.writer.flush();
        let _ = self.writer.get_ref().set_len(mark);
        let _ = self.writer.seek(SeekFrom::Start(mark));
        self.bytes_written = mark;
    }

    fn discard(mut self) -> PathBuf {
        let _ = self.writer.flush();
        let path = self.work_path.clone();
        drop(self.writer);
        path
    }

    fn finish(mut self) -> Result<FinishedPart, String> {
        self.writer.flush().map_err(write_error)?;
        let observed_flags = (u8::from(self.has_video)) | (u8::from(self.has_audio) << 2);
        let metadata = build_metadata(
            self.last_rel_ms,
            self.bytes_written,
            observed_flags,
            self.video_codec,
            self.audio_codec,
            self.metadata_reserve,
        )?;
        if metadata.len() != self.metadata_reserve {
            return Err("FLV 分段元数据长度与预留不一致".into());
        }
        // Patch header flags and metadata payload in place. The tag size and
        // ECMA array member count are unchanged by the patch.
        self.writer
            .seek(SeekFrom::Start(4))
            .map_err(write_error)?;
        self.writer
            .write_all(&[observed_flags])
            .map_err(write_error)?;
        self.writer
            .seek(SeekFrom::Start(METADATA_PAYLOAD_OFFSET))
            .map_err(write_error)?;
        self.writer.write_all(&metadata).map_err(write_error)?;
        self.writer.flush().map_err(write_error)?;
        let actual = self
            .writer
            .get_ref()
            .metadata()
            .map_err(write_error)?
            .len();
        if actual != self.bytes_written {
            return Err(format!(
                "FLV 分段 {} 字节计数 {} 与文件大小 {} 不一致",
                self.work_path.display(),
                self.bytes_written,
                actual
            ));
        }
        let bytes = self.bytes_written;
        let duration_ms = self.last_rel_ms;
        let clamped_tags = self.clamped_tags;
        let discontinuities = self.discontinuities;
        drop(self.writer);
        Ok(FinishedPart {
            bytes,
            duration_ms,
            clamped_tags,
            discontinuities,
        })
    }
}

fn read_previous_tag_size(
    input: &mut impl Read,
    expected: u32,
) -> Result<ReadFill, String> {
    let mut trailer = [0u8; FLV_PREVIOUS_TAG_SIZE_LEN];
    match read_fill(input, &mut trailer).map_err(read_error)? {
        ReadFill::Full => {
            let value = u32::from_be_bytes(trailer);
            if value != expected {
                return Err(format!(
                    "FLV PreviousTagSize 不匹配：读到 {value}，应为 {expected}"
                ));
            }
            Ok(ReadFill::Full)
        }
        other => Ok(other),
    }
}

struct Splitter<'a, R: Read> {
    input: &'a mut R,
    plan: &'a SplitPlan,
    policy: SplitPolicy,
    segment_duration: Option<Duration>,
    cut_request: Option<&'a CutRequest>,
    observer: &'a mut dyn SplitObserver,
    summary: SplitSummary,
    prefix: Prefix,
    source_flags: u8,
    current: Option<PartWriter>,
    current_announced: bool,
    next_index: u32,
    video_mode: bool,
    preroll: VecDeque<(u8, u32, Vec<u8>)>,
    preroll_bytes: usize,
    ended: bool,
}

impl<'a, R: Read> Splitter<'a, R> {
    fn new(
        input: &'a mut R,
        plan: &'a SplitPlan,
        policy: SplitPolicy,
        segment_duration: Option<Duration>,
        cut_request: Option<&'a CutRequest>,
        observer: &'a mut dyn SplitObserver,
    ) -> Self {
        Self {
            input,
            plan,
            policy,
            segment_duration,
            cut_request,
            observer,
            summary: SplitSummary::default(),
            prefix: Prefix::default(),
            source_flags: 0,
            current: None,
            current_announced: false,
            next_index: 0,
            video_mode: false,
            preroll: VecDeque::new(),
            preroll_bytes: 0,
            ended: false,
        }
    }

    fn read_header(&mut self) -> Result<(), String> {
        let mut fixed = [0u8; FLV_HEADER_LEN];
        match read_fill(self.input, &mut fixed).map_err(read_error)? {
            ReadFill::Full => {}
            ReadFill::Eof | ReadFill::Truncated => {
                return Err("录制管道在 FLV 文件头处结束，没有可分段的数据".into())
            }
        }
        if &fixed[0..3] != b"FLV" {
            return Err("录制管道不是 FLV 流（缺少 FLV 文件头）".into());
        }
        if fixed[3] != 1 {
            return Err(format!("不支持的 FLV 版本 {}", fixed[3]));
        }
        let flags = fixed[4];
        if flags & 0x05 == 0 {
            return Err(format!(
                "FLV 文件头未声明音频或视频轨（flags=0x{flags:02x}）"
            ));
        }
        let data_offset = u32::from_be_bytes([fixed[5], fixed[6], fixed[7], fixed[8]]) as usize;
        if data_offset < FLV_HEADER_LEN {
            return Err(format!("非法的 FLV DataOffset {data_offset}"));
        }
        if data_offset > FLV_HEADER_LEN + 1024 * 1024 {
            return Err(format!("FLV DataOffset 过大（{data_offset} 字节）"));
        }
        let extra = data_offset - FLV_HEADER_LEN;
        if extra > 0 {
            let mut skip = vec![0u8; extra.min(4096)];
            let mut remaining = extra;
            while remaining > 0 {
                let take = remaining.min(skip.len());
                match read_fill(self.input, &mut skip[..take]).map_err(read_error)? {
                    ReadFill::Full => remaining -= take,
                    ReadFill::Eof | ReadFill::Truncated => {
                        return Err("录制管道在 FLV 扩展头部处结束".into())
                    }
                }
            }
        }
        let mut previous = [0u8; 4];
        match read_fill(self.input, &mut previous).map_err(read_error)? {
            ReadFill::Full => {}
            _ => return Err("录制管道在 PreviousTagSize0 处结束".into()),
        }
        if u32::from_be_bytes(previous) != 0 {
            return Err("FLV 流首个 PreviousTagSize 不是 0".into());
        }
        self.source_flags = flags;
        // Video streams wait for the first video keyframe; audio-only streams
        // start at the first audio media tag. Flags are authoritative here.
        self.video_mode = flags & 0x01 != 0;
        Ok(())
    }

    fn open_part(&mut self, start_source: u32) -> Result<(), String> {
        let index = self.next_index;
        self.next_index += 1;
        let writer = PartWriter::create(
            self.plan,
            index,
            start_source,
            &self.prefix,
            self.source_flags,
        )?;
        self.current = Some(writer);
        self.current_announced = false;
        Ok(())
    }

    fn rotate_if_needed(&mut self, source_ts: u32) -> Result<(), String> {
        let should_rotate = self.current.as_ref().is_some_and(|current| {
            current.media_tags() > 0
                && (self.cut_request.is_some_and(CutRequest::take)
                    || current.bytes_written() >= self.policy.target_bytes
                    || self.segment_duration.zip(current.media_clock).is_some_and(|(target, clock)| {
                        Duration::from_millis(clock.advance(source_ts).elapsed_ms) >= target
                    }))
        });
        if should_rotate {
            self.close_current(false)?;
            self.summary.rotations += 1;
            self.open_part(source_ts)?;
        }
        Ok(())
    }

    fn advance_media_clock(&mut self, timestamp: u32) {
        if self.segment_duration.is_some() && let Some(current) = &mut self.current {
            current.advance_media_clock(timestamp);
        }
    }

    fn close_current(&mut self, partial: bool) -> Result<(), String> {
        let Some(writer) = self.current.take() else {
            return Ok(());
        };
        let announced = self.current_announced;
        self.current_announced = false;
        let index = writer.index;
        let final_path = writer.final_path().to_path_buf();
        let work_path = writer.work_path().to_path_buf();
        if writer.media_tags() == 0 && !announced {
            // Nothing media-bearing was ever admitted: remove the file and
            // leave no event behind.
            let _ = std::fs::remove_file(writer.discard());
            return Ok(());
        }
        let finished = writer.finish()?;
        self.summary.bytes_written += finished.bytes;
        self.summary.clamped_tags += finished.clamped_tags;
        self.summary.discontinuities += finished.discontinuities;
        if !announced {
            // Pre-rolled audio was written but the first keyframe never
            // completed: not a valid part.
            let _ = std::fs::remove_file(&work_path);
            return Ok(());
        }
        let closed = ClosedPart {
            index,
            final_path,
            flv_path: work_path,
            flv_bytes: finished.bytes,
            duration_ms: finished.duration_ms,
            partial,
        };
        self.observer.part_closed(&closed)?;
        self.summary.parts_closed += 1;
        Ok(())
    }

    /// Consume `data_size` payload bytes (after `first`) and validate the
    /// tag trailer, without retaining the payload.
    fn skip_payload(&mut self, first: &[u8], data_size: u32) -> Result<bool, String> {
        let mut remaining = data_size as usize - first.len();
        let mut scratch = [0u8; STREAM_CHUNK_BYTES];
        while remaining > 0 {
            let take = remaining.min(scratch.len());
            match read_fill(self.input, &mut scratch[..take]).map_err(read_error)? {
                ReadFill::Full => remaining -= take,
                ReadFill::Eof | ReadFill::Truncated => return Ok(false),
            }
        }
        match read_previous_tag_size(self.input, FLV_TAG_HEADER_LEN as u32 + data_size)? {
            ReadFill::Full => Ok(true),
            _ => Ok(false),
        }
    }

    fn end_truncated(&mut self) {
        self.summary.truncated_tail = true;
        self.ended = true;
    }

    fn read_rest(&mut self, first: &[u8], data_size: u32) -> Result<Option<Vec<u8>>, String> {
        let mut payload = Vec::with_capacity(data_size as usize);
        payload.extend_from_slice(first);
        let mut remaining = data_size as usize - first.len();
        let mut scratch = [0u8; STREAM_CHUNK_BYTES];
        while remaining > 0 {
            let take = remaining.min(scratch.len());
            match read_fill(self.input, &mut scratch[..take]).map_err(read_error)? {
                ReadFill::Full => {
                    payload.extend_from_slice(&scratch[..take]);
                    remaining -= take;
                }
                ReadFill::Eof | ReadFill::Truncated => return Ok(None),
            }
        }
        match read_previous_tag_size(self.input, FLV_TAG_HEADER_LEN as u32 + data_size)? {
            ReadFill::Full => Ok(Some(payload)),
            _ => Ok(None),
        }
    }

    fn store_prefix(&mut self, kind: TagKind, payload: Vec<u8>) {
        let cap = self.plan.max_prefix_bytes;
        let codec = match kind {
            TagKind::VideoConfig { codec }
            | TagKind::VideoMetadata { codec }
            | TagKind::AudioConfig { codec } => codec,
            _ => None,
        };
        let old_len = match kind {
            TagKind::VideoConfig { .. } => self.prefix.video.as_ref().map_or(0, Vec::len),
            TagKind::VideoMetadata { .. } => self.prefix.video_meta.as_ref().map_or(0, Vec::len),
            TagKind::AudioConfig { .. } => self.prefix.audio.as_ref().map_or(0, Vec::len),
            _ => return,
        };
        let total = self.prefix.total_bytes() - old_len + payload.len();
        if total > cap || payload.len() > cap {
            self.summary.config_too_large += 1;
            return;
        }
        match kind {
            TagKind::VideoConfig { .. } => {
                self.prefix.video = Some(payload);
                if codec.is_some() {
                    self.prefix.video_codec = codec;
                }
            }
            TagKind::VideoMetadata { .. } => {
                self.prefix.video_meta = Some(payload);
                // Enhanced colour metadata carries a FourCC in its tag, but it
                // must not replace an already-known video codec id: a legacy
                // AVC stream that also carries an enhanced colour tag would
                // otherwise write "avc1" (a FourCC) as videocodecid instead of
                // the legacy codec id 7. Only use it as a fallback when no
                // sequence header has named the codec yet.
                if codec.is_some() && self.prefix.video_codec.is_none() {
                    self.prefix.video_codec = codec;
                }
            }
            TagKind::AudioConfig { .. } => {
                self.prefix.audio = Some(payload);
                if codec.is_some() {
                    self.prefix.audio_codec = codec;
                }
            }
            _ => {}
        }
    }

    /// Write a complete, already-buffered tag (config, prefix or pre-roll) to
    /// the current part with normal timestamp rewriting.
    fn write_buffered_tag(
        &mut self,
        tag_type: u8,
        source_ts: u32,
        payload: &[u8],
        is_config: bool,
        codec: Option<u32>,
    ) -> Result<(), String> {
        let Some(current) = self.current.as_mut() else {
            return Ok(());
        };
        let data_size = u32::try_from(payload.len()).map_err(|_| "FLV 标签过大".to_string())?;
        let calc = current.timestamp_for(source_ts);
        current.begin_tag(tag_type, calc.out_ms, data_size)?;
        current.write_payload(payload)?;
        current.finish_tag(
            tag_type,
            data_size,
            calc.out_ms,
            source_ts,
            calc,
            is_config,
            codec,
        )
    }

    fn handle_prefix_tag(
        &mut self,
        tag_type: u8,
        timestamp: u32,
        data_size: u32,
        first: &[u8],
        kind: TagKind,
    ) -> Result<(), String> {
        if data_size as usize > self.plan.max_prefix_bytes {
            self.summary.config_too_large += 1;
            let complete = self.skip_payload(first, data_size)?;
            if !complete {
                self.end_truncated();
            }
            return Ok(());
        }
        let Some(payload) = self.read_rest(first, data_size)? else {
            self.end_truncated();
            return Ok(());
        };
        // A mid-stream config/metadata update belongs to the current part (if
        // one exists) and becomes the prefix for later parts.
        if self.current.is_some() {
            let codec = match kind {
                TagKind::VideoConfig { codec }
                | TagKind::AudioConfig { codec } => codec,
                TagKind::VideoMetadata { codec } => {
                    if self
                        .current
                        .as_ref()
                        .is_some_and(|current| current.video_codec.is_some())
                    {
                        None
                    } else {
                        codec
                    }
                }
                _ => None,
            };
            self.write_buffered_tag(tag_type, timestamp, &payload, true, codec)?;
        }
        self.store_prefix(kind, payload);
        Ok(())
    }

    fn buffer_preroll(
        &mut self,
        tag_type: u8,
        timestamp: u32,
        data_size: u32,
        first: &[u8],
        codec: Option<u32>,
    ) -> Result<(), String> {
        let _ = codec;
        if data_size as usize > self.plan.max_preroll_bytes {
            self.summary.preroll_dropped_tags += 1;
            self.summary.preroll_dropped_bytes += data_size as u64;
            let complete = self.skip_payload(first, data_size)?;
            if !complete {
                self.end_truncated();
            }
            return Ok(());
        }
        while !self.preroll.is_empty()
            && (self.preroll.len() >= self.plan.max_preroll_tags
                || self.preroll_bytes + data_size as usize > self.plan.max_preroll_bytes)
        {
            if let Some((_, _, dropped)) = self.preroll.pop_front() {
                self.preroll_bytes = self.preroll_bytes.saturating_sub(dropped.len());
                self.summary.preroll_dropped_tags += 1;
                self.summary.preroll_dropped_bytes += dropped.len() as u64;
            }
        }
        let Some(payload) = self.read_rest(first, data_size)? else {
            self.end_truncated();
            return Ok(());
        };
        self.preroll_bytes += payload.len();
        self.preroll.push_back((tag_type, timestamp, payload));
        Ok(())
    }

    /// Stream a media/config tag into the current part. Returns `Ok(false)`
    /// when the source ended mid-tag (the part has been rolled back).
    fn write_streamed_tag(
        &mut self,
        tag_type: u8,
        timestamp: u32,
        data_size: u32,
        first: &[u8],
        is_config: bool,
        codec: Option<u32>,
    ) -> Result<bool, String> {
        let Some(current) = self.current.as_mut() else {
            return Ok(false);
        };
        let mark = current.bytes_written();
        let calc = current.timestamp_for(timestamp);
        current.begin_tag(tag_type, calc.out_ms, data_size)?;
        current.write_payload(first)?;
        let mut remaining = data_size as usize - first.len();
        let mut scratch = [0u8; STREAM_CHUNK_BYTES];
        while remaining > 0 {
            let take = remaining.min(scratch.len());
            match read_fill(self.input, &mut scratch[..take]).map_err(read_error)? {
                ReadFill::Full => {
                    current.write_payload(&scratch[..take])?;
                    remaining -= take;
                }
                ReadFill::Eof | ReadFill::Truncated => {
                    current.rollback_to(mark);
                    return Ok(false);
                }
            }
        }
        match read_previous_tag_size(self.input, FLV_TAG_HEADER_LEN as u32 + data_size)? {
            ReadFill::Full => {}
            _ => {
                current.rollback_to(mark);
                return Ok(false);
            }
        }
        current.finish_tag(
            tag_type,
            data_size,
            calc.out_ms,
            timestamp,
            calc,
            is_config,
            codec,
        )?;
        Ok(true)
    }

    fn handle_media_tag(
        &mut self,
        tag_type: u8,
        timestamp: u32,
        data_size: u32,
        first: &[u8],
    ) -> Result<(), String> {
        if data_size == 0 {
            self.summary.ignored_unknown_tags += 1;
            let complete = self.skip_payload(&[], 0)?;
            if !complete {
                self.end_truncated();
            }
            return Ok(());
        }
        let kind = classify(tag_type, first, data_size);
        let codec = match kind {
            TagKind::VideoConfig { codec }
            | TagKind::VideoMetadata { codec }
            | TagKind::AudioConfig { codec }
            | TagKind::VideoKeyframe { codec }
            | TagKind::VideoInter { codec }
            | TagKind::AudioFrame { codec } => codec,
            TagKind::Ignore => None,
        };
        match kind {
            TagKind::Ignore => {
                self.summary.ignored_unknown_tags += 1;
                let complete = self.skip_payload(first, data_size)?;
                if !complete {
                    self.end_truncated();
                }
                return Ok(());
            }
            TagKind::VideoConfig { .. }
            | TagKind::VideoMetadata { .. }
            | TagKind::AudioConfig { .. } => {
                return self.handle_prefix_tag(tag_type, timestamp, data_size, first, kind);
            }
            _ => {}
        }

        let is_keyframe = matches!(kind, TagKind::VideoKeyframe { .. });
        let is_video_media = matches!(kind, TagKind::VideoKeyframe { .. } | TagKind::VideoInter { .. });
        let is_audio = matches!(kind, TagKind::AudioFrame { .. });

        if self.video_mode {
            if is_video_media {
                if is_keyframe {
                    self.summary.keyframes += 1;
                    // Rotation before admitting a keyframe to the current part.
                    self.rotate_if_needed(timestamp)?;
                    if self.current.is_none() {
                        // First keyframe of the stream: pre-rolled audio shares
                        // the first part and the earliest timestamp anchors it.
                        let earliest = self
                            .preroll
                            .iter()
                            .map(|(_, ts, _)| *ts)
                            .min()
                            .map_or(timestamp, |audio_ts| audio_ts.min(timestamp));
                        self.open_part(earliest)?;
                        // Replay pre-rolled audio frames in arrival order.
                        let preroll = std::mem::take(&mut self.preroll);
                        self.preroll_bytes = 0;
                        for (audio_type, audio_ts, payload) in preroll {
                            self.write_buffered_tag(audio_type, audio_ts, &payload, false, None)?;
                            self.advance_media_clock(audio_ts);
                        }
                    }
                } else if self.current.is_none() {
                    // Inter frames before the first keyframe cannot open a part.
                    self.summary.ignored_video_before_keyframe += 1;
                    let complete = self.skip_payload(first, data_size)?;
                    if !complete {
                        self.end_truncated();
                    }
                    return Ok(());
                }
            } else if is_audio && self.current.is_none() {
                return self.buffer_preroll(tag_type, timestamp, data_size, first, codec);
            }
        } else {
            // Audio-only stream: rotate at audio tag boundaries.
            if is_audio {
                if self.current.is_none() {
                    self.open_part(timestamp)?;
                } else {
                    self.rotate_if_needed(timestamp)?;
                }
            } else if is_video_media && self.current.is_none() {
                self.summary.ignored_video_before_keyframe += 1;
                let complete = self.skip_payload(first, data_size)?;
                if !complete {
                    self.end_truncated();
                }
                return Ok(());
            }
        }

        if self.current.is_none() {
            // Defensive: video-mode audio inter frames or similar before open.
            let complete = self.skip_payload(first, data_size)?;
            if !complete {
                self.end_truncated();
            }
            return Ok(());
        }
        let complete =
            self.write_streamed_tag(tag_type, timestamp, data_size, first, false, codec)?;
        if !complete {
            self.end_truncated();
            return Ok(());
        }
        // Video gate and clock use video DTS, ignoring interleaved audio skew.
        // Audio is authoritative for audio-only streams and initial pre-roll.
        if (self.video_mode && is_video_media) || (!self.video_mode && is_audio) {
            self.advance_media_clock(timestamp);
        }
        if let Some(current) = self.current.as_ref() {
            let (index, bytes) = (current.index, current.bytes_written());
            self.observer.part_progress(index, bytes);
        }
        if self.current.as_ref().is_some_and(|current| current.media_tags() > 0) {
            if !self.current_announced {
                let observer_error = {
                    let current = self.current.as_ref().unwrap();
                    // The tag just written arrived "now". Its output timestamp
                    // is relative to the part's PTS 0, so subtract that media
                    // offset from the callback wall time to report when the
                    // part's timeline actually started (pre-roll included).
                    let media_start_unix_ms = chrono::Utc::now()
                        .timestamp_millis()
                        .saturating_sub(current.last_rel_ms.min(i64::MAX as u64) as i64);
                    self.observer
                        .part_opened(
                            current.index,
                            current.final_path(),
                            media_start_unix_ms,
                        )
                        .err()
                };
                if let Some(err) = observer_error {
                    return Err(err);
                }
                self.current_announced = true;
                self.summary.parts_started += 1;
            }
        }
        Ok(())
    }

    fn drive(&mut self) -> Result<(), String> {
        self.read_header()?;
        loop {
            let mut header = [0u8; FLV_TAG_HEADER_LEN];
            match read_fill(self.input, &mut header).map_err(read_error)? {
                ReadFill::Full => {}
                ReadFill::Eof => {
                    self.close_current(true)?;
                    return Ok(());
                }
                ReadFill::Truncated => {
                    self.end_truncated();
                    self.close_current(true)?;
                    return Ok(());
                }
            }
            let filtered = header[0] & 0x20 != 0;
            let tag_type = header[0] & 0x1F;
            let data_size =
                u32::from_be_bytes([0, header[1], header[2], header[3]]);
            let timestamp =
                u32::from_be_bytes([header[7], header[4], header[5], header[6]]);
            if header[8] != 0 || header[9] != 0 || header[10] != 0 {
                return Err("不支持的 FLV 标签：StreamID 非 0".into());
            }
            if filtered || !matches!(tag_type, 8 | 9 | 18) {
                if tag_type == 18 {
                    self.summary.ignored_script_tags += 1;
                } else {
                    self.summary.ignored_unknown_tags += 1;
                }
                let first = [0u8; 0];
                if !self.skip_payload(&first, data_size)? {
                    self.end_truncated();
                    self.close_current(true)?;
                    return Ok(());
                }
                continue;
            }
            if tag_type == 18 {
                self.summary.ignored_script_tags += 1;
                let first = [0u8; 0];
                if !self.skip_payload(&first, data_size)? {
                    self.end_truncated();
                    self.close_current(true)?;
                    return Ok(());
                }
                continue;
            }
            let prefix_len = (data_size as usize).min(5);
            let mut first = [0u8; 5];
            match read_fill(self.input, &mut first[..prefix_len]).map_err(read_error)? {
                ReadFill::Full => {}
                ReadFill::Eof | ReadFill::Truncated => {
                    self.end_truncated();
                    self.close_current(true)?;
                    return Ok(());
                }
            }
            if tag_type == 8 || tag_type == 9 {
                self.handle_media_tag(tag_type, timestamp, data_size, &first[..prefix_len])?;
            }
            if self.ended {
                self.close_current(true)?;
                return Ok(());
            }
        }
    }
}

/// Run the splitter over `input` until EOF or a fatal error. The caller's
/// observer receives part lifecycle events; the returned summary contains the
/// error (if any) and accounting counters. A current part is always closed
/// best-effort so completed media stays usable.
pub fn run<R: Read>(
    input: &mut R,
    plan: &SplitPlan,
    policy: SplitPolicy,
    observer: &mut dyn SplitObserver,
) -> SplitSummary {
    run_with_duration(input, plan, policy, None, observer)
}

/// Split at the first safe media boundary reached by either configured limit.
pub fn run_with_duration<R: Read>(
    input: &mut R,
    plan: &SplitPlan,
    policy: SplitPolicy,
    segment_duration: Option<Duration>,
    observer: &mut dyn SplitObserver,
) -> SplitSummary {
    run_with_controls(input, plan, policy, segment_duration, None, observer)
}

pub(crate) fn run_with_controls<R: Read>(
    input: &mut R,
    plan: &SplitPlan,
    policy: SplitPolicy,
    segment_duration: Option<Duration>,
    cut_request: Option<&CutRequest>,
    observer: &mut dyn SplitObserver,
) -> SplitSummary {
    let mut splitter = Splitter::new(input, plan, policy, segment_duration, cut_request, observer);
    if segment_duration.is_some_and(|duration| duration.is_zero()) {
        splitter.summary.error = Some("按时间分段的阈值必须大于 0".to_owned());
        cut_request.inspect(|request| request.finish());
        return splitter.summary;
    }
    if let Err(err) = plan.validate() {
        splitter.summary.error = Some(err);
        cut_request.inspect(|request| request.finish());
        return splitter.summary;
    }
    match splitter.drive() {
        Ok(()) => {}
        Err(err) => {
            splitter.summary.error = Some(err);
            // Close the current part so already-written tags stay usable; an
            // observer failure here must not hide the original error.
            let _ = splitter.close_current(true);
        }
    }
    cut_request.inspect(|request| request.finish());
    splitter.summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("blt-flv-split-{name}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn tag(tag_type: u8, timestamp: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(11 + payload.len() + 4);
        let mut header = [0u8; 11];
        header[0] = tag_type;
        header[1] = ((payload.len() >> 16) & 0xFF) as u8;
        header[2] = ((payload.len() >> 8) & 0xFF) as u8;
        header[3] = (payload.len() & 0xFF) as u8;
        header[4] = ((timestamp >> 16) & 0xFF) as u8;
        header[5] = ((timestamp >> 8) & 0xFF) as u8;
        header[6] = (timestamp & 0xFF) as u8;
        header[7] = ((timestamp >> 24) & 0xFF) as u8;
        out.extend_from_slice(&header);
        out.extend_from_slice(payload);
        out.extend_from_slice(&((11 + payload.len()) as u32).to_be_bytes());
        out
    }

    fn flv_stream(flags: u8, tags: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"FLV\x01");
        out.push(flags);
        out.extend_from_slice(&9u32.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        for t in tags {
            out.extend_from_slice(t);
        }
        out
    }

    fn avc_config() -> Vec<u8> {
        vec![0x17, 0x00, 0x00, 0x00, 0x00, 0x01, 0x42, 0x00, 0x1E, 0xFF]
    }
    fn avc_keyframe(seq: u8) -> Vec<u8> {
        let mut v = vec![0x17, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x65, 0x88, 0x84, seq];
        v[4] = 0x00;
        v.push(seq);
        v
    }
    fn avc_inter(seq: u8) -> Vec<u8> {
        vec![0x27, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x41, seq]
    }
    fn aac_config() -> Vec<u8> {
        vec![0xAF, 0x00, 0x12, 0x10]
    }
    fn aac_frame(seq: u8) -> Vec<u8> {
        vec![0xAF, 0x01, seq, seq, seq, seq]
    }

    #[derive(Default)]
    struct Collector {
        opened: Vec<(u32, PathBuf, i64)>,
        closed: Vec<ClosedPart>,
    }
    impl SplitObserver for Collector {
        fn part_opened(
            &mut self,
            index: u32,
            final_path: &Path,
            media_start_unix_ms: i64,
        ) -> Result<(), String> {
            self.opened
                .push((index, final_path.to_path_buf(), media_start_unix_ms));
            Ok(())
        }
        fn part_closed(&mut self, closed: &ClosedPart) -> Result<(), String> {
            self.closed.push(closed.clone());
            Ok(())
        }
    }

    struct ParsedFile {
        flags: u8,
        tags: Vec<(u8, u32, Vec<u8>)>,
        metadata: Vec<u8>,
    }

    fn parse_flv(bytes: &[u8]) -> ParsedFile {
        assert_eq!(&bytes[0..3], b"FLV", "FLV signature");
        assert_eq!(bytes[3], 1);
        let flags = bytes[4];
        let offset = u32::from_be_bytes([bytes[5], bytes[6], bytes[7], bytes[8]]) as usize;
        let mut pos = offset;
        let prev0 = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]);
        assert_eq!(prev0, 0, "PreviousTagSize0");
        pos += 4;
        let mut tags = Vec::new();
        let mut metadata = Vec::new();
        while pos + 11 <= bytes.len() {
            let tag_type = bytes[pos] & 0x1F;
            let size = u32::from_be_bytes([0, bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]]) as usize;
            let ts = u32::from_be_bytes([bytes[pos + 7], bytes[pos + 4], bytes[pos + 5], bytes[pos + 6]]);
            let payload = bytes[pos + 11..pos + 11 + size].to_vec();
            let stored_prev = u32::from_be_bytes([
                bytes[pos + 11 + size],
                bytes[pos + 12 + size],
                bytes[pos + 13 + size],
                bytes[pos + 14 + size],
            ]);
            assert_eq!(stored_prev as usize, 11 + size, "PreviousTagSize");
            if tag_type == 18 {
                metadata = payload.clone();
            }
            tags.push((tag_type, ts, payload));
            pos += 11 + size + 4;
        }
        assert_eq!(pos, bytes.len(), "no trailing bytes after the last tag");
        ParsedFile { flags, tags, metadata }
    }

    fn amf_u32(metadata: &[u8], key: &str, number: bool) -> Option<u32> {
        // Locate the key's UTF-8 bytes preceded by the 2-byte name length; the
        // test metadata has unique keys, so a plain search is sufficient.
        let needle = key.as_bytes();
        let mut search = 0;
        while let Some(rel) = metadata[search..].windows(needle.len()).position(|w| w == needle) {
            let at = search + rel;
            if at >= 2 {
                let declared = u16::from_be_bytes([metadata[at - 2], metadata[at - 1]]) as usize;
                if declared == needle.len() {
                    let value_at = at + needle.len();
                    if number {
                        let raw = &metadata[value_at + 1..value_at + 9];
                        return Some(f64::from_be_bytes(raw.try_into().unwrap()) as u32);
                    }
                    return Some(u32::from(metadata[value_at + 1] != 0));
                }
            }
            search = at + 1;
        }
        None
    }

    fn audio_only_stream(parts: usize, per_part: usize) -> Vec<u8> {
        let mut tags = vec![tag(8, 0, &aac_config())];
        let mut seq = 0u8;
        for _ in 0..parts {
            for _ in 0..per_part {
                tags.push(tag(8, 1000 + seq as u32 * 23, &aac_frame(seq)));
                seq = seq.wrapping_add(1);
            }
        }
        flv_stream(0x04, &tags)
    }

    fn video_gops(gops: usize, frames_per_gop: usize, bytes_per_frame: usize) -> Vec<u8> {
        let mut tags = vec![tag(18, 0, b"onMetaData"), tag(9, 0, &avc_config()), tag(8, 0, &aac_config())];
        let mut seq = 0u8;
        for gop in 0..gops {
            let base = (gop * frames_per_gop) as u32 * 40;
            let mut key = avc_keyframe(seq);
            key.extend(std::iter::repeat_n(0xAA, bytes_per_frame));
            tags.push(tag(9, base + 1, &key));
            for f in 1..frames_per_gop {
                let mut inter = avc_inter(seq);
                inter.extend(std::iter::repeat_n(0xBB, bytes_per_frame));
                tags.push(tag(9, base + f as u32 * 40, &inter));
            }
            for a in 0..2 {
                tags.push(tag(8, base + a as u32 * 23, &aac_frame(seq)));
            }
            seq = seq.wrapping_add(1);
        }
        flv_stream(0x05, &tags)
    }

    #[test]
    fn metadata_placeholder_is_exact_and_codec_aware() {
        let meta = build_metadata(1234, 5678, 0x05, Some(7), Some(10), METADATA_RESERVE).unwrap();
        assert_eq!(meta.len(), METADATA_RESERVE);
        assert_eq!(amf_u32(&meta, "videocodecid", true), Some(7));
        assert_eq!(amf_u32(&meta, "audiocodecid", true), Some(10));
        // Enhanced FourCC numeric ids survive the AMF number round-trip.
        let meta = build_metadata(0, 0, 0x05, Some(0x6876_6331), Some(10), METADATA_RESERVE).unwrap();
        assert_eq!(amf_u32(&meta, "videocodecid", true), Some(0x6876_6331));
        assert!(build_metadata(0, 0, 0x05, Some(7), Some(10), 32).is_err());
    }

    #[test]
    fn metadata_reserve_is_validated_before_any_part_file_is_created() {
        let dir = temp_dir("reserve");
        let minimum = minimum_metadata_reserve();
        assert!(minimum > 128, "both codec ids need more than the old fixed 128 bytes: {minimum}");
        let mut plan = SplitPlan::new(dir.join("show.flv"), OutputContainer::Flv, dir.join("unused"));
        plan.metadata_reserve = minimum - 1;
        assert!(plan.validate().unwrap_err().contains("过小"));
        plan.metadata_reserve = 128;
        assert!(plan.validate().is_err(), "128 bytes cannot carry both codec ids");
        plan.metadata_reserve = minimum;
        assert!(plan.validate().is_ok(), "the derived minimum must be accepted");
        let meta = build_metadata(
            MAX_TIMESTAMP_MS,
            u64::MAX,
            0x05,
            Some(u32::MAX),
            Some(u32::MAX),
            minimum,
        )
        .unwrap();
        assert_eq!(meta.len(), minimum);

        // PartWriter::create builds the codec-aware placeholder before opening
        // the file. A reserve that is too small for the prefix codec ids must
        // fail without leaving an unregistered `<base>_partNNN.flv` behind.
        let prefix = Prefix {
            video_codec: Some(7),
            audio_codec: Some(10),
            ..Default::default()
        };
        plan.metadata_reserve = minimum - 1;
        let err = PartWriter::create(&plan, 0, 0, &prefix, 0x05).unwrap_err();
        assert!(err.contains("预留") && err.contains("不足"), "{err}");
        assert!(
            !plan.work_path(0).exists(),
            "a metadata build failure must not leave a partial part file"
        );
        // The same plan with the derived minimum creates the part normally.
        plan.metadata_reserve = minimum;
        drop(PartWriter::create(&plan, 0, 0, &prefix, 0x05).unwrap());
        assert!(plan.work_path(0).exists());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn enhanced_and_legacy_tag_classification_uses_container_bits_only() {
        let hvc = *b"hvc1";
        let mut config = vec![0x90];
        config.extend_from_slice(&hvc);
        assert!(matches!(
            classify_video(&config, config.len() as u32),
            TagKind::VideoConfig { codec: Some(0x6876_6331) }
        ));
        // Colour metadata: frame type 5 (command) + packet type 4.
        let mut metadata = vec![0xd4];
        metadata.extend_from_slice(&hvc);
        metadata.extend_from_slice(&[1, 2, 3]);
        assert!(matches!(
            classify_video(&metadata, metadata.len() as u32),
            TagKind::VideoMetadata { .. }
        ));
        let mut key = vec![0x91];
        key.extend_from_slice(&hvc);
        key.extend_from_slice(&[0, 0, 0, 1]);
        assert!(matches!(
            classify_video(&key, key.len() as u32),
            TagKind::VideoKeyframe { .. }
        ));
        let mut inter = vec![0xa1];
        inter.extend_from_slice(&hvc);
        assert!(matches!(
            classify_video(&inter, inter.len() as u32),
            TagKind::VideoInter { .. }
        ));
        let mut inter_x = vec![0xa3];
        inter_x.extend_from_slice(&hvc);
        assert!(matches!(
            classify_video(&inter_x, inter_x.len() as u32),
            TagKind::VideoInter { .. }
        ));
        // A command frame (frame type 5) is never media, whatever its packet type.
        let mut command = vec![0xd1];
        command.extend_from_slice(&hvc);
        assert!(matches!(
            classify_video(&command, command.len() as u32),
            TagKind::Ignore
        ));
        // Legacy AVC: command frame, sequence header, keyframe and inter frame.
        assert!(matches!(classify_video(&[0x57, 0x01, 0, 0, 0], 5), TagKind::Ignore));
        assert!(matches!(classify_video(&[0x17, 0x00, 0, 0, 0], 5), TagKind::VideoConfig { .. }));
        assert!(matches!(classify_video(&[0x17, 0x01, 0, 0, 0], 5), TagKind::VideoKeyframe { .. }));
        assert!(matches!(classify_video(&[0x27, 0x01, 0, 0, 0], 5), TagKind::VideoInter { .. }));
        // AAC's SoundFormat 10 sets bit 7; it must not be read as an Enhanced
        // audio tag. Packet type 0 is config, 1 is a raw frame.
        assert!(matches!(classify_audio(&[0xAF, 0x00, 0x12, 0x10], 4), TagKind::AudioConfig { .. }));
        assert!(matches!(classify_audio(&[0xAF, 0x01, 0x11], 3), TagKind::AudioFrame { .. }));
    }

    #[test]
    fn enhanced_colour_metadata_cannot_overwrite_legacy_avc_codec_id() {
        let mut colour = vec![0xd4];
        colour.extend_from_slice(b"avc1"); // enhanced colour/stream metadata FourCC
        colour.extend_from_slice(&[1, 2, 3]);
        // Case 0: metadata before the first keyframe (becomes prefix state).
        // Case 1: metadata mid-part after the video row/part already exists.
        let cases: Vec<Vec<Vec<u8>>> = vec![
            vec![
                tag(9, 0, &avc_config()),
                tag(8, 0, &aac_config()),
                tag(9, 10, &colour),
                tag(9, 1000, &avc_keyframe(0)),
                tag(9, 1040, &avc_inter(1)),
            ],
            vec![
                tag(9, 0, &avc_config()),
                tag(8, 0, &aac_config()),
                tag(9, 1000, &avc_keyframe(0)),
                tag(9, 1040, &avc_inter(1)),
                tag(9, 1060, &colour),
                tag(9, 1080, &avc_inter(2)),
            ],
        ];
        for (case, tags) in cases.into_iter().enumerate() {
            let dir = temp_dir(&format!("codec-meta-{case}"));
            let plan = SplitPlan::new(dir.join("show.flv"), OutputContainer::Flv, dir.join("unused"));
            let input = flv_stream(0x05, &tags);
            let mut observer = Collector::default();
            let summary = run(
                &mut input.as_slice(),
                &plan,
                SplitPolicy::new(64 * 1024).unwrap(),
                &mut observer,
            );
            assert!(summary.error.is_none(), "case {case}: {:?}", summary.error);
            let parsed = parse_flv(&fs::read(&observer.closed[0].flv_path).unwrap());
            assert_eq!(
                amf_u32(&parsed.metadata, "videocodecid", true),
                Some(7),
                "case {case}: the legacy AVC codec id must not become the enhanced colour FourCC"
            );
            assert!(
                parsed.tags.iter().any(|(t, _, p)| *t == 9 && p == &colour),
                "case {case}: the enhanced colour metadata tag is still preserved"
            );
            fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn audio_only_rotates_at_audio_boundaries_before_exceeding_target() {
        let dir = temp_dir("audio");
        let plan = SplitPlan::new(dir.join("show.flv"), OutputContainer::Flv, dir.join("unused"));
        let input = audio_only_stream(6, 10);
        let target = 900u64;
        let mut observer = Collector::default();
        let summary = run(
            &mut input.as_slice(),
            &plan,
            SplitPolicy::new(target).unwrap(),
            &mut observer,
        );
        assert!(summary.error.is_none(), "{:?}", summary.error);
        assert!(summary.rotations >= 2, "summary: {summary:?}");
        assert_eq!(summary.parts_closed, summary.parts_started);
        assert_eq!(observer.opened.len(), observer.closed.len());
        let mut previous_end = None;
        for (i, closed) in observer.closed.iter().enumerate() {
            assert!(closed.flv_path.exists());
            let bytes = fs::read(&closed.flv_path).unwrap();
            let parsed = parse_flv(&bytes);
            assert_eq!(parsed.flags, 0x04, "audio-only header flags part {i}");
            assert_eq!(amf_u32(&parsed.metadata, "hasAudio", false), Some(1));
            assert_eq!(amf_u32(&parsed.metadata, "hasVideo", false), Some(0));
            assert!(parsed.tags.iter().all(|(t, _, _)| *t == 8 || *t == 18));
            // Every part starts with the AAC sequence header prefix.
            let first_audio = parsed.tags.iter().find(|(t, _, _)| *t == 8).unwrap();
            assert_eq!(first_audio.2, aac_config(), "config prefix in part {i}");
            // Only the final part may be below the threshold.
            if i + 1 < observer.closed.len() {
                assert!(closed.flv_bytes >= target, "part {i}: {}", closed.flv_bytes);
            }
            if let Some(prev) = previous_end {
                assert!(closed.flv_bytes > 0 && prev <= closed.duration_ms.max(prev));
            }
            previous_end = Some(closed.duration_ms);
        }
        // Last part must have been closed at EOF (partial).
        assert!(observer.closed.last().unwrap().partial);
        // Concatenated media frames across parts equal the source frames.
        let source_frames = audio_only_stream(6, 10)
            .windows(2)
            .filter(|w| w[0] == 0xAF && w[1] == 0x01)
            .count();
        let part_frames: usize = observer
            .closed
            .iter()
            .map(|closed| {
                parse_flv(&fs::read(&closed.flv_path).unwrap())
                    .tags
                    .iter()
                    .filter(|(t, _, p)| *t == 8 && p.len() >= 2 && p[0] == 0xAF && p[1] == 0x01)
                    .count()
            })
            .sum();
        assert_eq!(part_frames, source_frames);
        // Each part's first media tag timestamp is rebased to 0.
        let parsed = parse_flv(&fs::read(&observer.closed[0].flv_path).unwrap());
        let first_media = parsed.tags.iter().find(|(t, _, p)| *t == 8 && p.len() >= 2 && p[1] == 0x01).unwrap();
        assert_eq!(first_media.1, 0);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn video_parts_start_at_keyframes_and_preserve_every_frame() {
        let dir = temp_dir("video");
        let plan = SplitPlan::new(dir.join("show.flv"), OutputContainer::Flv, dir.join("unused"));
        let input = video_gops(5, 4, 700);
        let target = 5000u64;
        let mut observer = Collector::default();
        let summary = run(&mut input.as_slice(), &plan, SplitPolicy::new(target).unwrap(), &mut observer);
        assert!(summary.error.is_none(), "{:?}", summary.error);
        assert!(summary.rotations >= 2, "summary: {summary:?}");
        assert_eq!(summary.keyframes, 5);
        let mut total_video = 0usize;
        let mut total_audio = 0usize;
        for (i, closed) in observer.closed.iter().enumerate() {
            let parsed = parse_flv(&fs::read(&closed.flv_path).unwrap());
            // First non-config video tag is a keyframe with timestamp 0.
            let first_video_media = parsed
                .tags
                .iter()
                .find(|(t, _, p)| *t == 9 && p.len() >= 2 && p[1] == 1)
                .unwrap_or_else(|| panic!("part {i} has video media"));
            assert_eq!(first_video_media.1, 0, "part {i} first keyframe rebased");
            assert_eq!(first_video_media.2[0] >> 4, 1, "part {i} starts with keyframe");
            // Every part carries both config prefixes before media.
            let configs: Vec<&Vec<u8>> = parsed
                .tags
                .iter()
                .take(3)
                .filter(|(t, _, _)| *t == 9 || *t == 8)
                .map(|(_, _, p)| p)
                .collect();
            assert!(configs.iter().any(|p| **p == avc_config()), "part {i} AVC config");
            assert!(configs.iter().any(|p| **p == aac_config()), "part {i} AAC config");
            assert_eq!(amf_u32(&parsed.metadata, "hasVideo", false), Some(1));
            assert_eq!(amf_u32(&parsed.metadata, "videocodecid", true), Some(7));
            assert_eq!(amf_u32(&parsed.metadata, "audiocodecid", true), Some(10));
            assert_eq!(amf_u32(&parsed.metadata, "filesize", true), Some(closed.flv_bytes as u32));
            // Metadata filesize matches the real file size.
            assert_eq!(closed.flv_bytes as usize, fs::metadata(&closed.flv_path).unwrap().len() as usize);
            if i + 1 < observer.closed.len() {
                assert!(closed.flv_bytes >= target, "part {i} >= target");
            }
            total_video += parsed
                .tags
                .iter()
                .filter(|(t, _, p)| *t == 9 && p.len() >= 2 && p[1] == 1)
                .count();
            total_audio += parsed
                .tags
                .iter()
                .filter(|(t, _, p)| *t == 8 && p.len() >= 2 && p[1] == 1)
                .count();
        }
        assert_eq!(total_video, 5 * 4);
        assert_eq!(total_audio, 5 * 2);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn preroll_audio_before_first_keyframe_joins_the_first_part() {
        let dir = temp_dir("preroll");
        let plan = SplitPlan::new(dir.join("show.flv"), OutputContainer::Flv, dir.join("unused"));
        let tags = vec![
            tag(9, 0, &avc_config()),
            tag(8, 0, &aac_config()),
            tag(8, 40, &aac_frame(1)),
            tag(8, 80, &aac_frame(2)),
            tag(9, 100, &avc_keyframe(3)),
            tag(9, 140, &avc_inter(4)),
        ];
        let input = flv_stream(0x05, &tags);
        let mut observer = Collector::default();
        let summary = run(&mut input.as_slice(), &plan, SplitPolicy::new(64 * 1024).unwrap(), &mut observer);
        assert!(summary.error.is_none(), "{:?}", summary.error);
        assert_eq!(observer.closed.len(), 1);
        let parsed = parse_flv(&fs::read(&observer.closed[0].flv_path).unwrap());
        let audio: Vec<u32> = parsed
            .tags
            .iter()
            .filter(|(t, _, p)| *t == 8 && p[1] == 1)
            .map(|(_, ts, _)| *ts)
            .collect();
        assert_eq!(audio, vec![0, 40], "audio timestamps relative to earliest pre-roll");
        let keyframe = parsed
            .tags
            .iter()
            .find(|(t, _, p)| *t == 9 && p[1] == 1)
            .unwrap();
        assert_eq!(keyframe.1, 60, "keyframe timestamp relative to earliest pre-roll (100-40)");
        assert_eq!(observer.opened.len(), 1);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn five_second_preroll_moves_the_opened_anchor_to_the_part_media_start() {
        let dir = temp_dir("preroll-anchor");
        let plan = SplitPlan::new(dir.join("show.flv"), OutputContainer::Flv, dir.join("unused"));
        let tags = vec![
            tag(9, 0, &avc_config()),
            tag(8, 0, &aac_config()),
            tag(8, 0, &aac_frame(1)),
            tag(8, 40, &aac_frame(2)),
            tag(8, 80, &aac_frame(3)),
            tag(9, 5080, &avc_keyframe(4)),
            tag(9, 5120, &avc_inter(5)),
        ];
        let input = flv_stream(0x05, &tags);
        let mut observer = Collector::default();
        let before = chrono::Utc::now().timestamp_millis();
        let summary = run(
            &mut input.as_slice(),
            &plan,
            SplitPolicy::new(64 * 1024).unwrap(),
            &mut observer,
        );
        let after = chrono::Utc::now().timestamp_millis();
        assert!(summary.error.is_none(), "{:?}", summary.error);
        assert_eq!(observer.opened.len(), 1);
        let anchor = observer.opened[0].2;
        // The Opened callback fires when the keyframe (source ts 5080) is
        // written, but the part's relative timestamp 0 is the first pre-rolled
        // audio frame. The reported media start must be ~5.08 s earlier.
        let callback_estimate = anchor + 5080;
        assert!(
            callback_estimate >= before - 5 && callback_estimate <= after + 5,
            "anchor {anchor} should be the callback wall time minus 5080 ms (before={before}, after={after})"
        );
        assert!(
            anchor < before,
            "pre-roll must move the anchor before the keyframe callback: {anchor} vs {before}"
        );
        // The file really is rebased to the earliest pre-rolled audio.
        let parsed = parse_flv(&fs::read(&observer.closed[0].flv_path).unwrap());
        let audio: Vec<u32> = parsed
            .tags
            .iter()
            .filter(|(t, _, p)| *t == 8 && p[1] == 1)
            .map(|(_, ts, _)| *ts)
            .collect();
        assert_eq!(audio, vec![0, 40, 80]);
        let keyframe = parsed
            .tags
            .iter()
            .find(|(t, _, p)| *t == 9 && p[1] == 1)
            .unwrap();
        assert_eq!(keyframe.1, 5080, "keyframe is 5080 ms after PTS 0");
        assert_eq!(observer.closed[0].duration_ms, 5120);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn enhanced_hevc_and_av1_fixtures_split_cleanly() {
        // Real Enhanced-FLV fixtures are gitignored phase-0 artifacts; run when
        // present in this checkout (and skip otherwise, so clean CI is unaffected).
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let fixtures = manifest.join("../../experiments/phase0-media/fixtures");
        for (name, fourcc) in [
            ("hevc_aac_4s.flv", 0x6876_6331u32),
            ("av1_aac_4s.flv", 0x6176_3031u32),
        ] {
            let path = fixtures.join(name);
            let Ok(source) = fs::read(&path) else {
                eprintln!("skip: fixture {} not present (gitignored)", path.display());
                continue;
            };
            let dir = temp_dir("enhanced");
            let plan = SplitPlan::new(dir.join("show.flv"), OutputContainer::Flv, dir.join("unused"));
            let mut observer = Collector::default();
            let target = 12_000u64;
            let summary = run(&mut source.as_slice(), &plan, SplitPolicy::new(target).unwrap(), &mut observer);
            assert!(summary.error.is_none(), "{name}: {:?}", summary.error);
            assert!(summary.rotations >= 1, "{name}: expected size rotations, summary {summary:?}");
            let source_parsed = parse_flv(&source);
            let source_video: Vec<Vec<u8>> = source_parsed
                .tags
                .iter()
                .filter(|(t, _, p)| *t == 9 && p.len() >= 2 && matches!(p[0] & 0x0f, 1 | 3) && (p[0] & 0x80 != 0))
                .map(|(_, _, p)| p.clone())
                .collect();
            let mut part_video = Vec::new();
            for closed in &observer.closed {
                let parsed = parse_flv(&fs::read(&closed.flv_path).unwrap());
                assert_eq!(amf_u32(&parsed.metadata, "videocodecid", true), Some(fourcc), "{name} fourcc");
                let first_media_video = parsed
                    .tags
                    .iter()
                    .find(|(t, _, p)| *t == 9 && p.len() >= 2 && (p[0] & 0x80 != 0) && matches!(p[0] & 0x0f, 1 | 3))
                    .unwrap_or_else(|| panic!("{name}: part has enhanced video media"));
                assert_eq!(first_media_video.2[0] >> 4 & 7, 1, "{name}: part starts with keyframe");
                // Every part carries the Enhanced sequence start (packet type 0).
                let sequence_start = parsed
                    .tags
                    .iter()
                    .find(|(t, _, p)| *t == 9 && p.len() >= 5 && (p[0] & 0x80 != 0) && (p[0] & 0x0f) == 0)
                    .unwrap_or_else(|| panic!("{name}: sequence start prefix missing"));
                assert_eq!(&sequence_start.2[1..5], &fourcc.to_be_bytes(), "{name}: prefix FourCC");
                for (t, _, p) in &parsed.tags {
                    if *t == 9 && p.len() >= 2 && (p[0] & 0x80 != 0) && matches!(p[0] & 0x0f, 1 | 3) {
                        part_video.push(p.clone());
                    }
                }
                if observer.closed.last().map(|c| c.index) != Some(closed.index) {
                    assert!(closed.flv_bytes >= target, "{name}: non-final part below target");
                }
            }
            // Payload parity: every source video CodedFrames/CodedFramesX tag is
            // present exactly once and unmodified (including CTS bytes).
            assert_eq!(part_video.len(), source_video.len(), "{name}: video frame parity");
            assert_eq!(part_video, source_video, "{name}: video payloads untouched");
            fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn backwards_jumps_and_wraps_are_rebased_without_breaking_order() {
        let dir = temp_dir("timestamps");
        let plan = SplitPlan::new(dir.join("show.flv"), OutputContainer::Flv, dir.join("unused"));
        let tags = vec![
            tag(9, 0, &avc_config()),
            tag(9, 1000, &avc_keyframe(0)),
            tag(9, 1500, &avc_inter(1)),
            tag(9, 2000, &avc_inter(2)),
            // Backwards reset beyond the 1.5 s tolerance (HLS reconnect):
            // continue from the previous output timestamp.
            tag(9, 100, &avc_keyframe(3)),
            tag(9, 140, &avc_inter(4)),
            // Small backwards jitter within tolerance clamps.
            tag(9, 120, &avc_inter(5)),
            // A huge forward jump whose wrapped 32-bit delta is negative
            // clamps; the following 32-bit wrap is then forward progression.
            tag(9, 0xFFFF_FE00, &avc_keyframe(6)),
            tag(9, 0xFFFF_FF00, &avc_inter(7)),
            tag(9, 0x0000_0020, &avc_keyframe(8)),
        ];
        let input = flv_stream(0x01, &tags);
        let mut observer = Collector::default();
        let summary = run(&mut input.as_slice(), &plan, SplitPolicy::new(64 * 1024).unwrap(), &mut observer);
        assert!(summary.error.is_none(), "{:?}", summary.error);
        let parsed = parse_flv(&fs::read(&observer.closed[0].flv_path).unwrap());
        let ts: Vec<u32> = parsed
            .tags
            .iter()
            .filter(|(t, _, p)| *t == 9 && p[1] == 1)
            .map(|(_, ts, _)| *ts)
            .collect();
        // 0,500,1000 then the reset continues at 1001,1041; the jitter tag and
        // the huge out-of-order jump clamp to 1041; then wrap deltas are
        // forward: +256 and +288.
        assert_eq!(ts[0], 0);
        assert_eq!(ts[1], 500);
        assert_eq!(ts[2], 1000);
        assert_eq!(ts[3], 1001, "backwards reset continues from previous output");
        assert_eq!(ts[4], 1041);
        assert_eq!(ts[5], 1041, "small backwards jump clamps");
        assert_eq!(ts[6], 1041, "huge wrapped-back jump clamps");
        assert_eq!(ts[7], 1297, "forward delta after clamp");
        assert_eq!(ts[8], 1585, "32-bit wrap is forward progression");
        assert!(summary.discontinuities >= 1);
        assert!(summary.clamped_tags >= 1);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn manual_cut_coalesces_until_a_keyframe_and_leaves_no_empty_file() {
        for (has_keyframe, expected_parts) in [(false, 1), (true, 2)] {
            let dir = temp_dir("manual_cut");
            let plan = SplitPlan::new(dir.join("show.flv"), OutputContainer::Flv, dir.join("unused"));
            let mut tags = vec![
                tag(9, 0, &avc_config()),
                tag(9, 0, &avc_keyframe(0)),
                tag(9, 40, &avc_inter(1)),
            ];
            if has_keyframe {
                tags.push(tag(9, 80, &avc_keyframe(2)));
                tags.push(tag(9, 120, &avc_keyframe(3)));
            }
            let cut = CutRequest::new();
            assert!(cut.request());
            assert!(cut.request());
            let mut observer = Collector::default();
            let summary = run_with_controls(
                &mut flv_stream(0x01, &tags).as_slice(),
                &plan,
                SplitPolicy::new(u64::MAX).unwrap(),
                None,
                Some(&cut),
                &mut observer,
            );
            assert!(summary.error.is_none(), "{:?}", summary.error);
            assert_eq!(observer.closed.len(), expected_parts);
            assert_eq!(summary.rotations, (expected_parts - 1) as u64);
            assert!(!plan.final_path(expected_parts as u32).exists());
            assert!(!cut.request(), "finished reader rejects cuts");
            fs::remove_dir_all(&dir).ok();
        }
    }

    #[test]
    fn combined_limits_rotate_at_video_keyframes_for_either_threshold() {
        let dir = temp_dir("combined_video");
        let plan = SplitPlan::new(dir.join("show.flv"), OutputContainer::Flv, dir.join("unused"));
        let mut large_keyframe = avc_keyframe(4);
        large_keyframe.resize(4096, 4);
        let input = flv_stream(0x05, &[
            tag(9, 0, &avc_config()),
            tag(8, 0, &aac_config()),
            tag(9, 0, &avc_keyframe(0)),
            tag(8, 8000, &aac_frame(1)), // Interleaved audio cannot advance the video clock.
            tag(9, 800, &avc_keyframe(2)),
            tag(9, 1200, &avc_inter(3)),
            tag(9, 1500, &large_keyframe), // Time reached, size still below limit.
            tag(9, 1600, &avc_keyframe(5)), // Size reached, new segment only 100 ms old.
        ]);
        let mut observer = Collector::default();
        let summary = run_with_duration(
            &mut input.as_slice(),
            &plan,
            SplitPolicy::new(4096).unwrap(),
            Some(Duration::from_secs(1)),
            &mut observer,
        );
        assert!(summary.error.is_none(), "{:?}", summary.error);
        assert_eq!(summary.rotations, 2);
        let first_frames: Vec<_> = observer.closed.iter().map(|part| {
            let parsed = parse_flv(&fs::read(&part.flv_path).unwrap());
            let (_, _, payload) = parsed.tags.iter().find(|(tag, _, payload)| {
                *tag == 9 && payload[1] == 1
            }).unwrap();
            assert_eq!(payload[0], 0x17);
            *payload.last().unwrap()
        }).collect();
        assert_eq!(first_frames, [0, 4, 5]);
        assert!(observer.closed[0].flv_bytes < 4096);
        assert!(observer.closed[1].flv_bytes >= 4096);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn combined_audio_uses_media_elapsed_through_wrap_jitter_and_reset() {
        let dir = temp_dir("combined_audio");
        let plan = SplitPlan::new(dir.join("show.flv"), OutputContainer::Flv, dir.join("unused"));
        let input = flv_stream(0x04, &[
            tag(8, 0, &aac_config()),
            tag(8, 0xffff_ff00, &aac_frame(0)),
            tag(8, 0xffff_ffc0, &aac_frame(1)),
            tag(8, 0xffff_ff80, &aac_frame(2)), // Backwards jitter must not be counted twice.
            tag(8, 0x20, &aac_frame(3)),      // 288 ms since start across a wrap.
            tag(8, 0x30, &aac_frame(4)),      // 304 ms, rotate before this frame.
            tag(8, 0x50, &aac_frame(5)),      // 32 ms elapsed in the new segment.
        ]);
        let mut observer = Collector::default();
        let summary = run_with_duration(
            &mut input.as_slice(),
            &plan,
            SplitPolicy::new(u64::MAX).unwrap(),
            Some(Duration::from_millis(300)),
            &mut observer,
        );
        assert!(summary.error.is_none(), "{:?}", summary.error);
        assert_eq!(summary.rotations, 1);
        let frames: Vec<Vec<_>> = observer.closed.iter().map(|part| {
            parse_flv(&fs::read(&part.flv_path).unwrap()).tags.into_iter()
                .filter(|(tag, _, payload)| *tag == 8 && payload[1] == 1)
                .map(|(_, _, payload)| payload[2]).collect()
        }).collect();
        assert_eq!(frames, [vec![0, 1, 2, 3], vec![4, 5]]);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn media_clock_reanchors_without_losing_elapsed_time_or_overflowing_flv_width() {
        let initial = MediaClock { source_ms: 2800, elapsed_ms: 0 };
        let clock = initial.advance(3000).advance(10).advance(110);
        assert_eq!(clock.elapsed_ms, 300);
        let past_flv_limit = clock.advance(0x8000_0000).advance(0xffff_ffff).advance(1024);
        assert_eq!(past_flv_limit.elapsed_ms, u64::from(u32::MAX) + 1215);
    }

    #[test]
    fn truncated_tail_and_corrupt_header_handling() {
        let dir = temp_dir("truncated");
        let plan = SplitPlan::new(dir.join("show.flv"), OutputContainer::Flv, dir.join("unused"));
        let mut input = video_gops(2, 3, 500);
        // Cut the stream in the middle of the final tag payload.
        let cut = input.len() - 40;
        input.truncate(cut);
        let mut observer = Collector::default();
        let summary = run(&mut input.as_slice(), &plan, SplitPolicy::new(64 * 1024).unwrap(), &mut observer);
        assert!(summary.error.is_none(), "truncated tail is not fatal: {:?}", summary.error);
        assert!(summary.truncated_tail);
        assert_eq!(observer.closed.len(), 1);
        assert!(observer.closed[0].partial);
        // The resulting part is structurally complete (no partial tag left).
        let parsed = parse_flv(&fs::read(&observer.closed[0].flv_path).unwrap());
        let frames = parsed.tags.iter().filter(|(t, _, p)| *t == 9 && p[1] == 1).count();
        assert_eq!(frames, 6, "all six complete video frames survive");
        let audio_frames = parsed
            .tags
            .iter()
            .filter(|(t, _, p)| *t == 8 && p.len() >= 2 && p[1] == 1)
            .count();
        assert_eq!(audio_frames, 2, "the two complete audio tags survive; the truncated one is discarded");

        // Clean EOF works too.
        let dir2 = temp_dir("eof");
        let plan2 = SplitPlan::new(dir2.join("show.flv"), OutputContainer::Flv, dir2.join("unused"));
        let input = video_gops(1, 2, 100);
        let mut observer = Collector::default();
        let summary = run(&mut input.as_slice(), &plan2, SplitPolicy::new(64 * 1024).unwrap(), &mut observer);
        assert!(summary.error.is_none());
        assert!(!summary.truncated_tail);
        assert_eq!(observer.closed.len(), 1);

        // Not an FLV stream / wrong version.
        let bad = vec![b'X', b'L', b'V', 1, 5, 0, 0, 0, 9, 0, 0, 0, 0];
        let summary = run(&mut bad.as_slice(), &plan2, SplitPolicy::new(1024).unwrap(), &mut Collector::default());
        assert!(summary.error.unwrap().contains("FLV"));
        let version = b"FLV\x02\x05\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
        let summary = run(&mut version.as_slice(), &plan2, SplitPolicy::new(1024).unwrap(), &mut Collector::default());
        assert!(summary.error.unwrap().contains("版本"));

        // Zero-media stream: no parts, no files, no events.
        let dir3 = temp_dir("zero");
        let plan3 = SplitPlan::new(dir3.join("show.flv"), OutputContainer::Flv, dir3.join("unused"));
        let tags = vec![tag(9, 0, &avc_config()), tag(9, 40, &avc_inter(1)), tag(9, 80, &avc_inter(2))];
        let input = flv_stream(0x05, &tags);
        let mut observer = Collector::default();
        let summary = run(&mut input.as_slice(), &plan3, SplitPolicy::new(64).unwrap(), &mut observer);
        assert!(summary.error.is_none(), "{:?}", summary.error);
        assert!(observer.opened.is_empty() && observer.closed.is_empty());
        assert_eq!(summary.parts_started, 0);
        assert!(!plan3.final_path(0).exists());
        for entry in fs::read_dir(&dir3).unwrap().flatten() {
            assert_ne!(entry.path().extension().and_then(|e| e.to_str()), Some("flv"));
        }
        fs::remove_dir_all(&dir).ok();
        fs::remove_dir_all(&dir2).ok();
        fs::remove_dir_all(&dir3).ok();
    }

    #[test]
    fn huge_tags_are_streamed_and_unknown_tags_skipped() {
        let dir = temp_dir("huge");
        let plan = SplitPlan::new(dir.join("show.flv"), OutputContainer::Flv, dir.join("unused"));
        let mut huge_key = vec![0x17, 0x01, 0x00, 0x00, 0x00];
        huge_key.extend(std::iter::repeat_n(0x5A, 2 * 1024 * 1024));
        let mut tags = vec![
            tag(18, 0, &vec![0xAB; 200_000]),
            tag(9, 0, &avc_config()),
            tag(9, 1000, &huge_key),
            tag(0x0C, 0, &vec![0xEE; 1000]),
            tag(9, 1040, &avc_inter(1)),
        ];
        let mut input = flv_stream(0x01, &tags);
        // Drop the huge tag's payload from the tag builder after moving it.
        tags.clear();
        let mut observer = Collector::default();
        let summary = run(&mut input.as_slice(), &plan, SplitPolicy::new(64 * 1024).unwrap(), &mut observer);
        assert!(summary.error.is_none(), "{:?}", summary.error);
        assert!(summary.ignored_script_tags >= 1);
        assert!(summary.ignored_unknown_tags >= 1);
        let parsed = parse_flv(&fs::read(&observer.closed[0].flv_path).unwrap());
        let key = parsed.tags.iter().find(|(t, _, p)| *t == 9 && p[1] == 1).unwrap();
        assert_eq!(key.2.len(), 5 + 2 * 1024 * 1024, "huge keyframe preserved");
        // The source's 200 KB script tag is not copied; the only script tag in
        // the part is our fixed-size metadata placeholder.
        let scripts: Vec<&Vec<u8>> = parsed
            .tags
            .iter()
            .filter(|(t, _, _)| *t == 18)
            .map(|(_, _, p)| p)
            .collect();
        assert_eq!(scripts.len(), 1);
        assert_eq!(scripts[0].len(), METADATA_RESERVE);
        assert!(!scripts[0].windows(4).any(|w| w == [0xAB; 4]));
        fs::remove_dir_all(&dir).ok();
        input.clear();
    }

    #[test]
    fn mid_stream_config_update_is_written_and_becomes_next_prefix() {
        let dir = temp_dir("config");
        let plan = SplitPlan::new(dir.join("show.flv"), OutputContainer::Flv, dir.join("unused"));
        let new_config = vec![0x17, 0x00, 0x00, 0x00, 0x00, 0x01, 0x64, 0x00, 0x1F, 0xFE];
        let mut tags = vec![tag(9, 0, &avc_config()), tag(8, 0, &aac_config()), tag(9, 1000, &avc_keyframe(0))];
        for f in 0..20 {
            let mut inter = avc_inter(f);
            inter.extend(std::iter::repeat_n(0xCC, 600));
            tags.push(tag(9, 1040 + f as u32 * 40, &inter));
        }
        tags.push(tag(9, 1900, &new_config));
        tags.push(tag(9, 2000, &avc_keyframe(1)));
        for f in 0..20 {
            let mut inter = avc_inter(f);
            inter.extend(std::iter::repeat_n(0xDD, 600));
            tags.push(tag(9, 2040 + f as u32 * 40, &inter));
        }
        let input = flv_stream(0x05, &tags);
        let mut observer = Collector::default();
        let summary = run(&mut input.as_slice(), &plan, SplitPolicy::new(3000).unwrap(), &mut observer);
        assert!(summary.error.is_none(), "{:?}", summary.error);
        assert!(observer.closed.len() >= 2, "expected rotation: {summary:?}");
        let first = parse_flv(&fs::read(&observer.closed[0].flv_path).unwrap());
        let second = parse_flv(&fs::read(&observer.closed[1].flv_path).unwrap());
        assert!(first.tags.iter().any(|(t, _, p)| *t == 9 && p == &new_config), "update goes into the current part");
        assert_eq!(second.tags.iter().find(|(t, _, _)| *t == 9).unwrap().2, new_config, "later part uses the updated prefix");
        assert_eq!(second.tags.iter().filter(|(t, _, p)| *t == 9 && p == &avc_config()).count(), 0, "old config not replayed after update");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn bounded_pre_roll_and_config_caps_are_enforced_and_counted() {
        let dir = temp_dir("caps");
        let mut plan = SplitPlan::new(dir.join("show.flv"), OutputContainer::Flv, dir.join("unused"));
        plan.max_preroll_tags = 2;
        plan.max_preroll_bytes = 4096;
        plan.max_prefix_bytes = 32;
        let tags = vec![
            tag(9, 0, &avc_config()),
            tag(8, 0, &aac_config()),
            tag(8, 10, &aac_frame(1)),
            tag(8, 20, &aac_frame(2)),
            tag(8, 30, &aac_frame(3)),
            tag(8, 40, &aac_frame(4)),
            tag(9, 100, &avc_keyframe(5)),
        ];
        let input = flv_stream(0x05, &tags);
        let mut observer = Collector::default();
        let summary = run(&mut input.as_slice(), &plan, SplitPolicy::new(64 * 1024).unwrap(), &mut observer);
        assert!(summary.error.is_none(), "{:?}", summary.error);
        assert_eq!(summary.preroll_dropped_tags, 2, "oldest pre-roll tags are dropped first");
        let parsed = parse_flv(&fs::read(&observer.closed[0].flv_path).unwrap());
        let audio: Vec<u32> = parsed
            .tags
            .iter()
            .filter(|(t, _, p)| *t == 8 && p[1] == 1)
            .map(|(_, ts, _)| *ts)
            .collect();
        assert_eq!(audio, vec![0, 10], "only the newest two pre-roll frames are replayed");
        let keyframe = parsed.tags.iter().find(|(t, _, p)| *t == 9 && p[1] == 1).unwrap();
        assert_eq!(keyframe.1, 70, "first part anchored at the oldest kept tag (30)");

        // An oversized config tag is counted and never replayed; the part still
        // opens at its keyframe (codec id is taken from the keyframe tag).
        let dir2 = temp_dir("caps2");
        let mut plan2 = SplitPlan::new(dir2.join("show.flv"), OutputContainer::Flv, dir2.join("unused"));
        plan2.max_prefix_bytes = 8;
        let input = flv_stream(0x05, &[tag(9, 0, &avc_config()), tag(9, 100, &avc_keyframe(0))]);
        let mut observer = Collector::default();
        let summary = run(&mut input.as_slice(), &plan2, SplitPolicy::new(64 * 1024).unwrap(), &mut observer);
        assert!(summary.error.is_none(), "{:?}", summary.error);
        assert!(summary.config_too_large >= 1);
        let parsed = parse_flv(&fs::read(&observer.closed[0].flv_path).unwrap());
        assert!(!parsed.tags.iter().any(|(t, _, p)| *t == 9 && p == &avc_config()), "oversized config not replayed");
        assert!(parsed.tags.iter().any(|(t, _, p)| *t == 9 && p[1] == 1), "keyframe still opens the part");
        fs::remove_dir_all(&dir).ok();
        fs::remove_dir_all(&dir2).ok();
    }

    #[test]
    fn non_flv_targets_write_intermediates_and_report_final_paths() {
        let dir = temp_dir("mp4");
        let hidden = dir.join(".loom-split").join("session");
        fs::create_dir_all(&hidden).unwrap();
        let base = dir.join("show.mp4");
        let plan = SplitPlan::new(base.clone(), OutputContainer::Mp4, hidden.clone());
        let input = video_gops(3, 4, 500);
        let mut observer = Collector::default();
        let summary = run(&mut input.as_slice(), &plan, SplitPolicy::new(5000).unwrap(), &mut observer);
        assert!(summary.error.is_none(), "{:?}", summary.error);
        assert!(observer.closed.len() >= 2, "{summary:?}");
        for (i, closed) in observer.closed.iter().enumerate() {
            assert_eq!(closed.final_path, dir.join(format!("show_part{i:03}.mp4")));
            assert_eq!(closed.flv_path, hidden.join(format!("show_part{i:03}.flv")));
            assert!(closed.flv_path.exists());
            assert!(!closed.final_path.exists(), "splitter never writes the final non-FLV file");
            assert_eq!(closed.flv_bytes, fs::metadata(&closed.flv_path).unwrap().len());
            assert_eq!(observer.opened[i].1, closed.final_path);
        }
        fs::remove_dir_all(&dir).ok();
    }
}
