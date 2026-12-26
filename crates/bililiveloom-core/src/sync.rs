//! Local folder synchronization: deterministic planning, chunked atomic copies,
//! conflict policies and containment guards.

use crate::fsutil::{replace_file, unique_path};
use crate::models::{SyncConflict, SyncSpec};
use crate::process::CancelToken;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncAction {
    Copy,
    Skip,
}

#[derive(Debug, Clone)]
pub struct SyncPlanItem {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub bytes: u64,
    pub action: SyncAction,
    pub note: String,
}

#[derive(Debug, Clone, Default)]
pub struct SyncPlan {
    pub items: Vec<SyncPlanItem>,
    pub total_bytes: u64,
    pub copy_count: usize,
    pub skip_count: usize,
}

impl SyncPlan {
    pub fn bytes_to_copy(&self) -> u64 {
        self.items
            .iter()
            .filter(|i| i.action == SyncAction::Copy)
            .map(|i| i.bytes)
            .sum()
    }
}

fn normalized_absolute(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(path)
    };
    if let Ok(canon) = fs::canonicalize(&absolute) {
        return canon;
    }
    // Canonicalize the deepest existing ancestor and append the remaining
    // components lexically so a not-yet-created destination can still be
    // checked for containment inside the source.
    let mut suffix = Vec::new();
    let mut cursor = absolute.as_path();
    while let Ok(canon) = fs::canonicalize(cursor) {
        let mut result = canon;
        for part in suffix.iter().rev() {
            result.push(part);
        }
        return result;
    }
    while let Some(name) = cursor.file_name() {
        suffix.push(name.to_os_string());
        cursor = cursor.parent().unwrap_or_else(|| Path::new(""));
        if cursor.as_os_str().is_empty() {
            break;
        }
        if let Ok(canon) = fs::canonicalize(cursor) {
            let mut result = canon;
            for part in suffix.iter().rev() {
                result.push(part);
            }
            return result;
        }
    }
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn comparable(path: &Path) -> String {
    let text = path.to_string_lossy().to_string();
    if cfg!(windows) {
        text.replace('/', "\\").to_lowercase()
    } else {
        text
    }
}

fn is_within(child: &Path, parent: &Path) -> bool {
    let c = comparable(child);
    let p = comparable(parent);
    c == p || c.starts_with(&(p.trim_end_matches(['\\', '/']).to_string() + std::path::MAIN_SEPARATOR_STR))
}

/// Reject source == destination, a destination inside the source tree, or a
/// directory copied into itself. This prevents accidental recursive copies and
/// accidental rewriting of the source material.
pub fn guard_sync_paths(source: &Path, destination: &Path) -> Result<(), String> {
    let src = normalized_absolute(source);
    let dst = normalized_absolute(destination);
    if comparable(&src) == comparable(&dst) {
        return Err("同步目标不能与同步源相同".into());
    }
    if source.is_file() && destination.is_dir() {
        let final_file = dst.join(source.file_name().unwrap_or_default());
        if comparable(&src) == comparable(&final_file) {
            return Err("同步会在源文件所在位置覆盖它".into());
        }
        return Ok(());
    }
    if source.is_dir() && is_within(&dst, &src) {
        return Err("同步目标不能位于源目录内部，否则会把复制出的文件再次当作源文件".into());
    }
    // A destination that is an ancestor of the source is allowed (common when
    // mirroring into a parent folder), but copying a directory onto itself is not.
    Ok(())
}

fn collect_files(source: &Path, recursive: bool, limit: usize) -> Result<Vec<PathBuf>, String> {
    if source.is_file() {
        return Ok(vec![source.to_path_buf()]);
    }
    if !source.is_dir() {
        return Err(format!("同步源不存在：{}", source.display()));
    }
    let mut queue = VecDeque::from([source.to_path_buf()]);
    let mut files = Vec::new();
    let mut dirs = 0usize;
    while let Some(dir) = queue.pop_front() {
        dirs += 1;
        if dirs > 5000 {
            return Err("同步源目录超过 5000 个目录，已中止以避免失控遍历".into());
        }
        let entries = fs::read_dir(&dir).map_err(|e| format!("无法读取 {}：{e}", dir.display()))?;
        let mut children = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                if recursive {
                    children.push(path);
                }
            } else if kind.is_file() {
                files.push(path);
                if files.len() > limit {
                    return Err(format!("同步源文件超过 {limit} 个，已中止。请拆分源目录后重试。"));
                }
            }
        }
        children.sort();
        queue.extend(children);
    }
    files.sort();
    Ok(files)
}

