//! 录播姬 FLV CLI engine support.
//!
//! Upstream BiliLive-Tools' "录播姬引擎" is the renmu123 fork of
//! BililiveRecorder, whose CLI exposes a `downloader` command that takes an
//! already-resolved stream URL and writes FLV. The official BililiveRecorder
//! v2 release does not have this command, so the selected executable is
//! capability-checked before recording starts.

use crate::ffmpeg_recorder::{StreamChoice, RECORD_REFERER, RECORD_USER_AGENT};
use std::fs;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

/// Case-insensitive check of the CLI help text for the fork-only command.
pub fn help_declares_downloader(help: &str) -> bool {
    help.to_ascii_lowercase().contains("downloader")
}

/// True when `binary --help` lists the `downloader` command.
pub fn supports_downloader(binary: &Path) -> Result<bool, String> {
    let mut cmd = Command::new(binary);
    cmd.arg("--help");
    let (_outcome, stdout, stderr) = crate::process::capture(cmd)?;
    Ok(help_declares_downloader(&format!("{stdout}\n{stderr}")))
}

/// Fork CLI argv (without the executable):
/// `downloader -p <url> --disable-log-file true -h <header>... <output.flv>`.
///
/// The wrapper class upstream follows the same order. `q\n` on stdin stops
/// the downloader gracefully, which is what our shared process supervisor
/// writes first before falling back to a hard kill.
pub fn record_args(choice: &StreamChoice, output: &Path) -> Vec<String> {
    vec![
        "downloader".into(),
        "-p".into(),
        choice.url.clone(),
        "--disable-log-file".into(),
        "true".into(),
        "-h".into(),
        format!("User-Agent: {RECORD_USER_AGENT}"),
        "-h".into(),
        format!("Referer: {RECORD_REFERER}"),
        output.to_string_lossy().into_owned(),
    ]
}

/// The fork's downloader writer does not open the path it is given directly:
/// it writes `{stem}_PART000.flv`, then `_PART001…` for further parts. Return
/// the existing part files for an intended final path, sorted by part index.
pub fn part_paths(final_path: &Path) -> Vec<PathBuf> {
    let dir = final_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = final_path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let ext = final_path.extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_else(|| "flv".into());
    let prefix = format!("{stem}_PART");
    let suffix = format!(".{ext}");
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut parts: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                return false;
            };
            let Some(index) = name.strip_prefix(&prefix).and_then(|rest| rest.strip_suffix(&suffix)) else {
                return false;
            };
            // The fork formats the part index with D3 (`_PART000`); being
            // strict avoids adopting unrelated `{stem}_PART1.flv` files.
            index.len() == 3 && index.chars().all(|c| c.is_ascii_digit())
        })
        .collect();
    parts.sort();
    parts
}

fn suffixed(path: &Path, index: u32) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "output".into());
    let ext = path.extension().map(|e| e.to_string_lossy().into_owned());
    match ext {
        Some(ext) if !ext.is_empty() => parent.join(format!("{stem} ({index}).{ext}")),
        _ => parent.join(format!("{stem} ({index})")),
    }
}

/// Collision-safe intended path for a Bililive FLV recording. Both the final
/// file and leftover `_PARTnnn` files reserve a name: the fork truncates
/// `_PART000.flv` with FileMode.Create, so reusing a stem would destroy a
/// previous crashed session's data.
pub fn unique_output_path(candidate: &Path) -> PathBuf {
    if !candidate.exists() && part_paths(candidate).is_empty() {
        return candidate.to_path_buf();
    }
    for index in 2..=9999u32 {
        let next = suffixed(candidate, index);
        if !next.exists() && part_paths(&next).is_empty() {
            return next;
        }
    }
    candidate.to_path_buf()
}

