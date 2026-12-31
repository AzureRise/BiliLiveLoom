//! Filesystem helpers: atomic publication, collision handling and shell actions.

use serde::de::DeserializeOwned;
use serde::Serialize;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub fn ensure_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)
}

/// A short-lived reader without FILE_SHARE_DELETE can make MoveFileExW
/// return access denied even though writing the sibling temp succeeded.
/// Retry only the atomic move, with the same flags and the same source.
/// Persistent access errors are returned without deleting the destination.
#[cfg(windows)]
fn move_windows(from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    let wide = |p: &Path| -> Vec<u16> {
        p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
    };
    let src = wide(from);
    let dst = wide(to);
    let mut flags = MOVEFILE_WRITE_THROUGH;
    if replace {
        flags |= MOVEFILE_REPLACE_EXISTING;
    }
    let deadline = Instant::now() + Duration::from_millis(150);
    let mut delays = [8, 16, 32, 64].into_iter();
    loop {
        if unsafe { MoveFileExW(src.as_ptr(), dst.as_ptr(), flags) } != 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if !matches!(
            err.raw_os_error().map(|code| code as u32),
            Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
        ) {
            return Err(err);
        }
        let Some(delay) = delays.next() else { return Err(err) };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(err);
        }
        std::thread::sleep(Duration::from_millis(delay).min(remaining));
    }
}

/// Move `from` onto `to`, replacing an existing destination on Windows without
/// deleting the old file first. `MoveFileExW(..., REPLACE_EXISTING | WRITE_THROUGH)`
/// keeps the old file intact when the move cannot be performed.
pub fn replace_file(from: &Path, to: &Path) -> io::Result<()> {
    if !from.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("待发布的文件不存在：{}", from.display()),
        ));
    }
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(windows)]
    {
        move_windows(from, to, true)
    }
    #[cfg(not(windows))]
    {
        fs::rename(from, to)
    }
}

/// Move `from` to `to` only when `to` does not exist yet. Unlike
/// [`replace_file`], an existing destination is never replaced: the call fails
/// with [`io::ErrorKind::AlreadyExists`] and leaves both files untouched.
/// Secondary task outputs use this so a name chosen just before publication
/// cannot clobber a file that appeared in the meantime.
pub fn move_file_new(from: &Path, to: &Path) -> io::Result<()> {
    if !from.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("待发布的文件不存在：{}", from.display()),
        ));
    }
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    #[cfg(windows)]
    {
        move_windows(from, to, false)
    }
    #[cfg(not(windows))]
    {
        // A hard link is created atomically and fails when `to` exists; remove
        // the source afterwards to complete the move.
        fs::hard_link(from, to)?;
        fs::remove_file(from)
    }
}

