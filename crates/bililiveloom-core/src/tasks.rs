//! Task workers: build an explicit plan, run external tools with progress and
//! cancellation, validate outputs, and only then atomically publish files.

use crate::backend::Inner;
use crate::biliup;
use crate::embedded_engine;
use crate::danmaku::{
    blacklist_text, build_convert_args, generate_hot_progress, activity_times, render_hot_progress, shift_ass, shift_srt,
};
use crate::ffmpeg::{
    build_audio_extract_args, build_burn_args, build_burn_overlay_args, build_clip_args, build_merge_args,
    build_transcode_args, effective_duration, parse_progress_line,
};
use crate::fsutil::{
    check_destination, check_source, ensure_dir, replace_file, task_temp_for, verify_output,
};
use crate::media::{probe_duration, probe_media, MediaInfo};
use crate::models::*;
use crate::process::{run_streaming, CancelToken};
use crate::sync::{execute_tracked, plan_guarded};
use crate::tools;
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::VecDeque;
use std::fs;
use std::io::{BufReader, Read as _, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) struct TaskRunResult {
    pub status: TaskStatus,
    pub error: Option<String>,
    pub outputs: Vec<String>,
    pub stage: String,
    /// Whether the task services should raise a completion notification.
    pub notify: bool,
}

impl TaskRunResult {
    pub fn succeeded(outputs: Vec<String>, stage: &str) -> Self {
        Self {
            status: TaskStatus::Succeeded,
            error: None,
            outputs,
            stage: stage.into(),
            notify: true,
        }
    }
    pub fn failed(error: impl Into<String>) -> Self {
        Self {
            status: TaskStatus::Failed,
            error: Some(error.into()),
            outputs: Vec::new(),
            stage: "失败".into(),
            notify: true,
        }
    }
    pub fn cancelled() -> Self {
        Self {
            status: TaskStatus::Cancelled,
            error: None,
            outputs: Vec::new(),
            stage: "已取消".into(),
            notify: false,
        }
    }
}

enum ExecError {
    Cancelled,
    Failed(String),
    /// Failed after some outputs were already committed (e.g. WebDAV partial
    /// upload). The output list stays visible in the task detail for recovery.
    FailedWithOutputs(String, Vec<String>),
}

impl From<String> for ExecError {
    fn from(value: String) -> Self {
        ExecError::Failed(value)
    }
}

impl From<&str> for ExecError {
    fn from(value: &str) -> Self {
        ExecError::Failed(value.to_string())
    }
}

impl From<std::io::Error> for ExecError {
    fn from(value: std::io::Error) -> Self {
        ExecError::Failed(value.to_string())
    }
}

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(inner: &Inner, task_id: &str) -> Result<Self, String> {
        let dir = inner.data_dir.join("tmp").join(task_id);
        if dir.exists() {
            let _ = fs::remove_dir_all(&dir);
        }
        fs::create_dir_all(&dir).map_err(|e| format!("无法创建任务临时目录：{e}"))?;
        Ok(Self { dir })
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn abs_path(text: &str) -> String {
    std::path::absolute(Path::new(text))
        .unwrap_or_else(|_| PathBuf::from(text))
        .to_string_lossy()
        .into_owned()
}

fn output_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Execute a task synchronously on a dedicated queue worker thread.
pub(crate) fn run_task(inner: &Arc<Inner>, id: &str, spec: &TaskSpec, cancel: &CancelToken) -> TaskRunResult {
    inner.log_task(id, &format!("[开始] {}", task_intro(spec)));
    if let Err(err) = validate_spec(spec) {
        return TaskRunResult::failed(err);
    }
    if let Err(err) = validate_io_targets(spec) {
        return TaskRunResult::failed(err);
    }
    let account_bound = match spec {
        TaskSpec::Upload(_) => true,
        TaskSpec::Download(spec) => {
            spec.account_id.trim() != ANONYMOUS_ACCOUNT_ID || !spec.account.trim().is_empty()
        }
        _ => false,
    };
    if account_bound {
        // Cached metadata proves who was signed in when the task was queued,
        // not who owns the provider alias right now. Verify immediately before
        // the child process can use those credentials.
        if let Err(err) = inner.refresh_accounts_from_provider() {
            return TaskRunResult::failed(format!(
                "开始前无法验证 B 站账户身份，已停止执行：{err}"
            ));
        }
    }
    if let Err(err) = inner.validate_task_account(spec) {
        return TaskRunResult::failed(err);
    }
    let result = match spec {
        TaskSpec::Transcode(s) => run_transcode(inner, id, s, cancel),
        TaskSpec::Burn(s) => run_burn(inner, id, s, cancel),
        TaskSpec::DanmakuConvert(s) => run_convert(inner, id, s, cancel),
        TaskSpec::AudioExtract(s) => run_audio(inner, id, s, cancel),
        TaskSpec::Merge(s) => run_merge(inner, id, s, cancel),
        TaskSpec::Repair(s) => run_repair(inner, id, s, cancel),
        TaskSpec::Clip(s) => run_clip(inner, id, s, cancel),
        TaskSpec::HotProgress(s) => run_hot_progress(inner, id, s, cancel),
        TaskSpec::Download(s) => run_download(inner, id, s, cancel),
        TaskSpec::Upload(s) => run_upload(inner, id, s, cancel),
        TaskSpec::Sync(s) => run_sync(inner, id, s, cancel),
        TaskSpec::Webdav(s) => run_webdav(inner, id, s, cancel),
    };
    match result {
        Ok((outputs, stage)) => {
            inner.progress_task(id, 1.0, &stage);
            TaskRunResult::succeeded(outputs, &stage)
        }
        Err(ExecError::Cancelled) => TaskRunResult::cancelled(),
        Err(ExecError::Failed(message)) => TaskRunResult::failed(message),
        Err(ExecError::FailedWithOutputs(message, outputs)) => {
            let mut result = TaskRunResult::failed(message);
            result.outputs = outputs;
            result.stage = "部分完成，失败".into();
            result
        }
    }
}

/// Validate filesystem-level safety rules shared by the queue entry point and
/// the worker. Kept separate from `validate_spec` because it reads paths.
pub(crate) fn validate_io_targets(spec: &TaskSpec) -> Result<(), String> {
    let check = |output: &str, inputs: &[&str]| -> Result<(), String> {
        let input_paths: Vec<&Path> = inputs.iter().map(|p| Path::new(*p)).collect();
        crate::fsutil::check_output_not_input(Path::new(output), &input_paths)
    };
    match spec {
        TaskSpec::Transcode(s) => check(&s.output, &[&s.input]),
        TaskSpec::Burn(s) => check(&s.output, &[&s.input]),
        TaskSpec::DanmakuConvert(s) => check(&s.output, &[&s.input]),
        TaskSpec::AudioExtract(s) => check(&s.output, &[&s.input]),
        TaskSpec::Merge(s) => check(&s.output, &s.inputs.iter().map(String::as_str).collect::<Vec<_>>()),
        TaskSpec::Repair(s) => check(&s.output, &[&s.input]),
        TaskSpec::Clip(s) => check(&s.output, &[&s.input]),
        TaskSpec::HotProgress(s) => check(&s.output, &[&s.input]),
        TaskSpec::Download(_) | TaskSpec::Upload(_) | TaskSpec::Sync(_) | TaskSpec::Webdav(_) => Ok(()),
    }
}

fn task_intro(spec: &TaskSpec) -> String {
    match spec {
        TaskSpec::Transcode(s) => format!("转码 {} → {}", s.input, s.output),
        TaskSpec::Burn(s) => format!("弹幕压制 {}（{}）→ {}", s.input, s.subtitle, s.output),
        TaskSpec::DanmakuConvert(s) => format!("XML 弹幕转 ASS {} → {}", s.input, s.output),
        TaskSpec::AudioExtract(s) => format!("提取音频 {} → {}", s.input, s.output),
        TaskSpec::Merge(s) => format!("合并 {} 个视频 → {}", s.inputs.len(), s.output),
        TaskSpec::Repair(s) => format!("修复 {} → {}", s.input, s.output),
        TaskSpec::Clip(s) => format!("切片 {}（起点 {:.2}s）→ {}", s.input, s.start_seconds, s.output),
        TaskSpec::HotProgress(s) => format!("生成高能进度 PNG {} → {}", s.input, s.output),
        TaskSpec::Download(s) => format!("下载 {} → {}", s.url, s.output_dir),
        TaskSpec::Upload(s) if s.append_only || !s.append_to.trim().is_empty() => {
            format!("追加 {} 个分 P 到已有稿件 {}", s.files.len(), s.append_to.trim())
        }
        TaskSpec::Upload(s) => format!("上传 {} 个文件：{}", s.files.len(), s.title),
        TaskSpec::Sync(s) => format!("同步 {} → {}", s.source, s.destination),
        TaskSpec::Webdav(s) => format!("WebDAV 同步 {} → {}", s.source, s.base_url),
    }
}

struct FfmpegRun {
    success: bool,
    cancelled: bool,
    code: Option<i32>,
    tail: String,
}

/// Run FFmpeg with `-progress pipe:1`, parsing out_time/speed on stdout and
/// keeping a short stderr tail for a useful error message.
fn run_ffmpeg(
    inner: &Arc<Inner>,
    id: &str,
    ffmpeg: &Path,
    args: &[String],
    total_duration: Option<f64>,
    progress_base: f64,
    progress_span: f64,
    cancel: &CancelToken,
) -> Result<FfmpegRun, ExecError> {
    inner.log_task(id, &format!("[命令] {} {}", ffmpeg.display(), args.join(" ")));
    let mut command = Command::new(ffmpeg);
    command.args(args);
    let mut last_out_seconds = 0.0f64;
    let mut last_speed = String::new();
    let mut stderr_tail: VecDeque<String> = VecDeque::new();
    let mut stage_tick = Instant::now();
    let outcome = run_streaming(command, cancel, |line, is_err| {
        if is_err {
            if !line.trim().is_empty() {
                stderr_tail.push_back(line.trim().to_string());
                while stderr_tail.len() > 8 {
                    stderr_tail.pop_front();
                }
                if stderr_tail.len() <= 2 || line.contains("Error") || line.contains("error") || line.contains("Invalid") {
                    inner.log_task(id, line);
                }
            }
            return;
        }
        if let Some((key, value)) = parse_progress_line(line) {
            match key {
                "out_time_us" | "out_time_ms" => {
                    if let Ok(micros) = value.parse::<f64>() {
                        last_out_seconds = micros / 1_000_000.0;
                    }
                }
                "out_time" => {
                    if let Some(sec) = parse_clock_time(value) {
                        last_out_seconds = sec;
                    }
                }
                "speed" => {
                    last_speed = value.to_string();
                }
                "progress" => {
                    if stage_tick.elapsed() >= Duration::from_millis(300) {
                        stage_tick = Instant::now();
                        let stage = if total_duration.is_some() {
                            format!(
                                "编码中 · {} · 已处理 {}{}",
                                if last_speed.is_empty() { "—" } else { &last_speed },
                                human_duration(last_out_seconds),
                                if total_duration.is_some() { format!(" / {}", human_duration(total_duration.unwrap_or(0.0))) } else { String::new() }
                            )
                        } else {
                            format!("处理中 · 已处理 {}{}", human_duration(last_out_seconds), if last_speed.is_empty() { String::new() } else { format!(" · {}", last_speed) })
                        };
                        let fraction = total_duration
                            .filter(|d| *d > 0.0)
                            .map(|d| progress_base + progress_span * (last_out_seconds / d).clamp(0.0, 1.0))
                            .unwrap_or(progress_base);
                        let remaining = encoding_remaining(total_duration, last_out_seconds, &last_speed);
                        inner.progress_task(id, fraction, &format!("{stage} · 预计剩余 {remaining}"));
                    }
                }
                _ => {}
            }
        } else if !line.trim().is_empty() {
            inner.log_task(id, line);
        }
    });
    let outcome = match outcome {
        Ok(o) => o,
        Err(err) => return Err(ExecError::Failed(err)),
    };
    let tail: Vec<String> = stderr_tail.into_iter().collect();
    Ok(FfmpegRun {
        success: outcome.success,
        cancelled: outcome.cancelled || cancel.is_cancelled(),
        code: outcome.code,
        tail: tail.join(" | "),
    })
}

fn encoding_remaining(duration: Option<f64>, processed: f64, speed: &str) -> String {
    let speed = speed.trim().strip_suffix('x').and_then(|value| value.trim().parse::<f64>().ok());
    if let (Some(duration), Some(speed)) = (duration, speed) {
        if speed.is_finite() && speed > 0.01 && duration.is_finite() && processed.is_finite() {
            return human_duration((duration - processed).max(0.0) / speed);
        }
    }
    "未知".into()
}

fn parse_clock_time(text: &str) -> Option<f64> {
    let mut parts = text.trim().split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let s: f64 = parts.next()?.parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + s)
}

fn ffmpeg_path(inner: &Inner) -> Result<PathBuf, ExecError> {
    let settings = inner.settings.lock().unwrap_or_else(|p| p.into_inner()).clone();
    tools::resolve(&settings).ffmpeg().map(Path::to_path_buf).map_err(ExecError::Failed)
}

fn ffprobe_path(inner: &Inner) -> Option<PathBuf> {
    let settings = inner.settings.lock().unwrap_or_else(|p| p.into_inner()).clone();
    tools::resolve(&settings).ffprobe
}

fn duration_of(ffprobe: Option<&Path>, input: &Path) -> Option<f64> {
    let ffprobe = ffprobe?;
    probe_duration(ffprobe, input).ok().filter(|d| d.is_finite() && *d > 0.0)
}

fn publish_temp(temp: &Path, dest: &Path, overwrite: bool) -> Result<String, String> {
    verify_output(temp)?;
    if dest.exists() && !overwrite {
        return Err(format!("输出文件在任务执行期间出现：{}，未覆盖它。", dest.display()));
    }
    if overwrite {
        replace_file(temp, dest).map_err(|e| format!("发布输出失败 {}：{e}", dest.display()))?;
    } else {
        // A plain check above is racy: two runs targeting the same new name can
        // both see it absent and the second would replace the first. Publish
        // without clobbering so the loser fails instead of destroying output.
        crate::fsutil::move_file_new(temp, dest).map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists || dest.exists() {
                format!("输出文件在任务执行期间出现：{}，未覆盖它。", dest.display())
            } else {
                format!("发布输出失败 {}：{e}", dest.display())
            }
        })?;
    }
    Ok(output_text(dest))
}

fn cancelled() -> ExecError {
    ExecError::Cancelled
}

// ---------------------------------------------------------------------------
// FFmpeg pipelines
// ---------------------------------------------------------------------------

