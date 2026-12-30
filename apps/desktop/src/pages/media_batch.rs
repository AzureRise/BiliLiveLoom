use std::collections::{HashMap, HashSet};
use std::path::Path;

use bililiveloom_core::models::{TaskSpec, TaskStatus};
use bililiveloom_core::Backend;

pub struct ReportRow {
    pub input: String,
    pub outcome: Result<String, String>,
}

pub fn path_key(path: &str) -> String {
    let path = Path::new(path);
    let canonical = path.canonicalize().or_else(|_| std::path::absolute(path));
    let path = canonical.as_deref().unwrap_or(path);
    let display = path.to_string_lossy();
    #[cfg(windows)]
    {
        let display = display.replace('/', "\\");
        if let Some(unc) = display.strip_prefix(r"\\?\UNC\") {
            return format!(r"\\{unc}").to_lowercase();
        }
        display.strip_prefix(r"\\?\").unwrap_or(&display).to_lowercase()
    }
    #[cfg(not(windows))]
    {
        display.into_owned()
    }
}

/// Reserve ordinary output paths for pending jobs and for the current batch.
/// A later worker can still find an external collision, so batch tasks never
/// authorize overwrite.
pub struct BatchOutputs {
    reserved: HashSet<String>,
    next_suffix: HashMap<String, usize>,
}

impl BatchOutputs {
    pub fn new(backend: &Backend) -> Self {
        let snapshot = backend.snapshot();
        let reserved = snapshot.tasks.iter()
            .filter(|task| !task.status.is_terminal())
            .flat_map(|task| [Some(&task.spec), task.follow_up.as_deref()])
            .flatten()
            .filter_map(TaskSpec::output_path)
            .map(path_key)
            .collect();
        Self { reserved, next_suffix: HashMap::new() }
    }

    pub fn reserve(&mut self, suggested: &str) -> Result<String, String> {
        let path = Path::new(suggested);
        let output_stem = path.file_stem().ok_or("输出路径缺少文件名")?.to_string_lossy();
        let extension = path.extension().ok_or("输出路径缺少扩展名")?.to_string_lossy();
        let key = path_key(suggested);
        let from = self.next_suffix.get(&key).copied().unwrap_or(1);
        for index in from..=9999 {
            let candidate = if index == 1 {
                path.to_path_buf()
            } else {
                path.with_file_name(format!("{output_stem} ({index}).{extension}"))
            };
            let available = matches!(
                candidate.symlink_metadata(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
            );
            let target = candidate.to_string_lossy().into_owned();
            if available && self.reserved.insert(path_key(&target)) {
                self.next_suffix.insert(key, index + 1);
                return Ok(target);
            }
        }
        Err("输出目录中找不到可用的文件名".into())
    }
}

pub fn check_source(input: &str) -> Result<(), String> {
    std::fs::metadata(input)
        .map_err(|err| format!("无法读取输入：{err}"))
        .and_then(|info| {
            if info.is_file() && info.len() > 0 {
                Ok(())
            } else {
                Err("输入必须是非空文件".into())
            }
        })
}

pub fn report(
    ui: &mut cpui::Ui<'_>,
    rows: &[ReportRow],
    tasks: &[bililiveloom_core::models::TaskSnapshot],
) -> Option<String> {
    use crate::{forms::path_file_name, widgets};
    if rows.is_empty() {
        return None;
    }
    widgets::section_header(ui, "批量处理报告", "");
    let mut open = None;
    for row in rows {
        ui.row().w_fill().items_center().gap(8).children(|ui| {
            ui.text(path_file_name(&row.input)).w_fill().truncate();
            match &row.outcome {
                Ok(id) => {
                    let task = tasks.iter().find(|task| &task.id == id);
                    let (label, tone) = match task.map(|task| task.status) {
                        Some(TaskStatus::Queued) => ("已排队", widgets::Tone::Neutral),
                        Some(TaskStatus::Running) => ("处理中", widgets::Tone::Accent),
                        Some(TaskStatus::Succeeded) => ("完成", widgets::Tone::Success),
                        Some(TaskStatus::Failed) => ("失败", widgets::Tone::Danger),
                        Some(TaskStatus::Cancelled) => ("已取消", widgets::Tone::Warning),
                        None => ("记录不可用", widgets::Tone::Neutral),
                    };
                    widgets::badge(ui, label, tone);
                    if task.is_some() && ui.button("查看任务").small().ghost().clicked() {
                        open = Some(id.clone());
                    }
                }
                Err(error) => widgets::inline_error(ui, error),
            }
        });
    }
    open
}