/// Build a preview/execution plan without touching the destination.
pub fn plan_sync(spec: &SyncSpec, max_files: usize) -> Result<SyncPlan, String> {
    let source = Path::new(spec.source.trim());
    let destination = Path::new(spec.destination.trim());
    if spec.source.trim().is_empty() || spec.destination.trim().is_empty() {
        return Err("同步源和目标都不能为空".into());
    }
    guard_sync_paths(source, destination)?;
    let files = collect_files(source, spec.recursive, max_files)?;
    let source_is_dir = source.is_dir();
    if !source_is_dir && destination.exists() && !destination.is_dir() && destination.is_dir() {
        return Err("目标路径无效".into());
    }
    if source_is_dir && destination.exists() && !destination.is_dir() {
        return Err(format!("同步目标是已存在的文件，但同步源是目录：{}", destination.display()));
    }
    let mut plan = SyncPlan::default();
    for file in files {
        let meta = fs::metadata(&file).map_err(|e| format!("无法读取 {}：{e}", file.display()))?;
        let relative = if source_is_dir {
            file.strip_prefix(source).unwrap_or(&file).to_path_buf()
        } else {
            PathBuf::from(file.file_name().unwrap_or_default())
        };
        let mut target = if source_is_dir {
            destination.join(&relative)
        } else if destination.is_dir() {
            destination.join(&relative)
        } else {
            destination.to_path_buf()
        };
        let mut action = SyncAction::Copy;
        let mut note = String::new();
        if target.exists() {
            match spec.conflict {
                SyncConflict::Skip => {
                    action = SyncAction::Skip;
                    note = "目标已存在，按策略跳过".into();
                }
                SyncConflict::Overwrite => {
                    note = "目标已存在，将原子覆盖".into();
                }
                SyncConflict::Rename => {
                    let renamed = unique_path(&target);
                    note = format!("目标已存在，将重命名为 {}", renamed.file_name().unwrap_or_default().to_string_lossy());
                    target = renamed;
                }
            }
        }
        plan.total_bytes += meta.len();
        match action {
            SyncAction::Copy => plan.copy_count += 1,
            SyncAction::Skip => plan.skip_count += 1,
        }
        plan.items.push(SyncPlanItem {
            source: file,
            destination: target,
            bytes: meta.len(),
            action,
            note,
        });
    }
    Ok(plan)
}

