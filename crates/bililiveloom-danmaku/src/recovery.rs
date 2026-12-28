// BiliLiveLoom danmaku engine — independent implementation.
//
// Crash-recovery rules follow docs/phase0-danmaku-binding.md §4.7: publish a
// temp XML only when the supervisor confirmed an accepted non-empty video for a
// non-terminal binding, after complete top-level rows have been kept, a closing
// root has been appended, the bytes are flushed/synced, and a no-clobber
// promotion has succeeded. This file is part of BiliLiveLoom and is licensed
// GPL-3.0-or-later.

//! Binding-aware recovery helpers for leftover `<binding>.xml.tmp` files.
//!
//! A temp file only says what its bytes say. It does **not** say whether the
//! core binding was `Open`/`Draining`/`Sealing` or already `Failed(Writer)` /
//! `Failed(Seal)` / `Failed(FinalXmlExists)` / `Rejected`; the core store is the
//! authority for that. Callers must therefore pass a [`RecoveryRequest`]
//! containing the expected [`RecoveryBinding`] and an explicit
//! [`RecoveryPolicy`]:
//!
//! * [`RecoveryPolicy::InterruptedAcceptedVideo`] — the caller has verified
//!   that the binding was non-terminal and that the supervisor accepted the
//!   corresponding video part as existing and non-empty. Only this policy may
//!   promote a salvaged temp to the normal final `.xml` path.
//! * [`RecoveryPolicy::FailedOrRejectedDiagnostic`] — the caller explicitly
//!   asks to salvage a temp retained from a failed/rejected binding. The helper
//!   only writes a non-`.xml` diagnostic sibling (`<final>.failed[.N]`) and
//!   **never** touches or creates the normal final XML.
//!
//! The helper verifies that the XML root's `session_id` and `segment_id` match
//! the expected binding before adopting an existing final or writing any
//! replacement/diagnostic output. It never guesses a binding from a temp name.
//!
//! Safety rules:
//!
//! * `temp_path` and `final_path` must not alias each other; symlink or
//!   non-regular temp/final paths are rejected (`RecoveryError::UnsafePath`).
//! * The source temp is opened read-only and never rewritten in place. Salvage
//!   streams it line by line into a newly created sibling file (create-new,
//!   bounded line memory), `sync_all`s that sibling, and then hard-links it to
//!   the final name (fails if the final exists). Only after that promotion is
//!   the source temp removed (best effort).
//! * Quarantine and diagnostic names use create-new/hard-link no-replace
//!   semantics: an existing candidate is skipped, never overwritten. Only
//!   `NotFound` means a path is absent; other metadata errors are surfaced.
//! * Reads are streamed, never loaded whole. A header line is capped at
//!   [`MAX_RECOVERY_HEADER_LINE_BYTES`] and a row line at
//!   [`MAX_RECOVERY_ROW_LINE_BYTES`]; an overlimit line is treated as torn and
//!   everything from it onward is dropped from the salvaged output. An adopted
//!   existing final is validated by streaming it too (never by trusting its
//!   extension or a trailing `</i>` alone).
//!
//! **Supervisor responsibility:** the helper cannot inspect the video file or
//! the core `DanmakuBinding` state. Passing
//! [`RecoveryPolicy::InterruptedAcceptedVideo`] is the caller's attestation that
//! the binding was non-terminal (`Open`/`Draining`/`Sealing`) and the video was
//! accepted and non-empty. Attempt-level completion (waiting for all XML seals)
//! remains the supervisor's decision.

use crate::paths::paths_alias;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

/// Maximum bytes accepted for one XML declaration/root header line during
/// recovery. Longer header lines make the temp unsalvageable/quarantined.
pub const MAX_RECOVERY_HEADER_LINE_BYTES: usize = 64 * 1024;
/// Maximum bytes stored for one row line during salvage. A longer line is
/// treated as torn/invalid and dropped with everything after it (memory stays
/// bounded; the overlimit line is drained without being stored).
pub const MAX_RECOVERY_ROW_LINE_BYTES: usize = 8 * 1024 * 1024;

const MAX_NAME_ATTEMPTS: u32 = 10_000;

