//! LosslessCut JSON5 exchange. Only the explicitly selected video is executable
//! input. Paths, callbacks and output settings in extensions are never acted on.
use crate::{ClipSpec, EncodeOptions, TaskSpec, fsutil, media, process};
use serde_json::{Map, Value, json};
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

const MAX_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_SEGMENTS: usize = 300;
const SCALE: f64 = 1_000_000.0;

pub fn micros(seconds: f64) -> Result<u64, String> {
    if !seconds.is_finite() || !(0.0..=1_000_000_000.0).contains(&seconds) {
        return Err("时间必须是有效的非负秒数".into());
    }
    Ok((seconds * SCALE).round() as u64)
}

pub fn seconds(us: u64) -> f64 {
    us as f64 / SCALE
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileIdentity {
    pub path: PathBuf,
    pub bytes: u64,
    pub modified: SystemTime,
}

impl FileIdentity {
    pub fn read(path: &Path) -> Result<Self, String> {
        let meta = path
            .metadata()
            .map_err(|e| format!("无法读取 {}（{e}）", path.display()))?;
        if !meta.is_file() || meta.len() == 0 {
            return Err("请选择非空的本地文件".into());
        }
        Ok(Self {
            path: path.to_owned(),
            bytes: meta.len(),
            modified: meta.modified().map_err(|e| e.to_string())?,
        })
    }

    pub fn verify(&self) -> Result<(), String> {
        if &Self::read(&self.path)? != self {
            return Err("文件已变化，请重新核对后再操作".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Video {
    pub file: FileIdentity,
    pub duration_us: u64,
    pub video_tracks: usize,
    pub audio_tracks: usize,
    pub subtitle_tracks: usize,
}

impl Video {
    pub fn probe(ffprobe: &Path, path: &Path) -> Result<Self, String> {
        let file = FileIdentity::read(path)?;
        let mut cmd = Command::new(ffprobe);
        cmd.args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-show_entries",
            "format=duration:stream=codec_type,duration",
            "-of",
            "json",
            "-i",
        ])
        .arg(path);
        let (outcome, output, err) = process::capture(cmd)?;
        if !outcome.success {
            return Err(format!(
                "无法读取视频信息：{}",
                err.lines().next().unwrap_or("ffprobe 失败")
            ));
        }
        file.verify()?;
        let parsed = media::parse_ffprobe_json(path, &output, file.bytes)?;
        let duration_us = micros(parsed.duration_seconds.ok_or("无法确认素材时长")?)?;
        let value: Value = serde_json::from_str(&output).map_err(|e| e.to_string())?;
        let streams = value["streams"].as_array().ok_or("未找到媒体轨道")?;
        let count = |kind: &str| streams.iter().filter(|s| s["codec_type"] == kind).count();
        if duration_us == 0 || count("video") == 0 {
            return Err("素材需要有视频轨道和有效时长".into());
        }
        Ok(Self {
            file,
            duration_us,
            video_tracks: count("video"),
            audio_tracks: count("audio"),
            subtitle_tracks: count("subtitle"),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub id: uuid::Uuid,
    pub start_us: u64,
    /// In a v2 .llc a missing end denotes a marker. The editor resolves
    /// explicit "through end" requests to the probed end before writing v2.
    pub end_us: Option<u64>,
    pub name: String,
    pub tags: String,
    pub enabled: bool,
    extra: Map<String, Value>,
}

impl Segment {
    pub fn new(start_us: u64, end_us: Option<u64>) -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            start_us,
            end_us,
            name: String::new(),
            tags: String::new(),
            enabled: true,
            extra: Map::new(),
        }
    }

    pub fn duplicate(&self) -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            ..self.clone()
        }
    }

    fn check(&self, duration: Option<u64>) -> Result<(), String> {
        if let Some(end) = self.end_us {
            if end <= self.start_us {
                return Err("终点必须晚于起点；单点请使用标记".into());
            }
            if duration.is_some_and(|d| end > d) {
                return Err("终点超过视频时长".into());
            }
        }
        if duration.is_some_and(|d| self.start_us > d) {
            return Err("起点超过视频时长".into());
        }
        Ok(())
    }

    fn value(&self, common_only: bool) -> Result<Value, String> {
        self.check(None)?;
        let mut fields = if common_only { Map::new() } else { self.extra.clone() };
        fields.insert("start".into(), json!(seconds(self.start_us)));
        if let Some(end) = self.end_us {
            fields.insert("end".into(), json!(seconds(end)));
        }
        fields.insert("name".into(), json!(self.name));
        if !self.tags.trim().is_empty() {
            let tags: Map<String, Value> =
                serde_json::from_str(&self.tags).map_err(|_| "标签需填写 JSON 对象，例如 {\"类型\":\"精彩\"}")?;
            fields.insert("tags".into(), Value::Object(tags));
        }
        Ok(Value::Object(fields))
    }
}

#[derive(Clone, Debug, Default)]
pub struct Project {
    pub segments: Vec<Segment>,
    pub version: u64,
    pub media_name: String,
    pub source: Option<FileIdentity>,
    original: String,
    original_ids: Vec<uuid::Uuid>,
    extra: Map<String, Value>,
}

pub fn is_project(path: &Path) -> bool {
    path.extension().is_some_and(|s| s.eq_ignore_ascii_case("llc"))
}

pub fn adjacent(video: &Path) -> PathBuf {
    video.with_file_name(format!(
        "{}-proj.llc",
        video.file_stem().unwrap_or_default().to_string_lossy()
    ))
}

fn read_project(path: &Path) -> Result<String, String> {
    if !is_project(path) {
        return Err("请选择 .llc 工程".into());
    }
    let mut text = String::new();
    let file = fs::File::open(path).map_err(|err| format!("无法打开切片工程：{err}"))?;
    file.take((MAX_BYTES + 1) as u64)
        .read_to_string(&mut text)
        .map_err(|err| format!("无法读取切片工程：{err}"))?;
    if text.len() > MAX_BYTES {
        return Err("工程超过 2 MiB，请拆分后再导入".into());
    }
    Ok(text)
}

// The JSON5 deserializer recurses. Bound nesting before feeding it external
// documents, including ones containing comments and escaped quotes.
fn check_depth(text: &str) -> Result<(), String> {
    let mut chars = text.chars().peekable();
    let mut depth = 0usize;
    while let Some(ch) = chars.next() {
        match ch {
            '/' if chars.peek() == Some(&'/') => {
                chars
                    .by_ref()
                    .find(|c| matches!(c, '\r' | '\n' | '\u{2028}' | '\u{2029}'));
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '*' && chars.peek() == Some(&'/') {
                        chars.next();
                        break;
                    }
                }
            }
            '\'' | '"' => {
                while let Some(c) = chars.next() {
                    if c == ch {
                        break;
                    }
                    if c == '\\' {
                        chars.next();
                    }
                }
            }
            '[' | '{' => {
                depth += 1;
                if depth > 48 {
                    return Err("工程字段嵌套过深".into());
                }
            }
            ']' | '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    Ok(())
}

impl Project {
    pub fn load(path: &Path) -> Result<Self, String> {
        let source = FileIdentity::read(path)?;
        let original = read_project(path)?;
        source.verify()?;
        let text = original.trim_start_matches('\u{feff}');
        check_depth(text)?;
        let mut extra: Map<String, Value> = json5::from_str(text).map_err(|err| format!("工程 JSON5 无效：{err}"))?;
        let version = extra
            .remove("version")
            .and_then(|v| v.as_u64())
            .ok_or("工程缺少有效版本")?;
        let media_name = extra
            .remove("mediaFileName")
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        let Some(Value::Array(rows)) = extra.remove("cutSegments") else {
            return Err("工程缺少片段列表".into());
        };
        if rows.len() > MAX_SEGMENTS {
            return Err(format!("单个工程最多 {MAX_SEGMENTS} 个片段"));
        }
        let mut segments = Vec::with_capacity(rows.len());
        for (index, row) in rows.into_iter().enumerate() {
            let Value::Object(mut fields) = row else {
                return Err(format!("片段 {} 不是对象", index + 1));
            };
            let parse_time = |value: Value| -> Result<_, String> {
                micros(
                    value
                        .as_f64()
                        .ok_or_else(|| format!("第 {} 段时间不是数字", index + 1))?,
                )
            };
            let start = fields.remove("start").map(parse_time).transpose()?.unwrap_or(0);
            let end = fields.remove("end").map(parse_time).transpose()?;
            let mut segment = Segment::new(start, end);
            segment
                .check(None)
                .map_err(|err| format!("第 {} 段：{err}", index + 1))?;
            if let Some(name) = fields.remove("name") {
                segment.name = name.as_str().ok_or("片段名称应为文本")?.to_owned();
            }
            if let Some(tags) = fields.remove("tags") {
                if !tags.is_object() {
                    return Err("片段标签应为对象".into());
                }
                segment.tags = tags.to_string();
            }
            segment.extra = fields;
            segments.push(segment);
        }
        let original_ids = segments.iter().map(|s| s.id).collect();
        Ok(Self {
            segments,
            version,
            source: Some(source),
            media_name,
            original,
            original_ids,
            extra,
        })
    }

    /// Only offer media under the project folder. Absolute paths and paths
    /// through a junction outside it require explicit user selection.
    pub fn nearby_video(&self) -> Option<PathBuf> {
        let parent = self.source.as_ref()?.path.parent()?;
        let relative = Path::new(&self.media_name);
        if !relative
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
            || media::classify_extension(relative.extension()?.to_str()?) != "video"
        {
            return None;
        }
        let file = parent.join(relative);
        (file.is_file() && file.canonicalize().ok()?.starts_with(parent.canonicalize().ok()?)).then_some(file)
    }

    pub fn changed(&self) -> bool {
        self.source.as_ref().is_some_and(|src| {
            src.verify().is_err() || !read_project(&src.path).is_ok_and(|text| text == self.original)
        })
    }

    pub fn has_extensions(&self) -> bool {
        !self.extra.is_empty() || self.segments.iter().any(|segment| !segment.extra.is_empty())
    }

    /// All saves create a new copy. Even if another program writes the chosen
    /// name between the dialog and publication, move_file_new cannot replace it.
    pub fn save_copy(&self, path: &Path, video: &Path, common_only: bool) -> Result<(), String> {
        if !is_project(path) {
            return Err("工程文件名需以 .llc 结尾".into());
        }
        if self.segments.is_empty() || self.segments.len() > MAX_SEGMENTS {
            return Err(format!("请保留 1–{MAX_SEGMENTS} 个片段"));
        }
        let parent = path.parent().ok_or("请选择工程目录")?;
        let video = std::path::absolute(video).map_err(|e| e.to_string())?;
        let relative = video
            .strip_prefix(parent)
            .map_err(|_| "请把工程保存在视频同目录或其上级目录，以便关联视频")?;
        let mut fields = if common_only { Map::new() } else { self.extra.clone() };
        if let Some(subtitles) = fields.get_mut("subtitles") {
            for subtitle in subtitles.as_array_mut().ok_or("字幕格式未知，请仅另存公共字段")? {
                if subtitle["index"].is_null() {
                    continue;
                }
                let target = subtitle["index"]
                    .as_u64()
                    .and_then(|idx| self.original_ids.get(idx as usize))
                    .and_then(|id| self.segments.iter().position(|s| &s.id == id))
                    .ok_or("字幕对应的片段已删除或索引无效，请恢复片段或仅另存公共字段")?;
                subtitle["index"] = json!(target);
            }
        }
        fields.insert("version".into(), json!(2));
        fields.insert("mediaFileName".into(), json!(relative.to_string_lossy()));
        let segments = self
            .segments
            .iter()
            .map(|s| s.value(common_only))
            .collect::<Result<Vec<_>, _>>()?;
        fields.insert("cutSegments".into(), Value::Array(segments));
        let bytes = serde_json::to_vec_pretty(&fields).map_err(|e| e.to_string())?;
        if bytes.len() > MAX_BYTES {
            return Err("另存工程超过 2 MiB，请减少片段或扩展字段".into());
        }
        let temp = parent.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
        let mut file = fs::File::create_new(&temp).map_err(|e| format!("无法创建工程：{e}"))?;
        let result = file.write_all(&bytes).and_then(|_| file.sync_all());
        drop(file);
        let result = result.and_then(|_| fsutil::move_file_new(&temp, path));
        if let Err(err) = result {
            let _ = fs::remove_file(&temp);
            return Err(format!("无法保存工程，请选用新文件名（{err}）"));
        }
        Ok(())
    }

    pub fn plan(&self, video: &Video, output: &Path, encode: Option<EncodeOptions>) -> Result<Vec<ClipSpec>, String> {
        video.file.verify()?;
        self.plan_ranges(&video.file.path, Some(video.duration_us), output, encode)
    }

    /// Simulation can expand editor intervals without touching a sample file.
    pub(crate) fn plan_ranges(&self, input: &Path, duration: Option<u64>, output: &Path, encode: Option<EncodeOptions>) -> Result<Vec<ClipSpec>, String> {
        if self.segments.len() > MAX_SEGMENTS {
            return Err("片段数量超出上限".into());
        }
        if encode.as_ref().is_some_and(|e| e.encoder.is_copy()) {
            return Err("精确切片需要选择视频编码器".into());
        }
        let stem = output.file_stem().ok_or("请选择输出文件名")?.to_string_lossy();
        let mut specs = Vec::new();
        for (index, segment) in self.segments.iter().enumerate() {
            if !segment.enabled {
                continue;
            }
            let Some(end) = segment.end_us else { continue };
            segment
                .check(duration)
                .map_err(|err| format!("第 {} 段：{err}", index + 1))?;
            let name: String = segment
                .name
                .chars()
                .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
                .take(36)
                .collect();
            let target = output.with_file_name(format!(
                "{stem}-{:03}{}.mp4",
                index + 1,
                if name.is_empty() { name } else { format!("-{name}") }
            ));
            let spec = ClipSpec {
                input: input.to_string_lossy().into_owned(),
                output: target.to_string_lossy().into_owned(),
                start_seconds: seconds(segment.start_us),
                duration_seconds: Some(seconds(end - segment.start_us)),
                encode: encode.clone(),
                overwrite: false,
            };
            crate::models::validate_spec(&TaskSpec::Clip(spec.clone()))?;
            specs.push(spec);
        }
        if specs.is_empty() {
            return Err("请启用至少一个有起止时间的片段，标记不出片".into());
        }
        Ok(specs)
    }
}

#[cfg(test)]
mod tests;
