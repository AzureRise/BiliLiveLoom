//! Space checks use caller-available bytes, including disk quota restrictions.
//! No active recording is stopped by this policy.
use super::{Inner, lock};
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

const GIB: u64 = 1 << 30;

#[cfg(test)]
#[test]
fn threshold_checks_bytes_without_rounding_or_overflow() {
    assert!(space_error(0, Err(io::ErrorKind::NotFound.into())).is_none());
    assert!(space_error(1, Err(io::ErrorKind::PermissionDenied.into())).is_some());
    assert!(space_error(1, Ok(GIB - 1)).is_some());
    assert!(space_error(1, Ok(GIB)).is_none());
    assert!(space_error(u32::MAX, Ok(u64::MAX)).is_none());
    #[cfg(any(windows, unix))]
    assert!(recording_available_bytes(&std::env::temp_dir().join("not-created").join("records")).is_ok());
}

/// Resolve not-yet-created output folders without falling back from an
/// inaccessible volume to an unrelated parent on a different filesystem.
pub fn recording_available_bytes(path: &Path) -> io::Result<u64> {
    let absolute = std::path::absolute(path)?;
    for directory in absolute.ancestors() {
        match directory.metadata() {
            Ok(meta) if meta.is_dir() => return available_bytes(directory),
            Ok(_) => return Err(io::ErrorKind::NotADirectory.into()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::ErrorKind::NotFound.into())
}

#[cfg(windows)]
fn available_bytes(directory: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let mut wide: Vec<_> = directory.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // A UNC share root requires a trailing backslash.
    if wide.last() != Some(&(b'\\' as u16)) {
        wide.push(b'\\' as u16);
    }
    wide.push(0);
    let mut available = 0;
    // SAFETY: wide is NUL-terminated and available is valid for the write.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(available)
}

#[cfg(unix)]
fn available_bytes(directory: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(directory.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: CString provides the terminated path, and statvfs initializes the
    // entire output on success. No field is read on failure.
    if unsafe { libc::statvfs(name.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let stat = unsafe { stat.assume_init() };
    Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

#[cfg(not(any(windows, unix)))]
fn available_bytes(_: &Path) -> io::Result<u64> {
    Err(io::ErrorKind::Unsupported.into())
}

fn space_error(threshold: u32, available: io::Result<u64>) -> Option<String> {
    match available {
        _ if threshold == 0 => None,
        Ok(bytes) if bytes >= u64::from(threshold) * GIB => None,
        Ok(bytes) => Some(format!(
            "录制磁盘空间不足，剩余 {:.2} GiB，低于 {threshold} GiB 阈值。暂缓新开录，正在录制的房间不受影响。",
            bytes as f64 / GIB as f64
        )),
        Err(err) => Some(format!(
            "无法检查录制磁盘空间，暂缓新开录。请检查录制目录是否可用（{err}）。"
        )),
    }
}

impl Inner {
    pub(super) fn check_recording_space(&self, directory: &Path, threshold: u32) -> Result<(), String> {
        if threshold == 0 {
            return Ok(());
        }
        let directory = std::path::absolute(directory).unwrap_or_else(|_| directory.to_owned());
        let available = recording_available_bytes(&directory);
        let Some(message) = space_error(threshold, available) else {
            lock(&self.recording_space_warnings).remove(&directory);
            return Ok(());
        };
        let message = format!("{message} 目录 {}", directory.display());
        // A single episode produces one inbox entry even when many rooms
        // attempt to start together. A successful probe rearms the warning.
        let previous = lock(&self.recording_space_warnings).insert(directory, threshold);
        if previous != Some(threshold) {
            self.push_notification("录制磁盘空间提醒", &message, "warning");
            self.bump();
        }
        Err(message)
    }

    pub(super) fn monitor_recording_space(&self) {
        let (threshold, root) = {
            let settings = lock(&self.settings);
            (
                settings.recording_space_threshold_gib,
                PathBuf::from(&settings.records_dir),
            )
        };
        if threshold == 0 {
            lock(&self.recording_space_warnings).clear();
            return;
        }
        // Copy paths under the recorder lock. Network share or disk probes
        // may block and must never hold the recorder lock.
        let mut roots = HashSet::from([root]);
        roots.extend(
            lock(&self.ffmpeg_active)
                .values()
                .map(|active| active.records_root.clone()),
        );
        for directory in roots {
            let _ = self.check_recording_space(&directory, threshold);
        }
    }
}
