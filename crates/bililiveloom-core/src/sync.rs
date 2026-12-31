//! Local folder synchronization: deterministic planning, chunked atomic copies,
//! conflict policies and containment guards.

pub(crate) mod verify;
use crate::{backend::move_no_replace, fsutil::replace_file};
use crate::models::{SyncConflict, SyncSpec};
use crate::process::CancelToken;
use std::collections::{HashSet, VecDeque};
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
    guards: verify::Sources,
    conflict: SyncConflict,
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

pub(crate) fn source_covers_path(source: &Path, path: &Path, recursive: bool) -> bool {
    if !source.is_dir() {
        return false;
    }
    let root = normalized_absolute(source);
    let path = normalized_absolute(path);
    if recursive {
        is_within(&path, &root)
    } else {
        path.parent().is_some_and(|parent| comparable(parent) == comparable(&root))
    }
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
    plan_guarded(spec, max_files, verify::Sources::default())
}

pub(crate) fn plan_guarded(spec:&SyncSpec, max_files:usize, guards:verify::Sources) -> Result<SyncPlan,String> {
    use std::io::ErrorKind::NotFound;

    let destination = Path::new(spec.destination.trim());
    if spec.source.trim().is_empty() || spec.destination.trim().is_empty() {
        return Err("同步源和目标都不能为空".into());
    }
    let directory_target = spec.directory_target || !spec.additional_sources.is_empty() || destination.is_dir();
    let excluded: HashSet<_> = spec.retry_skip_sources.iter()
        .map(|source| comparable(&normalized_absolute(Path::new(source)))).collect();
    let mut inputs = HashSet::new();
    let mut candidates = Vec::new();
    for raw_source in std::iter::once(&spec.source).chain(&spec.additional_sources) {
        if raw_source.trim().is_empty() {
            return Err("同步源不能为空".into());
        }
        let source = Path::new(raw_source.trim());
        if excluded.contains(&comparable(&normalized_absolute(source))) { continue; }
        let single = if let Some(guard)=guards.get(source) {
            guard.open(source)?;
            true
        } else { false };
        guard_sync_paths(source, destination)?;
        let into_directory = directory_target || source.is_dir();
        if into_directory && destination.exists() && !destination.is_dir() {
            return Err(format!("同步目标必须是目录：{}", destination.display()));
        }
        let files = if single { vec![source.to_path_buf()] } else {
            collect_files(source, spec.recursive, max_files)?
        };
        for file in files {
            let key = comparable(&normalized_absolute(&file));
            if inputs.contains(&key) || excluded.contains(&key) {
                continue;
            }
            if candidates.len() >= max_files {
                return Err(format!("本次同步超过 {max_files} 个文件，请拆分后重试"));
            }
            inputs.insert(key);
            let target = if !single && source.is_dir() {
                destination.join(file.strip_prefix(source).map_err(|err| err.to_string())?)
            } else if into_directory {
                destination.join(file.file_name().ok_or("同步源缺少文件名")?)
            } else {
                destination.to_path_buf()
            };
            if into_directory && !is_within(&normalized_absolute(&target), &normalized_absolute(destination)) {
                return Err(format!("同步目标超出目标目录：{}", target.display()));
            }
            candidates.push((file, target));
        }
    }

    let mut plan = SyncPlan { guards, conflict: spec.conflict, ..SyncPlan::default() };
    let mut targets = HashSet::new();
    let mut target_parents = HashSet::new();
    for (file, mut target) in candidates {
        let mut key = comparable(&normalized_absolute(&target));
        if inputs.contains(&key) {
            return Err(format!("同步目标与本次输入重合：{}", target.display()));
        }
        let bytes = fs::metadata(&file).map_err(|err| format!("无法读取 {}：{err}", file.display()))?.len();
        let planned = targets.contains(&key);
        let occupied = match target.symlink_metadata() {
            Ok(meta) if meta.file_type().is_symlink() || meta.is_dir() => {
                return Err(format!("文件目标被目录或链接占用：{}", target.display()));
            }
            Ok(_) => true,
            Err(err) if err.kind() == NotFound => false,
            Err(err) => return Err(format!("无法检查目标 {}：{err}", target.display())),
        };
        let mut action = SyncAction::Copy;
        let mut note = String::new();
        if planned || occupied {
            match spec.conflict {
                SyncConflict::Skip => {
                    action = SyncAction::Skip;
                    note = if planned { "本次同步中已有同名目标" } else { "目标已存在" }.into();
                }
                SyncConflict::Overwrite if planned => {
                    return Err(format!("多个输入会覆盖同一目标：{}", target.display()));
                }
                SyncConflict::Overwrite => note = "目标已存在，将原子覆盖".into(),
                SyncConflict::Rename => {
                    let stem = target.file_stem().ok_or("同步目标缺少文件名")?.to_string_lossy();
                    let extension = target.extension().map(|value| format!(".{}", value.to_string_lossy())).unwrap_or_default();
                    let available = (2..=9999).find_map(|index| {
                        let renamed = target.with_file_name(format!("{stem} ({index}){extension}"));
                        let renamed_key = comparable(&normalized_absolute(&renamed));
                        (!targets.contains(&renamed_key) && !inputs.contains(&renamed_key)
                            && matches!(renamed.symlink_metadata(), Err(err) if err.kind() == NotFound))
                            .then_some((renamed, renamed_key))
                    }).ok_or("找不到可用的同步目标文件名")?;
                    (target, key) = available;
                    note = "目标重名，已为此项分配新文件名".into();
                }
            }
        }
        if action == SyncAction::Copy {
            let normalized = normalized_absolute(&target);
            if target_parents.contains(&key)
                || normalized.ancestors().skip(1).any(|parent| targets.contains(&comparable(parent)))
            {
                return Err(format!("同步目标的文件和目录重名：{}", target.display()));
            }
            target_parents.extend(normalized.ancestors().skip(1).map(comparable));
            targets.insert(key);
            plan.copy_count += 1;
        } else {
            plan.skip_count += 1;
        }
        plan.total_bytes += bytes;
        plan.items.push(SyncPlanItem { source: file, destination: target, bytes, action, note });
    }
    Ok(plan)
}

