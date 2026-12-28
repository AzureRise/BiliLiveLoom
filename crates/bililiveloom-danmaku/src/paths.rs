// BiliLiveLoom danmaku engine — independent implementation.
// This file is part of BiliLiveLoom and is licensed GPL-3.0-or-later.

//! Lexical path comparison for duplicate detection and recovery safety.
//!
//! This is deliberately **not** a filesystem identity check: symlinks and
//! hard links are not resolved. It makes relative/absolute, `.`/`..` and
//! (on Windows) case aliases compare equal without touching the filesystem.
//! Non-UTF-8 components are compared through a lossy string; that can only
//! produce a conservative false positive (fail closed), never a silent
//! overwrite.

use std::path::{Component, Path, PathBuf};

/// Normalized comparison key for a path. Relative paths are anchored at the
/// current directory; `.` components are removed and `..` pops a preceding
/// normal component (never a prefix/root). Windows keys are case-folded.
pub(crate) fn comparison_key(path: &Path) -> String {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => path.to_path_buf(),
        }
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(normalized.components().next_back(), Some(Component::Normal(_))) {
                    normalized.pop();
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    let mut key = normalized.to_string_lossy().into_owned();
    if cfg!(windows) {
        key = key.to_lowercase();
    }
    key
}

/// `true` when two paths are lexically the same target for duplicate/collision
/// purposes. See [`comparison_key`] for the limitations.
pub(crate) fn paths_alias(left: &Path, right: &Path) -> bool {
    comparison_key(left) == comparison_key(right)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dot_and_parent_components_normalize() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("a.mp4");
        let alias = dir.path().join("sub").join("..").join("a.mp4");
        // `sub` need not exist for lexical normalization.
        assert!(paths_alias(&base, &alias));
        assert!(paths_alias(&base, &dir.path().join(".").join("a.mp4")));
        assert!(!paths_alias(&base, &dir.path().join("b.mp4")));
    }

    #[cfg(windows)]
    #[test]
    fn windows_case_aliases_are_equal_for_comparison() {
        assert!(paths_alias(
            Path::new("C:/Recordings/Part.MP4"),
            Path::new("c:/recordings/part.mp4")
        ));
    }
}
