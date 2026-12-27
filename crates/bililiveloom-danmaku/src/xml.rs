// BiliLiveLoom danmaku engine — independent implementation.
//
// The XML row layout and escaping/character-filtering rules follow biliup's
// danmaku crate (https://github.com/biliup/biliup,
// crates/danmaku/src/output/xml.rs), dual-licensed MIT OR Apache-2.0, and the
// Bilibili live XML conventions used by BililiveRecorder. No source code is
// copied verbatim. This file is part of BiliLiveLoom and is licensed
// GPL-3.0-or-later.

//! Bilibili/DanmakuFactory-compatible XML capture writer.
//!
//! The output is one XML document per recording session:
//!
//! ```xml
//! <?xml version="1.0" encoding="UTF-8"?>
//! <i recording_start_time_ms="1700000000000">
//!   <d p="0.123,1,25,16777215,1700000000123,0,12345,0" user="name">hello</d>
//! </i>
//! ```
//!
//! `p[0]` is the elapsed time since the persisted clock origin, `p[4]` is the
//! server send timestamp in Unix milliseconds (or the local receive time when
//! the server did not provide a plausible one). Characters that XML 1.0 cannot
//! represent are dropped; tabs, newlines and carriage returns are written as
//! numeric character references so each row stays on one physical line and
//! round-trips exactly.

use crate::config::OutputTarget;
use crate::message::DanmakuMessage;
use chrono::Local;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Capture file names are limited so room names cannot create over-long paths.
const MAX_STEM_CHARS: usize = 80;
/// Upper bound on collision suffixes before reserving a capture file fails.
const MAX_NAME_ATTEMPTS: u32 = 10_000;
const WRITE_BUFFER_CAPACITY: usize = 16 * 1024;
/// Flush buffered rows at least this often so a crash loses very little.
const FLUSH_INTERVAL: Duration = Duration::from_secs(1);
/// ... or after this many rows, whichever comes first.
const FLUSH_MESSAGE_LIMIT: u64 = 64;

/// XML 1.0 `Char` production: `#x9 | #xA | #xD | [#x20-#xD7FF] |
/// [#xE000-#xFFFD] | [#x10000-#x10FFFF]`.
fn is_xml_char(character: char) -> bool {
    matches!(
        character,
        '\u{9}'
            | '\u{A}'
            | '\u{D}'
            | '\u{20}'..='\u{D7FF}'
            | '\u{E000}'..='\u{FFFD}'
            | '\u{10000}'..='\u{10FFFF}'
    )
}

fn escape_into(out: &mut String, input: &str, attribute: bool) {
    for character in input.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if attribute => out.push_str("&quot;"),
            '\'' if attribute => out.push_str("&apos;"),
            '\t' => out.push_str("&#9;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            // Everything else must be a legal XML 1.0 character; characters
            // outside the Char production (C0 controls, U+FFFE, U+FFFF) are
            // dropped because even a numeric reference to them is not legal.
            other if is_xml_char(other) => out.push(other),
            _ => {}
        }
    }
}

/// Escape text content for XML. Quotes need no escaping in text nodes.
#[cfg(test)]
pub(crate) fn escape_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    escape_into(&mut out, input, false);
    out
}

/// Escape a value for a double-quoted XML attribute.
#[cfg(test)]
pub(crate) fn escape_attr(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    escape_into(&mut out, input, true);
    out
}

/// Format the `p` attribute: elapsed seconds, mode, size, color, source
/// timestamp in milliseconds, pool, uid, row id.
pub(crate) fn format_p(elapsed_secs: f64, message: &DanmakuMessage) -> String {
    let elapsed = if elapsed_secs.is_finite() && elapsed_secs > 0.0 {
        elapsed_secs
    } else {
        0.0
    };
    format!(
        "{elapsed:.3},{},{},{},{},0,{},0",
        message.mode,
        message.font_size,
        message.color,
        message.xml_timestamp_ms(),
        message.uid
    )
}