/// Error returned by a recovery operation.
#[derive(Debug)]
pub enum RecoveryError {
    /// The temp XML has no complete declaration/root header and cannot be
    /// salvaged; the file-level helper therefore quarantines it.
    Unsalvageable {
        /// Short static reason for diagnostics.
        reason: &'static str,
    },
    /// A path is unsafe for recovery: temp/final alias each other, or one of
    /// them is a symlink or other non-regular file. Nothing was modified.
    UnsafePath {
        /// Offending path.
        path: PathBuf,
        /// Short static reason.
        reason: &'static str,
    },
    /// The recovery request itself is incomplete (for example an empty
    /// expected binding id).
    InvalidRequest {
        /// Short static reason.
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
            Self::Unsalvageable { reason } => write!(f, "temp XML cannot be salvaged: {reason}"),
            Self::UnsafePath { path, reason } => {
                write!(f, "unsafe recovery path {}: {reason}", path.display())
            }
            Self::InvalidRequest { reason } => write!(f, "invalid recovery request: {reason}"),
            Self::Io { context, source } => write!(f, "{context}: {source}"),
        }
    }
}

impl std::error::Error for RecoveryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn io_error(context: &'static str, source: io::Error) -> RecoveryError {
    RecoveryError::Io { context, source }
}

/// Expected identity of the binding whose XML is being recovered. Both ids
/// must match the root attributes written into the temp/final document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryBinding {
    /// Host `LiveSession` id (`root session_id`).
    pub session_id: String,
    /// Core binding id (`root segment_id`).
    pub segment_id: String,
}

impl RecoveryBinding {
    /// Construct an expected binding identity.
    pub fn new(session_id: impl Into<String>, segment_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            segment_id: segment_id.into(),
        }
    }
}

/// What the caller has verified / explicitly requests. See the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryPolicy {
    /// The binding was non-terminal (`Open`/`Draining`/`Sealing`) and the
    /// supervisor confirmed the video is accepted and non-empty. This is the
    /// only policy that may publish the normal final `.xml`.
    InterruptedAcceptedVideo,
    /// The binding was already `Failed`/`Rejected` (writer/seal/collision/
    /// rejected/empty). Salvage is explicit and diagnostic only: write
    /// `<final>.failed[.N]` and never touch or create the normal final XML.
    FailedOrRejectedDiagnostic,
}

/// Request for one temp recovery attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryRequest {
    /// Leftover temp path (should be `<final-dir>/.loom-danmaku/<id>.xml.tmp`).
    pub temp_path: PathBuf,
    /// Normal final XML path. Must be the same-base target the temp was written
    /// for.
    pub final_path: PathBuf,
    /// Expected session/segment identity. Verified against the XML root.
    pub binding: RecoveryBinding,
    /// The caller's verified recovery policy (see [`RecoveryPolicy`]).
    pub policy: RecoveryPolicy,
}

impl RecoveryRequest {
    /// Construct an explicit request.
    pub fn new(
        temp_path: impl Into<PathBuf>,
        final_path: impl Into<PathBuf>,
        binding: RecoveryBinding,
        policy: RecoveryPolicy,
    ) -> Self {
        Self {
            temp_path: temp_path.into(),
            final_path: final_path.into(),
            binding,
            policy,
        }
    }

    /// Non-terminal binding + accepted non-empty video verified by the caller.
    /// Only this constructor/policy can publish a normal final XML.
    pub fn interrupted_accepted_video(
        temp_path: impl Into<PathBuf>,
        final_path: impl Into<PathBuf>,
        binding: RecoveryBinding,
    ) -> Self {
        Self::new(
            temp_path,
            final_path,
            binding,
            RecoveryPolicy::InterruptedAcceptedVideo,
        )
    }

    /// Explicit diagnostic salvage of a temp retained by a failed/rejected
    /// binding. The normal final XML is never touched or created.
    pub fn failed_diagnostic(
        temp_path: impl Into<PathBuf>,
        final_path: impl Into<PathBuf>,
        binding: RecoveryBinding,
    ) -> Self {
        Self::new(
            temp_path,
            final_path,
            binding,
            RecoveryPolicy::FailedOrRejectedDiagnostic,
        )
    }
}

/// Root binding identity parsed from the temp/final XML header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XmlRootIdentity {
    /// Root `session_id`.
    pub session_id: String,
    /// Root `segment_id`.
    pub segment_id: String,
    /// Root `recording_start_time_ms` when present and numeric.
    pub recording_start_time_ms: Option<i64>,
    /// Root `room_id` when present and numeric.
    pub room_id: Option<u64>,
}