/// Write a file by creating a sibling temp file and atomically replacing the target.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let temp = parent.join(format!(".{name}.tmp-{}", uuid::Uuid::new_v4().simple()));
    let result = (|| {
        use std::io::Write;
        let mut file = fs::File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all().ok();
        drop(file);
        replace_file(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

pub fn write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> io::Result<()> {
    let text = serde_json::to_vec_pretty(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    write_atomic(path, &text)
}

/// Candidate `<stem>.<ext>.corrupt-<timestamp>[-<n>]` backup path. The name is
/// informative only: callers reserve it with `create_new` so an existing
/// backup is never overwritten.
fn corrupt_backup_candidate(path: &Path, stamp: &str, n: u32) -> PathBuf {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!("{e}."))
        .unwrap_or_default();
    let suffix = if n == 0 {
        format!("{ext}corrupt-{stamp}")
    } else {
        format!("{ext}corrupt-{stamp}-{n}")
    };
    path.with_extension(suffix)
}

/// Keep a timestamped copy of a file that could not be parsed beside the
/// original, so user data is never silently destroyed. Returns the backup path
/// when the copy succeeded. The original file is left untouched.
///
/// The backup name is unique even when several corrupt files are preserved in
/// the same second (or an older backup from a previous run already exists):
/// the destination is reserved with `create_new` and a numeric suffix is added
/// on collision, so an older diagnostic copy is never overwritten.
pub fn backup_corrupt_file(path: &Path) -> Option<PathBuf> {
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
    for n in 0..10_000u32 {
        let backup = corrupt_backup_candidate(path, &stamp, n);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&backup)
        {
            Ok(mut target) => {
                let copied = fs::File::open(path)
                    .and_then(|mut source| io::copy(&mut source, &mut target))
                    .is_ok();
                if copied {
                    return Some(backup);
                }
                // The copy failed after reserving the name: remove the empty
                // placeholder so it cannot look like a real backup.
                let _ = fs::remove_file(&backup);
                return None;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

/// Preserve a file that exists but cannot be read (an I/O error, not a parse
/// error) before a later save can replace it. A readable-but-corrupt file is
/// copied by [`backup_corrupt_file`]; an unreadable one cannot be copied, so
/// the original is moved aside instead (still preserved byte-for-byte, and the
/// original path becomes free for the next save). Returns the preserved path
/// when either operation succeeded. The original is never deleted.
pub fn preserve_unreadable_file(path: &Path) -> Option<PathBuf> {
    if let Some(backup) = backup_corrupt_file(path) {
        return Some(backup);
    }
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
    for n in 0..10_000u32 {
        let candidate = corrupt_backup_candidate(path, &stamp, n);
        if candidate.exists() {
            continue;
        }
        // `rename` fails instead of replacing an existing destination on
        // Windows; the `exists` check above only narrows the race.
        match fs::rename(path, &candidate) {
            Ok(()) => return Some(candidate),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

/// Load JSON. Missing or corrupt files yield `default`; a corrupt file is kept
/// beside the original with a timestamp so user data is never silently destroyed.
pub fn read_json_or_default<T: DeserializeOwned + Default>(path: &Path) -> T {
    let Ok(text) = fs::read_to_string(path) else {
        return T::default();
    };
    match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(_) => {
            let _ = backup_corrupt_file(path);
            T::default()
        }
    }
}

/// Return `path` if it does not exist, otherwise `name (2).ext`, `name (3).ext`, ...
pub fn unique_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "output".into());
    let ext = path.extension().map(|e| e.to_string_lossy().into_owned());
    for n in 2..=9999 {
        let name = match &ext {
            Some(ext) if !ext.is_empty() => format!("{stem} ({n}).{ext}"),
            _ => format!("{stem} ({n})"),
        };
        let candidate = parent.join(name);
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{stem} (copy).{}", ext.unwrap_or_else(|| "bin".into())))
}

/// Whether both a video candidate and its same-base danmaku XML path are free.
fn video_path_pair_free(path: &Path) -> bool {
    !path.exists() && !path.with_extension("xml").exists()
}

/// Like [`unique_path`] but for video outputs: a candidate is reserved only
/// when both the video file and its same-base `.xml` sidecar path are free
/// (R7: video and XML names are reserved together). Never overwrites an
/// existing XML.
pub fn unique_video_path(path: &Path) -> PathBuf {
    if video_path_pair_free(path) {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".into());
    let ext = path.extension().map(|e| e.to_string_lossy().into_owned());
    for n in 2..=9999 {
        let name = match &ext {
            Some(ext) if !ext.is_empty() => format!("{stem} ({n}).{ext}"),
            _ => format!("{stem} ({n})"),
        };
        let candidate = parent.join(name);
        if video_path_pair_free(&candidate) {
            return candidate;
        }
    }
    parent.join(format!("{stem} (copy).{}", ext.unwrap_or_else(|| "bin".into())))
}

/// Sibling task-specific temp path preserving the final extension so FFmpeg can
/// infer its muxer from the file name. Hidden dot prefix avoids visual clutter.
pub fn task_temp_for(final_path: &Path, task_id: &str) -> PathBuf {
    let parent = final_path.parent().unwrap_or_else(|| Path::new("."));
    let name = final_path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "output".into());
    let short: String = task_id.chars().filter(|c| c.is_ascii_alphanumeric()).take(8).collect();
    parent.join(format!(".blt-{short}-{name}"))
}

pub fn check_source(path: &Path, label: &str) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err(format!("{label}未设置"));
    }
    if !path.is_file() {
        return Err(format!("{label}不存在或不是文件：{}", path.display()));
    }
    Ok(())
}

/// Check that a task may publish to `destination`. `overwrite=false` refuses an
/// existing file; `overwrite=true` allows replacement only after a new output
/// has succeeded and passed validation.
pub fn check_destination(destination: &Path, overwrite: bool) -> Result<(), String> {
    if destination.as_os_str().is_empty() {
        return Err("输出路径为空".into());
    }
    if destination.is_dir() {
        return Err(format!("输出路径是一个目录：{}", destination.display()));
    }
    if destination.exists() && !overwrite {
        return Err(format!(
            "输出文件已存在：{}。请改用不冲突的名称，或显式勾选“覆盖已有输出”。",
            destination.display()
        ));
    }
    Ok(())
}

pub fn verify_output(path: &Path) -> Result<u64, String> {
    let meta = fs::metadata(path).map_err(|e| format!("未找到任务输出 {}：{e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("任务输出不是文件：{}", path.display()));
    }
    if meta.len() == 0 {
        return Err(format!("任务输出为空文件：{}", path.display()));
    }
    Ok(meta.len())
}

pub fn into_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn comparable_absolute(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if let (Some(parent), Some(name)) = (abs.parent(), abs.file_name()) {
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            return canon_parent.join(name);
        }
    }
    abs
}

fn same_path(a: &Path, b: &Path) -> bool {
    let a = comparable_absolute(a).to_string_lossy().replace('/', "\\").to_lowercase();
    let b = comparable_absolute(b).to_string_lossy().replace('/', "\\").to_lowercase();
    a == b
}

/// Refuse an output path that refers to one of the task's inputs. Without this,
/// `overwrite=true` on a long transcode would complete and then atomically
/// replace the original source file with the derived output.
pub fn check_output_not_input(output: &Path, inputs: &[&Path]) -> Result<(), String> {
    if output.as_os_str().is_empty() {
        return Ok(());
    }
    for input in inputs {
        if input.as_os_str().is_empty() {
            continue;
        }
        if same_path(output, input) {
            return Err(format!(
                "输出路径不能与输入文件相同：{}。请另选输出位置，避免覆盖原始素材。",
                input.display()
            ));
        }
    }
    Ok(())
}

/// Open a directory or select a file in Windows Explorer. Other platforms fall
/// back to their usual file manager if available.
pub fn reveal_path(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("路径不存在：{}", path.display()));
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = std::process::Command::new("explorer.exe");
        if path.is_file() {
            cmd.arg(format!("/select,{}", path.display()));
        } else {
            cmd.arg(path);
        }
        cmd.creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("无法打开资源管理器：{e}"))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let target = if path.is_file() { path.parent().unwrap_or(path) } else { path };
        std::process::Command::new("xdg-open")
            .arg(target)
            .spawn()
            .map_err(|e| format!("无法打开文件管理器：{e}"))?;
        Ok(())
    }
}

pub fn open_external(url: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn()
            .map_err(|e| format!("无法打开链接：{e}"))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map_err(|e| format!("无法打开链接：{e}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_replaces_existing_and_leaves_no_temp() {
        let dir = std::env::temp_dir().join(format!("blt-fs-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("state.json");
        write_atomic(&target, b"old").unwrap();
        write_atomic(&target, b"new").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn atomic_replace_survives_a_short_windows_reader_lock_and_reports_a_persistent_one() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

        let dir = std::env::temp_dir().join(format!("blt-sharing-{}", uuid::Uuid::new_v4()));
        let target = dir.join("store.json");
        write_atomic(&target, b"original").unwrap();
        let reader = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&target)
            .unwrap();

        let err = write_atomic(&target, b"blocked").unwrap_err();
        assert!(matches!(err.raw_os_error(), Some(5 | 32 | 33)), "{err}");
        assert_eq!(fs::read(&target).unwrap(), b"original");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            drop(reader);
        });
        let result = write_atomic(&target, b"published");
        release.join().unwrap();
        result.unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"published");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unique_path_never_clobbers() {
        let dir = std::env::temp_dir().join(format!("blt-unique-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let a = dir.join("clip.mp4");
        fs::write(&a, b"a").unwrap();
        let b = unique_path(&a);
        assert_eq!(b.file_name().unwrap().to_string_lossy(), "clip (2).mp4");
        fs::write(&b, b"b").unwrap();
        assert_eq!(unique_path(&a).file_name().unwrap().to_string_lossy(), "clip (3).mp4");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn destination_guard_requires_explicit_overwrite() {
        let dir = std::env::temp_dir().join(format!("blt-dst-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("existing.txt");
        fs::write(&f, b"keep").unwrap();
        assert!(check_destination(&f, false).is_err());
        assert!(check_destination(&f, true).is_ok());
        assert_eq!(fs::read_to_string(&f).unwrap(), "keep");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_equal_to_input_is_rejected_even_with_overwrite() {
        let dir = std::env::temp_dir().join(format!("blt-same-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("source.mp4");
        fs::write(&file, b"keep me").unwrap();
        assert!(check_output_not_input(&file, &[&file]).is_err());
        assert!(check_output_not_input(&dir.join("other.mp4"), &[&file]).is_ok());
        assert_eq!(fs::read(&file).unwrap(), b"keep me");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_json_is_preserved_for_recovery() {
        let dir = std::env::temp_dir().join(format!("blt-json-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("settings.json");
        fs::write(&f, b"{broken").unwrap();
        let value: crate::models::Settings = read_json_or_default(&f);
        assert_eq!(value.max_concurrent, -1);
        assert!(fs::read_dir(&dir).unwrap().filter_map(Result::ok).count() >= 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_backups_get_unique_names_and_never_overwrite_earlier_copies() {
        let dir = std::env::temp_dir().join(format!("blt-backup-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("webhook-ledger.json");
        fs::write(&file, b"first").unwrap();
        let first = backup_corrupt_file(&file).expect("first backup");
        fs::write(&file, b"second").unwrap();
        let second = backup_corrupt_file(&file).expect("second backup");
        let third = backup_corrupt_file(&file).expect("third backup");
        assert_ne!(first, second);
        assert_ne!(second, third);
        assert_ne!(first, third);
        assert_eq!(fs::read(&first).unwrap(), b"first", "an older backup is never clobbered");
        assert_eq!(fs::read(&second).unwrap(), b"second");
        assert_eq!(fs::read(&third).unwrap(), b"second");
        assert_eq!(fs::read(&file).unwrap(), b"second", "the original stays in place");
        let names: Vec<String> = [&first, &second, &third]
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        for name in &names {
            assert!(name.starts_with("webhook-ledger.json.corrupt-"), "{name}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn move_file_new_never_replaces_an_existing_destination() {
        let dir = std::env::temp_dir().join(format!("blt-move-new-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let first = dir.join("first.flv");
        let fresh = dir.join("fresh.flv");
        fs::write(&first, b"first").unwrap();
        move_file_new(&first, &fresh).unwrap();
        assert_eq!(fs::read(&fresh).unwrap(), b"first");
        assert!(!first.exists(), "the source is moved, not copied");

        let second = dir.join("second.flv");
        fs::write(&second, b"second").unwrap();
        let err = move_file_new(&second, &fresh).expect_err("an existing target must not be replaced");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert_eq!(fs::read(&fresh).unwrap(), b"first", "the existing target is untouched");
        assert_eq!(fs::read(&second).unwrap(), b"second", "the source stays when the move is refused");
        let _ = fs::remove_dir_all(&dir);
    }
}