/// Turn a room display name into a file-system-safe stem. Invalid characters
/// and controls become `_`, trailing dots/spaces are removed, the length is
/// capped and reserved Windows device names are prefixed. An empty result
/// falls back to `room-<id>`.
pub(crate) fn sanitize_room_name(room_name: &str, room_id: u64) -> String {
    let mut sanitized = String::new();
    for character in room_name.trim().chars() {
        if character.is_control()
            || matches!(
                character,
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
            )
        {
            sanitized.push('_');
        } else {
            sanitized.push(character);
        }
    }
    let mut limited: String = sanitized.chars().take(MAX_STEM_CHARS).collect();
    while limited.ends_with(' ') || limited.ends_with('.') {
        limited.pop();
    }
    if limited.is_empty() {
        return format!("room-{room_id}");
    }
    if is_windows_reserved_name(&limited) {
        limited.insert(0, '_');
    }
    limited
}

fn is_windows_reserved_name(stem: &str) -> bool {
    let base = stem
        .split('.')
        .next()
        .unwrap_or(stem)
        .trim_end()
        .to_ascii_uppercase();
    if matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    for prefix in ["COM", "LPT"] {
        if let Some(rest) = base.strip_prefix(prefix) {
            return rest.len() == 1 && matches!(rest.as_bytes()[0], b'1'..=b'9');
        }
    }
    false
}

/// `capture.xml` -> `capture_2.xml`, `capture` -> `capture_2`. Works on the
/// OS-string level so non-UTF-8 file names survive.
fn suffixed_path(base: &Path, suffix: u32) -> PathBuf {
    let parent = base.parent().unwrap_or_else(|| Path::new(""));
    let Some(stem) = base.file_stem() else {
        return base.to_path_buf();
    };
    let extension = base.extension().filter(|extension| !extension.is_empty());
    let mut name = OsString::from(stem);
    name.push(format!("_{suffix}"));
    if let Some(extension) = extension {
        name.push(".");
        name.push(extension);
    }
    parent.join(name)
}

/// Reserve a new capture file. `timestamp` is the formatted local start time
/// (`YYYYMMDD-HHMMSS`) used for directory targets; explicit file targets use
/// the caller's path verbatim as the base name. Returns the open file and the
/// path actually chosen. Existing files are never overwritten.
pub(crate) fn reserve_capture_file(
    target: &OutputTarget,
    room_name: &str,
    room_id: u64,
    timestamp: &str,
) -> io::Result<(File, PathBuf)> {
    let base = match target {
        OutputTarget::Directory(directory) => {
            fs::create_dir_all(directory)?;
            let stem = sanitize_room_name(room_name, room_id);
            directory.join(format!("{stem}_{timestamp}.xml"))
        }
        OutputTarget::File(file) => {
            if let Some(parent) = file.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)?;
            }
            file.clone()
        }
    };
    for attempt in 1..=MAX_NAME_ATTEMPTS {
        let candidate = if attempt == 1 {
            base.clone()
        } else {
            suffixed_path(&base, attempt)
        };
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((file, candidate)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not find a free capture file name after 10000 attempts",
    ))
}

/// The single XML capture writer owned by one recorder for its whole session.
pub(crate) struct XmlWriter {
    file_path: PathBuf,
    writer: BufWriter<File>,
    started: Instant,
    messages: u64,
    finished: bool,
    last_flush: Instant,
    messages_at_last_flush: u64,
}

impl XmlWriter {
    /// Create a uniquely named capture using the current local time.
    pub(crate) fn create(
        target: &OutputTarget,
        room_name: &str,
        room_id: u64,
        origin_unix_ms: i64,
    ) -> io::Result<Self> {
        let timestamp = Local::now().format("%Y%m%d-%H%M%S").to_string();
        Self::create_at(target, room_name, room_id, origin_unix_ms, &timestamp)
    }

