//! External engine discovery and capability probing.

use crate::models::{Settings, ToolInfo, ToolsStatus};
use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct ResolvedTools {
    pub ffmpeg: Option<PathBuf>,
    pub ffprobe: Option<PathBuf>,
    pub danmaku_factory: Option<PathBuf>,
    pub recorder: Option<PathBuf>,
    pub mesio: Option<PathBuf>,
    pub bililive_flv: Option<PathBuf>,
    pub biliup: Option<PathBuf>,
}

impl ResolvedTools {
    pub fn ffmpeg(&self) -> Result<&Path, String> {
        self.ffmpeg
            .as_deref()
            .ok_or_else(|| "未找到 FFmpeg。请在“设置 → 工具与引擎”配置路径，或把 ffmpeg.exe 放到程序旁的 tools 目录。".to_string())
    }
    pub fn ffprobe(&self) -> Result<&Path, String> {
        self.ffprobe
            .as_deref()
            .ok_or_else(|| "未找到 FFprobe。请在“设置 → 工具与引擎”配置路径，或把 ffprobe.exe 放到程序旁的 tools 目录。".to_string())
    }
    pub fn danmaku_factory(&self) -> Result<&Path, String> {
        self.danmaku_factory
            .as_deref()
            .ok_or_else(|| "未找到 DanmakuFactory。请配置路径或把 DanmakuFactory.exe 放到程序旁的 tools 目录。".to_string())
    }
    pub fn recorder(&self) -> Result<&Path, String> {
        self.recorder
            .as_deref()
            .ok_or_else(|| "未找到录播姬 v2 CLI（BililiveRecorder.Cli.exe）。请在“设置 → 工具与引擎”配置路径，或把 v2 CLI 整个目录放到程序旁的 tools\\bililive-v2 目录。录播姬 v3 已不再支持。".to_string())
    }
    pub fn mesio(&self) -> Result<&Path, String> {
        self.mesio
            .as_deref()
            .ok_or_else(|| "未找到 mesio CLI（mesio.exe）。请在“设置 → 工具与引擎”配置路径，或把 mesio 放到程序旁的 tools 目录。".to_string())
    }
    pub fn bililive_flv(&self) -> Result<&Path, String> {
        self.bililive_flv
            .as_deref()
            .ok_or_else(|| "未找到录播姬 FLV CLI（renmu123 fork，含 downloader 命令）。请在“设置 → 工具与引擎”配置路径；官方 BililiveRecorder v2 CLI 不提供该命令。".to_string())
    }
    pub fn biliup(&self) -> Result<&Path, String> {
        self.biliup
            .as_deref()
            .ok_or_else(|| "未找到 biliup CLI。请在设置中配置，或把 biliup.exe 放到程序旁的 tools 目录。".to_string())
    }
}

pub fn exe_dir() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn dev_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push_ancestors = |start: PathBuf| {
        for ancestor in start.ancestors().take(6) {
            let candidate = ancestor.join(".dev-toolchains");
            if candidate.is_dir() && !roots.contains(&candidate) {
                roots.push(candidate);
            }
        }
    };
    push_ancestors(exe_dir());
    if let Ok(cwd) = env::current_dir() {
        push_ancestors(cwd);
    }
    if let Ok(manifest) = env::var("CARGO_MANIFEST_DIR") {
        push_ancestors(PathBuf::from(manifest));
    }
    roots
}