fn run_transcode(inner: &Arc<Inner>, id: &str, spec: &TranscodeSpec, cancel: &CancelToken) -> Result<(Vec<String>, String), ExecError> {
    let input = Path::new(&spec.input);
    check_source(input, "输入视频")?;
    let dest = Path::new(&spec.output);
    check_destination(dest, spec.overwrite)?;
    let ffmpeg = ffmpeg_path(inner)?;
    let ffprobe = ffprobe_path(inner);
    inner.progress_task(id, 0.02, "读取媒体信息");
    let source_duration = duration_of(ffprobe.as_deref(), input);
    let total = effective_duration(source_duration, spec.trim_start, spec.trim_duration);
    if let Some(parent) = dest.parent() {
        ensure_dir(parent)?;
    }
    let temp = task_temp_for(dest, id);
    let _ = fs::remove_file(&temp);
    let args = build_transcode_args(spec, &temp)?;
    inner.progress_task(id, 0.05, "启动 FFmpeg 转码");
    let run = run_ffmpeg(inner, id, &ffmpeg, &args, total, 0.05, 0.93, cancel)?;
    if run.cancelled {
        let _ = fs::remove_file(&temp);
        return Err(cancelled());
    }
    if !run.success {
        let _ = fs::remove_file(&temp);
        return Err(ExecError::Failed(format!("FFmpeg 转码失败（退出码 {:?}）：{}", run.code, run.tail)));
    }
    inner.progress_task(id, 0.985, "校验并发布输出");
    let published = match publish_temp(&temp, dest, spec.overwrite) {
        Ok(path) => path,
        Err(err) => {
            let _ = fs::remove_file(&temp);
            return Err(ExecError::Failed(err));
        }
    };
    Ok((vec![published], "已完成".into()))
}

fn run_clip(inner: &Arc<Inner>, id: &str, spec: &ClipSpec, cancel: &CancelToken) -> Result<(Vec<String>, String), ExecError> {
    let input = Path::new(&spec.input);
    check_source(input, "输入视频")?;
    let dest = Path::new(&spec.output);
    check_destination(dest, spec.overwrite)?;
    let ffmpeg = ffmpeg_path(inner)?;
    let ffprobe = ffprobe_path(inner);
    let source_duration = duration_of(ffprobe.as_deref(), input);
    let total = effective_duration(source_duration, spec.start_seconds, spec.duration_seconds);
    if let Some(d) = source_duration {
        if spec.start_seconds >= d {
            return Err(ExecError::Failed(format!("切片起点 {:.2}s 超过素材时长 {:.2}s", spec.start_seconds, d)));
        }
    }
    if let Some(parent) = dest.parent() {
        ensure_dir(parent)?;
    }
    let temp = task_temp_for(dest, id);
    let _ = fs::remove_file(&temp);
    let args = build_clip_args(spec, &temp)?;
    inner.progress_task(id, 0.05, if spec.encode.is_some() { "启动精确切片（重新编码）" } else { "启动快速切片（复制码流）" });
    let run = run_ffmpeg(inner, id, &ffmpeg, &args, total, 0.05, 0.93, cancel)?;
    if run.cancelled {
        let _ = fs::remove_file(&temp);
        return Err(cancelled());
    }
    if !run.success {
        let _ = fs::remove_file(&temp);
        return Err(ExecError::Failed(format!("FFmpeg 切片失败（退出码 {:?}）：{}", run.code, run.tail)));
    }
    inner.progress_task(id, 0.985, "校验并发布切片");
    let published = match publish_temp(&temp, dest, spec.overwrite) {
        Ok(p) => p,
        Err(err) => { let _ = fs::remove_file(&temp); return Err(ExecError::Failed(err)); }
    };
    Ok((vec![published], "已完成".into()))
}

fn write_subtitle_blacklist(tmpdir: &Path, options: &DanmakuOptions) -> Result<Option<PathBuf>, String> {
    match blacklist_text(options) {
        None => Ok(None),
        Some(text) => {
            let path = tmpdir.join("blacklist.txt");
            fs::write(&path, text).map_err(|e| format!("无法写入弹幕黑名单临时文件：{e}"))?;
            Ok(Some(path))
        }
    }
}

/// Resolve the XML file a `DanmakuConvert` task should feed to DanmakuFactory.
///
/// The workbench may hand over the recorded video (e.g. the FLV/TS file) as
/// the task input. A `.xml` input is used as-is; a video input resolves to the
/// same-base `.xml` sidecar recorded next to it. Anything else is rejected
/// before DanmakuFactory is spawned.
fn resolve_danmaku_xml_input(input: &Path) -> Result<PathBuf, String> {
    if extension_lower(&input.to_string_lossy()) == "xml" {
        return Ok(input.to_path_buf());
    }
    let sidecar = input.with_extension("xml");
    if sidecar.is_file() {
        return Ok(sidecar);
    }
    Err(format!(
        "弹幕转换需要 XML 文件：{} 不是 .xml，且未找到同名 .xml 文件",
        input.display()
    ))
}

/// DanmakuFactory 2.1.2 renders chat, gifts, guards and Super Chats. It exits
/// successfully without producing ASS for an empty or room-change-only XML.
/// Inspect actual rows, since root flags only say which kinds were enabled.
fn ensure_xml_has_danmaku_rows(path: &Path) -> Result<(), String> {
    use quick_xml::{Reader, events::Event};

    let file = fs::File::open(path)
        .map_err(|e| format!("无法读取弹幕 XML {}：{e}", path.display()))?;
    let mut reader = Reader::from_reader(BufReader::new(file));
    let mut buf = Vec::new();
    let mut room_changes = false;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(tag) | Event::Empty(tag)) => {
                let has = |key: &str| tag.try_get_attribute(key).is_ok_and(|v| v.is_some());
                match tag.name().as_ref() {
                    b"d" if has("p") => return Ok(()),
                    b"gift" if has("user") && has("giftname") => return Ok(()),
                    b"guard" | b"sc" if has("user") => return Ok(()),
                    b"roomchange" => room_changes = true,
                    b"d" | b"gift" | b"guard" | b"sc" => {
                        return Err("XML 中的弹幕或互动记录缺少必要属性，无法转换或压制".into());
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(format!("无法解析弹幕 XML {}：{e}", path.display())),
            _ => {}
        }
        buf.clear();
    }
    if room_changes {
        Err("XML 中只有房间变化记录，DanmakuFactory 不支持将房间变化转换为字幕。请选择含普通弹幕、礼物、醒目留言或舰长记录的 XML。".into())
    } else {
        Err("XML 中没有弹幕记录或互动记录，无法转换或压制".into())
    }
}

fn convert_xml_to_ass(
    inner: &Arc<Inner>,
    id: &str,
    danmaku_factory: &Path,
    input: &Path,
    output: &Path,
    options: &DanmakuOptions,
    blacklist: Option<&Path>,
    cancel: &CancelToken,
) -> Result<(), ExecError> {
    ensure_xml_has_danmaku_rows(input).map_err(ExecError::Failed)?;
    let args = build_convert_args(input, output, options, blacklist)?;
    let mut cmd = Command::new(danmaku_factory);
    cmd.args(&args);
    inner.log_task(id, &format!("[命令] {} {}", danmaku_factory.display(), args.join(" ")));
    let outcome = run_streaming(cmd, cancel, |line, _| {
        if !line.trim().is_empty() {
            inner.log_task(id, line);
        }
    })
    .map_err(ExecError::Failed)?;
    if outcome.cancelled || cancel.is_cancelled() {
        return Err(cancelled());
    }
    if !outcome.success {
        return Err(ExecError::Failed(format!(
            "DanmakuFactory 失败（退出码 {:?}）。请检查 XML 是否有效、字体是否存在，以及输出目录是否可写。",
            outcome.code
        )));
    }
    verify_output(output)?;
    Ok(())
}

fn run_convert(inner: &Arc<Inner>, id: &str, spec: &DanmakuConvertSpec, cancel: &CancelToken) -> Result<(Vec<String>, String), ExecError> {
    let resolved_input =
        resolve_danmaku_xml_input(Path::new(&spec.input)).map_err(ExecError::Failed)?;
    let input = resolved_input.as_path();
    check_source(input, "XML 弹幕文件")?;
    let dest = Path::new(&spec.output);
    check_destination(dest, spec.overwrite)?;
    let danmaku = inner.data_dir.clone();
    let _ = danmaku;
    let settings = inner.settings.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let factory = tools::resolve(&settings).danmaku_factory().map_err(|e| ExecError::Failed(e))?.to_path_buf();
    let scratch = Scratch::new(inner, id).map_err(ExecError::Failed)?;
    inner.progress_task(id, 0.05, "解析 XML 并生成 ASS");
    if let Some(parent) = dest.parent() { ensure_dir(parent)?; }
    let temp = task_temp_for(dest, id);
    let _ = fs::remove_file(&temp);
    let blacklist = write_subtitle_blacklist(&scratch.dir, &spec.options)?;
    let result = convert_xml_to_ass(inner, id, &factory, input, &temp, &spec.options, blacklist.as_deref(), cancel);
    if let Err(err) = result {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }
    inner.progress_task(id, 0.9, "校验 ASS 并发布");
    let published = match publish_temp(&temp, dest, spec.overwrite) {
        Ok(p) => p,
        Err(err) => { let _ = fs::remove_file(&temp); return Err(ExecError::Failed(err)); }
    };
    inner.log_task(id, &format!("[输出] {published}"));
    Ok((vec![published], "已完成".into()))
}

fn run_burn(inner: &Arc<Inner>, id: &str, spec: &BurnSpec, cancel: &CancelToken) -> Result<(Vec<String>, String), ExecError> {
    let input = Path::new(&spec.input);
    let subtitle = Path::new(&spec.subtitle);
    check_source(input, "输入视频")?;
    check_source(subtitle, "弹幕/字幕文件")?;
    let dest = Path::new(&spec.output);
    check_destination(dest, spec.overwrite)?;
    let settings = inner.settings.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let resolved = tools::resolve(&settings);
    let ffmpeg = resolved.ffmpeg().map_err(|e| ExecError::Failed(e))?.to_path_buf();
    let ffprobe = resolved.ffprobe.clone();
    let scratch = Scratch::new(inner, id).map_err(ExecError::Failed)?;
    let ext = extension_lower(&spec.subtitle);
    let subtitle_relative = if ext == "xml" {
        inner.progress_task(id, 0.03, "用 DanmakuFactory 转换 XML");
        let factory = resolved.danmaku_factory().map_err(|e| ExecError::Failed(e))?.to_path_buf();
        let blacklist = write_subtitle_blacklist(&scratch.dir, &spec.danmaku)?;
        let ass_path = scratch.dir.join("sub.ass");
        convert_xml_to_ass(inner, id, &factory, subtitle, &ass_path, &spec.danmaku, blacklist.as_deref(), cancel)?;
        if spec.subtitle_offset_seconds != 0.0 {
            // DanmakuFactory always writes the XML clock; apply the requested
            // subtitle offset after conversion, exactly as for plain ASS input.
            let text = fs::read_to_string(&ass_path)
                .map_err(|e| ExecError::Failed(format!("无法读取刚生成的 ASS：{e}")))?;
            let shifted = shift_ass(&text, spec.subtitle_offset_seconds).map_err(ExecError::Failed)?;
            fs::write(&ass_path, shifted)
                .map_err(|e| ExecError::Failed(format!("无法写回偏移后的 ASS：{e}")))?;
        }
        "sub.ass".to_string()
    } else if ext == "ass" || ext == "ssa" {
        let text = fs::read_to_string(subtitle).map_err(|e| ExecError::Failed(format!("无法读取 ASS 字幕：{e}")))?;
        let shifted = if spec.subtitle_offset_seconds != 0.0 {
            shift_ass(&text, spec.subtitle_offset_seconds).map_err(ExecError::Failed)?
        } else {
            text
        };
        fs::write(scratch.dir.join("sub.ass"), shifted).map_err(|e| ExecError::Failed(format!("无法写入临时字幕：{e}")))?;
        "sub.ass".to_string()
    } else if ext == "srt" {
        let text = fs::read_to_string(subtitle).map_err(|e| ExecError::Failed(format!("无法读取 SRT 字幕：{e}")))?;
        let shifted = if spec.subtitle_offset_seconds != 0.0 {
            shift_srt(&text, spec.subtitle_offset_seconds).map_err(ExecError::Failed)?
        } else {
            text
        };
        fs::write(scratch.dir.join("sub.srt"), shifted).map_err(|e| ExecError::Failed(format!("无法写入临时字幕：{e}")))?;
        "sub.srt".to_string()
    } else {
        return Err(ExecError::Failed("字幕只支持 .xml、.ass、.ssa、.srt".into()));
    };
    let overlay_layout = if let Some(overlay) = &spec.hot_progress_overlay {
        let probe = ffprobe.as_deref().ok_or_else(|| ExecError::Failed("高能进度叠加需要 ffprobe 才能读取视频宽度与时长".into()))?;
        let info = crate::media::probe_media(probe, input)
            .map_err(|e| ExecError::Failed(format!("读取高能进度叠加所需的视频信息失败：{e}")))?;
        // The PNG is overlaid after any encode.resolution scale/pad, so draw
        // it at the final display width (or source width when not resizing).
        let width = spec.encode.resolution.map(|[w, _]| w).unwrap_or_else(|| info.width.unwrap_or(0));
        if !(100..=8000).contains(&width) {
            return Err(ExecError::Failed("无法读取视频宽度（高能进度叠加需要 100–8000 像素宽）".into()));
        }
        let duration = info.duration_seconds
            .or_else(|| duration_of(ffprobe.as_deref(), input))
            .filter(|d| d.is_finite() && *d > 0.0)
            .ok_or_else(|| ExecError::Failed("无法读取视频时长，不能生成高能进度叠加".into()))?;
        inner.progress_task(id, 0.09, "生成高能进度叠加图层");
        let progress_png = scratch.dir.join("hot_progress.png");
        // Use the already prepared subtitle in scratch: it has the subtitle
        // offset applied (XML/ASS/SRT), so the activity curve follows what is
        // actually burned on screen. SRT cue starts are supported too.
        let times_path = scratch.dir.join(&subtitle_relative);
        // Align the progress layer with the output window: bucket only the
        // trimmed range (shifted to output time zero), stretch the wipe to its
        // duration, and delay its PTS by trim_start so output-side -ss lands on
        // the first animation frame.
        let progress_start = spec.trim_start.max(0.0);
        if progress_start >= duration {
            return Err(ExecError::Failed(format!("裁剪起点 {progress_start:.3}s 超出源视频时长 {duration:.3}s，无法叠加快能进度")));
        }
        let remaining = (duration - progress_start).max(0.001);
        // Never stretch the wipe beyond what the source can actually emit
        // when trim_duration asks for more than the remaining duration.
        let timeline_duration = spec.trim_duration.map(|d| d.min(remaining)).unwrap_or(remaining).max(0.001);
        let hp_spec = HotProgressSpec {
            input: times_path.to_string_lossy().into_owned(),
            output: progress_png.to_string_lossy().into_owned(),
            width,
            height: overlay.height,
            interval_seconds: overlay.interval_seconds,
            duration_seconds: timeline_duration,
            color: overlay.color.clone(),
            fill_color: overlay.fill_color.clone(),
            overwrite: true,
        };
        let times: Vec<f64> = activity_times(&times_path).map_err(ExecError::Failed)?
            .into_iter()
            .map(|time| time - progress_start)
            .filter(|time| *time >= 0.0 && *time < timeline_duration)
            .collect();
        let bytes = render_hot_progress(&hp_spec, &times).map_err(ExecError::Failed)?;
        fs::write(&progress_png, &bytes)
            .map_err(|e| ExecError::Failed(format!("写入临时高能进度图层失败：{e}")))?;
        Some((width, timeline_duration, progress_start))
    } else {
        None
    };
    if let Some(parent) = dest.parent() { ensure_dir(parent)?; }
    let temp = task_temp_for(dest, id);
    let temp_abs = PathBuf::from(abs_path(&output_text(&temp)));
    let _ = fs::remove_file(&temp);
    let total = effective_duration(
        duration_of(ffprobe.as_deref(), input),
        spec.trim_start,
        spec.trim_duration,
    );
    // Run FFmpeg inside the scratch dir so the filtergraph only sees a simple
    // relative subtitle filename (no drive colon / spaces to mis-parse).
    let fonts_dir = if spec.fonts_dir.trim().is_empty() { String::new() } else { abs_path(spec.fonts_dir.trim()) };
    let adjusted = BurnSpec {
        input: abs_path(&spec.input),
        subtitle: abs_path(&spec.subtitle),
        output: output_text(&temp_abs),
        encode: spec.encode.clone(),
        danmaku: spec.danmaku.clone(),
        subtitle_offset_seconds: spec.subtitle_offset_seconds,
        trim_start: spec.trim_start,
        trim_duration: spec.trim_duration,
        fonts_dir,
        overwrite: spec.overwrite,
        hot_progress_overlay: spec.hot_progress_overlay.clone(),
    };
    let args = if let Some((width, duration, progress_start)) = overlay_layout {
        build_burn_overlay_args(&adjusted, &temp_abs, &subtitle_relative, "hot_progress.png", width, duration, progress_start)?
    } else {
        build_burn_args(&adjusted, &temp_abs, &subtitle_relative)?
    };
    inner.progress_task(id, 0.22, "启动 FFmpeg 弹幕压制");
    inner.log_task(id, &format!("[工作目录] {}", scratch.dir.display()));
    let mut command = Command::new(&ffmpeg);
    command.args(&args).current_dir(&scratch.dir);
    // Reuse the progress parser by routing through a small local adaptation:
    // run_ffmpeg currently spawns its own command, so implement the loop via a
    // sibling helper that accepts a prepared Command.
    let run = run_prepared_ffmpeg(inner, id, command, total, 0.22, 0.75, cancel)?;
    if run.cancelled {
        let _ = fs::remove_file(&temp);
        return Err(cancelled());
    }
    if !run.success {
        let _ = fs::remove_file(&temp);
        return Err(ExecError::Failed(format!("FFmpeg 弹幕压制失败（退出码 {:?}）：{}", run.code, run.tail)));
    }
    inner.progress_task(id, 0.985, "校验并发布压制视频");
    let published = match publish_temp(&temp, dest, spec.overwrite) {
        Ok(p) => p,
        Err(err) => { let _ = fs::remove_file(&temp); return Err(ExecError::Failed(err)); }
    };
    inner.log_task(id, &format!("[输出] {published}"));
    Ok((vec![published], "已完成".into()))
}