    /// Create a capture with an explicit name timestamp (tests, deterministic
    /// callers). The XML header, including the clock origin, is written and
    /// flushed before this returns.
    pub(crate) fn create_at(
        target: &OutputTarget,
        room_name: &str,
        room_id: u64,
        origin_unix_ms: i64,
        timestamp: &str,
    ) -> io::Result<Self> {
        let (file, file_path) = reserve_capture_file(target, room_name, room_id, timestamp)?;
        let mut writer = BufWriter::with_capacity(WRITE_BUFFER_CAPACITY, file);
        write!(
            writer,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<i recording_start_time_ms=\"{origin_unix_ms}\">\n"
        )?;
        writer.flush()?;
        let now = Instant::now();
        Ok(Self {
            file_path,
            writer,
            started: now,
            messages: 0,
            finished: false,
            last_flush: now,
            messages_at_last_flush: 0,
        })
    }

    /// Append one `<d>` row. `p[0]` is measured with a monotonic clock from the
    /// writer's creation instant, so it agrees with the persisted wall-clock
    /// origin even if the system clock is adjusted mid-recording.
    pub(crate) fn write_danmaku(&mut self, message: &DanmakuMessage) -> io::Result<()> {
        let elapsed = self.started.elapsed().as_secs_f64();
        let mut row = String::with_capacity(64 + message.username.len() + message.text.len());
        row.push_str("  <d p=\"");
        row.push_str(&format_p(elapsed, message));
        row.push_str("\" user=\"");
        escape_into(&mut row, &message.username, true);
        row.push_str("\">");
        escape_into(&mut row, &message.text, false);
        row.push_str("</d>\n");
        self.writer.write_all(row.as_bytes())?;
        self.messages += 1;
        if self.last_flush.elapsed() >= FLUSH_INTERVAL
            || self.messages.saturating_sub(self.messages_at_last_flush) >= FLUSH_MESSAGE_LIMIT
        {
            self.flush()?;
        }
        Ok(())
    }

    /// Flush buffered rows to the operating system.
    pub(crate) fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()?;
        self.last_flush = Instant::now();
        self.messages_at_last_flush = self.messages;
        Ok(())
    }

    /// Flush when at least one row has been written since the last flush and
    /// the 1-second flush interval has elapsed. The recorder calls this on
    /// every poll tick (including idle read timeouts), so a single row written
    /// before a quiet period is persisted within ~1 s instead of waiting for
    /// the next row or finalization.
    pub(crate) fn flush_if_due(&mut self) -> io::Result<()> {
        if self.messages > self.messages_at_last_flush
            && self.last_flush.elapsed() >= FLUSH_INTERVAL
        {
            self.flush()?;
        }
        Ok(())
    }

    /// Write the closing root tag and flush. Idempotent: calling it again only
    /// flushes. `Drop` calls this if the caller forgot, so a dropped recorder
    /// still leaves a complete document.
    pub(crate) fn finalize(&mut self) -> io::Result<()> {
        if !self.finished {
            self.writer.write_all(b"</i>\n")?;
            self.finished = true;
        }
        self.flush()
    }

    pub(crate) fn file_path(&self) -> &Path {
        &self.file_path
    }

    pub(crate) fn messages(&self) -> u64 {
        self.messages
    }
}