/// Result of salvaging a temp XML byte buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SalvagedXml {
    /// A complete, closed XML document (UTF-8).
    pub xml: String,
    /// Number of complete top-level row elements kept.
    pub rows: u64,
    /// Bytes of the original input that were not kept (torn row/trailing
    /// garbage/trailing whitespace after a closing root).
    pub dropped_bytes: usize,
    /// `true` when the input already contained the closing `</i>` root.
    pub had_closing_root: bool,
    /// `true` when the input was already a complete closed document: header and
    /// rows were valid, a closing root was present and only whitespace followed
    /// it. Required before adopting an existing final file.
    pub complete: bool,
    /// Identity parsed from the root header, when `session_id` and `segment_id`
    /// attributes were present.
    pub root: Option<XmlRootIdentity>,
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

/// Decode the entity/character references that `escape_attr` can emit. Unknown
/// or malformed references are kept literally; the caller only uses this for
/// the trusted, crate-written root header.
fn decode_xml_entities(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp_index) = rest.find('&') {
        output.push_str(&rest[..amp_index]);
        let after = &rest[amp_index + 1..];
        let Some(semicolon_index) = after.find(';') else {
            output.push('&');
            rest = after;
            continue;
        };
        let entity = &after[..semicolon_index];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|dec| dec.parse::<u32>().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(character) => output.push(character),
            None => {
                output.push('&');
                output.push_str(entity);
                output.push(';');
            }
        }
        rest = &after[semicolon_index + 1..];
    }
    output.push_str(rest);
    output
}

/// Read a double-quoted attribute from the one-line `<i ...>` root header.
/// Attribute names are searched with a leading space, matching the writer's
/// fixed format; values are entity-decoded.
fn root_attribute(root_line: &str, name: &str) -> Option<String> {
    let needle = format!(" {name}=\"");
    let start = root_line.find(&needle)? + needle.len();
    let rest = &root_line[start..];
    let end = rest.find('"')?;
    Some(decode_xml_entities(&rest[..end]))
}

fn parse_root_identity(root_line: &str) -> Option<XmlRootIdentity> {
    let session_id = root_attribute(root_line, "session_id")?;
    let segment_id = root_attribute(root_line, "segment_id")?;
    let recording_start_time_ms = root_attribute(root_line, "recording_start_time_ms")
        .and_then(|value| value.parse::<i64>().ok());
    let room_id = root_attribute(root_line, "room_id").and_then(|value| value.parse::<u64>().ok());
    Some(XmlRootIdentity {
        session_id,
        segment_id,
        recording_start_time_ms,
        room_id,
    })
}

fn identity_matches(found: Option<&XmlRootIdentity>, expected: &RecoveryBinding) -> bool {
    matches!(
        found,
        Some(root)
            if root.session_id == expected.session_id && root.segment_id == expected.segment_id
    )
}

enum ReadLine {
    Eof,
    Line {
        content: Vec<u8>,
        /// Bytes consumed for this line, including `\r`/`\n`.
        raw_len: usize,
    },
    /// The line exceeded the content bound. `raw_len` is the full line length
    /// (including its terminator) because the reader drains the rest without
    /// storing it.
    TooLong { raw_len: usize },
}

/// Read one physical line with bounded memory. The returned content excludes
/// the line terminator. On overflow the remainder of the line is drained and
/// counted but not stored.
fn read_bounded_line<R: BufRead>(reader: &mut R, max_content: usize) -> io::Result<ReadLine> {
    let mut content: Vec<u8> = Vec::new();
    let mut raw_len: usize = 0;
    let mut any = false;
    let mut too_long = false;
    let max_raw_chunk = max_content.saturating_add(2);
    loop {
        let (take, has_newline) = {
            let buffer = reader.fill_buf()?;
            if buffer.is_empty() {
                break;
            }
            let newline = buffer.iter().position(|byte| *byte == b'\n');
            let take = newline.map(|position| position + 1).unwrap_or(buffer.len());
            if !too_long {
                if content.len().saturating_add(take) > max_raw_chunk {
                    too_long = true;
                    content.clear();
                    content.shrink_to_fit();
                } else {
                    content.extend_from_slice(&buffer[..take]);
                }
            }
            any = true;
            raw_len = raw_len.saturating_add(take);
            (take, newline.is_some())
        };
        reader.consume(take);
        if has_newline {
            break;
        }
    }
    if !any {
        return Ok(ReadLine::Eof);
    }
    if too_long {
        return Ok(ReadLine::TooLong { raw_len });
    }
    if content.last() == Some(&b'\n') {
        content.pop();
    }
    if content.last() == Some(&b'\r') {
        content.pop();
    }
    if content.len() > max_content {
        return Ok(ReadLine::TooLong { raw_len });
    }
    Ok(ReadLine::Line { content, raw_len })
}