/// Same as `run_ffmpeg`, but for an already prepared `Command` (e.g. with a
/// custom working directory for libass).
fn run_prepared_ffmpeg(
    inner: &Arc<Inner>,
    id: &str,
    command: Command,
    total_duration: Option<f64>,
    progress_base: f64,
    progress_span: f64,
    cancel: &CancelToken,
) -> Result<FfmpegRun, ExecError> {
    let mut last_out_seconds = 0.0f64;
    let mut last_speed = String::new();
    let mut stderr_tail: VecDeque<String> = VecDeque::new();
    let mut stage_tick = Instant::now();
    let outcome = run_streaming(command, cancel, |line, is_err| {
        if is_err {
            if !line.trim().is_empty() {
                stderr_tail.push_back(line.trim().to_string());
                while stderr_tail.len() > 8 { stderr_tail.pop_front(); }
                if stderr_tail.len() <= 2 || line.contains("Error") || line.contains("error") || line.contains("Invalid") {
                    inner.log_task(id, line);
                }
            }
            return;
        }
        if let Some((key, value)) = parse_progress_line(line) {
            match key {
                "out_time_us" | "out_time_ms" => {
                    if let Ok(micros) = value.parse::<f64>() { last_out_seconds = micros / 1_000_000.0; }
                }
                "out_time" => { if let Some(sec) = parse_clock_time(value) { last_out_seconds = sec; } }
                "speed" => last_speed = value.to_string(),
                "progress" => {
                    if stage_tick.elapsed() >= Duration::from_millis(300) {
                        stage_tick = Instant::now();
                        let stage = format!("压制中 · {} · 已处理 {}{}", if last_speed.is_empty() { "—" } else { &last_speed }, human_duration(last_out_seconds), total_duration.map(|d| format!(" / {}", human_duration(d))).unwrap_or_default());
                        let fraction = total_duration.filter(|d| *d > 0.0).map(|d| progress_base + progress_span * (last_out_seconds / d).clamp(0.0, 1.0)).unwrap_or(progress_base);
                        let remaining = encoding_remaining(total_duration, last_out_seconds, &last_speed);
                        inner.progress_task(id, fraction, &format!("{stage} · 预计剩余 {remaining}"));
                    }
                }
                _ => {}
            }
        } else if !line.trim().is_empty() {
            inner.log_task(id, line);
        }
    });
    let outcome = outcome.map_err(ExecError::Failed)?;
    let tail: Vec<String> = stderr_tail.into_iter().collect();
    Ok(FfmpegRun { success: outcome.success, cancelled: outcome.cancelled || cancel.is_cancelled(), code: outcome.code, tail: tail.join(" | ") })
}

fn run_audio(inner: &Arc<Inner>, id: &str, spec: &AudioExtractSpec, cancel: &CancelToken) -> Result<(Vec<String>, String), ExecError> {
    let input = Path::new(&spec.input);
    check_source(input, "输入音视频")?;
    let dest = Path::new(&spec.output);
    check_destination(dest, spec.overwrite)?;
    let ffmpeg = ffmpeg_path(inner)?;
    let ffprobe = ffprobe_path(inner);
    let mut adjusted = spec.clone();
    if let Some((_, _)) = spec.format.bitrate_bounds() {
        if adjusted.bitrate_kbps.is_none() {
            adjusted.bitrate_kbps = Some(adjusted.format.default_bitrate());
        }
    }
    let total = duration_of(ffprobe.as_deref(), input);
    if let Some(parent) = dest.parent() { ensure_dir(parent)?; }
    let temp = task_temp_for(dest, id);
    let _ = fs::remove_file(&temp);
    let args = build_audio_extract_args(&adjusted, &temp)?;
    inner.progress_task(id, 0.05, "提取音频");
    let run = run_ffmpeg(inner, id, &ffmpeg, &args, total, 0.05, 0.93, cancel)?;
    if run.cancelled { let _ = fs::remove_file(&temp); return Err(cancelled()); }
    if !run.success {
        let _ = fs::remove_file(&temp);
        return Err(ExecError::Failed(format!("FFmpeg 音频提取失败（退出码 {:?}）：{}", run.code, run.tail)));
    }
    inner.progress_task(id, 0.985, "校验并发布音频");
    let published = match publish_temp(&temp, dest, spec.overwrite) {
        Ok(p) => p,
        Err(err) => { let _ = fs::remove_file(&temp); return Err(ExecError::Failed(err)); }
    };
    Ok((vec![published], "已完成".into()))
}

fn concat_escape(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    format!("file '{}'", text.replace('\'', "'\\''"))
}

fn run_merge(inner: &Arc<Inner>, id: &str, spec: &MergeSpec, cancel: &CancelToken) -> Result<(Vec<String>, String), ExecError> {
    if spec.inputs.len() < 2 {
        return Err(ExecError::Failed("至少选择两个输入视频".into()));
    }
    for (i, input) in spec.inputs.iter().enumerate() {
        check_source(Path::new(input), &format!("第 {} 个输入视频", i + 1))?;
    }
    let dest = Path::new(&spec.output);
    check_destination(dest, spec.overwrite)?;
    let ffmpeg = ffmpeg_path(inner)?;
    let ffprobe = ffprobe_path(inner);
    // Stream-copy concat is only safe when the inputs share the codec,
    // picture geometry (and sane fps) plus audio presence/codec. Check with
    // ffprobe before creating any output; re-encoding skips this constraint.
    if spec.encode.is_none() {
        let ffprobe = ffprobe.as_deref().ok_or_else(|| ExecError::Failed("启用 FFprobe 后才能检查复制码流合并的输入".into()))?;
        check_merge_compatibility(ffprobe, &spec.inputs).map_err(ExecError::Failed)?;
    }
    let scratch = Scratch::new(inner, id).map_err(ExecError::Failed)?;
    let list_path = scratch.dir.join("concat.txt");
    let mut list = String::new();
    let mut total = Some(0.0f64);
    for input in &spec.inputs {
        list.push_str(&concat_escape(Path::new(&abs_path(input))));
        list.push('\n');
        match duration_of(ffprobe.as_deref(), Path::new(input)) {
            Some(d) => { if let Some(t) = total.as_mut() { *t += d; } }
            None => total = None,
        }
    }
    let mut file = fs::File::create(&list_path).map_err(|e| ExecError::Failed(format!("无法创建 concat 列表：{e}")))?;
    file.write_all(list.as_bytes()).map_err(|e| ExecError::Failed(format!("无法写入 concat 列表：{e}")))?;
    drop(file);
    if let Some(parent) = dest.parent() { ensure_dir(parent)?; }
    let temp = task_temp_for(dest, id);
    let _ = fs::remove_file(&temp);
    let args = build_merge_args(spec, &list_path, &temp)?;
    inner.progress_task(id, 0.04, if spec.encode.is_some() { "合并并重新编码" } else { "合并视频（复制码流）" });
    let run = run_ffmpeg(inner, id, &ffmpeg, &args, total, 0.04, 0.94, cancel)?;
    if run.cancelled { let _ = fs::remove_file(&temp); return Err(cancelled()); }
    if !run.success {
        let _ = fs::remove_file(&temp);
        return Err(ExecError::Failed(format!(
            "FFmpeg 合并失败（退出码 {:?}）。若素材编码/参数不一致，请选择“重新编码”：{}",
            run.code, run.tail
        )));
    }
    inner.progress_task(id, 0.985, "校验并发布合并视频");
    let published = match publish_temp(&temp, dest, spec.overwrite) {
        Ok(p) => p,
        Err(err) => { let _ = fs::remove_file(&temp); return Err(ExecError::Failed(err)); }
    };
    Ok((vec![published], "已完成".into()))
}

pub(crate) fn check_merge_compatibility(ffprobe: &Path, inputs: &[String]) -> Result<(), String> {
    if inputs.len() < 2 { return Err("至少选择两个文件进行检查".into()); }
    let mut infos = Vec::with_capacity(inputs.len());
    for (index, input) in inputs.iter().enumerate() {
        let info = probe_media(ffprobe, Path::new(input))?;
        if let Some(error) = info.probe_error.as_deref() {
            return Err(format!("第 {} 个输入无法探测：{error}", index + 1));
        }
        if info.video_codec.is_empty() || info.width.is_none() || info.height.is_none() {
            return Err(format!("第 {} 个输入缺少可用的视频流参数", index + 1));
        }
        infos.push(info);
    }
    if let Some(reason) = merge_stream_mismatch(&infos) {
        return Err(format!("输入流参数不一致：{reason}。请选择重新编码或先统一转码。"));
    }
    Ok(())
}

/// Return a human-readable reason when stream-copy concatenation of `infos`
/// would be unsafe. Empty/missing probe values are left to FFmpeg's fallback.
fn merge_stream_mismatch(infos: &[MediaInfo]) -> Option<String> {
    let first = infos.first()?;
    for (index, info) in infos.iter().enumerate().skip(1) {
        let n = index + 1;
        if info.video_codec != first.video_codec {
            return Some(format!("视频编码不一致（第1个 {}，第{n}个 {}）", if first.video_codec.is_empty() { "未知" } else { &first.video_codec }, if info.video_codec.is_empty() { "未知" } else { &info.video_codec }));
        }
        if info.width != first.width || info.height != first.height {
            return Some(format!("画面分辨率不一致（第1个 {}×{}，第{n}个 {}×{}）", first.width.unwrap_or(0), first.height.unwrap_or(0), info.width.unwrap_or(0), info.height.unwrap_or(0)));
        }
        if let (Some(a), Some(b)) = (first.fps, info.fps) {
            if (a - b).abs() > 0.5 {
                return Some(format!("帧率不一致（第1个 {a:.3} fps，第{n}个 {b:.3} fps）"));
            }
        }
        let first_has_audio = !first.audio_codec.trim().is_empty();
        let this_has_audio = !info.audio_codec.trim().is_empty();
        if first_has_audio != this_has_audio {
            return Some(format!("音轨有无不一致（第1个{}音轨，第{n}个{}音轨）", if first_has_audio { "有" } else { "无" }, if this_has_audio { "有" } else { "无" }));
        }
        if first_has_audio && info.audio_codec != first.audio_codec {
            return Some(format!("音频编码不一致（第1个 {}，第{n}个 {}）", first.audio_codec, info.audio_codec));
        }
    }
    None
}

/// Temporary repair workspace beside the destination. Keeping it on the same
/// volume lets the final move be atomic and avoids cross-device failures.
///
/// The directory is created with `create_dir` (create-new semantics) under a
/// random UUID name, so two repair runs can never share it. Dropping the guard
/// removes only the directory this run created; a pre-existing directory is
/// never reused or deleted.
struct RepairWorkspace(PathBuf);

impl RepairWorkspace {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for RepairWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Create a fresh repair workspace under `parent`. A name collision (the
/// random directory already exists) only makes us pick another random name;
/// nothing pre-existing is removed. The returned guard cleans the workspace up
/// on every exit path (success, error and cancellation).
fn create_repair_workspace(parent: &Path) -> Result<RepairWorkspace, String> {
    for _ in 0..16 {
        let candidate = parent.join(format!(".blt-repair-{}", uuid::Uuid::new_v4().simple()));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(RepairWorkspace(candidate)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(format!(
                    "无法创建修复临时目录 {}：{err}",
                    candidate.display()
                ))
            }
        }
    }
    Err("无法创建修复临时目录：随机目录名连续冲突".into())
}

fn mesio_repair_args(input: &Path, output_dir: &Path) -> Vec<String> {
    vec![
        "--fix".into(),
        "--disable-log-file".into(),
        "-o".into(),
        output_dir.to_string_lossy().into_owned(),
        input.to_string_lossy().into_owned(),
    ]
}

fn collect_repair_outputs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("flv"))
        })
        .collect();
    // Part order decides which repaired output becomes the primary file.
    // mesio names parts `<name>_p000.flv`, `<name>_p001.flv`, ... (zero-padded
    // to three digits); plain string order would put `_p1000` before `_p999`
    // once a repair produces more than 999 parts. Compare digit runs
    // numerically, with the raw path as a deterministic tie-break.
    files.sort_by(|a, b| {
        let a_name = a.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        let b_name = b.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        natural_file_name_order(&a_name, &b_name).then_with(|| a.cmp(b))
    });
    files
}

