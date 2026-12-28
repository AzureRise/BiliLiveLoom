// BiliLiveLoom danmaku engine — independent implementation.
//
// Crash-recovery rules follow docs/phase0-danmaku-binding.md §4.7: publish a
// temp XML only after complete top-level rows have been kept, a closing root has
// been appended, the bytes are flushed/synced, and a no-clobber promotion has
// succeeded. This file is part of BiliLiveLoom and is licensed
// GPL-3.0-or-later.

//! Recovery helpers for leftover `<binding>.xml.tmp` segment XML files.
//!
//! The streaming coordinator never publishes a partial document: it writes
//! rows to a temp file and hard-links it to the final name only after
//! `</i>\n` is written and `sync_all` succeeded. A process crash can still leave
//! a temp file containing a complete header and some rows (possibly with a torn
//! last row). These helpers:
//!
//! * [`salvage_temp_xml_bytes`] keeps the complete header and top-level rows up
//!   to the first incomplete/invalid line, appends `</i>\n` when the closing
//!   root is missing, and returns a complete closed XML document. It never
//!   invents rows and never produces a document without a header/root.
//! * [`recover_temp_xml`] applies that to a temp file and promotes the closed
//!   document to the final path with a no-clobber hard link. If the final path
//!   already exists it is adopted only when it is itself a complete closed
//!   document; otherwise nothing is overwritten. A temp that has no usable
//!   header is moved to a `.quarantine` name, never a normal `.xml` name.
//!
//! **No-orphan responsibility.** This helper does not know whether the video
//! part is accepted/non-empty. The caller must follow §4.7 and only promote a
//! salvaged temp when the supervisor confirmed that the corresponding video is
//! an accepted non-empty `Closed` video; a missing/empty video must delete or
//! quarantine the temp instead. The helper only guarantees that any file it
//! promotes is a closed, parseable XML document and that it never overwrites an
//! existing final path.
//!
//! No wall clock is read here. Temp file names are used for quarantine naming;
//! ordering is deterministic.

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Error returned by a recovery operation.
#[derive(Debug)]
pub enum RecoveryError {
    /// The temp XML has no complete declaration/root header and cannot be
    /// salvaged; the file-level helper therefore quarantines it.
    Unsalvageable {
        /// Short static reason for diagnostics.
        reason: &'static str,
    },
    /// File-system I/O failed. `context` names the operation.
    Io {
        /// What failed (never includes file contents).
        context: &'static str,
        /// Underlying error.
        source: io::Error,
    },
}

impl fmt::Display for RecoveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsalvageable { reason } => {
                write!(f, "temp XML cannot be salvaged: {reason}")
            }
            Self::Io { context, source } => write!(f, "{context}: {source}"),
        }
    }
}

impl std::error::Error for RecoveryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Unsalvageable { .. } => None,
        }
    }
}

fn io_error(context: &'static str, source: io::Error) -> RecoveryError {
    RecoveryError::Io { context, source }
}

/// Result of salvaging a temp XML byte buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SalvagedXml {
    /// A complete, closed XML document (UTF-8).
    pub xml: String,
    /// Number of complete top-level row elements kept.
    pub rows: u64,
    /// Bytes of the original input that were not kept (torn row/trailing
    /// garbage/invalid UTF-8 tail/trailing whitespace after a closing root).
    pub dropped_bytes: usize,
    /// `true` when the input already contained the closing `</i>` root.
    pub had_closing_root: bool,
    /// `true` when the input was already a complete closed document: header and
    /// rows were valid, a closing root was present, and no non-whitespace bytes
    /// followed it. This is what [`recover_temp_xml`] requires to adopt an
    /// existing final file.
    pub complete: bool,
}

fn line_content(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

fn is_xml_declaration(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with("<?xml") && trimmed.ends_with("?>")
}

fn is_root_start(line: &str) -> bool {
    let trimmed = line.trim();
    (trimmed.starts_with("<i ") || trimmed.starts_with("<i>")) && trimmed.ends_with('>')
}

fn is_complete_row(line: &str) -> bool {
    let trimmed = line.trim();
    (trimmed.starts_with("<d ") && trimmed.ends_with("</d>"))
        || (trimmed.starts_with("<sc ") && trimmed.ends_with("</sc>"))
        || ((trimmed.starts_with("<gift ")
            || trimmed.starts_with("<guard ")
            || trimmed.starts_with("<roomchange "))
            && trimmed.ends_with("/>"))
}

/// Split into physical lines, retaining the newline in each slice. The last
/// slice may have no newline.
fn lines_with_newlines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        match rest.find('\n') {
            Some(index) => {
                lines.push(&rest[..=index]);
                rest = &rest[index + 1..];
            }
            None => {
                lines.push(rest);
                rest = "";
            }
        }
    }
    lines
}