struct StreamSalvage {
    rows: u64,
    dropped_bytes: usize,
    had_closing_root: bool,
    complete: bool,
    root: Option<XmlRootIdentity>,
}

fn read_header_line<R: BufRead>(reader: &mut R) -> Result<String, RecoveryError> {
    match read_bounded_line(reader, MAX_RECOVERY_HEADER_LINE_BYTES)
        .map_err(|source| io_error("read temp XML header", source))?
    {
        ReadLine::Line { content, .. } => String::from_utf8(content).map_err(|_| {
            RecoveryError::Unsalvageable {
                reason: "XML header is not valid UTF-8",
            }
        }),
        ReadLine::TooLong { .. } => Err(RecoveryError::Unsalvageable {
            reason: "XML header line exceeds the recovery bound",
        }),
        ReadLine::Eof => Err(RecoveryError::Unsalvageable {
            reason: "file has no XML declaration/root",
        }),
    }
}

fn drain_remaining<R: Read>(reader: &mut R) -> Result<usize, RecoveryError> {
    let copied = io::copy(reader, &mut io::sink())
        .map_err(|source| io_error("drain dropped XML tail", source))?;
    Ok(usize::try_from(copied).unwrap_or(usize::MAX))
}

fn write_all<W: Write>(writer: &mut W, bytes: &[u8], context: &'static str) -> Result<(), RecoveryError> {
    writer
        .write_all(bytes)
        .map_err(|source| io_error(context, source))
}

/// Stream a complete XML prefix from `reader` into `writer`, then append the
/// closing root if needed. `writer` is flushed. Memory use is bounded by the
/// two line limits; the amount of streamed data is not otherwise capped.
fn stream_salvage<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
) -> Result<StreamSalvage, RecoveryError> {
    let declaration = read_header_line(reader)?;
    let root_line = read_header_line(reader)?;
    if !is_xml_declaration(&declaration) || !is_root_start(&root_line) {
        return Err(RecoveryError::Unsalvageable {
            reason: "file has no complete XML declaration/root",
        });
    }
    let root = parse_root_identity(&root_line);
    write_all(writer, declaration.as_bytes(), "write salvaged XML declaration")?;
    write_all(writer, b"\n", "write salvaged XML declaration")?;
    write_all(writer, root_line.as_bytes(), "write salvaged XML root")?;
    write_all(writer, b"\n", "write salvaged XML root")?;

    let mut rows = 0u64;
    let mut dropped_bytes = 0usize;
    let mut had_closing_root = false;
    let mut invalid_seen = false;
    let mut trailing_non_whitespace = false;

    loop {
        match read_bounded_line(reader, MAX_RECOVERY_ROW_LINE_BYTES)
            .map_err(|source| io_error("read temp XML row", source))?
        {
            ReadLine::Eof => break,
            ReadLine::TooLong { raw_len } => {
                dropped_bytes = dropped_bytes.saturating_add(raw_len);
                dropped_bytes = dropped_bytes.saturating_add(drain_remaining(reader)?);
                invalid_seen = true;
                break;
            }
            ReadLine::Line { content, raw_len } => {
                let line = match std::str::from_utf8(&content) {
                    Ok(line) => line,
                    Err(_) => {
                        dropped_bytes = dropped_bytes.saturating_add(raw_len);
                        dropped_bytes = dropped_bytes.saturating_add(drain_remaining(reader)?);
                        invalid_seen = true;
                        break;
                    }
                };
                let trimmed = line.trim();
                if trimmed.eq("</i>") {
                    had_closing_root = true;
                    write_all(writer, b"</i>\n", "write salvaged XML closing root")?;
                    // Trailing bytes after a closing root are dropped. Only
                    // whitespace is tolerated for the input to be "complete".
                    loop {
                        match read_bounded_line(reader, MAX_RECOVERY_ROW_LINE_BYTES)
                            .map_err(|source| io_error("read temp XML trailing bytes", source))?
                        {
                            ReadLine::Eof => break,
                            ReadLine::TooLong { raw_len } => {
                                dropped_bytes = dropped_bytes.saturating_add(raw_len);
                                dropped_bytes = dropped_bytes.saturating_add(drain_remaining(reader)?);
                                trailing_non_whitespace = true;
                                break;
                            }
                            ReadLine::Line { content, raw_len } => {
                                dropped_bytes = dropped_bytes.saturating_add(raw_len);
                                match std::str::from_utf8(&content) {
                                    Ok(trailing) if trailing.trim().is_empty() => {}
                                    _ => trailing_non_whitespace = true,
                                }
                            }
                        }
                    }
                    break;
                }
                if trimmed.is_empty() {
                    write_all(writer, &content, "write salvaged XML blank line")?;
                    write_all(writer, b"\n", "write salvaged XML blank line")?;
                    continue;
                }
                if is_complete_row(trimmed) {
                    write_all(writer, &content, "write salvaged XML row")?;
                    write_all(writer, b"\n", "write salvaged XML row")?;
                    rows = rows.saturating_add(1);
                    continue;
                }
                // Torn/invalid row: drop it and everything after it.
                dropped_bytes = dropped_bytes.saturating_add(raw_len);
                dropped_bytes = dropped_bytes.saturating_add(drain_remaining(reader)?);
                invalid_seen = true;
                break;
            }
        }
    }

    if !had_closing_root {
        write_all(writer, b"</i>\n", "write salvaged XML closing root")?;
    }
    writer
        .flush()
        .map_err(|source| io_error("flush salvaged XML", source))?;
    Ok(StreamSalvage {
        rows,
        dropped_bytes,
        had_closing_root,
        complete: had_closing_root && !invalid_seen && !trailing_non_whitespace,
        root,
    })
}