impl Drop for XmlWriter {
    fn drop(&mut self) {
        if !self.finished && self.writer.write_all(b"</i>\n").is_ok() {
            self.finished = true;
        }
        let _ = self.writer.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quick_xml::Reader;
    use quick_xml::events::Event;

    #[derive(Debug, Default)]
    struct ParsedRow {
        attrs: Vec<(String, String)>,
        text: String,
    }

    impl ParsedRow {
        fn attr(&self, name: &str) -> &str {
            self.attrs
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
                .unwrap_or_else(|| panic!("missing attribute {name}"))
        }
    }

    #[derive(Debug, Default)]
    struct ParsedXml {
        origin: Option<String>,
        rows: Vec<ParsedRow>,
        saw_root_end: bool,
    }

    /// Parse the document strictly with quick-xml, resolving the entity and
    /// numeric references our writer emits. Any unexpected element or parser
    /// error fails the test.
    fn parse_xml(xml: &str) -> ParsedXml {
        let mut reader = Reader::from_str(xml);
        let mut parsed = ParsedXml::default();
        let mut current: Option<ParsedRow> = None;
        loop {
            match reader.read_event() {
                Ok(Event::Start(element)) => {
                    let name = std::str::from_utf8(element.name().as_ref())
                        .unwrap()
                        .to_string();
                    let attrs: Vec<(String, String)> = element
                        .attributes()
                        .map(|attribute| {
                            let attribute = attribute.expect("valid attribute");
                            let key = std::str::from_utf8(attribute.key.as_ref())
                                .unwrap()
                                .to_string();
                            let value = attribute
                                .normalized_value(quick_xml::XmlVersion::Explicit1_0)
                                .expect("valid attribute escapes")
                                .into_owned();
                            (key, value)
                        })
                        .collect();
                    match name.as_str() {
                        "i" => {
                            parsed.origin = attrs
                                .iter()
                                .find(|(key, _)| key == "recording_start_time_ms")
                                .map(|(_, value)| value.clone());
                        }
                        "d" => {
                            assert!(current.is_none(), "nested <d> element");
                            current = Some(ParsedRow {
                                attrs,
                                text: String::new(),
                            });
                        }
                        other => panic!("unexpected element <{other}>"),
                    }
                }
                Ok(Event::Text(text)) => {
                    let decoded = text.decode().expect("valid text encoding");
                    if let Some(row) = current.as_mut() {
                        row.text.push_str(&decoded);
                    }
                }
                Ok(Event::GeneralRef(reference)) => {
                    let replacement = match reference
                        .resolve_char_ref()
                        .expect("valid character reference")
                    {
                        Some(character) => character,
                        None => {
                            let name = reference.decode().expect("valid entity name");
                            match name.as_ref() {
                                "amp" => '&',
                                "lt" => '<',
                                "gt" => '>',
                                "apos" => '\'',
                                "quot" => '"',
                                other => panic!("unexpected entity &{other};"),
                            }
                        }
                    };
                    let row = current.as_mut().expect("entity outside a <d> row");
                    row.text.push(replacement);
                }
                Ok(Event::End(element)) => {
                    let name = std::str::from_utf8(element.name().as_ref())
                        .unwrap()
                        .to_string();
                    match name.as_str() {
                        "d" => parsed
                            .rows
                            .push(current.take().expect("closing </d> without open <d>")),
                        "i" => {
                            assert!(current.is_none(), "root closed before row");
                            parsed.saw_root_end = true;
                        }
                        other => panic!("unexpected closing element </{other}>"),
                    }
                }
                Ok(Event::Decl(_)) => {}
                Ok(Event::Eof) => break,
                Ok(other) => panic!("unexpected XML event: {other:?}"),
                Err(error) => panic!("XML parse failed: {error}\n{xml}"),
            }
        }
        assert!(current.is_none(), "unclosed <d> row");
        assert!(parsed.saw_root_end, "missing </i>");
        parsed
    }

    #[allow(clippy::too_many_arguments)]
    fn message(
        text: &str,
        username: &str,
        uid: u64,
        color: u32,
        mode: u8,
        font_size: u32,
        sent_at_ms: Option<i64>,
        received_at_ms: i64,
    ) -> DanmakuMessage {
        DanmakuMessage {
            text: text.to_string(),
            uid,
            username: username.to_string(),
            color,
            mode,
            font_size,
            sent_at_ms,
            received_at_ms,
        }
    }

    fn simple_message(text: &str) -> DanmakuMessage {
        message(text, "sender", 12345, 0x123456, 4, 18, Some(1_700_000_000_123), 1_700_000_000_456)
    }

    #[test]
    fn escape_text_and_attr_escape_markup_and_preserve_whitespace() {
        assert_eq!(
            escape_text("a & b < c > d \" '"),
            "a &amp; b &lt; c &gt; d \" '"
        );
        assert_eq!(
            escape_attr("a & b < c > d \" '"),
            "a &amp; b &lt; c &gt; d &quot; &apos;"
        );
        assert_eq!(escape_text("\t\n\r"), "&#9;&#10;&#13;");
        assert_eq!(escape_attr("\t\n\r"), "&#9;&#10;&#13;");
        // Emoji and other astral characters are preserved.
        assert_eq!(escape_text("中文😀👩‍👩‍👧‍👦"), "中文😀👩‍👩‍👧‍👦");
        assert_eq!(
            escape_text("]]> & <tag attr=\"x\">"),
            "]]&gt; &amp; &lt;tag attr=\"x\"&gt;"
        );
    }

    #[test]
    fn illegal_xml_1_0_characters_are_dropped_from_text_and_attributes() {
        let mut all_controls = String::new();
        for byte in 0x00u8..=0x1F {
            all_controls.push(char::from(byte));
        }
        all_controls.push('\u{7F}');
        all_controls.push('\u{FFFE}');
        all_controls.push('\u{FFFF}');
        let preserved = "A\tB\nC\rD & \"'<>\u{FFFD}😀\u{10FFFF}";
        let noisy = format!("{all_controls}{preserved}");
        // The three legal C0 whitespace controls survive from `all_controls`
        // (as references), 0x7F is legal in XML 1.0 and stays literal, and the
        // remaining controls plus U+FFFE/U+FFFF are dropped.
        let expected = format!(
            "&#9;&#10;&#13;\u{7F}A&#9;B&#10;C&#13;D &amp; \"'&lt;&gt;\u{FFFD}😀\u{10FFFF}"
        );
        assert_eq!(escape_text(&noisy), expected);
        // 0x7F is legal in XML 1.0 and must remain.
        assert!(escape_text("\u{7F}").contains('\u{7F}'));
        assert!(escape_attr("\u{1}\u{8}\u{B}\u{C}\u{FFFE}\u{FFFF}").is_empty());
        assert_eq!(escape_attr("ok\u{0}ok"), "okok");
    }

    #[test]
    fn p_attribute_contains_all_eight_reference_fields() {
        let msg = simple_message("x");
        assert_eq!(
            format_p(0.1234, &msg),
            "0.123,4,18,1193046,1700000000123,0,12345,0"
        );
        let p = format_p(12.3456, &msg);
        let fields: Vec<&str> = p.split(',').collect();
        assert_eq!(fields.len(), 8);
        assert_eq!(&fields[1..], ["4", "18", "1193046", "1700000000123", "0", "12345", "0"]);
        assert_eq!(fields[0], "12.346");
    }

    #[test]
    fn p_attribute_uses_receive_time_without_a_send_time_and_clamps_elapsed() {
        let msg = message("x", "u", 7, 0, 1, 25, None, 1_700_000_000_777);
        assert_eq!(
            format_p(0.5, &msg),
            "0.500,1,25,0,1700000000777,0,7,0"
        );
        assert!(format_p(-1.0, &msg).starts_with("0.000,"));
        assert!(format_p(f64::NAN, &msg).starts_with("0.000,"));
        assert!(format_p(f64::INFINITY, &msg).starts_with("0.000,"));
    }

    #[test]
    fn written_rows_round_trip_through_a_strict_xml_reader() {
        let directory = tempfile::tempdir().unwrap();
        let target = OutputTarget::Directory(directory.path().to_path_buf());
        let origin_ms = 1_700_000_000_000i64;
        let mut writer =
            XmlWriter::create_at(&target, "测试房间", 6, origin_ms, "20261228-015500").unwrap();
        assert_eq!(
            writer.file_path().file_name().unwrap(),
            "测试房间_20261228-015500.xml"
        );

        let first = message(
            "A & B <tag> \"quoted\" 'apos' ]]> \t tab\nline\r\n 😀 bad\u{1}\u{8}\u{FFFE}end",
            "名 <&>\"'\u{2}\n",
            12345,
            0x12_3456,
            4,
            18,
            Some(1_700_000_000_123),
            1_700_000_000_456,
        );
        let second = message("second", "u2", 7, 0xFF_FFFF, 1, 25, None, 1_700_000_000_999);
        writer.write_danmaku(&first).unwrap();
        writer.write_danmaku(&second).unwrap();
        writer.finalize().unwrap();
        assert_eq!(writer.messages(), 2);
        let path = writer.file_path().to_path_buf();
        drop(writer);

        let xml = std::fs::read_to_string(&path).unwrap();
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<i recording_start_time_ms=\"1700000000000\">\n"));
        assert!(xml.ends_with("</i>\n"));
        assert!(!xml.contains('\u{1}'));
        assert!(!xml.contains('\u{8}'));
        assert!(!xml.contains('\u{FFFE}'));
        // Rows stay on one physical line even with embedded CR/LF/tab.
        assert_eq!(xml.lines().count(), 5);