/// Salvage a complete XML prefix from a (possibly torn) temp XML buffer.
///
/// The writer's format is line oriented: XML declaration, one-line root start,
/// one physical line per complete row and a closing `</i>` line. All row text
/// and attributes have newlines escaped, so a safe truncation point is always
/// a line boundary. The parser is deliberately strict about element shape;
/// writers other than this crate's segment writer are not a supported input.
///
/// The returned document always has a closing root. A buffer without a complete
/// XML declaration/root start is rejected as [`RecoveryError::Unsalvageable`];
/// the file helper quarantines such a temp.
pub fn salvage_temp_xml_bytes(bytes: &[u8]) -> Result<SalvagedXml, RecoveryError> {
    // A crash can tear a multi-byte UTF-8 character at the tail. Keep the
    // longest valid prefix; the invalid tail is dropped and counted.
    let (text, invalid_tail_bytes) = match std::str::from_utf8(bytes) {
        Ok(text) => (text, 0usize),
        Err(error) => {
            let valid = error.valid_up_to();
            if valid == 0 {
                return Err(RecoveryError::Unsalvageable {
                    reason: "file is not valid UTF-8 at all",
                });
            }
            let text = std::str::from_utf8(&bytes[..valid]).map_err(|_| {
                RecoveryError::Unsalvageable {
                    reason: "file has no valid UTF-8 prefix",
                }
            })?;
            (text, bytes.len() - valid)
        }
    };
    if text.trim().is_empty() {
        return Err(RecoveryError::Unsalvageable {
            reason: "file is empty",
        });
    }

    let lines = lines_with_newlines(text);
    if lines.len() < 2 {
        return Err(RecoveryError::Unsalvageable {
            reason: "file has no complete XML declaration/root",
        });
    }
    if !is_xml_declaration(line_content(lines[0])) || !is_root_start(line_content(lines[1])) {
        return Err(RecoveryError::Unsalvageable {
            reason: "file has no complete XML declaration/root",
        });
    }

    let mut xml = String::with_capacity(text.len() + 16);
    // Keep the original header lines; add the trailing newline if a torn write
    // left a syntactically complete declaration/root without it.
    let mut kept_input_bytes = 0usize;
    for line in &lines[..2] {
        let content = line_content(line);
        xml.push_str(content);
        xml.push('\n');
        kept_input_bytes += line.len();
    }

    let mut rows = 0u64;
    let mut had_closing_root = false;
    let mut invalid_seen = false;
    let mut trailing_non_whitespace = false;

    let mut index = 2usize;
    while index < lines.len() {
        let line = lines[index];
        let content = line_content(line);
        let trimmed = content.trim();
        if trimmed.eq("</i>") {
            had_closing_root = true;
            xml.push_str("</i>\n");
            kept_input_bytes += line.len();
            // Everything after the closing root is ignored; only whitespace is
            // acceptable for the file to count as already complete.
            if lines[index + 1..]
                .iter()
                .any(|trailing| !line_content(trailing).trim().is_empty())
            {
                trailing_non_whitespace = true;
            }
            break;
        }
        if trimmed.is_empty() {
            // The writer does not emit blank lines between rows, but blank
            // space is legal XML; keep it so a complete document round-trips.
            xml.push_str(content);
            xml.push('\n');
            kept_input_bytes += line.len();
            index += 1;
            continue;
        }
        if is_complete_row(trimmed) {
            xml.push_str(content);
            xml.push('\n');
            kept_input_bytes += line.len();
            rows += 1;
            index += 1;
            continue;
        }
        // Torn/invalid top-level line: drop it and everything after it.
        invalid_seen = true;
        break;
    }

    if !had_closing_root {
        xml.push_str("</i>\n");
    }

    let dropped_bytes = bytes.len().saturating_sub(kept_input_bytes);
    let complete = had_closing_root
        && !invalid_seen
        && !trailing_non_whitespace
        && invalid_tail_bytes == 0;

    Ok(SalvagedXml {
        xml,
        rows,
        dropped_bytes,
        had_closing_root,
        complete,
    })
}

/// Outcome of [`recover_temp_xml`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TempRecoveryOutcome {
    /// The temp was salvaged/closed and promoted to the final path; the temp
    /// name was removed when possible.
    Salvaged {
        /// Final XML path that now exists.
        final_path: PathBuf,
        /// Size of the promoted final file in bytes.
        size_bytes: u64,
        /// Complete rows kept.
        rows: u64,
        /// Original temp bytes not kept (torn row/invalid tail, etc.).
        dropped_torn_bytes: usize,
    },
    /// An existing final XML was already a complete closed document and was
    /// adopted unchanged. Any leftover temp was removed when possible.
    AdoptedExisting {
        /// Existing final XML path.
        final_path: PathBuf,
        /// Existing final file size in bytes.
        size_bytes: u64,
        /// Complete rows in the existing final document.
        rows: u64,
    },
    /// Neither a temp nor a final file exists.
    Nothing,
    /// The temp had no usable header/root. It was renamed to a non-`.xml`
    /// quarantine path; no final XML was created.
    Quarantined {
        /// Original temp path (no longer exists).
        temp_path: PathBuf,
        /// New quarantine path.
        quarantine_path: PathBuf,
    },
    /// A final path exists but is not a complete closed document. Nothing was
    /// overwritten and the temp (if any) was left in place.
    FinalConflict {
        /// Existing final XMl path that was not overwritten.
        final_path: PathBuf,
        /// Static reason for the conflict.
        detail: &'static str,
    },
}