/// Salvage a complete XML prefix from an in-memory (possibly torn) temp XML
/// buffer.
///
/// The returned document always has a closing root. A buffer without a complete
/// XML declaration/root is rejected as [`RecoveryError::Unsalvageable`]; the
/// file helper quarantines such a temp. The output is built in memory; the
/// file-level helper streams instead.
pub fn salvage_temp_xml_bytes(bytes: &[u8]) -> Result<SalvagedXml, RecoveryError> {
    let mut reader = BufReader::new(bytes);
    let mut output: Vec<u8> = Vec::new();
    let summary = stream_salvage(&mut reader, &mut output)?;
    let xml = String::from_utf8(output).map_err(|_| RecoveryError::Unsalvageable {
        reason: "salvaged XML output is not valid UTF-8",
    })?;
    Ok(SalvagedXml {
        xml,
        rows: summary.rows,
        dropped_bytes: summary.dropped_bytes,
        had_closing_root: summary.had_closing_root,
        complete: summary.complete,
        root: summary.root,
    })
}

/// Outcome of [`recover_temp_xml`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TempRecoveryOutcome {
    /// A temp from an interrupted, accepted/non-empty video binding was
    /// salvaged and promoted to the normal final path. The source temp was
    /// removed best-effort after promotion.
    Salvaged {
        /// Final XML path that now exists.
        final_path: PathBuf,
        /// Size of the promoted final file in bytes.
        size_bytes: u64,
        /// Complete rows kept.
        rows: u64,
        /// Original temp bytes not kept (torn row/invalid tail/trailing bytes).
        dropped_torn_bytes: usize,
    },
    /// An existing final XML was already a complete closed document for the
    /// expected binding and was adopted unchanged. The temp (if any) was left
    /// untouched; the caller may remove it after checking the same binding.
    AdoptedExisting {
        /// Existing final XML path.
        final_path: PathBuf,
        /// Existing final file size in bytes.
        size_bytes: u64,
        /// Complete rows in the existing final document.
        rows: u64,
    },
    /// Explicit diagnostic salvage of a failed/rejected binding's temp. Only a
    /// non-`.xml` sibling (`<final>.failed[.N]`) was created; the normal final
    /// path was never touched and the source temp is left untouched.
    DiagnosticSalvaged {
        /// Diagnostic sibling that now exists.
        diagnostic_path: PathBuf,
        /// Size of the diagnostic file in bytes.
        size_bytes: u64,
        /// Complete rows kept.
        rows: u64,
        /// Original temp bytes not kept.
        dropped_torn_bytes: usize,
    },
    /// Neither a temp nor a final file exists (or no temp for the diagnostic
    /// policy).
    Nothing,
    /// The temp had no usable header/root. It was moved by no-replace hard link
    /// to a non-`.xml` quarantine path; no final XML was created.
    Quarantined {
        /// Original temp path (normally no longer exists).
        temp_path: PathBuf,
        /// New quarantine path.
        quarantine_path: PathBuf,
    },
    /// A final path exists but is not a complete closed document for the
    /// expected binding. Nothing was overwritten; any temp was left untouched.
    FinalConflict {
        /// Existing final XML path that was not overwritten.
        final_path: PathBuf,
        /// Static reason for the conflict.
        detail: &'static str,
    },
    /// An existing final has a complete closed document, but its root
    /// session/segment identity does not match the expected binding. It was
    /// left untouched and the temp was not modified.
    FinalBindingMismatch {
        /// Existing final XML path that was not overwritten.
        final_path: PathBuf,
        /// Static reason for the mismatch.
        detail: &'static str,
    },
    /// The temp root session/segment identity does not match the expected
    /// binding (or its roots ids are missing). The temp was left untouched and
    /// no final/diagnostic file was kept.
    TempBindingMismatch {
        /// Temp XML path that was not modified.
        temp_path: PathBuf,
        /// Static reason for the mismatch.
        detail: &'static str,
    },
}