/// Compare two file names with embedded digit runs ordered by numeric value.
fn natural_file_name_order(a: &str, b: &str) -> Ordering {
    let mut a = a.chars().peekable();
    let mut b = b.chars().peekable();
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut a_run = String::new();
                while let Some(c) = a.peek().copied() {
                    if c.is_ascii_digit() { a_run.push(c); a.next(); } else { break; }
                }
                let mut b_run = String::new();
                while let Some(c) = b.peek().copied() {
                    if c.is_ascii_digit() { b_run.push(c); b.next(); } else { break; }
                }
                let a_digits = a_run.trim_start_matches('0');
                let b_digits = b_run.trim_start_matches('0');
                let ordering = a_digits
                    .len()
                    .cmp(&b_digits.len())
                    .then_with(|| a_digits.cmp(b_digits));
                if ordering != Ordering::Equal {
                    return ordering;
                }
            }
            (Some(x), Some(y)) => {
                if x != y {
                    return x.cmp(&y);
                }
                a.next();
                b.next();
            }
        }
    }
}

/// Structural validation of a repaired FLV before it is published, shared by
/// both repair engines.
///
/// Verifies the complete 9-byte header (signature, version 1, only the
/// audio/video flag bits, a data offset inside the file), the
/// `PreviousTagSize0` field (at offset 9 for the standard data offset 9,
/// otherwise in the four bytes immediately before the declared data start),
/// and walks every tag using its 11-byte header, declared data size and
/// trailing `PreviousTagSize`. At least one audio or video tag with a plausible
/// payload is required; leading script/metadata tags are allowed and are not
/// counted as media. Truncated tags, inconsistent sizes and trailing garbage
/// are rejected. Payloads are skipped by seeking, so multi-GB recordings are
/// never loaded into memory.
fn verify_repair_flv(path: &Path) -> Result<u64, String> {
    let size = verify_output(path)?;
    let truncated = || format!("修复输出被截断或不是完整的 FLV：{}", path.display());
    let mut file = BufReader::new(
        fs::File::open(path).map_err(|err| format!("无法打开修复输出 {}：{err}", path.display()))?,
    );
    let mut header = [0u8; 9];
    file.read_exact(&mut header).map_err(|_| truncated())?;
    if &header[..3] != b"FLV" {
        return Err(format!("修复输出不是 FLV 文件：{}", path.display()));
    }
    if header[3] != 1 {
        return Err(format!(
            "修复输出的 FLV 版本无效（{}，应为 1）：{}",
            header[3],
            path.display()
        ));
    }
    let flags = header[4];
    if flags & !0x05 != 0 {
        return Err(format!(
            "修复输出的 FLV 头标志无效（0x{flags:02X}，只允许音频/视频位）：{}",
            path.display()
        ));
    }
    let data_offset = u32::from_be_bytes([header[5], header[6], header[7], header[8]]) as u64;
    if data_offset < 9 || data_offset > size {
        return Err(format!(
            "修复输出的 FLV 数据偏移无效（{data_offset}）：{}",
            path.display()
        ));
    }
    let zero_previous_size = |file: &mut BufReader<fs::File>| -> Result<(), String> {
        let mut previous_zero = [0u8; 4];
        file.read_exact(&mut previous_zero).map_err(|_| truncated())?;
        if previous_zero != [0; 4] {
            return Err(format!(
                "修复输出的 FLV PreviousTagSize0 不为 0：{}",
                path.display()
            ));
        }
        Ok(())
    };
    let tag_start = if data_offset == 9 {
        zero_previous_size(&mut file)?;
        13
    } else {
        // The FLV spec fixes DataOffset at 9. An extended (larger, possibly
        // odd) offset is accepted conservatively: it must leave room for the
        // four-byte PreviousTagSize0 field before the declared data start and
        // those four bytes must be zero.
        if data_offset < 13 {
            return Err(format!(
                "修复输出的 FLV 数据偏移无效（{data_offset}）：{}",
                path.display()
            ));
        }
        file.seek(SeekFrom::Start(data_offset - 4)).map_err(|_| truncated())?;
        zero_previous_size(&mut file)?;
        data_offset
    };
    file.seek(SeekFrom::Start(tag_start)).map_err(|_| truncated())?;
    let mut position = tag_start;
    let mut has_media = false;
    while position < size {
        if size - position < 11 {
            return Err(truncated());
        }
        let mut tag_header = [0u8; 11];
        file.read_exact(&mut tag_header).map_err(|_| truncated())?;
        let raw_type = tag_header[0];
        if raw_type & 0xC0 != 0 {
            return Err(format!(
                "修复输出的 FLV 标签类型字节无效（0x{raw_type:02X}）：{}",
                path.display()
            ));
        }
        let tag_type = raw_type & 0x1F;
        let data_size = u32::from_be_bytes([0, tag_header[1], tag_header[2], tag_header[3]]) as u64;
        let data_start = position + 11;
        let data_end = data_start + data_size;
        if data_end + 4 > size {
            return Err(format!("修复输出的 FLV 标签数据被截断：{}", path.display()));
        }
        let mut consumed = data_start;
        if tag_type == 8 || tag_type == 9 {
            let mut payload = [0u8; 5];
            let wanted = data_size.min(payload.len() as u64) as usize;
            file.read_exact(&mut payload[..wanted]).map_err(|_| truncated())?;
            consumed = data_start + wanted as u64;
            if plausible_repair_media_tag(tag_type, data_size, &payload[..wanted]) {
                has_media = true;
            }
        }
        // Skip the rest of the payload without discarding the read buffer; on
        // long recordings the per-tag seek would otherwise re-fill it every
        // time and roughly double validation I/O.
        let remaining = data_end.saturating_sub(consumed);
        if remaining > 0 {
            file.seek_relative(remaining as i64).map_err(|_| truncated())?;
        }
        let mut previous_size = [0u8; 4];
        file.read_exact(&mut previous_size).map_err(|_| truncated())?;
        let expected_previous_size = 11 + data_size;
        let actual_previous_size = u32::from_be_bytes(previous_size) as u64;
        if actual_previous_size != expected_previous_size {
            return Err(format!(
                "修复输出的 FLV 标签 PreviousTagSize 不一致（应为 {expected_previous_size}，实际为 {actual_previous_size}）：{}",
                path.display()
            ));
        }
        position = data_end + 4;
    }
    if !has_media {
        return Err(format!(
            "修复输出不包含有效的音频或视频标签：{}",
            path.display()
        ));
    }
    Ok(size)
}

/// Whether the sampled first bytes of an audio/video tag look like a real FLV
/// media tag header rather than random garbage. Only the tag header is
/// inspected (up to 5 payload bytes); codec data is not decoded.
fn plausible_repair_media_tag(tag_type: u8, data_size: u64, payload: &[u8]) -> bool {
    let Some(&first) = payload.first() else {
        return false;
    };
    match tag_type {
        8 => {
            // SoundFormat (4 bits) | SoundRate (2 bits) | SoundSize | SoundType
            let format = first >> 4;
            if format == 9 {
                // Enhanced FLV audio carries a FourCC after the tag header.
                return data_size >= 5
                    && payload
                        .get(1..5)
                        .is_some_and(|fourcc| fourcc.iter().all(|byte| byte.is_ascii_graphic()));
            }
            if !matches!(format, 0..=8 | 10 | 11 | 14) {
                return false;
            }
            if format == 10 {
                // AAC adds an AACPacketType byte: 0 = sequence header, 1 = raw.
                data_size >= 2 && payload.get(1).is_some_and(|packet| *packet <= 1)
            } else {
                data_size >= 1
            }
        }
        9 => {
            // FrameType (4 bits) | CodecID (4 bits). In Enhanced FLV the low
            // nibble is the packet type, where 0 is a sequence start carrying
            // a FourCC and classic AVC/HEVC tags use codes 7/12.
            // Bit 7 marks Enhanced FLV: bits 6-4 are the frame type (3 bits)
            // and bits 3-0 the packet type. Reading `first >> 4` would always
            // reject 0x90/0x91/0xA3 (HEVC/AV1) as an invalid frame type.
            let enhanced = first & 0x80 != 0;
            let frame_type = if enhanced { (first >> 4) & 0x07 } else { first >> 4 };
            if !(1..=5).contains(&frame_type) {
                return false;
            }
            if enhanced {
                let packet_type = first & 0x0F;
                return match packet_type {
                    // SequenceStart, CodedFrames, CodedFramesX and
                    // MPEG2TSSequenceStart carry a FourCC after the header.
                    0 | 1 | 3 | 5 => data_size >= 5,
                    // SequenceEnd / Metadata are structurally valid tags.
                    2 | 4 => true,
                    _ => false,
                };
            }
            let codec = first & 0x0F;
            if !matches!(codec, 0..=7 | 12) {
                return false;
            }
            if matches!(codec, 0 | 7 | 12) {
                // Sequence starts and AVC/HEVC tags carry AVCPacketType +
                // CompositionTime (or a FourCC) after the first byte.
                data_size >= 5
            } else {
                data_size >= 1
            }
        }
        _ => false,
    }
}

/// Choose the next free `name (2).ext`, `name (3).ext`, ... target for a
/// secondary repaired part. A suffix is skipped when the file already exists
/// or when this run has already reserved it, so two parts can never be given
/// the same target and an existing `(2)` file is never overwritten. Numbering
/// starts right after the files that actually exist.
fn next_repair_secondary_path(dest: &Path, reserved: &[PathBuf]) -> PathBuf {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let stem = dest
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".into());
    let ext = dest.extension().map(|ext| ext.to_string_lossy().into_owned());
    for n in 2..=9999u32 {
        let name = match &ext {
            Some(ext) if !ext.is_empty() => format!("{stem} ({n}).{ext}"),
            _ => format!("{stem} ({n})"),
        };
        let candidate = parent.join(name);
        if !candidate.exists() && !reserved.iter().any(|used| used == &candidate) {
            return candidate;
        }
    }
    // Practically unreachable. Keep a random, non-clobbering fallback instead
    // of reusing a fixed "(copy)" name that might already exist.
    let extension = ext.as_deref().map(|ext| format!(".{ext}")).unwrap_or_default();
    parent.join(format!("{stem} ({}){extension}", uuid::Uuid::new_v4().simple()))
}

/// Publish one secondary output without ever replacing an existing file.
fn publish_repair_secondary(temp: &Path, dest: &Path) -> Result<(), String> {
    verify_output(temp)?;
    if dest.exists() {
        return Err(format!(
            "次级输出目标在发布期间出现：{}，未覆盖它。",
            dest.display()
        ));
    }
    crate::fsutil::move_file_new(temp, dest).map_err(|err| {
        if err.kind() == std::io::ErrorKind::AlreadyExists || dest.exists() {
            format!("次级输出目标在发布期间出现：{}，未覆盖它。", dest.display())
        } else {
            format!("发布次级输出失败 {}：{err}", dest.display())
        }
    })
}

/// Publish repaired parts. `overwrite` applies ONLY to the primary output
/// (`dest`, fed from `outputs[0]`); every secondary part is published first
/// under the next free `name (2)`, `name (3)`, ... target without replacing
/// any existing file. The primary is published last, so a failure while
/// publishing any secondary leaves both the existing primary and existing
/// `(n)` files untouched. When publishing fails, the secondary files created
/// by this run are removed again; nothing that existed before the call is
/// deleted. A single-output run publishes only the primary: it is replaced
/// when `overwrite` is set and refused otherwise.
///
/// Returns the published paths with the primary first, followed by the
/// secondary parts in part order.
fn publish_repair_outputs(
    outputs: &[PathBuf],
    dest: &Path,
    overwrite: bool,
) -> Result<Vec<String>, String> {
    let Some((primary, secondaries)) = outputs.split_first() else {
        return Err("修复未产生包含媒体的 FLV 输出".into());
    };
    let mut reserved: Vec<PathBuf> = Vec::new();
    let mut created: Vec<PathBuf> = Vec::new();
    let rollback = |created: &[PathBuf]| {
        for path in created {
            let _ = fs::remove_file(path);
        }
    };
    for source in secondaries {
        let target = next_repair_secondary_path(dest, &reserved);
        reserved.push(target.clone());
        if let Err(err) = publish_repair_secondary(source, &target) {
            rollback(&created);
            return Err(err);
        }
        created.push(target);
    }
    let published_primary = match publish_temp(primary, dest, overwrite) {
        Ok(path) => path,
        Err(err) => {
            rollback(&created);
            return Err(err);
        }
    };
    let mut published = Vec::with_capacity(created.len() + 1);
    published.push(published_primary);
    published.extend(created.iter().map(|path| output_text(path)));
    Ok(published)
}

fn run_repair(
    inner: &Arc<Inner>,
    id: &str,
    spec: &RepairSpec,
    cancel: &CancelToken,
) -> Result<(Vec<String>, String), ExecError> {
    let input = Path::new(&spec.input);
    check_source(input, "输入 FLV")?;
    if extension_lower(&spec.input) != "flv" {
        return Err(ExecError::Failed(REPAIR_INPUT_NOT_FLV.into()));
    }
    if extension_lower(&spec.output) != "flv" {
        return Err(ExecError::Failed(REPAIR_OUTPUT_NOT_FLV.into()));
    }
    let dest = Path::new(&spec.output);
    check_destination(dest, spec.overwrite)?;
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    let settings = inner
        .settings
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    ensure_dir(parent)?;
    // A fresh random workspace per run, beside the destination. The guard
    // removes only this run's directory on every exit path; existing
    // directories (including another run's workspace) are never touched.
    let workspace = create_repair_workspace(parent).map_err(ExecError::Failed)?;

    let outputs = match spec.engine {
        RepairEngine::Bililive => {
            inner.progress_task(id, 0.1, "使用内嵌录播姬库修复 FLV");
            let repaired = embedded_engine::repair_flv(input, &workspace.path().join("repair"))
                .map_err(ExecError::Failed)?;
            for line in &repaired.log_lines {
                inner.log_task(id, line);
            }
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            repaired.outputs
        }
        RepairEngine::Mesio => {
            let resolved = tools::resolve(&settings);
            let mesio = resolved
                .mesio()
                .map_err(ExecError::Failed)?
                .to_path_buf();
            inner.progress_task(id, 0.1, "使用 mesio --fix 修复 FLV");
            let args = mesio_repair_args(input, workspace.path());
            inner.log_task(id, &format!("[命令] {} {}", mesio.display(), args.join(" ")));
            let mut command = Command::new(&mesio);
            command.args(&args);
            let mut tail: VecDeque<String> = VecDeque::new();
            let outcome = run_streaming(command, cancel, |line, _| {
                if line.trim().is_empty() {
                    return;
                }
                inner.log_task(id, line);
                tail.push_back(line.to_string());
                while tail.len() > 20 {
                    tail.pop_front();
                }
            })
            .map_err(ExecError::Failed)?;
            if outcome.cancelled || cancel.is_cancelled() {
                return Err(cancelled());
            }
            if !outcome.success {
                let detail = tail.into_iter().collect::<Vec<_>>().join(" | ");
                return Err(ExecError::Failed(format!(
                    "mesio 修复失败（退出码 {:?}）：{detail}",
                    outcome.code
                )));
            }
            collect_repair_outputs(workspace.path())
        }
    };
    if outputs.is_empty() {
        return Err(ExecError::Failed(
            "修复未产生包含媒体的 FLV 输出".into(),
        ));
    }
    for path in &outputs {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        verify_repair_flv(path).map_err(ExecError::Failed)?;
    }
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    inner.progress_task(id, 0.98, "发布修复结果");
    let published = publish_repair_outputs(&outputs, dest, spec.overwrite).map_err(ExecError::Failed)?;
    Ok((published, "已完成".into()))
}