/// Chunked copy with a sibling temp file. Cancellation removes the partial temp
/// and never touches an existing destination.
pub fn copy_file_chunked(
    source: &Path,
    destination: &Path,
    cancel: &CancelToken,
    mut on_progress: impl FnMut(u64),
) -> Result<u64, String> {
    let meta = fs::metadata(source).map_err(|e| format!("无法读取源文件：{e}"))?;
    let total = meta.len();
    let parent = destination.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| format!("无法创建目标目录：{e}"))?;
    let temp = parent.join(format!(".blt-sync-{}.part", uuid::Uuid::new_v4().simple()));
    let result = (|| -> Result<u64, String> {
        let mut input = File::open(source).map_err(|e| format!("无法打开源文件：{e}"))?;
        let mut output = File::create(&temp).map_err(|e| format!("无法创建临时文件：{e}"))?;
        let mut buffer = vec![0u8; 1024 * 1024];
        let mut copied = 0u64;
        let mut last_report = Instant::now();
        loop {
            if cancel.is_cancelled() {
                return Err("已取消".into());
            }
            let n = input.read(&mut buffer).map_err(|e| format!("读取源文件失败：{e}"))?;
            if n == 0 {
                break;
            }
            output.write_all(&buffer[..n]).map_err(|e| format!("写入目标文件失败：{e}"))?;
            copied += n as u64;
            if last_report.elapsed().as_millis() >= 80 || copied == total {
                on_progress(copied);
                last_report = Instant::now();
            }
        }
        output.sync_all().ok();
        drop(output);
        replace_file(&temp, destination).map_err(|e| format!("发布同步文件失败：{e}"))?;
        Ok(copied)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[derive(Debug, Clone, Default)]
pub struct SyncOutcome {
    pub copied: usize,
    pub skipped: usize,
    pub copied_bytes: u64,
}

/// Execute a sync plan, reporting monotonic byte progress and concise log lines.
pub fn execute_plan(
    plan: &SyncPlan,
    max_bytes: u64,
    cancel: &CancelToken,
    mut on_progress: impl FnMut(f64, &str),
    mut log: impl FnMut(String),
) -> Result<SyncOutcome, String> {
    let mut outcome = SyncOutcome::default();
    let mut copied_bytes = 0u64;
    let total_bytes = max_bytes.max(1);
    for item in &plan.items {
        if cancel.is_cancelled() {
            return Err("已取消".into());
        }
        if item.action == SyncAction::Skip {
            outcome.skipped += 1;
            log(format!("跳过：{}（{}）", item.source.display(), item.note));
            continue;
        }
        log(format!("复制：{} → {}{}", item.source.display(), item.destination.display(), if item.note.is_empty() { String::new() } else { format!("（{}）", item.note) }));
        let base = copied_bytes;
        copy_file_chunked(&item.source, &item.destination, cancel, |done| {
            let fraction = ((base + done) as f64 / total_bytes as f64).clamp(0.0, 1.0) * 0.95;
            on_progress(fraction, "正在复制文件");
        })?;
        copied_bytes += item.bytes;
        outcome.copied += 1;
        outcome.copied_bytes += item.bytes;
        on_progress((copied_bytes as f64 / total_bytes as f64).clamp(0.0, 1.0) * 0.95, "正在复制文件");
    }
    on_progress(1.0, "同步完成");
    Ok(outcome)
}

/// A simple non-cancellable sync used by automation rule unit tests and small
/// one-off operations.
pub fn sync_once(spec: &SyncSpec) -> Result<SyncOutcome, String> {
    let plan = plan_sync(spec, 50_000)?;
    let cancel = CancelToken::new();
    let bytes = plan.bytes_to_copy();
    execute_plan(&plan, bytes, &cancel, |_, _| {}, |_| {})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("blt-sync-{name}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sync_copies_nested_files_and_skips_existing() {
        let root = temp("plan");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("a.txt"), b"hello").unwrap();
        fs::write(src.join("sub/b.txt"), b"world").unwrap();
        let spec = SyncSpec {
            source: src.to_string_lossy().into(),
            destination: dst.to_string_lossy().into(),
            recursive: true,
            conflict: SyncConflict::Skip,
        };
        let first = sync_once(&spec).unwrap();
        assert_eq!(first.copied, 2);
        assert_eq!(fs::read_to_string(dst.join("sub/b.txt")).unwrap(), "world");
        fs::write(src.join("a.txt"), b"changed").unwrap();
        let second = sync_once(&spec).unwrap();
        assert_eq!(second.copied, 0);
        assert_eq!(second.skipped, 2);
        assert_eq!(fs::read_to_string(dst.join("a.txt")).unwrap(), "hello");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn overwrite_replaces_atomically_and_rename_preserves_both() {
        let root = temp("conflict");
        let src = root.join("src.txt");
        let dst = root.join("dst.txt");
        fs::write(&src, b"new").unwrap();
        fs::write(&dst, b"old").unwrap();
        let mut spec = SyncSpec {
            source: src.to_string_lossy().into(),
            destination: dst.to_string_lossy().into(),
            recursive: false,
            conflict: SyncConflict::Rename,
        };
        sync_once(&spec).unwrap();
        assert_eq!(fs::read_to_string(&dst).unwrap(), "old");
        assert_eq!(fs::read_to_string(root.join("dst (2).txt")).unwrap(), "new");
        spec.conflict = SyncConflict::Overwrite;
        sync_once(&spec).unwrap();
        assert_eq!(fs::read_to_string(&dst).unwrap(), "new");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_destination_inside_source() {
        let root = temp("guard");
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        let dst = src.join("nested/copy");
        let spec = SyncSpec {
            source: src.to_string_lossy().into(),
            destination: dst.to_string_lossy().into(),
            recursive: true,
            conflict: SyncConflict::Skip,
        };
        assert!(plan_sync(&spec, 100).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn non_recursive_ignores_subdirectories() {
        let root = temp("shallow");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(src.join("top.txt"), b"1").unwrap();
        fs::write(src.join("nested/deep.txt"), b"2").unwrap();
        let spec = SyncSpec {
            source: src.to_string_lossy().into(),
            destination: dst.to_string_lossy().into(),
            recursive: false,
            conflict: SyncConflict::Skip,
        };
        let plan = plan_sync(&spec, 100).unwrap();
        assert_eq!(plan.items.len(), 1);
        assert!(plan.items[0].destination.ends_with("top.txt"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn single_file_into_directory_uses_file_name() {
        let root = temp("file-to-dir");
        let src = root.join("clip.txt");
        let dst = root.join("out");
        fs::write(&src, b"abc").unwrap();
        fs::create_dir_all(&dst).unwrap();
        let spec = SyncSpec {
            source: src.to_string_lossy().into(),
            destination: dst.to_string_lossy().into(),
            recursive: false,
            conflict: SyncConflict::Overwrite,
        };
        sync_once(&spec).unwrap();
        assert_eq!(fs::read_to_string(dst.join("clip.txt")).unwrap(), "abc");
        let _ = fs::remove_dir_all(&root);
    }
}