fn ensure_regular_or_missing(path: &Path, context: &'static str) -> Result<bool, RecoveryError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            let file_type = metadata.file_type();
            if file_type.is_symlink() {
                return Err(RecoveryError::UnsafePath {
                    path: path.to_path_buf(),
                    reason: "symlinks are rejected for recovery",
                });
            }
            if !file_type.is_file() {
                return Err(RecoveryError::UnsafePath {
                    path: path.to_path_buf(),
                    reason: "only regular files are allowed for recovery",
                });
            }
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(io_error(context, source)),
    }
}

fn open_regular(path: &Path, context: &'static str) -> Result<File, RecoveryError> {
    let file = File::open(path).map_err(|source| io_error(context, source))?;
    let metadata = file
        .metadata()
        .map_err(|source| io_error("stat opened recovery file", source))?;
    if !metadata.file_type().is_file() {
        return Err(RecoveryError::UnsafePath {
            path: path.to_path_buf(),
            reason: "only regular files are allowed for recovery",
        });
    }
    Ok(file)
}

/// Create a new sibling path by appending `suffix` (and `.N` on collisions).
/// Only `AlreadyExists` moves to the next candidate; any other error is
/// surfaced. Candidates aliasing a forbidden path are skipped.
fn create_replacement_file(
    base: &Path,
    suffix: &str,
    forbidden: &[&Path],
) -> Result<(File, PathBuf), RecoveryError> {
    let parent = base.parent().unwrap_or_else(|| Path::new(""));
    let name = base
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "segment.xml".to_owned());
    for attempt in 0..MAX_NAME_ATTEMPTS {
        let candidate = parent.join(if attempt == 0 {
            format!("{name}{suffix}")
        } else {
            format!("{name}{suffix}.{attempt}")
        });
        if forbidden
            .iter()
            .any(|forbidden_path| paths_alias(forbidden_path, &candidate))
        {
            continue;
        }
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((file, candidate)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(io_error("create recovery replacement file", source));
            }
        }
    }
    Err(io_error(
        "create recovery replacement file",
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no free recovery replacement name after 10000 attempts",
        ),
    ))
}

/// Quarantine a temp by no-replace hard link plus source removal. The temp
/// content is never modified and an existing quarantine name is never
/// overwritten (candidates are tried via `AlreadyExists` only).
fn quarantine_no_replace(temp_path: &Path) -> Result<PathBuf, RecoveryError> {
    let parent = temp_path.parent().unwrap_or_else(|| Path::new(""));
    let name = temp_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "segment.xml.tmp".to_owned());
    for attempt in 0..MAX_NAME_ATTEMPTS {
        let candidate = parent.join(if attempt == 0 {
            format!("{name}.quarantine")
        } else {
            format!("{name}.quarantine.{attempt}")
        });
        if paths_alias(temp_path, &candidate) {
            continue;
        }
        match fs::hard_link(temp_path, &candidate) {
            Ok(()) => {
                fs::remove_file(temp_path)
                    .map_err(|source| io_error("remove temp XML after quarantine", source))?;
                return Ok(candidate);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(io_error("quarantine temp XML without overwriting", source));
            }
        }
    }
    Err(io_error(
        "quarantine temp XML",
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no free quarantine name after 10000 attempts",
        ),
    ))
}

fn inspect_open_file(file: &File) -> Result<StreamSalvage, RecoveryError> {
    let mut reader = BufReader::new(file);
    let mut sink = io::sink();
    stream_salvage(&mut reader, &mut sink)
}

