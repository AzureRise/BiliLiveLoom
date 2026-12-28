//! Spawn external tools, stream their output and support prompt cancellation.

use std::io::{BufRead, BufReader};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Clone)]
pub struct CommandOutcome {
    pub success: bool,
    pub cancelled: bool,
    pub code: Option<i32>,
}

struct StreamLine {
    text: String,
    stderr: bool,
}

/// Prevents a short-lived console window from flashing on Windows.
pub fn hide_console(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

#[cfg(windows)]
static PROCESS_JOB: std::sync::OnceLock<isize> = std::sync::OnceLock::new();

/// Put the whole app process (and therefore every child it spawns) into a
/// Windows Job Object with `KILL_ON_JOB_CLOSE`. The job handle stays open for
/// the process lifetime; the kernel closes it on normal exit or crash and
/// terminates any recorder/FFmpeg/biliup grandchild that escaped explicit
/// cleanup. This is a safety net behind `Backend::shutdown`, not a substitute
/// for graceful `q` stops or cancelling tasks.
///
/// Call once at the very start of the windowed entry point, before spawning
/// any external tool. Returns true when the current process is in the job.
pub fn init_process_tree_cleanup() -> bool {
    #[cfg(windows)]
    {
        let handle = *PROCESS_JOB.get_or_init(|| unsafe {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
                SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            };
            use windows_sys::Win32::System::Threading::GetCurrentProcess;
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return 0;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let configured = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            // Windows 8+ permits nested jobs when the parent allows it. If a
            // host restricts nesting this returns false; explicit shutdown +
            // taskkill remain the primary cleanup path.
            let assigned = AssignProcessToJobObject(job, GetCurrentProcess());
            if configured == 0 || assigned == 0 {
                let _ = CloseHandle(job);
                return 0;
            }
            job as isize
        });
        handle != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub fn kill_tree(child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = Command::new("taskkill.exe")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    let _ = child.kill();
}

/// Run a prepared command, emitting every stdout/stderr line as it arrives.
///
/// The command is configured with piped output and a null stdin. On
/// cancellation the whole process tree is terminated before returning.
pub fn run_streaming(
    mut command: Command,
    cancel: &CancelToken,
    mut on_line: impl FnMut(&str, bool),
) -> Result<CommandOutcome, String> {
    hide_console(&mut command);
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|e| format!("无法启动进程：{e}"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (tx, rx) = mpsc::channel::<StreamLine>();

    let spawn_reader = |stream: Option<Box<dyn std::io::Read + Send>>, is_err: bool, tx: mpsc::Sender<StreamLine>| {
        thread::spawn(move || {
            if let Some(stream) = stream {
                let mut reader = BufReader::new(stream);
                let mut buf = Vec::new();
                loop {
                    buf.clear();
                    match reader.read_until(b'\n', &mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let text = String::from_utf8_lossy(&buf)
                                .trim_end_matches(['\r', '\n'])
                                .to_string();
                            if tx.send(StreamLine { text, stderr: is_err }).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        })
    };
    let out_thread = spawn_reader(stdout.map(|s| Box::new(s) as Box<dyn std::io::Read + Send>), false, tx.clone());
    let err_thread = spawn_reader(stderr.map(|s| Box::new(s) as Box<dyn std::io::Read + Send>), true, tx.clone());
    drop(tx);

    let mut cancelled = false;
    let mut status: Option<ExitStatus> = None;
    loop {
        loop {
            match rx.try_recv() {
                Ok(line) => on_line(&line.text, line.stderr),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }
        match child.try_wait() {
            Ok(Some(st)) => {
                status = Some(st);
                break;
            }
            Ok(None) => {}
            Err(e) => {
                kill_tree(&mut child);
                let _ = child.wait();
                let _ = out_thread.join();
                let _ = err_thread.join();
                return Err(format!("等待进程失败：{e}"));
            }
        }
        if cancel.is_cancelled() {
            cancelled = true;
            kill_tree(&mut child);
            status = child.wait().ok();
            break;
        }
        match rx.recv_timeout(Duration::from_millis(60)) {
            Ok(line) => on_line(&line.text, line.stderr),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // Pipes closed; wait briefly for the process status to settle.
                for _ in 0..20 {
                    if let Ok(Some(st)) = child.try_wait() {
                        status = Some(st);
                        break;
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                if status.is_some() {
                    break;
                }
            }
        }
    }
    if !cancelled {
        let _ = out_thread.join();
        let _ = err_thread.join();
        while let Ok(line) = rx.try_recv() {
            on_line(&line.text, line.stderr);
        }
    } else {
        // A grandchild may still hold the pipe open briefly after a tree kill.
        // Do not let cancellation block on that reader: detach the two reader
        // threads and return as soon as the direct child is confirmed dead.
        drop(out_thread);
        drop(err_thread);
        while let Ok(line) = rx.try_recv() {
            on_line(&line.text, line.stderr);
        }
    }
    let status = status.or_else(|| child.wait().ok());
    let code = status.and_then(|s| s.code());
    Ok(CommandOutcome {
        success: !cancelled && code == Some(0),
        cancelled,
        code,
    })
}

/// Run a command and capture all output. Intended for worker threads only.
pub fn capture(mut command: Command) -> Result<(CommandOutcome, String, String), String> {
    hide_console(&mut command);
    let output = command
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("无法启动进程：{e}"))?;
    Ok((
        CommandOutcome {
            success: output.status.success(),
            cancelled: false,
            code: output.status.code(),
        },
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streams_stdout_and_reports_failure_code() {
        #[cfg(windows)]
        {
            let mut cmd = Command::new("cmd.exe");
            cmd.args(["/C", "echo first & echo second 1>&2"]);
            let mut lines = Vec::new();
            let result = run_streaming(cmd, &CancelToken::new(), |line, err| {
                lines.push((line.to_string(), err));
            })
            .unwrap();
            assert!(result.success);
            assert!(lines.iter().any(|(l, e)| l.contains("first") && !e));
            assert!(lines.iter().any(|(l, e)| l.contains("second") && *e));
            let mut fail = Command::new("cmd.exe");
            fail.args(["/C", "exit 7"]);
            let r = run_streaming(fail, &CancelToken::new(), |_, _| {}).unwrap();
            assert!(!r.success);
            assert_eq!(r.code, Some(7));
        }
    }

    #[test]
    fn cancel_stops_running_process() {
        #[cfg(windows)]
        {
            let mut cmd = Command::new("cmd.exe");
            cmd.args(["/C", "ping -n 12 127.0.0.1 >nul"]);
            let token = CancelToken::new();
            let killer = token.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(220));
                killer.cancel();
            });
            let started = std::time::Instant::now();
            let r = run_streaming(cmd, &token, |_, _| {}).unwrap();
            assert!(r.cancelled);
            assert!(!r.success);
            assert!(started.elapsed() < Duration::from_secs(4));
        }
    }

    #[test]
    fn process_tree_cleanup_job_initialization_is_idempotent() {
        #[cfg(windows)]
        {
            let first = init_process_tree_cleanup();
            let second = init_process_tree_cleanup();
            assert_eq!(first, second, "the job handle must be created once and reused");
        }
    }
}