/// Read and salvage a temp file, promote it without clobbering, or quarantine
/// it. See the module documentation for the no-orphan caller responsibility.
///
/// The final path is created with a hard link from the temp (same directory),
/// which fails if the destination already exists on all supported platforms;
/// an existing final is never overwritten. A successful promotion removes the
/// temp name (best effort; the final file is already complete if removal
/// fails).
pub fn recover_temp_xml(
    temp_path: &Path,
    final_path: &Path,
) -> Result<TempRecoveryOutcome, RecoveryError> {
    // Existing final: adopt only if it is already a complete closed document.
    // Use symlink_metadata so a dangling symlink counts as "exists" and is
    // never overwritten or followed for a publish decision.
    match fs::symlink_metadata(final_path) {
        Ok(_) => {
            let final_bytes = fs::read(final_path)
                .map_err(|source| io_error("read existing final XML", source))?;
            let adopted = salvage_temp_xml_bytes(&final_bytes);
            return match adopted {
                Ok(salvaged) if salvaged.complete => {
                    // The final is valid; a leftover temp is redundant.
                    match fs::symlink_metadata(temp_path) {
                        Ok(_) => {
                            let _ = fs::remove_file(temp_path);
                        }
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(_) => {
                            // Best effort only; the final adoption is still
                            // valid and nothing was overwritten.
                        }
                    }
                    Ok(TempRecoveryOutcome::AdoptedExisting {
                        final_path: final_path.to_path_buf(),
                        size_bytes: final_bytes.len() as u64,
                        rows: salvaged.rows,
                    })
                }
                Ok(_) => Ok(TempRecoveryOutcome::FinalConflict {
                    final_path: final_path.to_path_buf(),
                    detail: "existing final XML is not closed/complete",
                }),
                Err(RecoveryError::Unsalvageable { .. }) => {
                    Ok(TempRecoveryOutcome::FinalConflict {
                        final_path: final_path.to_path_buf(),
                        detail: "existing final XML is not a readable closed document",
                    })
                }
                Err(error) => Err(error),
            };
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(io_error(
                "inspect existing final XML path",
                source,
            ));
        }
    }

    let temp_bytes = match fs::read(temp_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(TempRecoveryOutcome::Nothing);
        }
        Err(source) => return Err(io_error("read temp XML", source)),
    };

    let salvaged = match salvage_temp_xml_bytes(&temp_bytes) {
        Ok(salvaged) => salvaged,
        Err(RecoveryError::Unsalvageable { .. }) => {
            let quarantine_path = quarantine_path_for(temp_path);
            fs::rename(temp_path, &quarantine_path)
                .map_err(|source| io_error("quarantine unusable temp XML", source))?;
            return Ok(TempRecoveryOutcome::Quarantined {
                temp_path: temp_path.to_path_buf(),
                quarantine_path,
            });
        }
        Err(error) => return Err(error),
    };

    // Replace the temp contents with the closed document and force it to disk
    // before any final name can appear. The temp is still a non-`.xml` file if
    // this process dies mid-way.
    {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(temp_path)
            .map_err(|source| io_error("open temp XML for salvage rewrite", source))?;
        file.write_all(salvaged.xml.as_bytes())
            .map_err(|source| io_error("write salvaged XML", source))?;
        file.sync_all()
            .map_err(|source| io_error("sync salvaged XML", source))?;
    }

    match fs::hard_link(temp_path, final_path) {
        Ok(()) => {
            let _ = fs::remove_file(temp_path);
            // Best effort; the final link is already durable and complete.
            sync_parent_directory(final_path);
            let size_bytes = fs::symlink_metadata(final_path)
                .map_err(|source| io_error("stat recovered XML", source))?
                .len();
            Ok(TempRecoveryOutcome::Salvaged {
                final_path: final_path.to_path_buf(),
                size_bytes,
                rows: salvaged.rows,
                dropped_torn_bytes: salvaged.dropped_bytes,
            })
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            Ok(TempRecoveryOutcome::FinalConflict {
                final_path: final_path.to_path_buf(),
                detail: "final XML appeared during recovery; not overwritten",
            })
        }
        Err(source) => Err(io_error("promote salvaged XML to final path", source)),
    }
}

/// Pick a free quarantine path next to the temp. The result never ends in
/// `.xml` and never collides with an existing file when FS metadata succeeds.
fn quarantine_path_for(temp_path: &Path) -> PathBuf {
    let parent = temp_path.parent().unwrap_or_else(|| Path::new(""));
    let file_name = temp_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "segment.xml.tmp".to_owned());
    let base = parent.join(format!("{file_name}.quarantine"));
    if fs::symlink_metadata(&base).is_err() {
        return base;
    }
    for index in 1..=10_000u32 {
        let candidate = parent.join(format!("{file_name}.quarantine.{index}"));
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    base
}

fn sync_parent_directory(path: &Path) {
    #[cfg(unix)]
    {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                if let Ok(directory) = fs::File::open(parent) {
                    let _ = directory.sync_all();
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}