fn rename_with_retry(from: &Path, to: &Path) -> Result<(), String> {
    let mut last = String::new();
    for attempt in 0..20 {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last = err.to_string();
                if attempt < 19 {
                    thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
    Err(format!("重命名 {} -> {} 失败：{last}", from.display(), to.display()))
}

/// Rename the fork's `_PARTnnn` files to final paths. The first part becomes
/// `final_path`; additional parts (when the fork split the stream) are kept
/// under `stem (2).flv`, `stem (3).flv`, … so no data is dropped. Returns the
/// final paths in part order; empty when there were no part files.
pub fn finalize_parts(final_path: &Path) -> Result<Vec<PathBuf>, String> {
    let parts = part_paths(final_path);
    let mut targets = Vec::with_capacity(parts.len());
    for (position, part) in parts.iter().enumerate() {
        let target = if position == 0 && !final_path.exists() {
            final_path.to_path_buf()
        } else {
            let mut chosen = None;
            for index in 2..=9999u32 {
                let candidate = suffixed(final_path, index);
                if !candidate.exists() {
                    chosen = Some(candidate);
                    break;
                }
            }
            chosen.ok_or_else(|| "没有可用的分段输出文件名".to_string())?
        };
        rename_with_retry(part, &target)?;
        targets.push(target);
    }
    Ok(targets)
}

/// Result of a bounded crash-recovery scan.
#[derive(Debug, Default, Clone)]
pub struct RecoveryReport {
    /// Final paths produced from leftover `_PARTnnn` files.
    pub finalized: Vec<PathBuf>,
    pub failures: Vec<String>,
    /// True when the scan hit its entry/depth limit.
    pub truncated: bool,
}

fn intended_final_path(part: &Path) -> Option<PathBuf> {
    let name = part.file_name()?.to_str()?;
    let full_stem = name.strip_suffix(".flv")?;
    let index = full_stem.rfind("_PART")?;
    let digits = &full_stem[index + 5..];
    if digits.len() != 3 || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let base = &full_stem[..index];
    if base.is_empty() {
        return None;
    }
    Some(part.parent().unwrap_or_else(|| Path::new(".")).join(format!("{base}.flv")))
}

/// Rename leftover fork part files found under `root` to their intended final
/// names. Used at Bililive FLV engine start so a crashed session's files do
/// not stay hidden behind `_PARTnnn`. The walk is bounded (50k entries, depth
/// 8) to keep startup cheap on large recording libraries.
pub fn recover_leftover_parts(root: &Path) -> RecoveryReport {
    let mut report = RecoveryReport::default();
    if !root.is_dir() {
        return report;
    }
    let mut pending = vec![(root.to_path_buf(), 0u32)];
    let mut groups: BTreeMap<PathBuf, u32> = BTreeMap::new();
    let mut seen = 0usize;
    while let Some((dir, depth)) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            seen += 1;
            if seen > 50_000 {
                report.truncated = true;
                break;
            }
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else { continue };
            if file_type.is_dir() {
                if depth < 8 {
                    pending.push((path, depth + 1));
                }
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            if let Some(intended) = intended_final_path(&path) {
                *groups.entry(intended).or_insert(0) += 1;
            }
        }
        if report.truncated {
            break;
        }
    }
    for (intended, _) in groups {
        match finalize_parts(&intended) {
            Ok(targets) => report.finalized.extend(targets),
            Err(err) => report.failures.push(err),
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice() -> StreamChoice {
        StreamChoice {
            url: "https://a.example/live/avc.flv?k=1".into(),
            protocol: "http_stream".into(),
            format: "flv".into(),
            codec: "avc".into(),
            qn: 10000,
        }
    }

    #[test]
    fn downloader_args_match_the_fork_contract() {
        let args = record_args(&choice(), Path::new("C:/rec/主播/标题.flv"));
        assert_eq!(&args[..3], ["downloader", "-p", "https://a.example/live/avc.flv?k=1"]);
        assert!(args.windows(2).any(|w| w[0] == "--disable-log-file" && w[1] == "true"));
        assert!(args.windows(2).any(|w| w[0] == "-h" && w[1].starts_with("User-Agent: Mozilla/")));
        assert!(args.windows(2).any(|w| w[0] == "-h" && w[1] == "Referer: https://live.bilibili.com/"));
        assert_eq!(args.last().unwrap(), "C:/rec/主播/标题.flv");
        // The wrapper from upstream ends with the output path and has no `-o`.
        assert!(!args.iter().any(|arg| arg == "-o"));
    }

    #[test]
    fn only_a_help_listing_with_downloader_is_accepted() {
        assert!(help_declares_downloader("Commands:\n  r, run <path>\n  downloader <url> <output>"));
        assert!(help_declares_downloader("DOWNLOADER"));
        assert!(!help_declares_downloader("Commands:\n  r, run <path>\n  p, portable <output-path>"));
    }

    #[test]
    fn part_files_are_discovered_renamed_and_extra_parts_are_preserved() {
        let dir = std::env::temp_dir().join(format!("blt-bililive-flv-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let intended = dir.join("主播 20261228.flv");
        fs::write(dir.join("主播 20261228_PART000.flv"), b"first").unwrap();
        fs::write(dir.join("主播 20261228_PART001.flv"), b"second").unwrap();
        // Unrelated lookalike names must not be treated as parts.
        fs::write(dir.join("主播 20261228_PART000.backup.flv"), b"x").unwrap();
        fs::write(dir.join("主播 20261228_PARTabc.flv"), b"x").unwrap();
        assert_eq!(part_paths(&intended).len(), 2);
        // A leftover part reserves the stem, so a new attempt picks a new name.
        let fresh = unique_output_path(&intended);
        assert_eq!(fresh.file_name().unwrap(), "主播 20261228 (2).flv");
        let targets = finalize_parts(&intended).unwrap();
        assert_eq!(targets, vec![intended.clone(), dir.join("主播 20261228 (2).flv")]);
        assert_eq!(fs::read(&targets[0]).unwrap(), b"first");
        assert_eq!(fs::read(&targets[1]).unwrap(), b"second");
        assert!(part_paths(&intended).is_empty());
        assert!(fs::read(dir.join("主播 20261228_PART000.backup.flv")).is_ok());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn crash_recovery_finds_nested_parts_and_keeps_unrelated_files() {
        let dir = std::env::temp_dir().join(format!("blt-bililive-flv-recover-{}", uuid::Uuid::new_v4()));
        let nested = dir.join("主播").join("2026");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("直播_PART000.flv"), b"part0").unwrap();
        fs::write(nested.join("直播_PART001.flv"), b"part1").unwrap();
        fs::write(nested.join("说明.flv"), b"main").unwrap();
        fs::write(nested.join("直播_PART000.backup.flv"), b"backup").unwrap();
        let report = recover_leftover_parts(&dir);
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(report.finalized.len(), 2);
        assert_eq!(fs::read(nested.join("直播.flv")).unwrap(), b"part0");
        assert_eq!(fs::read(nested.join("直播 (2).flv")).unwrap(), b"part1");
        assert_eq!(fs::read(nested.join("说明.flv")).unwrap(), b"main");
        assert!(nested.join("直播_PART000.backup.flv").is_file());
        assert!(part_paths(&nested.join("直播.flv")).is_empty());
        fs::remove_dir_all(&dir).ok();
    }
}