fn run_hot_progress(inner: &Arc<Inner>, id: &str, spec: &HotProgressSpec, cancel: &CancelToken) -> Result<(Vec<String>, String), ExecError> {
    check_source(Path::new(&spec.input), "弹幕/字幕文件")?;
    let dest = Path::new(&spec.output);
    check_destination(dest, spec.overwrite)?;
    if cancel.is_cancelled() { return Err(cancelled()); }
    inner.progress_task(id, 0.2, "解析弹幕时间点");
    if let Some(parent) = dest.parent() { ensure_dir(parent)?; }
    if cancel.is_cancelled() { return Err(cancelled()); }
    inner.progress_task(id, 0.5, "绘制双层高能进度曲线");
    let bytes = generate_hot_progress(spec)?;
    if cancel.is_cancelled() { return Err(cancelled()); }
    inner.progress_task(id, 0.85, "写入透明 PNG");
    // Publish atomically to a temp sibling, then replace.
    let temp = task_temp_for(dest, id);
    fs::write(&temp, &bytes).map_err(|e| ExecError::Failed(format!("写入 PNG 失败：{e}")))?;
    let published = match publish_temp(&temp, dest, spec.overwrite) {
        Ok(p) => p,
        Err(err) => { let _ = fs::remove_file(&temp); return Err(ExecError::Failed(err)); }
    };
    inner.log_task(id, &format!("[输出] {published}（{} 字节）", bytes.len()));
    Ok((vec![published], "已完成".into()))
}

// ---------------------------------------------------------------------------
// biliup pipelines
// ---------------------------------------------------------------------------

/// Synchronous upload preflight; called by a UI background worker. Returns a
/// structured outcome even when metadata precheck fails (`ok=false` with the
/// per-field report) so the UI can point at the offending fields; only
/// infrastructure failures return `Err`.
pub fn preflight_upload(biliup: &Path, spec: &UploadSpec) -> Result<biliup::PreflightOutcome, String> {
    preflight_upload_for_uid(biliup, spec, None)
}

pub(crate) fn preflight_upload_for_uid(biliup: &Path, spec: &UploadSpec, uid: Option<u64>) -> Result<biliup::PreflightOutcome, String> {
    validate_spec(&TaskSpec::Upload(spec.clone()))?;
    for file in &spec.files {
        let path = Path::new(file);
        check_source(path, "上传文件")?;
    }
    if !(spec.append_only || !spec.append_to.trim().is_empty()) && !spec.cover.trim().is_empty() {
        check_source(Path::new(spec.cover.trim()), "封面图片")?;
    }
    let auth = biliup::check_auth(biliup, &spec.account)?;
    if uid.is_some() && uid != auth.uid {
        return Err("预检账户 UID 不一致，请刷新后重新选择账户。".into());
    }
    if !auth.logged_in {
        let account = if spec.account.trim().is_empty() {
            "默认账号".to_string()
        } else {
            format!("账号“{}”", spec.account.trim())
        };
        return Err(format!(
            "未检测到 biliup 登录凭据（{account}）。请先在“账户”页添加账户或重新登录，完成扫码后再预检。"
        ));
    }
    let args = if spec.part_titles.is_empty() {
        biliup::upload_args(spec, true)?
    } else {
        let entries = spec.part_titles.iter().enumerate().map(|(index, title)| {
            serde_json::json!({"filename": format!("preview-{}", index + 1), "title": title, "desc": ""})
        }).collect::<Vec<_>>();
        let mut draft = spec.clone();
        draft.cover.clear(); // The file was checked above. No image is transmitted in preflight.
        biliup::publish_uploaded_parts_args(&draft, &Value::Array(entries).to_string(), true)?
    };
    let mut cmd = Command::new(biliup);
    cmd.args(&args);
    let (outcome, stdout, stderr) = crate::process::capture(cmd)?;
    if !outcome.success {
        return Err(biliup::format_cli_error(&stderr, &stdout, outcome.code));
    }
    let envelope = biliup::parse_envelope(&stdout)
        .map_err(|e| format!("{e}。{}", biliup::format_cli_error(&stderr, &stdout, outcome.code)))?;
    let data = envelope.get("data").cloned().unwrap_or(Value::Null);
    let dry_summary = format!("上传命令预检通过（未上传文件）：{}", biliup::summarize_data(&data));
    if spec.append_only || !spec.append_to.trim().is_empty() {
        return Ok(biliup::PreflightOutcome {
            ok: true,
            summary: dry_summary,
            report: None,
        });
    }
    // New submissions get biliup's metadata precheck as well: local checks
    // (title/tags/tid/cover/files) plus online login/tid/duplicate checks.
    let precheck_args = biliup::precheck_args(spec, true)?;
    let mut precheck_cmd = Command::new(biliup);
    precheck_cmd.args(&precheck_args);
    let (precheck_outcome, precheck_stdout, precheck_stderr) = crate::process::capture(precheck_cmd)?;
    if !precheck_outcome.success {
        return Err(biliup::format_cli_error(&precheck_stderr, &precheck_stdout, precheck_outcome.code));
    }
    let report = biliup::parse_precheck(&precheck_stdout)?;
    let ok = report.passed();
    let summary = format!("{}；{dry_summary}", report.summary());
    Ok(biliup::PreflightOutcome {
        ok,
        summary,
        report: Some(report),
    })
}

fn run_upload_stage(binary: &Path, args: Vec<String>, cancel: &CancelToken) -> Result<Value, ExecError> {
    let mut command = Command::new(binary);
    command.args(args);
    let mut stdout = String::new();
    let mut stderr = String::new();
    let outcome = run_streaming(command, cancel, |line, is_error| {
        let output = if is_error { &mut stderr } else { &mut stdout };
        if output.len() < 4 * 1024 * 1024 {
            output.push_str(line);
            output.push('\n');
        }
    }).map_err(ExecError::Failed)?;
    if outcome.cancelled || cancel.is_cancelled() {
        return Err(cancelled());
    }
    if !outcome.success {
        return Err(ExecError::Failed(biliup::format_cli_error(&stderr, &stdout, outcome.code)));
    }
    let envelope = biliup::parse_envelope(&stdout).map_err(ExecError::Failed)?;
    Ok(envelope.get("data").cloned().unwrap_or(Value::Null))
}

fn check_upload_uid(binary: &Path, alias: &str, uid: u64, cancel: &CancelToken) -> Result<(), ExecError> {
    if cancel.is_cancelled() { return Err(cancelled()); }
    let auth = biliup::check_auth(binary, alias).map_err(|_| ExecError::Failed("无法验证投稿账户身份，已停止执行。".into()))?;
    if !auth.logged_in || auth.uid != Some(uid) {
        return Err(ExecError::Failed("投稿账户登录失效或 UID 变化，已停止执行。".into()));
    }
    if cancel.is_cancelled() { return Err(cancelled()); }
    Ok(())
}

fn prepare_titled_upload(
    inner: &Arc<Inner>, id: &str, binary: &Path, spec: &UploadSpec, uid: u64, cancel: &CancelToken,
) -> Result<(Vec<String>, UploadManifest), ExecError> {
    let path = inner.data_dir.join(format!("upload-manifest-{}.json", uuid::Uuid::new_v4()));
    let manifest = UploadManifest(path);
    let mut videos = Vec::with_capacity(spec.files.len());
    for (index, file) in spec.files.iter().enumerate() {
        let mut part = spec.clone();
        part.files = vec![file.clone()];
        inner.progress_task(id, 0.05 + 0.8 * index as f64 / spec.files.len() as f64,
            &format!("上传 P{} / {}", index + 1, spec.files.len()));
        let args = biliup::upload_parts_args(&part, &manifest.0).map_err(ExecError::Failed)?;
        check_upload_uid(binary, &spec.account, uid, cancel)?;
        run_upload_stage(binary, args, cancel)?;
        let content = std::fs::read(&manifest.0).map_err(|e| ExecError::Failed(format!("读取上传清单失败：{e}")))?;
        let value = serde_json::from_slice(&content).map_err(|e| ExecError::Failed(format!("上传清单无效：{e}")))?;
        let part = biliup::apply_uploaded_part_titles(value, &spec.part_titles[index..=index])
            .map_err(ExecError::Failed)?;
        videos.extend(part.as_array().into_iter().flatten().cloned());
        std::fs::remove_file(&manifest.0).map_err(|e| ExecError::Failed(format!("清理临时清单失败：{e}")))?;
    }
    let videos = biliup::apply_uploaded_part_titles(Value::Array(videos), &spec.part_titles)
        .map_err(ExecError::Failed)?;
    let content = serde_json::to_vec(&videos).map_err(|e| ExecError::Failed(e.to_string()))?;
    std::fs::write(&manifest.0, content).map_err(|e| ExecError::Failed(format!("保存投稿清单失败：{e}")))?;
    let mut publish = spec.clone();
    if !spec.cover.is_empty() {
        let mut args = biliup::video_stage_args(spec, "upload-cover");
        args.push(spec.cover.clone());
        check_upload_uid(binary, &spec.account, uid, cancel)?;
        let cover = run_upload_stage(binary, args, cancel)?;
        let raw = cover.as_str().or_else(|| ["url", "cover", "cover_url"].into_iter()
            .find_map(|key| cover.get(key).and_then(Value::as_str)))
            .ok_or_else(|| ExecError::Failed("封面上传结果缺少 URL".into()))?;
        let url = if raw.starts_with("//") { format!("https:{raw}") } else { raw.to_owned() };
        let parsed = url::Url::parse(&url).map_err(|_| ExecError::Failed("封面地址无效".into()))?;
        if parsed.scheme() != "https" || !parsed.host_str().is_some_and(|host| host.ends_with(".hdslb.com")) {
            return Err(ExecError::Failed("封面上传结果不是 B 站图片地址".into()));
        }
        publish.cover = url;
    }
    let args = biliup::publish_uploaded_parts_args(&publish, &manifest.0.to_string_lossy(), false).map_err(ExecError::Failed)?;
    Ok((args, manifest))
}

struct UploadManifest(PathBuf);

impl Drop for UploadManifest {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn run_upload(inner: &Arc<Inner>, id: &str, spec: &UploadSpec, cancel: &CancelToken) -> Result<(Vec<String>, String), ExecError> {
    let append_mode = spec.append_only || !spec.append_to.trim().is_empty();
    for (i, file) in spec.files.iter().enumerate() {
        check_source(Path::new(file), &format!("第 {} 个上传文件", i + 1))?;
    }
    if !append_mode && !spec.cover.trim().is_empty() {
        check_source(Path::new(spec.cover.trim()), "封面图片")?;
    }
    let settings = inner.settings.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let binary = tools::resolve(&settings).biliup().map_err(|e| ExecError::Failed(e))?.to_path_buf();
    let _lease = inner.reserve_account_use(&spec.account, false)?;
    let uid = inner.verify_provider_uid(&binary, &spec.account_id, &spec.account, true)?;
    if append_mode {
        // The draft check can be stale by the time a queued task runs.
        let auth = biliup::check_auth(&binary, &spec.account).map_err(ExecError::Failed)?;
        if !auth.logged_in || auth.uid != Some(uid) {
            return Err(ExecError::Failed("追加前验证失败，投稿账户未登录或 UID 不一致".into()));
        }
        let target = biliup::get_remote_video(&binary, &spec.account, &spec.append_to)
            .map_err(ExecError::Failed)?;
        biliup::verify_remote_ownership(&target, auth.uid).map_err(ExecError::Failed)?;
        let part_count = (target.part_count as usize).max(target.parts.len());
        if let Some(expected) = spec.append_expected_parts {
            if expected != part_count {
                return Err(ExecError::Failed(format!(
                    "目标原有分 P 已从 {expected} 变为 {part_count}，请重新核对后再添加任务"
                )));
            }
        }
    }
    let (args, _manifest) = if spec.part_titles.is_empty() {
        (biliup::upload_args(spec, false)?, None)
    } else {
        let (args, manifest) = prepare_titled_upload(inner, id, &binary, spec, uid, cancel)?;
        (args, Some(manifest))
    };
    inner.progress_task(id, if spec.part_titles.is_empty() { 0.03 } else { 0.9 }, if append_mode { "调用 biliup 向已有稿件追加分 P" } else { "调用 biliup 上传到 B 站" });
    inner.log_task(id, &format!("[命令] {} {}", binary.display(), args.join(" ")));
    let mut cmd = Command::new(&binary);
    cmd.args(&args);
    let total_bytes: u64 = spec
        .files
        .iter()
        .filter_map(|file| std::fs::metadata(file.trim()).ok())
        .map(|meta| meta.len())
        .sum();
    inner.log_task(
        id,
        &format!(
            "[上传] {} 个文件 · {} · {}",
            spec.files.len(),
            human_size(total_bytes),
            if append_mode { format!("追加到 {}", spec.append_to.trim()) } else { format!("提交接口 {}", spec.submit) }
        ),
    );
    let started = Instant::now();
    let mut stdout_buf = String::new();
    let mut stderr_tail: VecDeque<String> = VecDeque::new();
    let mut last_stage = Instant::now();
    // External tools can still replace a provider alias between CLI stages.
    // Recheck both the provider registry and actual credentials before publish.
    if !spec.part_titles.is_empty() {
        inner.verify_provider_uid(&binary, &spec.account_id, &spec.account, true)?;
    }
    check_upload_uid(&binary, &spec.account, uid, cancel)?;
    // From this point even a transport error may follow a successful submission.
    inner.set_upload_run_info(id, crate::upload_records::UploadRunInfo::default());
    let outcome = run_streaming(cmd, cancel, |line, is_err| {
        if is_err {
            if !line.trim().is_empty() {
                stderr_tail.push_back(line.trim().to_string());
                while stderr_tail.len() > 10 { stderr_tail.pop_front(); }
                inner.log_task(id, line);
            }
        } else {
            if stdout_buf.len() < 4 * 1024 * 1024 {
                stdout_buf.push_str(line);
                stdout_buf.push('\n');
            }
            if !line.trim_start().starts_with('{') {
                inner.log_task(id, line);
            }
        }
        // biliup's `--json` mode does not stream per-byte progress, so the
        // measurable feedback is elapsed time plus the queued payload size.
        if last_stage.elapsed() >= Duration::from_millis(800) && !cancel.is_cancelled() {
            last_stage = Instant::now();
            inner.progress_task(
                id,
                if spec.part_titles.is_empty() { 0.05 } else { 0.9 },
                &format!(
                    "上传中 · 共 {} 个文件 · {} · 已运行 {}",
                    spec.files.len(),
                    human_size(total_bytes),
                    human_duration(started.elapsed().as_secs_f64())
                ),
            );
        }
    }).map_err(ExecError::Failed)?;
    if outcome.cancelled || cancel.is_cancelled() {
        inner.log_task(
            id,
            "[取消] 上传进程已终止；平台可能已接收到部分分片或分 P。若为追加分 P，请到稿件管理核对实际分 P 后再决定是否重试。",
        );
        return Err(cancelled());
    }
    let envelope = biliup::parse_envelope(&stdout_buf);
    if !outcome.success {
        let err = match envelope {
            Err(err) => format!("{}：{err}", if append_mode { "biliup 追加分 P 失败" } else { "biliup 上传失败" }),
            Ok(_) => format!("{}：退出码 {:?} {}", if append_mode { "biliup 追加分 P 失败" } else { "biliup 上传失败" }, outcome.code, stderr_tail.iter().cloned().collect::<Vec<_>>().join(" | ")),
        };
        return Err(ExecError::Failed(err));
    }
    let envelope = envelope.map_err(|e| {
        ExecError::Failed(format!("biliup 退出码为 0，但结果不可识别：{e}。{}", stderr_tail.iter().cloned().collect::<Vec<_>>().join(" | ")))
    })?;
    let data = envelope.get("data").cloned().unwrap_or(Value::Null);
    let summary = biliup::summarize_data(&data);
    inner.log_task(id, &format!("[上传结果] {summary}"));
    // The CLI's `--json` result only carries the final envelope: total time is
    // measurable, realtime transfer speed is not reported by this channel.
    inner.log_task(
        id,
        &format!(
            "[上传耗时] {} · {} · 文件 {} 个",
            human_duration(started.elapsed().as_secs_f64()),
            human_size(total_bytes),
            spec.files.len()
        ),
    );
    let link = biliup::upload_link(&data);
    if let Some(link) = &link {
        inner.log_task(id, &format!("[稿件链接] {link}"));
    }
    inner.set_upload_run_info(
        id,
        crate::upload_records::UploadRunInfo {
            target: biliup::upload_video_id(&data),
            link: link.clone(),
        },
    );
    inner.progress_task(id, 0.97, "上传提交完成，等待平台处理");
    let stage = match (append_mode, link) {
        (true, Some(link)) => format!("分 P 已追加 · {link}"),
        (true, None) => "分 P 已追加到已有稿件".into(),
        (false, Some(link)) => format!("上传已完成 · {link}"),
        (false, None) => "上传已完成".into(),
    };
    Ok((Vec::new(), stage))
}

fn collect_recent_files(dir: &Path, since: std::time::SystemTime) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    let mut visited = 0usize;
    while let Some(current) = stack.pop() {
        if visited > 3000 { break; }
        visited += 1;
        let Ok(entries) = fs::read_dir(&current) else { continue };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_symlink() { continue; }
            let path = entry.path();
            if kind.is_dir() {
                stack.push(path);
            } else if kind.is_file() {
                if let Ok(meta) = entry.metadata() {
                    if meta.len() > 0 && meta.modified().ok().is_some_and(|m| m >= since) {
                        out.push(path);
                    }
                }
            }
        }
    }
    out.sort();
    out
}

