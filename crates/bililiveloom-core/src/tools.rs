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
    pub mesio: Option<PathBuf>,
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
    pub fn mesio(&self) -> Result<&Path, String> {
        self.mesio
            .as_deref()
            .ok_or_else(|| "未找到 mesio CLI（mesio.exe）。请在“设置 → 工具与引擎”配置路径，或把 mesio 放到程序旁的 tools 目录。".to_string())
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
    }
    let roots = dev_roots();
    if !roots.is_empty() {
        // Development convenience only: these locations simply do not exist in
        // a normal installation.
        let dev_candidates = match dev_rel {
            "ffmpeg" => vec!["ffmpeg-bundled/ffmpeg.exe", "ffmpeg/ffmpeg.exe", "ffmpeg/bin/ffmpeg.exe"],
            "ffprobe" => vec!["ffmpeg-bundled/ffprobe.exe", "ffmpeg/ffprobe.exe", "ffmpeg/bin/ffprobe.exe"],
            "danmaku" => vec!["danmaku-bundled/DanmakuFactory.exe", "danmaku/DanmakuFactory.exe"],
            "mesio" => vec!["mesio/mesio.exe", "mesio/bin/mesio.exe"],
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
        mesio: discover(&settings.mesio_path, &["mesio.exe", "mesio"], &["BLT_MESIO"], "mesio"),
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
    // used to flash ffmpeg/ffprobe/biliup consoles at startup.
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
        ("ffmpeg", "FFmpeg", "转码、压制、切片、合并、音频提取", settings.ffmpeg_path.as_str(), resolved.ffmpeg.as_deref(), &["-version"][..]),
        ("ffprobe", "FFprobe", "读取媒体元数据与时长", settings.ffprobe_path.as_str(), resolved.ffprobe.as_deref(), &["-version"][..]),
        ("danmaku", "DanmakuFactory", "XML 弹幕转 ASS、弹幕压制", settings.danmaku_factory_path.as_str(), resolved.danmaku_factory.as_deref(), &["--help"][..]),
        ("mesio", "mesio CLI", "B 站直播 FLV 录制（实验性引擎）、FLV 修复", settings.mesio_path.as_str(), resolved.mesio.as_deref(), &["--version"][..]),
        ("biliup", "biliup CLI", "B 站登录、上传与下载", settings.biliup_path.as_str(), resolved.biliup.as_deref(), &["--version"][..]),
    ];
    for (key, label, required_for, configured, path, args) in specs {
        let (info, ok) = probe_one(key, label, required_for, configured, path, args);
        runnable.insert(key, ok);
        tools.push(info);
    }
    // The embedded BililiveRecorder engine has no executable to run --version
    // against. Report the resolved layout and directory; the first actual
    // start performs the loader/ABI checks and reports failures as a per-room
    // FFmpeg fallback reason.
    tools.push(embedded_engine_tool_info());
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

fn embedded_engine_tool_info() -> ToolInfo {
    let label = "内嵌录播姬引擎";
    let purpose = "B 站直播 FLV 录制与 FLV 修复（进程内嵌；NativeAOT 优先，hostfxr 回退）";
    match crate::embedded_engine::resolve() {
        Ok(assets) => {
            let mut detail = assets.source.label().to_string();
            if let Some(runtime) = &assets.runtime_root {
                detail.push_str(&format!("；运行时 {}", runtime.display()));
            }
            ToolInfo {
                key: "bililive_engine".into(),
                label: label.into(),
                path: assets.engine_dir.to_string_lossy().into_owned(),
                available: true,
                version: format!("{} 布局", assets.layout.label()),
                detail,
                required_for: purpose.into(),
            }
        }
        Err(err) => ToolInfo {
            key: "bililive_engine".into(),
            label: label.into(),
            path: String::new(),
            available: false,
            version: String::new(),
            detail: err,
            required_for: purpose.into(),
        },
    }
}

/// Use a fresh Windows console. A GUI process can have NULL or redirected
/// standard handles. Leaving STARTF_USESTDHANDLES unset lets the console host
/// supply all three handles, instead of copying those of the desktop process.
#[cfg(windows)]
pub(crate) struct LoginConsole(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl LoginConsole {
    pub(crate) fn launch(binary: &Path, name: &str) -> std::io::Result<Self> {
        use std::os::windows::{ffi::OsStrExt, io::FromRawHandle};
        use windows_sys::Win32::{Foundation::CloseHandle, System::Threading::*};
        let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidInput);
        let name = crate::biliup::validate_account_name(name).map_err(|_| invalid())?;
        let path: Vec<u16> = binary.as_os_str().encode_wide().collect();
        if path.contains(&0) || path.contains(&34) || name.starts_with('-') {
            return Err(invalid());
        }
        // CreateProcessW accepts one writable UTF-16 argv buffer. The path is
        // quoted explicitly. Every subsequent argument is a validated atom.
        let mut argv = vec![34u16];
        argv.extend_from_slice(&path);
        argv.push(34);
        for arg in ["auth", "login", "--name", &name, "--method", "qrcode"] {
            argv.push(32);
            argv.extend(arg.encode_utf16());
        }
        argv.push(0);
        let mut exe = path;
        exe.push(0);
        let mut startup = STARTUPINFOW::default();
        startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        #[cfg(test)]
        { startup.dwFlags = STARTF_USESHOWWINDOW; } // SW_HIDE for the fixture
        let mut info = PROCESS_INFORMATION::default();
        // SAFETY: both buffers are NUL-terminated and live through the call.
        // No handles are inherited. The returned handles are closed exactly once.
        unsafe {
            if CreateProcessW(
                exe.as_ptr(), argv.as_mut_ptr(), std::ptr::null(), std::ptr::null(),
                0, CREATE_NEW_CONSOLE, std::ptr::null(), std::ptr::null(), &startup, &mut info,
            ) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            CloseHandle(info.hThread);
            Ok(Self(std::os::windows::io::OwnedHandle::from_raw_handle(info.hProcess)))
        }
    }

    pub(crate) fn poll(&self) -> std::io::Result<Option<i32>> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::{Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT}, System::Threading::*};
        let mut code = 0;
        let handle = self.0.as_raw_handle();
        // SAFETY: self holds the process handle until after both calls.
        unsafe {
            match WaitForSingleObject(handle, 100) {
                WAIT_TIMEOUT => Ok(None),
                WAIT_OBJECT_0 if GetExitCodeProcess(handle, &mut code) != 0 => Ok(Some(code as i32)),
                _ => Err(std::io::Error::last_os_error()),
            }
        }
    }

    pub(crate) fn stop(&self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Threading::*;
        // SAFETY: cancellation targets only this request's process handle.
        unsafe {
            let handle = self.0.as_raw_handle();
            TerminateProcess(handle, 1);
            WaitForSingleObject(handle, 2000);
        }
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