        let parsed = parse_xml(&xml);
        assert_eq!(parsed.origin.as_deref(), Some("1700000000000"));
        assert_eq!(parsed.rows.len(), 2);

        let row = &parsed.rows[0];
        assert_eq!(
            row.text,
            "A & B <tag> \"quoted\" 'apos' ]]> \t tab\nline\r\n 😀 badend"
        );
        assert_eq!(row.attr("user"), "名 <&>\"'\n");
        let fields: Vec<&str> = row.attr("p").split(',').collect();
        assert_eq!(fields.len(), 8);
        assert_eq!(&fields[1..], ["4", "18", "1193046", "1700000000123", "0", "12345", "0"]);
        let elapsed: f64 = fields[0].parse().unwrap();
        assert!((0.0..5.0).contains(&elapsed), "unexpected elapsed {elapsed}");

        let row = &parsed.rows[1];
        assert_eq!(row.text, "second");
        assert_eq!(row.attr("user"), "u2");
        let fields: Vec<&str> = row.attr("p").split(',').collect();
        assert_eq!(&fields[1..], ["1", "25", "16777215", "1700000000999", "0", "7", "0"]);
        let second_elapsed: f64 = fields[0].parse().unwrap();
        assert!(second_elapsed >= elapsed);
    }

    #[test]
    fn finalize_is_idempotent_and_drop_finalizes_when_forgotten() {
        let directory = tempfile::tempdir().unwrap();
        let target = OutputTarget::File(directory.path().join("explicit.xml"));

        // Finalized twice on purpose.
        let mut writer = XmlWriter::create_at(&target, "ignored", 1, 5, "unused").unwrap();
        writer.write_danmaku(&simple_message("x")).unwrap();
        writer.finalize().unwrap();
        writer.finalize().unwrap();
        let xml = std::fs::read_to_string(writer.file_path()).unwrap();
        assert_eq!(xml.matches("</i>").count(), 1);
        assert_eq!(parse_xml(&xml).rows.len(), 1);
        drop(writer);

        // Never finalized explicitly; Drop must close the document.
        let path = {
            let mut writer =
                XmlWriter::create_at(&target, "ignored", 1, 6, "unused").unwrap();
            writer.write_danmaku(&simple_message("dropped")).unwrap();
            writer.file_path().to_path_buf()
        };
        assert_ne!(path, directory.path().join("explicit.xml"));
        let xml = std::fs::read_to_string(&path).unwrap();
        assert!(xml.ends_with("</i>\n"));
        assert_eq!(parse_xml(&xml).origin.as_deref(), Some("6"));
        assert_eq!(parse_xml(&xml).rows[0].text, "dropped");

        // An empty session still produces a complete document with its origin.
        let empty_path = {
            let writer = XmlWriter::create_at(&target, "ignored", 1, 7, "unused").unwrap();
            writer.file_path().to_path_buf()
        };
        let xml = std::fs::read_to_string(&empty_path).unwrap();
        let parsed = parse_xml(&xml);
        assert_eq!(parsed.origin.as_deref(), Some("7"));
        assert!(parsed.rows.is_empty());
    }

    #[test]
    fn room_names_are_sanitized_for_file_systems() {
        assert_eq!(sanitize_room_name("测试/房间:名*?", 6), "测试_房间_名__");
        assert_eq!(sanitize_room_name("a<b>c:d\"e/f\\g|h?i*j", 6), "a_b_c_d_e_f_g_h_i_j");
        assert_eq!(sanitize_room_name("  padded  ", 6), "padded");
        assert_eq!(sanitize_room_name("a\u{1}b\tc\n", 6), "a_b_c");
        assert_eq!(sanitize_room_name("", 6), "room-6");
        assert_eq!(sanitize_room_name(" \t ", 6), "room-6");
        assert_eq!(sanitize_room_name("...", 6), "room-6");
        assert_eq!(sanitize_room_name("name. ", 6), "name");
        assert_eq!(sanitize_room_name("CON", 6), "_CON");
        assert_eq!(sanitize_room_name("con.txt", 6), "_con.txt");
        assert_eq!(sanitize_room_name("Lpt1", 6), "_Lpt1");
        assert_eq!(sanitize_room_name("COM0", 6), "COM0");
        assert_eq!(sanitize_room_name("console", 6), "console");

        let long = "长".repeat(300);
        let sanitized = sanitize_room_name(&long, 6);
        assert_eq!(sanitized.chars().count(), MAX_STEM_CHARS);
        // Truncation that leaves only trailing dots still yields a usable name.
        assert_eq!(sanitize_room_name(&format!("{}...", "x".repeat(80)), 6).len(), 80);
        let dots = sanitize_room_name(&format!("{}...", "x".repeat(79)), 6);
        assert_eq!(dots.chars().count(), 79);
        assert!(!dots.ends_with('.'));
    }

    #[test]
    fn explicit_file_targets_never_overwrite_and_get_numeric_suffixes() {
        let directory = tempfile::tempdir().unwrap();
        let target = OutputTarget::File(directory.path().join("capture.xml"));

        let (mut first, first_path) =
            reserve_capture_file(&target, "room", 1, "ignored").unwrap();
        first.write_all(b"first capture").unwrap();
        drop(first);
        let (mut second, second_path) =
            reserve_capture_file(&target, "room", 1, "ignored").unwrap();
        second.write_all(b"second capture").unwrap();
        drop(second);
        let (_, third_path) = reserve_capture_file(&target, "room", 1, "ignored").unwrap();

        assert_eq!(first_path, directory.path().join("capture.xml"));
        assert_eq!(second_path, directory.path().join("capture_2.xml"));
        assert_eq!(third_path, directory.path().join("capture_3.xml"));
        assert_eq!(std::fs::read(&first_path).unwrap(), b"first capture");
        assert_eq!(std::fs::read(&second_path).unwrap(), b"second capture");

        // Dotted stems keep all extensions and get the suffix on the stem.
        let dotted = OutputTarget::File(directory.path().join("capture.v1.xml"));
        fs::write(directory.path().join("capture.v1.xml"), b"existing").unwrap();
        let (_, path) = reserve_capture_file(&dotted, "room", 1, "ignored").unwrap();
        assert_eq!(path, directory.path().join("capture.v1_2.xml"));
        assert_eq!(
            std::fs::read(directory.path().join("capture.v1.xml")).unwrap(),
            b"existing"
        );

        // A file target without an extension simply gets the suffix appended.
        let extensionless = OutputTarget::File(directory.path().join("capture"));
        fs::write(directory.path().join("capture"), b"existing").unwrap();
        let (_, path) = reserve_capture_file(&extensionless, "room", 1, "ignored").unwrap();
        assert_eq!(path, directory.path().join("capture_2"));
    }

    #[test]
    fn directory_targets_use_sanitized_names_timestamps_and_collision_suffixes() {
        let directory = tempfile::tempdir().unwrap();
        let output = directory.path().join("nested").join("captures");
        let target = OutputTarget::Directory(output.clone());

        let (mut first, first_path) =
            reserve_capture_file(&target, "房间/一", 9, "20261228-015500").unwrap();
        first.write_all(b"a").unwrap();
        drop(first);
        let (mut second, second_path) =
            reserve_capture_file(&target, "房间/一", 9, "20261228-015500").unwrap();
        second.write_all(b"b").unwrap();
        drop(second);
        let (_, third_path) =
            reserve_capture_file(&target, "房间/一", 9, "20261228-015500").unwrap();
        let (_, next_second_path) =
            reserve_capture_file(&target, "房间/一", 9, "20261228-015501").unwrap();

        assert_eq!(first_path, output.join("房间_一_20261228-015500.xml"));
        assert_eq!(second_path, output.join("房间_一_20261228-015500_2.xml"));
        assert_eq!(third_path, output.join("房间_一_20261228-015500_3.xml"));
        assert_eq!(
            next_second_path,
            output.join("房间_一_20261228-015501.xml")
        );
        assert_eq!(std::fs::read(&first_path).unwrap(), b"a");
        assert_eq!(std::fs::read(&second_path).unwrap(), b"b");

        // An empty room name falls back to room-<id>.
        let (_, fallback) = reserve_capture_file(&target, "", 77, "20261228-015500").unwrap();
        assert_eq!(fallback.file_name().unwrap(), "room-77_20261228-015500.xml");
    }

    #[test]
    fn opening_a_writer_on_an_existing_file_keeps_the_original_intact() {
        let directory = tempfile::tempdir().unwrap();
        let existing = directory.path().join("existing.xml");
        fs::write(&existing, b"do not overwrite").unwrap();
        let target = OutputTarget::File(existing.clone());
        let mut writer = XmlWriter::create_at(&target, "room", 1, 123, "ignored").unwrap();
        writer.write_danmaku(&simple_message("new")).unwrap();
        writer.finalize().unwrap();

        assert_eq!(std::fs::read(&existing).unwrap(), b"do not overwrite");
        assert_eq!(
            writer.file_path(),
            directory.path().join("existing_2.xml")
        );
        let xml = std::fs::read_to_string(writer.file_path()).unwrap();
        assert_eq!(parse_xml(&xml).rows[0].text, "new");
    }

    #[test]
    fn suffix_helper_handles_edge_shapes() {
        assert_eq!(
            suffixed_path(Path::new("dir/capture.xml"), 2),
            PathBuf::from("dir/capture_2.xml")
        );
        assert_eq!(
            suffixed_path(Path::new("capture"), 3),
            PathBuf::from("capture_3")
        );
        assert_eq!(
            suffixed_path(Path::new("dir/.hidden"), 4),
            PathBuf::from("dir/.hidden_4")
        );
        assert_eq!(
            suffixed_path(Path::new("dir/a.b.c"), 5),
            PathBuf::from("dir/a.b_5.c")
        );
    }

    #[test]
    fn a_single_row_becomes_visible_via_the_timer_without_finalizing() {
        let directory = tempfile::tempdir().unwrap();
        let target = OutputTarget::File(directory.path().join("flush-timer.xml"));
        let mut writer = XmlWriter::create_at(&target, "room", 1, 123, "unused").unwrap();
        writer
            .write_danmaku(&simple_message("visible before finalize"))
            .unwrap();
        let path = writer.file_path().to_path_buf();
        // No further rows and no finalization: only the timer-driven flush can
        // make the row visible.
        std::thread::sleep(FLUSH_INTERVAL + Duration::from_millis(100));
        writer.flush_if_due().unwrap();
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(
            on_disk.contains("visible before finalize</d>"),
            "timer flush did not persist the row: {on_disk}"
        );
        assert!(
            !on_disk.contains("</i>"),
            "a timer flush must not finalize the document"
        );

        // No new rows: a second call is a no-op; finalization still closes it.
        writer.flush_if_due().unwrap();
        writer.finalize().unwrap();
        let finished = std::fs::read_to_string(&path).unwrap();
        assert!(finished.ends_with("</i>\n"));
        assert_eq!(parse_xml(&finished).rows.len(), 1);
    }
}