/// Chunked copy with a sibling temp file. Cancellation removes the partial temp
/// and never touches an existing destination.
fn copy_file_chunked(
    source: &Path,
    guard: Option<&verify::Source>,
    destination: &Path,
    cancel: &CancelToken,
    conflict: SyncConflict,
    mut on_progress: impl FnMut(u64),
) -> Result<bool, String> {
    let meta = fs::metadata(source).map_err(|e| format!("无法读取源文件：{e}"))?;
    let total = meta.len();
    let parent = destination.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| format!("无法创建目标目录：{e}"))?;
    let temp = parent.join(format!(".blt-sync-{}.part", uuid::Uuid::new_v4().simple()));
    let result = (|| -> Result<bool, String> {
        let mut input = if let Some(guard) = guard {
            guard.open(source)?
        } else {
            File::open(source).map_err(|e| format!("无法打开源文件：{e}"))?
        };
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
        if let Some(guard) = guard {
            guard.verify(&input)?;
            if copied != total {return Err("复制期间文件大小发生变化".into());}
        }
        output.sync_all().map_err(|err| format!("无法刷新目标文件：{err}"))?;
        drop(output);
        if cancel.is_cancelled() {
            return Err("已取消".into());
        }
        if conflict == SyncConflict::Overwrite {
            replace_file(&temp, destination).map_err(|e| format!("发布同步文件失败：{e}"))?;
        } else if let Err(err) = move_no_replace(&temp, destination) {
            if conflict == SyncConflict::Skip && destination.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
                return Ok(false);
            }
            return Err(format!("发布同步文件失败：{err}"));
        }
        Ok(true)
    })();
    if !matches!(result, Ok(true)) {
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
    on_progress: impl FnMut(f64, &str),
    log: impl FnMut(String),
) -> Result<SyncOutcome, String> {
    execute_plan_with_receipts(plan, max_bytes, cancel, on_progress, log, |_| {})
}

pub fn execute_plan_with_receipts(
    plan: &SyncPlan,
    max_bytes: u64,
    cancel: &CancelToken,
    on_progress: impl FnMut(f64, &str),
    log: impl FnMut(String),
    mut copied_source: impl FnMut(&Path),
) -> Result<SyncOutcome, String> {
    execute_tracked(plan,max_bytes,cancel,on_progress,log,|item| {copied_source(&item.source);Ok(())})
}