fn path_lookup(names: &[&str]) -> Option<PathBuf> {
    let paths = env::var_os("PATH")?;
    for dir in env::split_paths(&paths) {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn discover(
    explicit: &str,
    names: &[&str],
    env_names: &[&str],
    dev_rel: &str,
) -> Option<PathBuf> {
    let explicit = explicit.trim();
    if !explicit.is_empty() {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
        // A configured but missing path should not silently fall back to a
        // different engine: the caller sees the missing tool and can correct it.
        return None;
    }
    for key in env_names {
        if let Some(value) = env::var_os(key) {
            let p = PathBuf::from(value);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let exe = exe_dir();
    let dirs = [exe.join("tools"), exe.clone()];
    for dir in &dirs {
        for name in names {
            let p = dir.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
        if dev_rel == "recorder" {
            // The official v2 CLI is a framework-dependent .NET apphost: its
            // DLLs and runtime must stay together in a subfolder.
            for sub in ["bililive-v2", "recorder_v2", "bililive"] {
                for name in names {
                    let p = dir.join(sub).join(name);
                    if p.is_file() {
                        return Some(p);
                    }
                }
            }
        }
        if dev_rel == "bililive_flv" {
            // The fork is also a .NET directory app; keep it in its own
            // subfolder so it cannot be confused with the official v2 CLI.
            for sub in ["bililive-flv", "bililive_flv"] {
                for name in names {
                    let p = dir.join(sub).join(name);
                    if p.is_file() {
                        return Some(p);
                    }
                }
            }
        }
    }
    let roots = dev_roots();
    if !roots.is_empty() {
        // Development convenience only: these locations simply do not exist in
        // a normal installation.
        let dev_candidates = match dev_rel {
            "ffmpeg" => vec!["ffmpeg-bundled/ffmpeg.exe", "ffmpeg/ffmpeg.exe", "ffmpeg/bin/ffmpeg.exe"],
            "ffprobe" => vec!["ffmpeg-bundled/ffprobe.exe", "ffmpeg/ffprobe.exe", "ffmpeg/bin/ffprobe.exe"],
            "danmaku" => vec!["danmaku-bundled/DanmakuFactory.exe", "danmaku/DanmakuFactory.exe"],
            "recorder" => vec!["bililive/cli/BililiveRecorder.Cli.exe"],
            "mesio" => vec!["mesio/mesio.exe", "mesio/bin/mesio.exe"],
            "bililive_flv" => vec!["bililive-flv/BililiveRecorder.Cli.exe", "bililive-flv/cli/BililiveRecorder.Cli.exe"],
            "biliup" => vec![
                "biliup/cli/biliupR-v1.5.1-x86_64-windows/biliup.exe",
                "biliup/biliup.exe",
                "biliup/cli/biliup.exe",
            ],
            _ => vec![],
        };
        for root in &roots {
            for rel in &dev_candidates {
                let p = root.join(rel);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    path_lookup(names)
}

pub fn resolve(settings: &Settings) -> ResolvedTools {
    // Migration from 0.56.0: recorder_path used to point at the removed v3
    // `brec.exe`. Ignore that value (and prefer the old optional v2 path when
    // set), otherwise let normal discovery find BililiveRecorder.Cli.exe.
    let configured_recorder = settings.recorder_path.trim();
    let recorder_path = if configured_recorder.is_empty()
        || Path::new(configured_recorder).file_name().and_then(|s| s.to_str()).is_some_and(|s| s.to_ascii_lowercase().contains("brec"))
    {
        settings.recorder_v2_path.as_str()
    } else {
        settings.recorder_path.as_str()
    };
    ResolvedTools {
        ffmpeg: discover(
            &settings.ffmpeg_path,
            &["ffmpeg.exe", "ffmpeg"],
            &["BLT_FFMPEG"],
            "ffmpeg",
        ),
        ffprobe: discover(
            &settings.ffprobe_path,
            &["ffprobe.exe", "ffprobe"],
            &["BLT_FFPROBE"],
            "ffprobe",
        ),
        danmaku_factory: discover(
            &settings.danmaku_factory_path,
            &["DanmakuFactory.exe", "DanmakuFactory"],
            &["BLT_DANMAKU", "BLT_DANMAKU_FACTORY"],
            "danmaku",
        ),
        recorder: discover(
            recorder_path,
            &["BililiveRecorder.Cli.exe", "BililiveRecorder.Cli"],
            &["BLT_BILIREC_V2", "BLT_RECORDER_V2"],
            "recorder",
        ),
        mesio: discover(&settings.mesio_path, &["mesio.exe", "mesio"], &["BLT_MESIO"], "mesio"),
        bililive_flv: discover(
            &settings.bililive_flv_path,
            &["BililiveRecorder.Cli.exe", "BililiveRecorder.Cli"],
            &["BLT_BILILIVE_FLV"],
            "bililive_flv",
        ),
        biliup: discover(
            &settings.biliup_path,
            &["biliup.exe", "biliup"],
            &["BLT_BILIUP"],
            "biliup",
        ),
    }
}

fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .chars()
        .take(160)
        .collect()
}

fn output_version(path: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new(path);
    cmd.args(args);
    // Never inherit or allocate a console window for version probes; this
    // used to flash ffmpeg/ffprobe/v2/biliup consoles at startup.
    let (outcome, stdout, stderr) = crate::process::capture(cmd)?;
    let combined = if stdout.trim().is_empty() { stderr.as_str() } else { stdout.as_str() };
    if combined.trim().is_empty() {
        if outcome.success {
            return Ok("已检测到，但未返回版本文本".into());
        }
        return Err(format!("退出码 {:?}", outcome.code));
    }
    Ok(first_line(combined))
}

fn probe_one(
    key: &str,
    label: &str,
    required_for: &str,
    configured: &str,
    path: Option<&Path>,
    args: &[&str],
) -> (ToolInfo, bool) {
    let Some(path) = path else {
        let detail = if configured.trim().is_empty() {
            "未找到可执行文件".to_string()
        } else {
            format!("配置的路径不存在：{}", configured.trim())
        };
        return (
            ToolInfo {
                key: key.into(),
                label: label.into(),
                path: String::new(),
                available: false,
                version: String::new(),
                detail,
                required_for: required_for.into(),
            },
            true,
        );
    };
    match output_version(path, args) {
        Ok(version) => (
            ToolInfo {
                key: key.into(),
                label: label.into(),
                path: path.to_string_lossy().into_owned(),
                available: true,
                version,
                detail: "可执行文件可启动".into(),
                required_for: required_for.into(),
            },
            true,
        ),
        Err(err) => (
            ToolInfo {
                key: key.into(),
                label: label.into(),
                path: path.to_string_lossy().into_owned(),
                available: false,
                version: String::new(),
                detail: err,
                required_for: required_for.into(),
            },
            false,
        ),
    }
}

pub fn probe(settings: &Settings) -> ToolsStatus {
    let started = Instant::now();
    let resolved = resolve(settings);
    let mut tools = Vec::new();
    let mut runnable = std::collections::HashMap::new();
    let specs = [
        ("ffmpeg", "FFmpeg", "转码、压制、切片、合并、修复、音频提取", settings.ffmpeg_path.as_str(), resolved.ffmpeg.as_deref(), &["-version"][..]),
        ("ffprobe", "FFprobe", "读取媒体元数据与时长", settings.ffprobe_path.as_str(), resolved.ffprobe.as_deref(), &["-version"][..]),
        ("danmaku", "DanmakuFactory", "XML 弹幕转 ASS、弹幕压制", settings.danmaku_factory_path.as_str(), resolved.danmaku_factory.as_deref(), &["--help"][..]),
        ("recorder", "录播姬 v2 CLI", "B 站直播录制（GraphQL/本地 HTTP）与 FLV 修复", settings.recorder_path.as_str(), resolved.recorder.as_deref(), &["--version"][..]),
        ("mesio", "mesio CLI", "B 站直播 FLV 录制（实验性引擎）", settings.mesio_path.as_str(), resolved.mesio.as_deref(), &["--version"][..]),
        ("bililive_flv", "录播姬 FLV CLI", "B 站直播 FLV 录制（renmu123 fork 的 downloader 命令）", settings.bililive_flv_path.as_str(), resolved.bililive_flv.as_deref(), &["--version"][..]),
        ("biliup", "biliup CLI", "B 站登录、上传与下载", settings.biliup_path.as_str(), resolved.biliup.as_deref(), &["--version"][..]),
    ];
    for (key, label, required_for, configured, path, args) in specs {
        let (info, ok) = probe_one(key, label, required_for, configured, path, args);
        runnable.insert(key, ok);
        tools.push(info);
    }
    // The official v2 CLI and the fork share an executable name. Only a
    // binary whose help lists `downloader` can run this engine.
    if let Some(info) = tools.iter_mut().find(|tool| tool.key == "bililive_flv") {
        if info.available {
            if let Some(path) = resolved.bililive_flv.as_deref() {
                match crate::bililive_flv::supports_downloader(path) {
                    Ok(true) => {
                        info.version = format!("{}（含 downloader）", info.version);
                    }
                    Ok(false) => {
                        info.available = false;
                        info.detail = "该 BililiveRecorder.Cli 不支持 downloader 命令；这是官方 v2 或非 fork 构建".into();
                    }
                    Err(err) => {
                        info.available = false;
                        info.detail = format!("无法探测 downloader 能力：{err}");
                    }
                }
            }
        }
    }
    let mut ffmpeg_encoders = Vec::new();
    if let Some(ffmpeg) = &resolved.ffmpeg {
        let mut cmd = Command::new(ffmpeg);
        cmd.args(["-hide_banner", "-encoders"]);
        if let Ok((outcome, stdout, _stderr)) = crate::process::capture(cmd) {
            let text = stdout.as_str();
            let notable = [
                "libx264", "libx265", "libsvtav1", "h264_qsv", "hevc_qsv", "av1_qsv",
                "aac", "libmp3lame", "libopus", "flac", "libass",
            ];
            for line in text.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 2 {
                    let name = parts[1];
                    if notable.contains(&name) {
                        ffmpeg_encoders.push(name.to_string());
                    }
                }
            }
            ffmpeg_encoders.sort();
            ffmpeg_encoders.dedup();
            let _ = outcome;
        }
    }
    let _ = started;
    let _ = runnable;
    ToolsStatus {
        tools,
        ffmpeg_encoders,
        probed_at: Some(chrono::Utc::now()),
    }
}

/// Find a sibling executable for signing in through a separate console.
pub fn launch_login_console(biliup: &Path, account: &str) -> Result<std::process::Child, String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        let mut cmd = Command::new("cmd.exe");
        cmd.arg("/C");
        let mut command_line = format!("\"\"{}\" auth login --method qrcode --activate", biliup.display());
        if !account.trim().is_empty() {
            command_line.push_str(&format!(" --name \"{}\"", account.trim().replace('"', "")));
        }
        command_line.push_str(" && echo. && echo Login finished. You can close this window. && pause\"");
        cmd.arg(command_line);
        let child = cmd.creation_flags(CREATE_NEW_CONSOLE)
            .spawn()
            .map_err(|e| format!("无法打开登录终端：{e}"))?;
        return Ok(child);
    }
    #[cfg(not(windows))]
    {
        let _ = (biliup, account);
        Err("当前平台请在终端运行 biliup auth login --method qrcode".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_missing_path_is_not_silently_replaced() {
        let mut settings = Settings::default();
        settings.ffmpeg_path = "Z:/definitely/missing/ffmpeg.exe".into();
        assert!(resolve(&settings).ffmpeg.is_none());
    }

    #[test]
    fn empty_explicit_path_uses_discovery() {
        let settings = Settings::default();
        let resolved = resolve(&settings);
        // Discovery depends on the host; this only asserts it does not panic.
        let _ = resolved.ffmpeg;
    }
}