/// Isolate explicitly anonymous downloads from biliup's active account and
/// legacy cookies fallback. Named accounts rely on the explicit `--account`.
fn configure_download_account(cmd: &mut Command, data_dir: &Path, spec: &DownloadSpec) -> Result<(), std::io::Error> {
    if spec.account_id.trim() == ANONYMOUS_ACCOUNT_ID && spec.account.trim().is_empty() {
        let anonymous_profile = data_dir.join("biliup-anonymous");
        ensure_dir(&anonymous_profile)?;
        cmd.env("BILIUP_CONFIG_DIR", &anonymous_profile);
        // biliup also consults work_dir/cookies.json (work_dir defaults to the
        // current directory). Run it from the empty isolated profile so an
        // unrelated cookies.json in the app's working tree cannot authenticate
        // an explicitly anonymous download.
        cmd.current_dir(&anonymous_profile);
    }
    Ok(())
}

fn run_download(inner: &Arc<Inner>, id: &str, spec: &DownloadSpec, cancel: &CancelToken) -> Result<(Vec<String>, String), ExecError> {
    let settings = inner.settings.lock().unwrap_or_else(|p| p.into_inner()).clone();
    let binary = tools::resolve(&settings).biliup().map_err(|e| ExecError::Failed(e))?.to_path_buf();
    let mut out_dir = PathBuf::from(spec.output_dir.trim());
    ensure_dir(&out_dir)?;
    let mut effective = spec.clone();
    if spec.account_id.trim() == ANONYMOUS_ACCOUNT_ID && spec.account.trim().is_empty() {
        // The child now runs from an isolated directory, so every output path
        // handed to it must be absolute. The parent uses the same path for
        // recent-file verification and cleanup.
        out_dir = std::path::absolute(&out_dir)
            .map_err(|err| ExecError::Failed(format!("无法解析匿名下载输出目录：{err}")))?;
        effective.output_dir = out_dir.to_string_lossy().into_owned();
    }
    let args = biliup::download_args(&effective)?;
    let started_system = std::time::SystemTime::now() - Duration::from_secs(2);
    let started = Instant::now();
    inner.progress_task(id, 0.03, "调用 biliup 解析并下载");
    inner.log_task(id, &format!("[命令] {} {}", binary.display(), args.join(" ")));
    inner.log_task(id, "[提示] biliup 在独立进程中下载；此任务只有完成/失败两个阶段，日志实时显示。");
    let mut cmd = Command::new(&binary);
    cmd.args(&args);
    configure_download_account(&mut cmd, &inner.data_dir, spec)?;
    let mut stdout_buf = String::new();
    let mut stderr_tail: VecDeque<String> = VecDeque::new();
    let mut last_log = Instant::now();
    let outcome = run_streaming(cmd, cancel, |line, is_err| {
        if is_err {
            if !line.trim().is_empty() {
                stderr_tail.push_back(line.trim().to_string());
                while stderr_tail.len() > 10 { stderr_tail.pop_front(); }
                inner.log_task(id, line);
            }
        } else {
            if stdout_buf.len() < 4 * 1024 * 1024 {
                stdout_buf.push_str(line);
                stdout_buf.push('\n');
            }
            if !line.trim_start().starts_with('{') {
                inner.log_task(id, line);
            }
        }
        if last_log.elapsed() >= Duration::from_millis(600) && !cancel.is_cancelled() {
            last_log = Instant::now();
            inner.progress_task(id, 0.08, &format!("正在下载 · 已运行 {}", human_duration(started.elapsed().as_secs_f64())));
        }
    }).map_err(ExecError::Failed)?;
    if outcome.cancelled || cancel.is_cancelled() {
        // biliup is responsible for its own temporary files; any complete new
        // files already produced remain valid.
        return Err(cancelled());
    }
    let envelope = biliup::parse_envelope(&stdout_buf);
    if !outcome.success {
        let err = match envelope {
            Err(err) => format!("biliup 下载失败：{err}"),
            Ok(_) => format!("biliup 下载失败：退出码 {:?} {}", outcome.code, stderr_tail.iter().cloned().collect::<Vec<_>>().join(" | ")),
        };
        return Err(ExecError::Failed(err));
    }
    let envelope = envelope.map_err(|e| {
        ExecError::Failed(format!("biliup 退出码为 0，但结果不可识别：{e}。{}", stderr_tail.iter().cloned().collect::<Vec<_>>().join(" | ")))
    })?;
    let data = envelope.get("data").cloned().unwrap_or(Value::Null);
    inner.progress_task(id, 0.92, "核对已下载的成片");
    let mut files = collect_recent_files(&out_dir, started_system);
    // Include an explicit path reported by biliup if it exists and was not
    // already discovered by mtime.
    for key in ["path", "file", "output", "saved_to"] {
        if let Some(p) = data.get(key).and_then(Value::as_str) {
            let candidate = PathBuf::from(p);
            let candidate = if candidate.is_absolute() { candidate } else { out_dir.join(candidate) };
            if candidate.is_file() && !files.contains(&candidate) {
                files.push(candidate);
            }
        }
    }
    let mut outputs = Vec::new();
    for file in files {
        match verify_output(&file) {
            Ok(_) => outputs.push(output_text(&file)),
            Err(err) => return Err(ExecError::Failed(format!("下载校验失败：{err}"))),
        }
    }
    if outputs.is_empty() {
        return Err(ExecError::Failed(format!(
            "biliup 报告成功，但在 {} 未找到任何新生成的非空文件（{}）。未把退出码 0 当作下载成功。",
            out_dir.display(),
            biliup::summarize_data(&data)
        )));
    }
    inner.log_task(id, &format!("[下载结果] 找到 {} 个新文件", outputs.len()));
    inner.progress_task(id, 0.97, "下载完成，成片已校验");
    Ok((outputs, "下载已完成".into()))
}

// ---------------------------------------------------------------------------
// File synchronization
// ---------------------------------------------------------------------------

fn run_webdav(inner: &Arc<Inner>, id: &str, spec: &WebDavSpec, cancel: &CancelToken) -> Result<(Vec<String>, String), ExecError> {
    let files = crate::webdav::collect_files(spec).map_err(ExecError::Failed)?;
    let total_bytes: u64 = files.iter().map(|f| f.size).sum();
    let total_files = files.len();
    inner.log_task(
        id,
        &format!(
            "[WebDAV] 来源 {} 个文件 · {} → {}",
            total_files,
            human_size(total_bytes),
            spec.base_url.trim().trim_end_matches('/')
        ),
    );
    if total_files == 0 {
        inner.progress_task(id, 0.9, "来源目录没有可上传的文件");
    }
    let file_by_target: std::collections::HashMap<_, _> = files.iter().filter(|file| !file.skip_in_batch)
        .map(|file| (file.relative.as_str(), &file.local)).collect();
    let mut copied_sources = Vec::new();
    let upload_result = crate::webdav::upload_all_report(spec, cancel, &mut |event| match event {
        crate::webdav::UploadEvent::FileStart { index, total, relative, size } => {
            let base = 0.03 + 0.9 * (index as f64 / total.max(1) as f64);
            inner.progress_task(id, base, &format!("上传 {}/{} · {relative}", index + 1, total));
            inner.log_task(id, &format!("[上传 {}/{}] {relative} ({})", index + 1, total, human_size(size)));
        }
        crate::webdav::UploadEvent::FileSkipped { relative } => {
            inner.log_task(id, &format!("[跳过] {relative} 远端已存在"));
        }
        crate::webdav::UploadEvent::FileUploaded { relative, url } => {
            inner.log_task(id, &format!("[完成] {relative} → {url}"));
            if let Some(path) = file_by_target.get(relative.as_str()) {
                copied_sources.push(path.to_string_lossy().into_owned());
            }
        }
    });
    inner.record_sync_completed_sources(id, copied_sources);
    match upload_result {
        Ok(report) => {
            let outputs = report.outputs;
            if let Some(failure) = report.failure {
                inner.log_task(id, &format!("[部分完成] 已成功上传 {} 个文件；后续文件失败：{failure}", outputs.len()));
                return Err(ExecError::FailedWithOutputs(
                    format!("WebDAV 上传部分失败（已上传 {} 个文件，其余可重试）：{failure}", outputs.len()),
                    outputs,
                ));
            }
            if outputs.len() == 1 && spec.additional_sources.is_empty() && Path::new(&spec.source).is_file() {
                inner.record_synced_single_source(id);
            }
            let stage = if total_files == 0 {
                "WebDAV 同步完成（没有可上传的文件）".to_string()
            } else if outputs.is_empty() {
                "WebDAV 同步完成（远端均已存在，没有上传新文件）".to_string()
            } else {
                format!("WebDAV 同步完成 · 上传 {} 个文件（{}）", outputs.len(), human_size(total_bytes))
            };
            inner.progress_task(id, 0.98, "核对 WebDAV 上传结果");
            Ok((outputs, stage))
        }
        Err(crate::webdav::WebDavError::Cancelled) => Err(ExecError::Cancelled),
        Err(crate::webdav::WebDavError::Failed(message)) => Err(ExecError::Failed(message)),
    }
}

