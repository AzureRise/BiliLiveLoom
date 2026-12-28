#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod async_rt;
mod covers;
mod forms;
mod pages;
mod theme;
mod tray;
mod widgets;

use app::DesktopApp;

fn main() {
    let silent_start = std::env::args().skip(1).any(|arg| arg.eq_ignore_ascii_case("--silent"));
    // Kernel-level safety net: every recorder/tool child belongs to this job
    // and is terminated when the app's job handle closes (normal exit/crash).
    let _ = bililiveloom_core::process::init_process_tree_cleanup();
    let application = match DesktopApp::new_with_startup(silent_start) {
        Ok(app) => app,
        Err(err) => {
            eprintln!("BiliLiveLoom 无法启动：{err}");
            // Keep a visible signal even when launched from a windowed shortcut.
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                let mut dialog = std::process::Command::new("powershell.exe");
                dialog.args([
                        "-NoProfile",
                        "-WindowStyle",
                        "Hidden",
                        "-Command",
                        &format!(
                            "Add-Type -AssemblyName PresentationFramework; [System.Windows.MessageBox]::Show('{}', 'BiliLiveLoom')",
                            err.replace('\'', "''")
                        ),
                    ])
                    .creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console flash on startup failure
                let _ = dialog.status();
            }
            std::process::exit(1);
        }
    };
    if let Err(err) = cpui::run(app::options(!silent_start), application) {
        eprintln!("BiliLiveLoom 窗口退出：{err}");
        std::process::exit(2);
    }
}