pub(crate) fn execute_tracked(
    plan: &SyncPlan,
    max_bytes: u64,
    cancel: &CancelToken,
    mut on_progress: impl FnMut(f64, &str),
    mut log: impl FnMut(String),
    mut checkpoint: impl FnMut(&SyncPlanItem)->Result<(),String>,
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
        let copied = copy_file_chunked(&item.source, plan.guards.get(&item.source), &item.destination, cancel, plan.conflict, |done| {
            let fraction = ((base + done) as f64 / total_bytes as f64).clamp(0.0, 1.0) * 0.95;
            on_progress(fraction, "正在复制文件");
        })?;
        copied_bytes += item.bytes;
        if copied {
            checkpoint(item)?;
            outcome.copied += 1;
            outcome.copied_bytes += item.bytes;
        } else {
            outcome.skipped += 1;
            log(format!("跳过：{}（目标在复制时出现）", item.destination.display()));
        }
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
    fn multi_source_plan_resolves_collisions_without_touching_disk() {
        let root = temp("multi-source");
        let a = root.join("a");
        let b = root.join("b");
        let destination = root.join("new-target");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        fs::write(a.join("clip.mp4"), b"first").unwrap();
        fs::write(b.join("clip.mp4"), b"second").unwrap();
        let mut spec = SyncSpec {
            source: a.to_string_lossy().into_owned(),
            additional_sources: vec![a.join("clip.mp4").to_string_lossy().into_owned(), b.to_string_lossy().into_owned()],
            retry_skip_sources: Vec::new(),
            directory_target: true,
            destination: destination.to_string_lossy().into_owned(),
            recursive: true,
            conflict: SyncConflict::Skip,
        };
        let skip = plan_sync(&spec, 2).unwrap();
        assert_eq!((skip.copy_count, skip.skip_count), (1, 1));
        assert!(plan_sync(&spec, 1).is_err());
        assert!(!destination.exists());
        spec.conflict = SyncConflict::Overwrite;
        assert!(plan_sync(&spec, 2).unwrap_err().contains("覆盖同一目标"));
        spec.conflict = SyncConflict::Rename;
        let outcome = sync_once(&spec).unwrap();
        assert_eq!(outcome.copied, 2);
        assert_eq!(fs::read(destination.join("clip.mp4")).unwrap(), b"first");
        assert_eq!(fs::read(destination.join("clip (2).mp4")).unwrap(), b"second");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn directory_target_and_skip_preserve_a_file_created_after_preview() {
        let root = temp("late-target");
        let source = root.join("clip.mp4");
        let destination = root.join("new-target");
        fs::write(&source, b"source").unwrap();
        let spec = SyncSpec {
            source: source.to_string_lossy().into_owned(),
            additional_sources: Vec::new(),
            retry_skip_sources: Vec::new(),
            directory_target: true,
            destination: destination.to_string_lossy().into_owned(),
            recursive: false,
            conflict: SyncConflict::Skip,
        };
        let plan = plan_sync(&spec, 10).unwrap();
        let final_path = destination.join("clip.mp4");
        assert_eq!(plan.items[0].destination, final_path);
        fs::create_dir(&destination).unwrap();
        fs::write(&final_path, b"concurrent").unwrap();
        let result = execute_plan(&plan, plan.bytes_to_copy(), &CancelToken::new(), |_, _| {}, |_| {}).unwrap();
        assert_eq!((result.copied, result.skipped), (0, 1));
        assert_eq!(fs::read(&final_path).unwrap(), b"concurrent");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn retry_excludes_receipts_already_copied_even_in_rename_mode() {
        let root = temp("retry-receipts");
        let source = root.join("source");
        let target = root.join("target");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(source.join("a"), b"first").unwrap();
        fs::write(source.join("b"), b"second").unwrap();
        let mut spec = SyncSpec {
            source: source.to_string_lossy().into_owned(), additional_sources: Vec::new(),
            retry_skip_sources: Vec::new(), directory_target: true,
            destination: target.to_string_lossy().into_owned(), recursive: false, conflict: SyncConflict::Rename,
        };
        let plan = plan_sync(&spec, 10).unwrap();
        fs::write(target.join("b"), b"comparison").unwrap();
        let result = execute_plan_with_receipts(&plan, plan.bytes_to_copy(), &CancelToken::new(), |_, _| {}, |_| {},
            |source| spec.retry_skip_sources.push(source.to_string_lossy().into_owned()));
        assert!(result.is_err());
        assert_eq!(spec.retry_skip_sources.len(), 1);
        assert_eq!(sync_once(&spec).unwrap().copied, 1);
        assert!(!target.join("a (2)").exists());
        assert_eq!(fs::read(target.join("b (2)")).unwrap(), b"second");
        let _ = fs::remove_dir_all(&root);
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
            additional_sources: Vec::new(),
            retry_skip_sources: Vec::new(),
            directory_target: false,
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
            additional_sources: Vec::new(),
            retry_skip_sources: Vec::new(),
            directory_target: false,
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
            additional_sources: Vec::new(),
            retry_skip_sources: Vec::new(),
            directory_target: false,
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
            additional_sources: Vec::new(),
            retry_skip_sources: Vec::new(),
            directory_target: false,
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
            additional_sources: Vec::new(),
            retry_skip_sources: Vec::new(),
            directory_target: false,
            destination: dst.to_string_lossy().into(),
            recursive: false,
            conflict: SyncConflict::Overwrite,
        };
        sync_once(&spec).unwrap();
        assert_eq!(fs::read_to_string(dst.join("clip.txt")).unwrap(), "abc");
        let _ = fs::remove_dir_all(&root);
    }
}