fn run_sync(inner: &Arc<Inner>, id: &str, spec: &SyncSpec, cancel: &CancelToken) -> Result<(Vec<String>, String), ExecError> {
    let src = Path::new(spec.source.trim());
    let dst = Path::new(spec.destination.trim());
    if !src.exists() {
        return Err(ExecError::Failed(format!("同步源不存在：{}", src.display())));
    }
    inner.progress_task(id, 0.02, "扫描同步源并生成计划");
    let guards = inner.task_sync_guards(id)?;
    let automated = guards.is_some();
    let plan = plan_guarded(spec, 50_000, guards.unwrap_or_default())?;
    inner.log_task(id, &format!(
        "[计划] 共 {} 项：复制 {} 项（{}），跳过 {} 项",
        plan.items.len(), plan.copy_count, human_size(plan.bytes_to_copy()), plan.skip_count
    ));
    if plan.items.is_empty() {
        if src.is_dir() { ensure_dir(dst)?; }
        return Ok((vec![output_text(dst)], "已完成（无可同步文件）".into()));
    }
    let bytes_to_copy = plan.bytes_to_copy().max(1);
    let mut copied_sources = Vec::new();
    let outcome = execute_tracked(
        &plan,
        bytes_to_copy,
        cancel,
        |fraction, stage| {
            let adjusted = 0.03 + fraction * 0.92;
            inner.progress_task(id, adjusted, stage);
        },
        |line| inner.log_task(id, &line),
        |item| {
            if automated { inner.checkpoint_sync(id,item)?; }
            else { copied_sources.push(item.source.to_string_lossy().into_owned()); }
            Ok(())
        },
    );
    if !automated { inner.record_sync_completed_sources(id, copied_sources); }
    match outcome {
        Ok(result) => {
            if automated && result.skipped > 0 {
                return Err(ExecError::Failed(format!("已复制 {} 项，跳过 {} 项，请核对目标", result.copied, result.skipped)));
            }
            if result.copied == 1 && spec.additional_sources.is_empty() && src.is_file() {
                inner.record_synced_single_source(id);
            }
            inner.log_task(id, &format!("[同步完成] 复制 {} 个，跳过 {} 个，共 {} 字节", result.copied, result.skipped, result.copied_bytes));
            Ok((vec![output_text(dst)], format!("同步完成 · 复制 {} 项 · 跳过 {} 项", result.copied, result.skipped)))
        }
        Err(err) if err == "已取消" || cancel.is_cancelled() => Err(cancelled()),
        Err(err) => Err(ExecError::Failed(err)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AudioFormat, MergeSpec, RepairSpec};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn stamp() -> u128 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()
    }

    #[test]
    fn clock_parser_handles_hours() {
        assert!((parse_clock_time("01:02:03.500").unwrap() - 3723.5).abs() < 1e-6);
        assert!(parse_clock_time("bad").is_none());
    }

    #[test]
    fn concat_list_escapes_single_quotes() {
        let text = concat_escape(Path::new("C:/a b/it's.mp4"));
        assert_eq!(text, "file 'C:/a b/it'\\''s.mp4'");
    }

    #[test]
    fn collect_recent_files_only_returns_new_nonempty_files() {
        let dir = std::env::temp_dir().join(format!("blt-recent-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("sub")).unwrap();
        let since = SystemTime::now() - Duration::from_secs(5);
        fs::write(dir.join("a.mp4"), b"abc").unwrap();
        fs::write(dir.join("empty.mp4"), b"").unwrap();
        fs::write(dir.join("sub/b.mp4"), b"x").unwrap();
        let found = collect_recent_files(&dir, since);
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|p| p.file_name().unwrap() != "empty.mp4"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_specs_are_rejected_before_dispatch() {
        let spec = TaskSpec::Merge(MergeSpec {
            inputs: vec!["only-one.mp4".into()],
            output: "out.mp4".into(),
            encode: None,
            overwrite: false,
        });
        assert!(validate_spec(&spec).is_err());
        let spec = TaskSpec::AudioExtract(AudioExtractSpec {
            input: "in.mp4".into(), output: "out.ogg".into(), format: AudioFormat::Mp3, bitrate_kbps: Some(192), overwrite: false,
        });
        assert!(validate_spec(&spec).is_err());
        let spec = TaskSpec::Repair(RepairSpec { input: "a.flv".into(), output: "b.flv".into(), overwrite: false, ..Default::default() });
        assert!(validate_spec(&spec).is_ok());
        let value = serde_json::to_value(&spec).unwrap();
        assert_eq!(value["kind"], serde_json::json!("repair"));
        assert_eq!(value["engine"], serde_json::json!("bililive"));
        let wrong_input = TaskSpec::Repair(RepairSpec {
            input: "a.mp4".into(),
            output: "b.flv".into(),
            overwrite: false,
            ..Default::default()
        });
        let wrong_input_error = validate_spec(&wrong_input).unwrap_err();
        assert!(wrong_input_error.contains("仅支持 .flv 输入"), "{wrong_input_error}");
        assert!(wrong_input_error.contains("不会自动转换格式或回退到 FFmpeg"), "{wrong_input_error}");
        let wrong_output = TaskSpec::Repair(RepairSpec {
            input: "a.flv".into(),
            output: "b.mp4".into(),
            overwrite: false,
            ..Default::default()
        });
        let wrong_output_error = validate_spec(&wrong_output).unwrap_err();
        assert!(wrong_output_error.contains("必须使用 .flv 扩展名"), "{wrong_output_error}");
        let _ = stamp();
    }

    const VALID_VIDEO_TAG: &[u8] = &[0x17, 0x01, 0x00, 0x00, 0x00, 0xAA, 0xBB];
    const VALID_AUDIO_TAG: &[u8] = &[0xAF, 0x01, 0xAA];
    const SCRIPT_TAG: &[u8] = &[0x02, 0x00, 0x0A, b'o', b'n', b'M', b'e', b't', b'a', b'D', b'a', b't', b'a'];

    fn append_flv_tag(bytes: &mut Vec<u8>, tag_type: u8, payload: &[u8]) {
        bytes.push(tag_type);
        bytes.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
        bytes.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0]); // timestamp(3) + extended(1) + stream id(3)
        bytes.extend_from_slice(payload);
        bytes.extend_from_slice(&(11 + payload.len() as u32).to_be_bytes());
    }

    /// Structurally valid FLV with the standard data offset of 9.
    fn flv_bytes(flags: u8, tags: &[(u8, &[u8])]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"FLV");
        bytes.push(1);
        bytes.push(flags);
        bytes.extend_from_slice(&9u32.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        for (tag_type, payload) in tags {
            append_flv_tag(&mut bytes, *tag_type, payload);
        }
        bytes
    }

    /// FLV with an extended data offset, zero-filling the extended header and
    /// placing `previous_zero` in the four bytes before the declared data start.
    fn flv_bytes_with_data_offset(data_offset: u32, previous_zero: u32, tags: &[(u8, &[u8])]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"FLV");
        bytes.push(1);
        bytes.push(0x05);
        bytes.extend_from_slice(&data_offset.to_be_bytes());
        while bytes.len() < data_offset as usize {
            if bytes.len() == data_offset as usize - 4 {
                bytes.extend_from_slice(&previous_zero.to_be_bytes());
            } else {
                bytes.push(0);
            }
        }
        for (tag_type, payload) in tags {
            append_flv_tag(&mut bytes, *tag_type, payload);
        }
        bytes
    }

    fn temp_repair_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("blt-{label}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn verify_flv_bytes(dir: &Path, name: &str, bytes: &[u8]) -> Result<u64, String> {
        let path = dir.join(name);
        fs::write(&path, bytes).unwrap();
        verify_repair_flv(&path)
    }

    #[test]
    fn mesio_repair_args_and_flv_output_validation() {
        assert_eq!(
            mesio_repair_args(Path::new("C:/in.flv"), Path::new("C:/repair-out")),
            vec![
                "--fix".to_string(),
                "--disable-log-file".to_string(),
                "-o".to_string(),
                "C:/repair-out".to_string(),
                "C:/in.flv".to_string(),
            ]
        );
        let dir = temp_repair_dir("repair-files");
        fs::write(dir.join("b.flv"), flv_bytes(0x05, &[(9, VALID_VIDEO_TAG)])).unwrap();
        fs::write(dir.join("a.flv"), b"not an flv").unwrap();
        fs::write(dir.join("ignore.txt"), b"FLV").unwrap();
        let files = collect_repair_outputs(&dir);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].file_name().unwrap(), "a.flv");
        assert_eq!(files[1].file_name().unwrap(), "b.flv");
        assert!(verify_repair_flv(&files[0]).is_err());
        assert_eq!(verify_repair_flv(&files[1]).unwrap(), 13 + (11 + VALID_VIDEO_TAG.len() as u64) + 4);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repair_outputs_are_ordered_by_part_number_not_plain_string_order() {
        let dir = temp_repair_dir("repair-order");
        for name in ["clip_p999.flv", "clip_p1000.flv", "clip_p000.flv", "clip_p010.flv", "clip_p2.flv"] {
            fs::write(dir.join(name), flv_bytes(0x05, &[(9, VALID_VIDEO_TAG)])).unwrap();
        }
        fs::write(dir.join("note.txt"), b"FLV").unwrap();
        let names: Vec<String> = collect_repair_outputs(&dir)
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["clip_p000.flv", "clip_p2.flv", "clip_p010.flv", "clip_p999.flv", "clip_p1000.flv"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_repair_flv_accepts_well_formed_streams() {
        let dir = temp_repair_dir("repair-valid");
        let video_only = flv_bytes(0x01, &[(9, VALID_VIDEO_TAG)]);
        assert_eq!(verify_flv_bytes(&dir, "video.flv", &video_only).unwrap(), video_only.len() as u64);
        // Script/metadata tags may precede the media and are not rejected.
        let with_script = flv_bytes(0x05, &[(18, SCRIPT_TAG), (9, VALID_VIDEO_TAG), (8, VALID_AUDIO_TAG)]);
        assert_eq!(verify_flv_bytes(&dir, "script.flv", &with_script).unwrap(), with_script.len() as u64);
        let audio_only = flv_bytes(0x04, &[(8, VALID_AUDIO_TAG)]);
        assert_eq!(verify_flv_bytes(&dir, "audio.flv", &audio_only).unwrap(), audio_only.len() as u64);
        // An extended data offset with a zero PreviousTagSize0 just before the
        // first tag is accepted.
        let extended = flv_bytes_with_data_offset(17, 0, &[(9, VALID_VIDEO_TAG)]);
        assert_eq!(verify_flv_bytes(&dir, "extended.flv", &extended).unwrap(), extended.len() as u64);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_repair_flv_accepts_real_recording_fixtures() {
        // Real FLVs (leading onMetaData script tag, AVC video and AAC audio,
        // including one split into parts by the engine) must keep passing the
        // structural validator.
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../native/fixtures");
        for name in ["tiny.flv", "sample20s.flv"] {
            let path = fixtures.join(name);
            let size = verify_repair_flv(&path).unwrap_or_else(|err| panic!("{name} was rejected: {err}"));
            assert_eq!(size, fs::metadata(&path).unwrap().len(), "{name}");
        }
    }

    #[test]
    fn verify_repair_flv_accepts_enhanced_flv_video_and_audio() {
        let dir = temp_repair_dir("repair-enhanced");
        // Enhanced-FLV video-only tags: bit 7 marks the Enhanced layout, the
        // low nibble is the packet type. These are the bytes FFmpeg emits for
        // HEVC (`hvc1`) and AV1 (`av01`); the old frame-type extraction rejected
        // all of them, so a repaired video-only Enhanced FLV was discarded.
        let hevc_sequence: &[u8] = &[0x90, b'h', b'v', b'c', b'1', 0x01, 0x01, 0x60];
        let av1_sequence: &[u8] = &[0x90, b'a', b'v', b'0', b'1', 0x81, 0x00, 0x0C];
        let hevc_coded: &[u8] = &[0x91, b'h', b'v', b'c', b'1', 0x00, 0x00, 0x00, 0x00, 0x01];
        let enhanced_metadata: &[u8] = &[0xD4, 0x00, 0x00, 0x00, 0x00, 0x00];
        for (name, tag) in [
            ("hevc-sequence", hevc_sequence),
            ("av1-sequence", av1_sequence),
            ("hevc-coded", hevc_coded),
            ("enhanced-metadata", enhanced_metadata),
        ] {
            let bytes = flv_bytes(0x01, &[(9, tag)]);
            assert_eq!(
                verify_flv_bytes(&dir, &format!("{name}.flv"), &bytes).unwrap(),
                bytes.len() as u64,
                "{name} should count as video media"
            );
        }
        // Enhanced audio: SoundFormat 9 with a FourCC. Legacy format 10 (AAC)
        // remains supported; garbage after a 9 nibble does not count.
        let enhanced_audio: &[u8] = &[0x9F, b'O', b'p', b'u', b's', 0x01];
        let audio_bytes = flv_bytes(0x04, &[(8, enhanced_audio)]);
        assert_eq!(
            verify_flv_bytes(&dir, "enhanced-audio.flv", &audio_bytes).unwrap(),
            audio_bytes.len() as u64
        );
        assert!(verify_flv_bytes(&dir, "bad-enhanced-audio.flv", &flv_bytes(0x04, &[(8, &[0x90, 0x00, 0x01])])).is_err());
        // Real Enhanced-FLV fixtures (HEVC/AV1 + AAC) also pass; they are an
        // experiment artifact, so tolerate a checkout without them.
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../experiments/phase0-media/fixtures");
        for name in ["hevc_aac_4s.flv", "av1_aac_4s.flv"] {
            let path = fixtures.join(name);
            if path.is_file() {
                let size = verify_repair_flv(&path).unwrap_or_else(|err| panic!("{name} was rejected: {err}"));
                assert_eq!(size, fs::metadata(&path).unwrap().len(), "{name}");
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_repair_flv_rejects_invalid_headers() {
        let dir = temp_repair_dir("repair-headers");
        // Magic only / truncated header: the old 3-byte check would have passed.
        assert!(verify_flv_bytes(&dir, "magic.flv", b"FLV").is_err());
        assert!(verify_flv_bytes(&dir, "short.flv", b"FLV\x01\x05\x00").is_err());
        assert!(verify_flv_bytes(&dir, "empty.flv", b"").is_err());
        let valid = flv_bytes(0x05, &[(9, VALID_VIDEO_TAG)]);
        for (name, mutate) in [
            ("version", (|bytes: &mut Vec<u8>| bytes[3] = 2) as fn(&mut Vec<u8>)),
            ("reserved-flag", |bytes: &mut Vec<u8>| bytes[4] = 0x07),
            ("unknown-flag", |bytes: &mut Vec<u8>| bytes[4] = 0x02),
            ("reserved-only-flag", |bytes: &mut Vec<u8>| bytes[4] = 0x00 | 0x08),
            ("previous-tag-size0", |bytes: &mut Vec<u8>| bytes[12] = 1),
            ("data-offset-too-small", |bytes: &mut Vec<u8>| bytes[5..9].copy_from_slice(&8u32.to_be_bytes())),
            ("data-offset-beyond-file", |bytes: &mut Vec<u8>| {
                let beyond = (bytes.len() as u32) + 1;
                bytes[5..9].copy_from_slice(&beyond.to_be_bytes());
            }),
        ] {
            let mut bytes = valid.clone();
            mutate(&mut bytes);
            assert!(verify_flv_bytes(&dir, &format!("{name}.flv"), &bytes).is_err(), "{name} must be rejected");
        }
        // Data offsets that fall inside the 4-byte PreviousTagSize0 region but
        // are not the standard 9 are rejected conservatively.
        let mut odd = valid.clone();
        odd[5..9].copy_from_slice(&11u32.to_be_bytes());
        assert!(verify_flv_bytes(&dir, "odd-offset.flv", &odd).is_err());
        // Extended offsets still require a zero PreviousTagSize0.
        let bad_extended = flv_bytes_with_data_offset(17, 1, &[(9, VALID_VIDEO_TAG)]);
        assert!(verify_flv_bytes(&dir, "bad-extended.flv", &bad_extended).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_repair_flv_rejects_truncated_and_garbage_streams() {
        let dir = temp_repair_dir("repair-truncated");
        let valid = flv_bytes(0x05, &[(18, SCRIPT_TAG), (9, VALID_VIDEO_TAG), (8, VALID_AUDIO_TAG)]);
        assert!(verify_flv_bytes(&dir, "ok.flv", &valid).is_ok());
        // Truncated tail (inside the last tag's PreviousTagSize).
        assert!(verify_flv_bytes(&dir, "truncated-tail.flv", &valid[..valid.len() - 3]).is_err());
        // Truncated right after the media tag header, before its payload.
        let data_start = 13 + (11 + SCRIPT_TAG.len()) + 4 + 11;
        assert!(verify_flv_bytes(&dir, "truncated-payload.flv", &valid[..data_start + 2]).is_err());
        // Truncated inside the declared data size.
        let cut = 13 + (11 + SCRIPT_TAG.len()) + 4 + (11 + VALID_VIDEO_TAG.len()) - 2;
        assert!(verify_flv_bytes(&dir, "truncated-tag.flv", &valid[..cut]).is_err());
        // Trailing garbage after the final tag.
        let mut trailing = valid.clone();
        trailing.extend_from_slice(b"garbage");
        assert!(verify_flv_bytes(&dir, "trailing.flv", &trailing).is_err());
        // Wrong PreviousTagSize on a tag.
        let mut wrong_previous = valid.clone();
        let last = wrong_previous.len() - 4;
        wrong_previous[last] ^= 0xFF;
        assert!(verify_flv_bytes(&dir, "wrong-previous.flv", &wrong_previous).is_err());
        // Script-only stream: structurally fine but no media.
        let script_only = flv_bytes(0x05, &[(18, SCRIPT_TAG)]);
        assert!(verify_flv_bytes(&dir, "script-only.flv", &script_only).is_err());
        // Media tags with empty or implausible payloads do not count as media.
        let empty_media = flv_bytes(0x05, &[(9, &[])]);
        assert!(verify_flv_bytes(&dir, "empty-media.flv", &empty_media).is_err());
        let bad_codec = flv_bytes(0x01, &[(9, &[0x1F, 0x01, 0x00, 0x00, 0x00])]);
        assert!(verify_flv_bytes(&dir, "bad-codec.flv", &bad_codec).is_err());
        let short_avc = flv_bytes(0x01, &[(9, &[0x17, 0x01, 0x00])]);
        assert!(verify_flv_bytes(&dir, "short-avc.flv", &short_avc).is_err());
        let bad_audio = flv_bytes(0x04, &[(8, &[0xF0, 0xAA, 0xBB])]);
        assert!(verify_flv_bytes(&dir, "bad-audio.flv", &bad_audio).is_err());
        // A bogus audio tag does not hide a valid video tag, and vice versa.
        let mixed = flv_bytes(0x05, &[(8, &[0xF0, 0xAA]), (9, VALID_VIDEO_TAG)]);
        assert!(verify_flv_bytes(&dir, "mixed.flv", &mixed).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repair_workspaces_are_unique_and_only_their_own_directories_are_removed() {
        let dir = temp_repair_dir("repair-workspace");
        // A directory left behind by an older build (task-id-derived name) and a
        // sibling run's workspace must never be reused or removed.
        let legacy = dir.join(".blt-repair-abc12345");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("other-run.flv"), b"keep").unwrap();
        let first = create_repair_workspace(&dir).unwrap();
        let second = create_repair_workspace(&dir).unwrap();
        assert_ne!(first.path(), second.path());
        assert!(first.path().file_name().unwrap().to_string_lossy().starts_with(".blt-repair-"));
        assert!(first.path().is_dir() && second.path().is_dir());
        fs::write(first.path().join("repair.fix_p000.flv"), b"in progress").unwrap();
        let first_path = first.path().to_path_buf();
        let second_path = second.path().to_path_buf();
        drop(first);
        assert!(!first_path.exists(), "the dropped run's workspace is removed");
        assert!(second_path.is_dir(), "another run's workspace is untouched");
        assert_eq!(fs::read(legacy.join("other-run.flv")).unwrap(), b"keep");
        drop(second);
        assert!(!second_path.exists());
        assert_eq!(fs::read(legacy.join("other-run.flv")).unwrap(), b"keep");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repair_publication_overwrites_only_the_primary() {
        let dir = temp_repair_dir("repair-publish");
        let dest = dir.join("repaired.flv");
        fs::write(&dest, b"OLD-PRIMARY").unwrap();
        fs::write(dir.join("repaired (2).flv"), b"OLD-SECOND").unwrap();
        let primary = dir.join("src-primary.flv");
        let first = dir.join("src-first.flv");
        let second = dir.join("src-second.flv");
        let missing = dir.join("src-missing.flv");
        fs::write(&primary, b"NEW-PRIMARY").unwrap();
        fs::write(&first, b"NEW-FIRST").unwrap();
        fs::write(&second, b"NEW-SECOND").unwrap();

        // A later secondary part fails: secondaries published earlier in this
        // run are removed again, the pre-existing "(2)" file and the old
        // primary are untouched, and no "(3)"/"(4)" is left behind.
        let outputs = vec![primary.clone(), first.clone(), second.clone(), missing.clone()];
        let err = publish_repair_outputs(&outputs, &dest, true).unwrap_err();
        assert!(err.contains("未找到任务输出"), "{err}");
        assert_eq!(fs::read(&dest).unwrap(), b"OLD-PRIMARY");
        assert_eq!(fs::read(dir.join("repaired (2).flv")).unwrap(), b"OLD-SECOND");
        assert!(!dir.join("repaired (3).flv").exists(), "newly published secondaries are rolled back");
        assert!(!dir.join("repaired (4).flv").exists());

        // After a failed run the next run starts from the same free suffix:
        // failures do not make numbering skip. On success the secondary parts
        // are published first as (3) and (4), and only the primary is replaced
        // (overwrite=true); the existing "(2)" file stays intact.
        fs::write(&first, b"NEW-FIRST").unwrap();
        fs::write(&second, b"NEW-SECOND").unwrap();
        let outputs = vec![primary.clone(), first.clone(), second.clone()];
        let published = publish_repair_outputs(&outputs, &dest, true).unwrap();
        let expected = vec![
            dest.to_string_lossy().into_owned(),
            dir.join("repaired (3).flv").to_string_lossy().into_owned(),
            dir.join("repaired (4).flv").to_string_lossy().into_owned(),
        ];
        assert_eq!(published, expected);
        assert_eq!(fs::read(&dest).unwrap(), b"NEW-PRIMARY");
        assert_eq!(fs::read(dir.join("repaired (2).flv")).unwrap(), b"OLD-SECOND");
        assert_eq!(fs::read(dir.join("repaired (3).flv")).unwrap(), b"NEW-FIRST");
        assert_eq!(fs::read(dir.join("repaired (4).flv")).unwrap(), b"NEW-SECOND");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repair_publication_without_overwrite_rolls_back_secondaries_when_the_primary_is_taken() {
        let dir = temp_repair_dir("repair-publish-no-overwrite");
        let dest = dir.join("repaired.flv");
        fs::write(&dest, b"OLD-PRIMARY").unwrap();
        let primary = dir.join("src-primary.flv");
        let secondary = dir.join("src-secondary.flv");
        fs::write(&primary, b"NEW-PRIMARY").unwrap();
        fs::write(&secondary, b"NEW-SECONDARY").unwrap();

        let err = publish_repair_outputs(&[primary.clone(), secondary.clone()], &dest, false).unwrap_err();
        assert!(err.contains("在任务执行期间出现"), "{err}");
        assert_eq!(fs::read(&dest).unwrap(), b"OLD-PRIMARY", "an existing primary is never replaced without overwrite");
        assert!(!dir.join("repaired (2).flv").exists(), "the newly published secondary is rolled back");
        // Single-output runs follow the same rule: no overwrite, no replacement.
        let err = publish_repair_outputs(&[primary.clone()], &dest, false).unwrap_err();
        assert!(err.contains("在任务执行期间出现"), "{err}");
        assert_eq!(fs::read(&dest).unwrap(), b"OLD-PRIMARY");
        // With overwrite=true the single primary is replaced.
        let published = publish_repair_outputs(&[primary], &dest, true).unwrap();
        assert_eq!(published, vec![dest.to_string_lossy().into_owned()]);
        assert_eq!(fs::read(&dest).unwrap(), b"NEW-PRIMARY");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn repair_publication_single_output_creates_the_requested_name() {
        let dir = temp_repair_dir("repair-publish-single");
        let dest = dir.join("repaired.flv");
        let primary = dir.join("src-primary.flv");
        fs::write(&primary, b"NEW-PRIMARY").unwrap();
        let published = publish_repair_outputs(&[primary], &dest, false).unwrap();
        assert_eq!(published, vec![dest.to_string_lossy().into_owned()]);
        assert_eq!(fs::read(&dest).unwrap(), b"NEW-PRIMARY");
        let _ = fs::remove_dir_all(&dir);
    }

    fn merge_info(codec: &str, width: u32, height: u32, audio: &str, fps: f64) -> MediaInfo {
        MediaInfo {
            path: "C:/rec/sample.mp4".into(), name: "sample.mp4".into(), extension: "mp4".into(),
            kind: "video".into(), size_bytes: 1, modified_epoch_ms: None, duration_seconds: Some(1.0),
            width: Some(width), height: Some(height), video_codec: codec.into(), audio_codec: audio.into(),
            fps: Some(fps), bit_rate: None, probe_error: None,
        }
    }

    #[test]
    fn merge_stream_preflight_reports_codec_geometry_fps_and_audio_mismatches() {
        let base = merge_info("h264", 1920, 1080, "aac", 30.0);
        assert_eq!(merge_stream_mismatch(&[base.clone(), base.clone()]), None, "identical stream parameters pass");
        let same_with_small_fps_noise = merge_info("h264", 1920, 1080, "aac", 29.97);
        assert_eq!(merge_stream_mismatch(&[base.clone(), same_with_small_fps_noise]), None, "29.97 vs 30 fps is tolerated");
        let codec = merge_stream_mismatch(&[base.clone(), merge_info("hevc", 1920, 1080, "aac", 30.0)]).unwrap();
        assert!(codec.contains("视频编码不一致") && codec.contains("hevc"), "{codec}");
        let size = merge_stream_mismatch(&[base.clone(), merge_info("h264", 1280, 720, "aac", 30.0)]).unwrap();
        assert!(size.contains("分辨率不一致") && size.contains("1280×720"), "{size}");
        let fps = merge_stream_mismatch(&[base.clone(), merge_info("h264", 1920, 1080, "aac", 60.0)]).unwrap();
        assert!(fps.contains("帧率不一致"), "{fps}");
        let no_audio = merge_stream_mismatch(&[base.clone(), merge_info("h264", 1920, 1080, "", 30.0)]).unwrap();
        assert!(no_audio.contains("音轨有无不一致"), "{no_audio}");
        let audio_codec = merge_stream_mismatch(&[base.clone(), merge_info("h264", 1920, 1080, "opus", 30.0)]).unwrap();
        assert!(audio_codec.contains("音频编码不一致"), "{audio_codec}");
    }

    #[test]
    fn anonymous_download_gets_an_isolated_biliup_profile_and_named_one_does_not() {
        let dir = std::env::temp_dir().join(format!("blt-anon-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let mut anonymous = DownloadSpec {
            url: "https://www.bilibili.com/video/BV1test".into(),
            output_dir: dir.to_string_lossy().into(),
            account_id: ANONYMOUS_ACCOUNT_ID.into(),
            account: String::new(),
            quality: "best".into(),
            all_pages: false,
            audio_only: false,
            cover_only: false,
            subtitle_only: false,
            subtitle_lang: String::new(),
            pages: String::new(),
        };
        let mut cmd = Command::new("biliup");
        configure_download_account(&mut cmd, &dir, &anonymous).unwrap();
        let profile = dir.join("biliup-anonymous");
        let env = cmd.get_envs().find(|(key, _)| *key == "BILIUP_CONFIG_DIR").expect("anonymous profile env");
        assert_eq!(env.1.map(Path::new), Some(profile.as_path()));
        assert_eq!(cmd.get_current_dir(), Some(profile.as_path()), "working directory cookies must also be isolated");
        assert!(profile.is_dir());

        anonymous.account = "main".into();
        let mut named = Command::new("biliup");
        configure_download_account(&mut named, &dir, &anonymous).unwrap();
        assert!(named.get_envs().all(|(key, _)| key != "BILIUP_CONFIG_DIR"));
        assert!(named.get_current_dir().is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn danmaku_convert_input_resolves_xml_video_sidecar_and_rejects_missing_sidecar() {
        let dir = std::env::temp_dir().join(format!("blt-dm-input-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let xml = dir.join("show.xml");
        fs::write(&xml, "<i><d p=\"1.0,1,25,0,0,0,0,0\">a</d></i>").unwrap();
        // XML input: used as-is.
        assert_eq!(resolve_danmaku_xml_input(&xml).unwrap(), xml);
        // Uppercase extension is still XML.
        let upper = dir.join("SHOW.XML");
        fs::write(&upper, "<i></i>").unwrap();
        assert_eq!(resolve_danmaku_xml_input(&upper).unwrap(), upper);

        // Video input with a same-base XML sidecar resolves to the sidecar.
        let video = dir.join("show.flv");
        fs::write(&video, b"video").unwrap();
        assert_eq!(resolve_danmaku_xml_input(&video).unwrap(), xml);

        // Video input without a sidecar fails with an actionable message.
        let missing = dir.join("other.flv");
        fs::write(&missing, b"video").unwrap();
        let err = resolve_danmaku_xml_input(&missing).unwrap_err();
        assert!(err.contains("弹幕转换需要 XML 文件"), "{err}");
        assert!(err.contains("other.flv"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn xml_conversion_accepts_each_supported_kind_without_ordinary_chat() {
        let path = std::env::temp_dir().join(format!("blt-dm-kinds-{}.xml", uuid::Uuid::new_v4()));
        let change = r#"<roomchange ts="1.0" title="new" area="a" parent_area="b" />"#;
        for row in [
            r#"<gift ts="1.2" uid="1" user="alice" giftname="rose" giftcount="1" />"#,
            r#"<guard ts="2" uid="1" user="alice" level="3" count="1" />"#,
            r#"<sc ts="3.5" uid="1" user="alice" price="30" time="60">hello</sc>"#,
            r#"<d user="alice" p="1,1,25,0,0,0,0,0">hello</d>"#,
        ] {
            for prefix in ["", change] {
                fs::write(&path, format!("<i>{prefix}{row}</i>")).unwrap();
                ensure_xml_has_danmaku_rows(&path).unwrap();
            }
        }
        fs::write(&path, format!("<i>{change}</i>")).unwrap();
        let err = ensure_xml_has_danmaku_rows(&path).unwrap_err();
        assert!(err.contains("只有房间变化") && err.contains("DanmakuFactory"), "{err}");
        assert!(!err.contains("未收到弹幕"), "{err}");
        fs::write(&path, r#"<i><gift ts="1"/></i>"#).unwrap();
        assert!(ensure_xml_has_danmaku_rows(&path).unwrap_err().contains("缺少必要属性"));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn empty_or_header_only_xml_is_rejected_before_danmaku_factory() {
        let dir = std::env::temp_dir().join(format!("blt-dm-empty-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        for (name, body) in [
            ("empty.xml", ""),
            ("whitespace.xml", "  \n\t \n"),
            ("header.xml", "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<i></i>\n"),
            ("header-open.xml", "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<i>\n</i>\n"),
            ("flags.xml", r#"<i chat="1" gift="1" guard="1" super_chat="1" room_change="1"/>"#),
            ("comment.xml", r#"<i><!-- <d p="1">not a row</d> --><![CDATA[<sc user="a"/>]]></i>"#),
        ] {
            let path = dir.join(name);
            fs::write(&path, body).unwrap();
            let err = ensure_xml_has_danmaku_rows(&path).unwrap_err();
            assert!(err.contains("XML 中没有弹幕记录"), "{name}: {err}");
        }
        let with_rows = dir.join("rows.xml");
        fs::write(
            &with_rows,
            "<?xml version=\"1.0\"?>\n<i>\n<d p=\"1.0,1,25,0,0,0,0,0\">a</d>\n</i>\n",
        )
        .unwrap();
        assert!(ensure_xml_has_danmaku_rows(&with_rows).is_ok());
        // A rejected input never surfaces as a missing-output error.
        let empty = dir.join("empty.xml");
        let err = ensure_xml_has_danmaku_rows(&empty).unwrap_err();
        assert!(!err.contains("未找到任务输出"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }
}