fn sync_parent_directory(path: &Path) {
    #[cfg(unix)]
    {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                if let Ok(directory) = File::open(parent) {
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

#[allow(clippy::too_many_arguments)]
fn write_salvage_to_sibling(
    request: &RecoveryRequest,
    temp_file: &File,
    suffix: &str,
) -> Result<(StreamSalvage, PathBuf), RecoveryError> {
    let (sibling_file, sibling_path) = create_replacement_file(
        &request.temp_path,
        suffix,
        &[&request.final_path, &request.temp_path],
    )?;
    let mut reader = BufReader::new(temp_file);
    let mut writer = BufWriter::new(sibling_file);
    let summary = match stream_salvage(&mut reader, &mut writer) {
        Ok(summary) => summary,
        Err(error) => {
            drop(writer);
            let _ = fs::remove_file(&sibling_path);
            return Err(error);
        }
    };
    if let Err(source) = writer.flush().and_then(|()| writer.get_ref().sync_all()) {
        drop(writer);
        let _ = fs::remove_file(&sibling_path);
        return Err(io_error("sync salvaged XML sibling", source));
    }
    drop(writer);
    Ok((summary, sibling_path))
}

fn failed_diagnostic(
    request: &RecoveryRequest,
    temp_present: bool,
) -> Result<TempRecoveryOutcome, RecoveryError> {
    if !temp_present {
        return Ok(TempRecoveryOutcome::Nothing);
    }
    let temp_file = open_regular(&request.temp_path, "read temp XML")?;
    let (sibling_file, diagnostic_path) = create_replacement_file(
        &request.final_path,
        ".failed",
        &[&request.final_path, &request.temp_path],
    )?;
    let mut reader = BufReader::new(&temp_file);
    let mut writer = BufWriter::new(sibling_file);
    let summary = match stream_salvage(&mut reader, &mut writer) {
        Ok(summary) => summary,
        Err(RecoveryError::Unsalvageable { .. }) => {
            drop(writer);
            drop(reader);
            drop(temp_file);
            let _ = fs::remove_file(&diagnostic_path);
            let quarantine_path = quarantine_no_replace(&request.temp_path)?;
            return Ok(TempRecoveryOutcome::Quarantined {
                temp_path: request.temp_path.clone(),
                quarantine_path,
            });
        }
        Err(error) => {
            drop(writer);
            let _ = fs::remove_file(&diagnostic_path);
            return Err(error);
        }
    };
    if let Err(source) = writer.flush().and_then(|()| writer.get_ref().sync_all()) {
        drop(writer);
        let _ = fs::remove_file(&diagnostic_path);
        return Err(io_error("sync diagnostic XML sibling", source));
    }
    drop(writer);
    drop(reader);
    drop(temp_file);
    if !identity_matches(summary.root.as_ref(), &request.binding) {
        let _ = fs::remove_file(&diagnostic_path);
        return Ok(TempRecoveryOutcome::TempBindingMismatch {
            temp_path: request.temp_path.clone(),
            detail: "temp XML root session_id/segment_id does not match the expected binding",
        });
    }
    let size_bytes = fs::symlink_metadata(&diagnostic_path)
        .map_err(|source| io_error("stat diagnostic XML", source))?
        .len();
    Ok(TempRecoveryOutcome::DiagnosticSalvaged {
        diagnostic_path,
        size_bytes,
        rows: summary.rows,
        dropped_torn_bytes: summary.dropped_bytes,
    })
}

fn interrupted_accepted_video(
    request: &RecoveryRequest,
    final_present: bool,
    temp_present: bool,
) -> Result<TempRecoveryOutcome, RecoveryError> {
    if final_present {
        let final_file = open_regular(&request.final_path, "read existing final XML")?;
        let size_bytes = final_file
            .metadata()
            .map_err(|source| io_error("stat existing final XML", source))?
            .len();
        let inspection = inspect_open_file(&final_file);
        drop(final_file);
        return match inspection {
            Ok(summary) => {
                if !summary.complete {
                    Ok(TempRecoveryOutcome::FinalConflict {
                        final_path: request.final_path.clone(),
                        detail: "existing final XML is not a complete closed document",
                    })
                } else if !identity_matches(summary.root.as_ref(), &request.binding) {
                    Ok(TempRecoveryOutcome::FinalBindingMismatch {
                        final_path: request.final_path.clone(),
                        detail: "existing final XML root session_id/segment_id does not match the expected binding",
                    })
                } else {
                    Ok(TempRecoveryOutcome::AdoptedExisting {
                        final_path: request.final_path.clone(),
                        size_bytes,
                        rows: summary.rows,
                    })
                }
            }
            Err(RecoveryError::Unsalvageable { .. }) => Ok(TempRecoveryOutcome::FinalConflict {
                final_path: request.final_path.clone(),
                detail: "existing final XML is not a readable closed document",
            }),
            Err(error) => Err(error),
        };
    }
    if !temp_present {
        return Ok(TempRecoveryOutcome::Nothing);
    }
    let temp_file = open_regular(&request.temp_path, "read temp XML")?;
    let (summary, sibling_path) = match write_salvage_to_sibling(request, &temp_file, ".salvaged") {
        Ok(result) => result,
        Err(RecoveryError::Unsalvageable { .. }) => {
            drop(temp_file);
            let quarantine_path = quarantine_no_replace(&request.temp_path)?;
            return Ok(TempRecoveryOutcome::Quarantined {
                temp_path: request.temp_path.clone(),
                quarantine_path,
            });
        }
        Err(error) => return Err(error),
    };
    drop(temp_file);
    if !identity_matches(summary.root.as_ref(), &request.binding) {
        let _ = fs::remove_file(&sibling_path);
        return Ok(TempRecoveryOutcome::TempBindingMismatch {
            temp_path: request.temp_path.clone(),
            detail: "temp XML root session_id/segment_id does not match the expected binding",
        });
    }
    // The sibling is closed, flushed and synced. Promote it by hard link so an
    // existing final can never be replaced, then remove the replacement/source
    // names best-effort.
    match fs::hard_link(&sibling_path, &request.final_path) {
        Ok(()) => {
            let _ = fs::remove_file(&sibling_path);
            let _ = fs::remove_file(&request.temp_path);
            sync_parent_directory(&request.final_path);
            let size_bytes = fs::symlink_metadata(&request.final_path)
                .map_err(|source| io_error("stat recovered XML", source))?
                .len();
            Ok(TempRecoveryOutcome::Salvaged {
                final_path: request.final_path.clone(),
                size_bytes,
                rows: summary.rows,
                dropped_torn_bytes: summary.dropped_bytes,
            })
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&sibling_path);
            Ok(TempRecoveryOutcome::FinalConflict {
                final_path: request.final_path.clone(),
                detail: "final XML appeared during recovery; not overwritten",
            })
        }
        Err(source) => {
            let _ = fs::remove_file(&sibling_path);
            Err(io_error("promote salvaged XML to final path", source))
        }
    }
}

/// Recover a leftover temp XML under the caller's explicit binding/policy.
///
/// See the module documentation for the exact safety rules. In summary:
/// * [`RecoveryPolicy::InterruptedAcceptedVideo`] may adopt a complete final
///   that matches the expected binding, or salvage the temp to a sibling and
///   no-clobber promote it to the final XML. Unusable temps are quarantined.
/// * [`RecoveryPolicy::FailedOrRejectedDiagnostic`] only writes a `.failed[.N]`
///   diagnostic sibling; the normal final XML is never touched or created.
/// * Paths are validated to be regular files (or absent); aliases of
///   `temp_path` and `final_path` are rejected. The source temp is never
///   rewritten in place and reads are streamed with bounded lines.
pub fn recover_temp_xml(request: &RecoveryRequest) -> Result<TempRecoveryOutcome, RecoveryError> {
    if request.binding.session_id.is_empty() || request.binding.segment_id.is_empty() {
        return Err(RecoveryError::InvalidRequest {
            reason: "expected session_id and segment_id must not be empty",
        });
    }
    if paths_alias(&request.temp_path, &request.final_path) {
        return Err(RecoveryError::UnsafePath {
            path: request.final_path.clone(),
            reason: "temp and final paths refer to the same file",
        });
    }
    let final_present = ensure_regular_or_missing(&request.final_path, "inspect final XML path")?;
    let temp_present = ensure_regular_or_missing(&request.temp_path, "inspect temp XML path")?;
    match request.policy {
        RecoveryPolicy::InterruptedAcceptedVideo => {
            interrupted_accepted_video(request, final_present, temp_present)
        }
        RecoveryPolicy::FailedOrRejectedDiagnostic => {
            failed_diagnostic(request, temp_present)
        }
    }
}
