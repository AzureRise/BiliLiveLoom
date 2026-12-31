// BiliLiveLoom danmaku engine — independent implementation.
//
// The element/attribute layout follows BililiveRecorder's BasicDanmakuWriter.cs
// (d/gift/guard/sc) and the phase-0 design in docs/phase0-danmaku-binding.md
// (server_ts, ts_src, root flags, roomchange). Both were checked against the
// bundled DanmakuFactory 2.1.2: it renders d/gift/guard/sc from this shape and
// silently ignores roomchange and the extra attributes. This file is part of
// BiliLiveLoom and is licensed GPL-3.0-or-later.

//! DanmakuFactory/BililiveRecorder-compatible XML rows.
//!
//! This is the data layer a future segment-bound writer/actor needs. It is
//! deliberately free of file I/O, clocks and buffering:
//!
//! * [`DanmakuCaptureOptions`] selects which kinds are recorded and whether
//!   raw JSON and server timestamps are used.
//! * [`XmlRow::from_event`] deterministically converts a normalized
//!   [`DanmakuEvent`] at a caller-supplied host-relative offset into an
//!   [`XmlRow`], or explains why no row should be written (`NotRecordable` vs
//!   `DisabledKind`).
//! * [`XmlFlags`] mirrors the root flags and controls row rendering.
//! * [`XmlRow::to_xml`] renders one row; [`XmlHeader`] renders the document
//!   header/root start; [`render_document`] is a pure convenience that joins a
//!   header and rows for tests/tools.
//!
//! `elapsed_ms` is **host-relative placement** (`p[0]`/`ts`), measured from the
//! segment anchor by the caller. The platform send time is never used for
//! placement. Integer milliseconds are formatted as `{seconds}.{millis:03}`,
//! matching the phase-0 requirement and avoiding float rounding drift.
//!
//! Schema (verified against the references):
//!
//! ```xml
//! <d p="elapsed,type,size,color,ts,0,uid,0" user="..." ts_src="server|host" [raw="..."]>text</d>
//! <gift ts="..." uid="..." user="..." giftname="..." giftcount="..." [price="..."] [cointype="..."] [server_ts="..."] ts_src="..." [raw="..."] />
//! <guard ts="..." uid="..." user="..." level="..." count="..." [server_ts="..."] ts_src="..." [raw="..."] />
//! <sc ts="..." uid="..." user="..." price="..." time="..." [server_ts="..."] ts_src="..." [raw="..."]>text</sc>
//! <roomchange ts="..." title="..." area="..." parent_area="..." ts_src="..." [raw="..."] />
//! ```
//!
//! `ts_src` is written on every row: `"server"` exactly when
//! `server_timestamp` is enabled and the row has a plausible platform
//! timestamp, otherwise `"host"`. For `<d>`, `p[4]` is the server timestamp
//! when `ts_src="server"` and the host receive Unix time otherwise. Extended
//! rows always place by `ts` (host elapsed) and only include `server_ts` under
//! the same condition.

use crate::config::DanmakuCaptureOptions;
use crate::event::{DanmakuEvent, DanmakuEventKind};
use crate::xml::{escape_attr, escape_text};
use std::fmt::Write as _;

/// Root flags (and render controls) for one segment XML document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XmlFlags {
    /// Ordinary chat rows were enabled.
    pub chat: bool,
    /// `gift="1"`: gift rows were enabled when the segment opened.
    pub gift: bool,
    /// `super_chat="1"`: SuperChat rows were enabled.
    pub super_chat: bool,
    /// `guard="1"`: guard rows were enabled.
    pub guard: bool,
    /// `room_change="1"`: room-change rows were enabled.
    pub room_change: bool,
    /// `server_timestamp="1"`: platform timestamps are used in `p[4]` and
    /// `server_ts` when available; otherwise all rows use host time.
    pub server_timestamp: bool,
    /// `raw="1"`: bounded raw JSON attributes are emitted on rows.
    pub raw: bool,
}

impl Default for XmlFlags {
    fn default() -> Self {
        Self {
            chat: false,
            gift: false,
            super_chat: false,
            guard: false,
            room_change: false,
            server_timestamp: false,
            raw: false,
        }
    }
}

impl From<&DanmakuCaptureOptions> for XmlFlags {
    fn from(options: &DanmakuCaptureOptions) -> Self {
        Self {
            chat: options.chat,
            gift: options.gift,
            super_chat: options.super_chat,
            guard: options.guard,
            room_change: options.room_changes,
            server_timestamp: options.server_timestamp,
            raw: options.raw,
        }
    }
}

impl From<DanmakuCaptureOptions> for XmlFlags {
    fn from(options: DanmakuCaptureOptions) -> Self {
        Self::from(&options)
    }
}

impl DanmakuCaptureOptions {
    /// Root/row flags corresponding to these options.
    pub fn xml_flags(&self) -> XmlFlags {
        XmlFlags::from(self)
    }

    /// Whether an event kind should produce an XML row under these options.
    /// Non-recordable kinds (interaction, room status/stats) always return
    /// `false`.
    pub fn records_kind(&self, kind: &DanmakuEventKind) -> bool {
        match kind {
            DanmakuEventKind::Chat { .. } => self.chat,
            DanmakuEventKind::Gift { .. } => self.gift,
            DanmakuEventKind::GuardBuy { .. } => self.guard,
            DanmakuEventKind::SuperChat { .. } => self.super_chat,
            DanmakuEventKind::RoomChange { .. } => self.room_changes,
            DanmakuEventKind::Interact { .. }
            | DanmakuEventKind::RoomStatus { .. }
            | DanmakuEventKind::RoomStats { .. } => false,
        }
    }

    /// Whether this parsed event should produce an XML row. This does not
    /// change the event's `accepted`/`filtered_disabled_kind` accounting; the
    /// caller decides whether to inspect [`Self::records_kind`] first.
    pub fn records(&self, event: &DanmakuEvent) -> bool {
        event.is_xml_recordable() && self.records_kind(&event.kind)
    }
}

/// Why [`XmlRow::from_event`] did not produce a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowSkip {
    /// The event kind has no DanmakuFactory XML representation (interaction,
    /// room status, room statistics).
    NotRecordable,
    /// The kind is recordable but disabled by [`DanmakuCaptureOptions`]. Count
    /// it as `filtered_disabled_kind`, not as a failure.
    DisabledKind,
}

/// Kind-specific payload of an [`XmlRow`]. Generic sender/time/dedup fields
/// live on [`XmlRow`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XmlRowKind {
    /// `<d>` text chat: position (`mode`), font size and color feed `p`.
    Chat {
        text: String,
        /// `p[1]`: display mode (`1..=9` already validated).
        mode: u8,
        /// `p[2]`: font size.
        font_size: u32,
        /// `p[3]`: `0xRRGGBB` color.
        color: u32,
    },
    /// `<gift>`: BililiveRecorder's four required attributes plus optional
    /// price/coin metadata stored for consumers (only price/coin type are
    /// written, as optional attributes).
    Gift {
        gift_name: String,
        count: u32,
        price: Option<u64>,
        coin_type: Option<String>,
        total_coin: Option<u64>,
    },
    /// `<guard>`: level 1..=3, count, and the gift name/price kept in the data
    /// model (BililiveRecorder's element carries only ts/user/uid/level/count).
    Guard {
        guard_level: u8,
        count: u32,
        gift_name: String,
        price: Option<u64>,
    },
    /// `<sc>`: text content, price and display duration.
    SuperChat {
        text: String,
        price: u64,
        duration_seconds: u32,
    },
    /// `<roomchange>`: an extension element the phase-0 design adds;
    /// DanmakuFactory 2.1.2 accepts it without error and ignores it.
    RoomChange {
        title: String,
        area: String,
        parent_area: String,
    },
}

/// One DanmakuFactory/BililiveRecorder-compatible XML row.
///
/// All clocks are supplied by the caller: `elapsed_ms` is host-relative
/// placement; `host_timestamp_ms` is the host wall-clock receive time (used for
/// `<d>`'s `p[4]` fallback); `server_timestamp_ms` is the validated platform
/// timestamp, if any. No method reads a clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XmlRow {
    /// Element type and kind-specific payload.
    pub kind: XmlRowKind,
    /// Sender uid; `0` for room changes.
    pub uid: u64,
    /// Sender display name; empty for room changes.
    pub uname: String,
    /// Host-relative placement in integer milliseconds (segment anchor based).
    pub elapsed_ms: u64,
    /// Host wall-clock receive time in Unix milliseconds.
    pub host_timestamp_ms: i64,
    /// Validated platform send time in Unix milliseconds, when available.
    pub server_timestamp_ms: Option<i64>,
    /// Stable dedup key carried for the actor/stat layer. Not written to XML.
    pub dedup_key: String,
    /// Bounded raw JSON attribute (`info` for chat, `data` otherwise) when raw
    /// retention was active. Not written unless `XmlFlags::raw` is set.
    pub raw: Option<String>,
}

impl XmlRow {
    /// Convert a normalized event at `elapsed_ms` into an XML row, applying the
    /// capture options. The conversion is pure and deterministic.
    ///
    /// Returns [`RowSkip::NotRecordable`] for interaction/room-status kinds and
    /// [`RowSkip::DisabledKind`] when the kind is disabled by `options`.
    /// `raw` is copied only when `options.raw` is set and the event retained
    /// raw JSON at parse time.
    pub fn from_event(
        event: &DanmakuEvent,
        elapsed_ms: u64,
        options: &DanmakuCaptureOptions,
    ) -> Result<Self, RowSkip> {
        if !event.is_xml_recordable() {
            return Err(RowSkip::NotRecordable);
        }
        if !options.records_kind(&event.kind) {
            return Err(RowSkip::DisabledKind);
        }
        let (kind, uid, uname) = match &event.kind {
            DanmakuEventKind::Chat {
                text,
                uid,
                username,
                color,
                mode,
                font_size,
                ..
            } => (
                XmlRowKind::Chat {
                    text: text.clone(),
                    mode: *mode,
                    font_size: *font_size,
                    color: *color,
                },
                *uid,
                username.clone(),
            ),
            DanmakuEventKind::Gift {
                uid,
                username,
                gift_name,
                count,
                price,
                coin_type,
                total_coin,
                ..
            } => (
                XmlRowKind::Gift {
                    gift_name: gift_name.clone(),
                    count: *count,
                    price: *price,
                    coin_type: coin_type.clone(),
                    total_coin: *total_coin,
                },
                *uid,
                username.clone(),
            ),
            DanmakuEventKind::GuardBuy {
                uid,
                username,
                guard_level,
                count,
                gift_name,
                price,
                ..
            } => (
                XmlRowKind::Guard {
                    guard_level: *guard_level,
                    count: *count,
                    gift_name: gift_name.clone(),
                    price: *price,
                },
                *uid,
                username.clone(),
            ),
            DanmakuEventKind::SuperChat {
                uid,
                username,
                text,
                price,
                duration_seconds,
                ..
            } => (
                XmlRowKind::SuperChat {
                    text: text.clone(),
                    price: *price,
                    duration_seconds: *duration_seconds,
                },
                *uid,
                username.clone(),
            ),
            DanmakuEventKind::RoomChange {
                title,
                area,
                parent_area,
            } => (
                XmlRowKind::RoomChange {
                    title: title.clone(),
                    area: area.clone(),
                    parent_area: parent_area.clone(),
                },
                0,
                String::new(),
            ),
            _ => return Err(RowSkip::NotRecordable),
        };
        Ok(Self {
            kind,
            uid,
            uname,
            elapsed_ms,
            host_timestamp_ms: event.recv_unix_ms,
            server_timestamp_ms: event.server_ts_ms,
            dedup_key: event.dedup_key(),
            raw: if options.raw {
                event.raw.clone()
            } else {
                None
            },
        })
    }

    /// XML element name: `d`, `gift`, `guard`, `sc` or `roomchange`.
    pub fn element_name(&self) -> &'static str {
        match &self.kind {
            XmlRowKind::Chat { .. } => "d",
            XmlRowKind::Gift { .. } => "gift",
            XmlRowKind::Guard { .. } => "guard",
            XmlRowKind::SuperChat { .. } => "sc",
            XmlRowKind::RoomChange { .. } => "roomchange",
        }
    }

    /// `true` for a `<d>` chat row.
    pub fn is_chat(&self) -> bool {
        matches!(self.kind, XmlRowKind::Chat { .. })
    }

    /// `true` for a `<gift>` row (the `is-gift` flag for stats).
    pub fn is_gift(&self) -> bool {
        matches!(self.kind, XmlRowKind::Gift { .. })
    }

    /// `true` for a `<guard>` row (the `is-guard` flag for stats).
    pub fn is_guard(&self) -> bool {
        matches!(self.kind, XmlRowKind::Guard { .. })
    }

    /// `true` for an `<sc>` SuperChat row (the `is-SC` flag for stats).
    pub fn is_super_chat(&self) -> bool {
        matches!(self.kind, XmlRowKind::SuperChat { .. })
    }

    /// Alias for [`Self::is_super_chat`] using the XML element name (`sc`).
    pub fn is_sc(&self) -> bool {
        self.is_super_chat()
    }

    /// `true` for a `<roomchange>` row.
    pub fn is_room_change(&self) -> bool {
        matches!(self.kind, XmlRowKind::RoomChange { .. })
    }

    /// Text content of a chat or SuperChat row.
    pub fn text(&self) -> Option<&str> {
        match &self.kind {
            XmlRowKind::Chat { text, .. } | XmlRowKind::SuperChat { text, .. } => Some(text),
            _ => None,
        }
    }

    /// Render this row (including leading indentation and trailing newline).
    /// No file or clock access; attributes are emitted in a fixed order.
    pub fn to_xml(&self, flags: &XmlFlags) -> String {
        let mut out = String::new();
        self.write_xml(flags, &mut out);
        out
    }

    /// Append the rendered row to `out`. See [`Self::to_xml`].
    pub fn write_xml(&self, flags: &XmlFlags, out: &mut String) {
        // `ts_src` is always present; it is "server" only when the flag is on
        // AND the row actually has a plausible platform timestamp.
        let use_server = flags.server_timestamp && self.server_timestamp_ms.is_some();
        let ts_src = if use_server { "server" } else { "host" };
        let p4 = if use_server {
            self.server_timestamp_ms.unwrap_or(self.host_timestamp_ms)
        } else {
            self.host_timestamp_ms
        };
        let ts = format_elapsed_ms(self.elapsed_ms);

        let write_raw = |out: &mut String| {
            if flags.raw
                && let Some(raw) = &self.raw
            {
                out.push_str(" raw=\"");
                out.push_str(&escape_attr(raw));
                out.push('"');
            }
        };
        let write_server_ts = |out: &mut String| {
            if use_server
                && let Some(server) = self.server_timestamp_ms
            {
                let _ = write!(out, " server_ts=\"{server}\"");
            }
        };

        match &self.kind {
            XmlRowKind::Chat {
                text,
                mode,
                font_size,
                color,
            } => {
                out.push_str("  <d p=\"");
                let _ = write!(
                    out,
                    "{ts},{mode},{font_size},{color},{p4},0,{},0",
                    self.uid
                );
                out.push_str("\" user=\"");
                out.push_str(&escape_attr(&self.uname));
                out.push_str("\" ts_src=\"");
                out.push_str(ts_src);
                out.push('"');
                write_raw(out);
                out.push('>');
                out.push_str(&escape_text(text));
                out.push_str("</d>\n");
            }
            XmlRowKind::Gift {
                gift_name,
                count,
                price,
                coin_type,
                ..
            } => {
                out.push_str("  <gift ts=\"");
                out.push_str(&ts);
                let _ = write!(out, "\" uid=\"{}\" user=\"", self.uid);
                out.push_str(&escape_attr(&self.uname));
                out.push_str("\" giftname=\"");
                out.push_str(&escape_attr(gift_name));
                let _ = write!(out, "\" giftcount=\"{count}\"");
                if let Some(price) = price {
                    let _ = write!(out, " price=\"{price}\"");
                }
                if let Some(coin_type) = coin_type {
                    out.push_str(" cointype=\"");
                    out.push_str(&escape_attr(coin_type));
                    out.push('"');
                }
                write_server_ts(out);
                out.push_str(" ts_src=\"");
                out.push_str(ts_src);
                out.push('"');
                write_raw(out);
                out.push_str(" />\n");
            }
            XmlRowKind::Guard {
                guard_level,
                count,
                ..
            } => {
                out.push_str("  <guard ts=\"");
                out.push_str(&ts);
                let _ = write!(out, "\" uid=\"{}\" user=\"", self.uid);
                out.push_str(&escape_attr(&self.uname));
                let _ = write!(out, "\" level=\"{guard_level}\" count=\"{count}\"");
                write_server_ts(out);
                out.push_str(" ts_src=\"");
                out.push_str(ts_src);
                out.push('"');
                write_raw(out);
                out.push_str(" />\n");
            }
            XmlRowKind::SuperChat {
                text,
                price,
                duration_seconds,
            } => {
                out.push_str("  <sc ts=\"");
                out.push_str(&ts);
                let _ = write!(out, "\" uid=\"{}\" user=\"", self.uid);
                out.push_str(&escape_attr(&self.uname));
                let _ = write!(out, "\" price=\"{price}\" time=\"{duration_seconds}\"");
                write_server_ts(out);
                out.push_str(" ts_src=\"");
                out.push_str(ts_src);
                out.push('"');
                write_raw(out);
                out.push('>');
                out.push_str(&escape_text(text));
                out.push_str("</sc>\n");
            }
            XmlRowKind::RoomChange {
                title,
                area,
                parent_area,
            } => {
                out.push_str("  <roomchange ts=\"");
                out.push_str(&ts);
                out.push_str("\" title=\"");
                out.push_str(&escape_attr(title));
                out.push_str("\" area=\"");
                out.push_str(&escape_attr(area));
                out.push_str("\" parent_area=\"");
                out.push_str(&escape_attr(parent_area));
                out.push_str("\" ts_src=\"");
                out.push_str(ts_src);
                out.push('"');
                write_raw(out);
                out.push_str(" />\n");
            }
        }
    }
}

impl DanmakuEvent {
    /// Convenience wrapper around [`XmlRow::from_event`].
    pub fn to_xml_row(
        &self,
        elapsed_ms: u64,
        options: &DanmakuCaptureOptions,
    ) -> Result<XmlRow, RowSkip> {
        XmlRow::from_event(self, elapsed_ms, options)
    }
}

/// Root start tag and flags for one segment XML document.
///
/// The future segment writer writes [`Self::to_xml`] at open, appends
/// [`XmlRow`]s and finally `</i>\n`. `recording_start_time_ms` is the segment
/// anchor wall time, not the session origin or first row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XmlHeader {
    /// Segment open anchor in Unix milliseconds (`recording_start_time_ms`).
    pub recording_start_time_ms: i64,
    /// Bilibili room id.
    pub room_id: u64,
    /// Host `LiveSession` id.
    pub session_id: String,
    /// Host binding/segment id.
    pub segment_id: String,
    /// Root flags.
    pub flags: XmlFlags,
}

impl XmlHeader {
    /// Render the XML declaration and root start tag, ending with a newline.
    pub fn to_xml(&self) -> String {
        let mut out = String::new();
        self.write_xml(&mut out);
        out
    }

    /// Append the XML declaration and root start tag to `out`.
    pub fn write_xml(&self, out: &mut String) {
        let flags = &self.flags;
        let _ = writeln!(
            out,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>"
        );
        let _ = write!(
            out,
            "<i recording_start_time_ms=\"{}\" room_id=\"{}\" session_id=\"",
            self.recording_start_time_ms, self.room_id
        );
        out.push_str(&escape_attr(&self.session_id));
        out.push_str("\" segment_id=\"");
        out.push_str(&escape_attr(&self.segment_id));
        let _ = writeln!(
            out,
            "\" loom_version=\"1\" chat=\"{}\" gift=\"{}\" super_chat=\"{}\" guard=\"{}\" room_change=\"{}\" server_timestamp=\"{}\" raw=\"{}\">",
            flag(flags.chat),
            flag(flags.gift),
            flag(flags.super_chat),
            flag(flags.guard),
            flag(flags.room_change),
            flag(flags.server_timestamp),
            flag(flags.raw),
        );
    }
}

fn flag(value: bool) -> u8 {
    u8::from(value)
}

/// Render a complete document from a header and already-selected rows.
///
/// This is a pure convenience for tests/tools. The future streaming writer
/// writes the header and rows incrementally and seals with `</i>\n`; it must
/// not buffer the whole segment in memory. Rows are rendered with
/// `header.flags`; callers must have applied [`DanmakuCaptureOptions`] when
/// building rows.
pub fn render_document(header: &XmlHeader, rows: &[XmlRow]) -> String {
    let mut out = header.to_xml();
    for row in rows {
        row.write_xml(&header.flags, &mut out);
    }
    out.push_str("</i>\n");
    out
}

/// Format host-relative integer milliseconds as seconds with exactly three
/// fractional digits: `1234 -> "1.234"`, `0 -> "0.000"`.
fn format_elapsed_ms(elapsed_ms: u64) -> String {
    format!("{}.{:03}", elapsed_ms / 1000, elapsed_ms % 1000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{RawRetention, ReceiveStamp, parse_notification};
    use quick_xml::Reader;
    use quick_xml::events::Event;

    #[derive(Debug, Default, PartialEq, Eq)]
    struct Parsed {
        name: String,
        attrs: Vec<(String, String)>,
        text: String,
    }

    impl Parsed {
        fn attr(&self, key: &str) -> &str {
            self.attrs
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.as_str())
                .unwrap_or_else(|| panic!("missing attribute {key} on <{}>", self.name))
        }

    }

    /// Strictly parse a document and return its top-level rows. Any malformed
    /// XML reference or unexpected nesting fails the test.
    fn parse_rows(xml: &str) -> Vec<Parsed> {
        let mut reader = Reader::from_str(xml);
        let mut rows: Vec<Parsed> = Vec::new();
        let mut current: Option<Parsed> = None;
        let mut saw_root = false;
        let mut saw_root_end = false;
        loop {
            match reader.read_event() {
                Ok(Event::Start(element)) => {
                    let name = String::from_utf8(element.name().as_ref().to_vec()).unwrap();
                    let attrs = attributes(&element);
                    match name.as_str() {
                        "i" => {
                            assert!(!saw_root, "duplicate root");
                            saw_root = true;
                        }
                        _ => {
                            assert!(current.is_none(), "nested row <{name}>");
                            assert!(saw_root, "row outside root");
                            current = Some(Parsed {
                                name,
                                attrs,
                                text: String::new(),
                            });
                        }
                    }
                }
                Ok(Event::Empty(element)) => {
                    let name = String::from_utf8(element.name().as_ref().to_vec()).unwrap();
                    assert_ne!(name, "i", "root must not be empty");
                    assert!(saw_root, "row outside root");
                    assert!(current.is_none(), "nested row <{name}>");
                    rows.push(Parsed {
                        name,
                        attrs: attributes(&element),
                        text: String::new(),
                    });
                }
                Ok(Event::Text(text)) => {
                    let decoded = text.decode().expect("valid text encoding");
                    if let Some(row) = current.as_mut() {
                        row.text.push_str(&decoded);
                    } else {
                        // The writer emits newlines between rows; no other
                        // document-level text is allowed.
                        assert!(
                            decoded.trim().is_empty(),
                            "unexpected text outside a row: {decoded:?}"
                        );
                    }
                }
                Ok(Event::GeneralRef(reference)) => {
                    let character = match reference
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
                    let row = current.as_mut().expect("entity outside a row");
                    row.text.push(character);
                }
                Ok(Event::End(element)) => {
                    let name = String::from_utf8(element.name().as_ref().to_vec()).unwrap();
                    if name == "i" {
                        assert!(current.is_none(), "root closed inside a row");
                        saw_root_end = true;
                    } else {
                        let row = current.take().expect("closing row without open row");
                        assert_eq!(row.name, name);
                        rows.push(row);
                    }
                }
                Ok(Event::Decl(_)) => {}
                Ok(Event::Eof) => break,
                Ok(other) => panic!("unexpected XML event: {other:?}"),
                Err(error) => panic!("XML parse failed: {error}\n{xml}"),
            }
        }
        assert!(current.is_none(), "unclosed row");
        assert!(saw_root && saw_root_end, "missing root");
        rows
    }

    fn attributes(element: &quick_xml::events::BytesStart<'_>) -> Vec<(String, String)> {
        element
            .attributes()
            .map(|attribute| {
                let attribute = attribute.expect("valid attribute");
                let key = String::from_utf8(attribute.key.as_ref().to_vec()).unwrap();
                let value = attribute
                    .normalized_value(quick_xml::XmlVersion::Explicit1_0)
                    .expect("valid attribute escape")
                    .into_owned();
                (key, value)
            })
            .collect()
    }

    fn stamp() -> ReceiveStamp {
        ReceiveStamp::new(500, 1_767_000_001_200)
    }

    fn event(value: serde_json::Value, raw: RawRetention) -> DanmakuEvent {
        parse_notification(&serde_json::to_vec(&value).unwrap(), &stamp(), raw)
            .into_event()
            .expect("fixture should parse")
    }

    fn chat_event(text: &str, sent_at_ms: Option<i64>) -> DanmakuEvent {
        event(
            serde_json::json!({
                "cmd": "DANMU_MSG",
                "info": [
                    [0, 1, 25, 0xFF_FFFF, sent_at_ms.unwrap_or(0), 0, 0, "x"],
                    text,
                    [12345, "alice", 0, 0]
                ]
            }),
            RawRetention::off(),
        )
    }

    fn all_options() -> DanmakuCaptureOptions {
        DanmakuCaptureOptions {
            chat: true,
            gift: true,
            super_chat: true,
            guard: true,
            room_changes: true,
            server_timestamp: true,
            raw: false,
        }
    }

    fn sample_gift() -> serde_json::Value {
        serde_json::json!({
            "cmd": "SEND_GIFT",
            "data": {
                "uid": 12345,
                "uname": "alice",
                "giftName": "辣条",
                "num": 1,
                "price": 100,
                "coin_type": "gold",
                "total_coin": 100,
                "tid": "gift-tid-1",
                "timestamp": 1_767_000_005
            }
        })
    }

    fn sample_guard() -> serde_json::Value {
        serde_json::json!({
            "cmd": "GUARD_BUY",
            "data": {
                "uid": 12345,
                "username": "alice",
                "guard_level": 3,
                "num": 1,
                "price": 198000,
                "gift_name": "舰长",
                "start_time": 1_767_000_006
            }
        })
    }

    fn sample_sc() -> serde_json::Value {
        serde_json::json!({
            "cmd": "SUPER_CHAT_MESSAGE",
            "data": {
                "uid": 12345,
                "user_info": {"uname": "alice"},
                "message": "super chat text",
                "price": 30,
                "time": 60,
                "id": 99,
                "start_time": 1_767_000_007
            }
        })
    }

    fn sample_room_change() -> serde_json::Value {
        serde_json::json!({
            "cmd": "ROOM_CHANGE",
            "data": {
                "title": "new title",
                "area_name": "虚拟主播",
                "parent_area_name": "娱乐"
            }
        })
    }

    #[test]
    fn defaults_disable_all_kinds_in_options_and_xml_flags() {
        let options = DanmakuCaptureOptions::default();
        assert!(!options.chat);
        assert!(!options.gift);
        assert!(!options.super_chat);
        assert!(!options.guard);
        assert!(!options.room_changes);
        assert!(options.server_timestamp);
        assert!(!options.raw);
        let flags = options.xml_flags();
        assert_eq!(
            flags,
            XmlFlags {
                chat: false,
                gift: false,
                super_chat: false,
                guard: false,
                room_change: false,
                server_timestamp: true,
                raw: false,
            }
        );
        assert_eq!(XmlFlags::from(options), flags);
        assert!(options.raw_retention() == RawRetention::off());
        let with_raw = DanmakuCaptureOptions {
            raw: true,
            ..options
        };
        assert!(with_raw.raw_retention().enabled);
    }

    #[test]
    fn options_filter_kinds_and_distinguish_disabled_from_unrecordable() {
        let options = DanmakuCaptureOptions::default();
        let chat = chat_event("hello", None);
        assert!(!options.records(&chat));
        assert_eq!(XmlRow::from_event(&chat, 0, &options), Err(RowSkip::DisabledKind));
        let chat_only = DanmakuCaptureOptions { chat: true, ..options };
        assert!(chat_only.records(&chat));
        assert!(XmlRow::from_event(&chat, 0, &chat_only).is_ok());

        let gift = event(sample_gift(), RawRetention::off());
        assert!(!options.records(&gift), "gift defaults to disabled");
        assert_eq!(
            XmlRow::from_event(&gift, 0, &options),
            Err(RowSkip::DisabledKind)
        );
        assert_eq!(gift.to_xml_row(0, &options), Err(RowSkip::DisabledKind));
        let enabled = DanmakuCaptureOptions {
            gift: true,
            ..options
        };
        assert!(enabled.records(&gift));
        assert!(XmlRow::from_event(&gift, 0, &enabled).is_ok());

        assert!(!enabled.records(&chat));
        assert!(!chat_only.records(&gift));
        let interact = event(
            serde_json::json!({"cmd": "INTERACT_WORD", "data": {"uid": 1, "uname": "u", "msg_type": 2}}),
            RawRetention::off(),
        );
        assert!(!options.records(&interact));
        assert_eq!(
            XmlRow::from_event(&interact, 0, &DanmakuCaptureOptions {
                gift: true,
                ..options
            }),
            Err(RowSkip::NotRecordable)
        );
        assert_eq!(interact.to_xml_row(0, &options), Err(RowSkip::NotRecordable));
    }

    #[test]
    fn integer_milliseconds_format_without_float_drift() {
        assert_eq!(format_elapsed_ms(0), "0.000");
        assert_eq!(format_elapsed_ms(1), "0.001");
        assert_eq!(format_elapsed_ms(999), "0.999");
        assert_eq!(format_elapsed_ms(1_000), "1.000");
        assert_eq!(format_elapsed_ms(1_234), "1.234");
        assert_eq!(format_elapsed_ms(60_005), "60.005");
        assert_eq!(format_elapsed_ms(86_399_999), "86399.999");
    }

    #[test]
    fn chat_row_matches_the_reference_p_layout_and_server_timestamp_rules() {
        let options = all_options();
        // Server timestamp present and flag on: p[4] is server time.
        let with_server = chat_event("hello", Some(1_767_000_001_000));
        let row = XmlRow::from_event(&with_server, 0, &options).unwrap();
        assert!(row.is_chat());
        assert_eq!(row.element_name(), "d");
        assert_eq!(row.uid, 12345);
        assert_eq!(row.uname, "alice");
        assert_eq!(row.text(), Some("hello"));
        assert_eq!(row.host_timestamp_ms, 1_767_000_001_200);
        assert_eq!(row.server_timestamp_ms, Some(1_767_000_001_000));
        assert_eq!(row.dedup_key, with_server.dedup_key());
        assert_eq!(
            row.to_xml(&options.xml_flags()),
            "  <d p=\"0.000,1,25,16777215,1767000001000,0,12345,0\" user=\"alice\" ts_src=\"server\">hello</d>\n"
        );

        // Same row but the server timestamp option is off: host time in p[4].
        let off = DanmakuCaptureOptions {
            server_timestamp: false,
            ..options
        };
        assert_eq!(
            row.to_xml(&off.xml_flags()),
            "  <d p=\"0.000,1,25,16777215,1767000001200,0,12345,0\" user=\"alice\" ts_src=\"host\">hello</d>\n"
        );

        // No plausible server timestamp: host time even when the flag is on.
        let no_server = chat_event("hello", None);
        let row = XmlRow::from_event(&no_server, 1_234, &options).unwrap();
        assert_eq!(
            row.to_xml(&options.xml_flags()),
            "  <d p=\"1.234,1,25,16777215,1767000001200,0,12345,0\" user=\"alice\" ts_src=\"host\">hello</d>\n"
        );
    }

    #[test]
    fn extended_rows_match_the_phase_zero_example() {
        let stamp = ReceiveStamp::new(0, 1_767_000_010_000);
        let options = all_options();
        let rows = vec![
            XmlRow::from_event(
                &parse_notification(
                    br#"{"cmd":"DANMU_MSG","info":[[0,1,25,16777215,1767000001200],"hello",[12345,"alice"]]}"#,
                    &stamp,
                    RawRetention::off(),
                )
                .into_event()
                .unwrap(),
                0,
                &options,
            )
            .unwrap(),
            XmlRow::from_event(&event(sample_gift(), RawRetention::off()), 1_234, &options).unwrap(),
            XmlRow::from_event(&event(sample_guard(), RawRetention::off()), 2_000, &options).unwrap(),
            XmlRow::from_event(&event(sample_sc(), RawRetention::off()), 3_500, &options).unwrap(),
            XmlRow::from_event(&event(sample_room_change(), RawRetention::off()), 4_000, &options)
                .unwrap(),
        ];
        let gift = rows[1].to_xml(&options.xml_flags());
        // Gift includes the optional price/cointype attributes (the phase-0
        // example payload happened to omit them).
        assert_eq!(
            gift,
            "  <gift ts=\"1.234\" uid=\"12345\" user=\"alice\" giftname=\"辣条\" giftcount=\"1\" price=\"100\" cointype=\"gold\" server_ts=\"1767000005000\" ts_src=\"server\" />\n"
        );
        assert_eq!(
            rows[2].to_xml(&options.xml_flags()),
            "  <guard ts=\"2.000\" uid=\"12345\" user=\"alice\" level=\"3\" count=\"1\" server_ts=\"1767000006000\" ts_src=\"server\" />\n"
        );
        assert_eq!(
            rows[3].to_xml(&options.xml_flags()),
            "  <sc ts=\"3.500\" uid=\"12345\" user=\"alice\" price=\"30\" time=\"60\" server_ts=\"1767000007000\" ts_src=\"server\">super chat text</sc>\n"
        );
        assert_eq!(
            rows[4].to_xml(&options.xml_flags()),
            "  <roomchange ts=\"4.000\" title=\"new title\" area=\"虚拟主播\" parent_area=\"娱乐\" ts_src=\"host\" />\n"
        );
        assert!(rows[1].is_gift() && !rows[1].is_guard() && !rows[1].is_super_chat());
        assert!(rows[2].is_guard() && !rows[2].is_gift());
        assert!(rows[3].is_super_chat() && !rows[3].is_gift());
        assert!(rows[4].is_room_change() && rows[4].text().is_none());
        assert_eq!(rows[3].text(), Some("super chat text"));
        assert_eq!(rows[1].element_name(), "gift");
        assert_eq!(rows[2].element_name(), "guard");
        assert_eq!(rows[3].element_name(), "sc");
        assert_eq!(rows[4].element_name(), "roomchange");
        // Room changes have no user; the optional kind payload still carries
        // fields that are not written as attributes.
        assert_eq!(rows[2].uid, 12345);
        assert_eq!(rows[4].uid, 0);
        match &rows[1].kind {
            XmlRowKind::Gift { total_coin, .. } => assert_eq!(*total_coin, Some(100)),
            other => panic!("unexpected kind {other:?}"),
        }
        match &rows[2].kind {
            XmlRowKind::Guard {
                gift_name, price, ..
            } => {
                assert_eq!(gift_name, "舰长");
                assert_eq!(*price, Some(198_000));
            }
            other => panic!("unexpected kind {other:?}"),
        }
        // Disabling server timestamps removes server_ts everywhere but keeps
        // the extension rows well-formed with ts_src="host".
        let off = DanmakuCaptureOptions {
            server_timestamp: false,
            ..options
        };
        let flags = off.xml_flags();
        let gift_off = rows[1].to_xml(&flags);
        assert_eq!(
            gift_off,
            "  <gift ts=\"1.234\" uid=\"12345\" user=\"alice\" giftname=\"辣条\" giftcount=\"1\" price=\"100\" cointype=\"gold\" ts_src=\"host\" />\n"
        );
        assert!(!rows[3].to_xml(&flags).contains("server_ts"));
        assert!(!rows[4].to_xml(&flags).contains("server_ts"));
        assert!(rows[4].to_xml(&flags).contains("ts_src=\"host\""));
    }

    #[test]
    fn header_contains_anchor_identity_and_flags() {
        let header = XmlHeader {
            recording_start_time_ms: 1_767_000_004_321,
            room_id: 5_440,
            session_id: "session-1".to_owned(),
            segment_id: "segment-1".to_owned(),
            flags: all_options().xml_flags(),
        };
        assert_eq!(
            header.to_xml(),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<i recording_start_time_ms=\"1767000004321\" room_id=\"5440\" session_id=\"session-1\" segment_id=\"segment-1\" loom_version=\"1\" chat=\"1\" gift=\"1\" super_chat=\"1\" guard=\"1\" room_change=\"1\" server_timestamp=\"1\" raw=\"0\">\n"
        );
        let mut out = String::new();
        header.write_xml(&mut out);
        assert_eq!(out, header.to_xml());

        let disabled = XmlHeader {
            session_id: "a&b<c>\"d\"".to_owned(),
            segment_id: "seg'&".to_owned(),
            flags: XmlFlags::default(),
            ..header
        };
        let xml = disabled.to_xml();
        assert!(xml.contains("session_id=\"a&amp;b&lt;c&gt;&quot;d&quot;\""));
        assert!(xml.contains("segment_id=\"seg&apos;&amp;\""));
        assert!(xml.contains("chat=\"0\" gift=\"0\" super_chat=\"0\" guard=\"0\" room_change=\"0\" server_timestamp=\"0\" raw=\"0\""));
    }

    #[test]
    fn escaping_and_illegal_xml_characters_round_trip_through_a_strict_reader() {
        let mut dirty = String::from("A & B <tag> \"q\" 'a' ]]> \t tab\nline\r\n 😀");
        dirty.push('\u{1}');
        dirty.push('\u{8}');
        dirty.push('\u{FFFE}');
        dirty.push_str("end");
        let value = serde_json::json!({
            "cmd": "DANMU_MSG",
            "info": [[0, 1, 25, 0xFF_FFFF, 1_767_000_001_000i64], dirty, [12345, "名 <&>\"'\u{2}\n"]]
        });
        let options = all_options();
        let row = XmlRow::from_event(&event(value, RawRetention::off()), 1_234, &options).unwrap();
        let xml = row.to_xml(&options.xml_flags());
        assert!(!xml.contains('\u{1}') && !xml.contains('\u{8}') && !xml.contains('\u{FFFE}'));
        // One physical line per row: embedded CR/LF/tab are character
        // references, not literal line breaks.
        assert_eq!(xml.lines().count(), 1);
        let parsed = parse_rows(&row_doc(&xml));
        assert_eq!(parsed.len(), 1);
        assert_eq!(
            parsed[0].text,
            "A & B <tag> \"q\" 'a' ]]> \t tab\nline\r\n 😀end"
        );
        assert_eq!(parsed[0].attr("user"), "名 <&>\"'\n");
        let p: Vec<&str> = parsed[0].attr("p").split(',').collect();
        assert_eq!(p.len(), 8);
        assert_eq!(p[0], "1.234");
        assert_eq!(&p[1..], ["1", "25", "16777215", "1767000001000", "0", "12345", "0"]);
    }

    fn row_doc(row_xml: &str) -> String {
        let header = XmlHeader {
            recording_start_time_ms: 1_767_000_004_321,
            room_id: 1,
            session_id: "s".to_owned(),
            segment_id: "g".to_owned(),
            flags: all_options().xml_flags(),
        };
        format!("{}{row_xml}</i>\n", header.to_xml())
    }

    #[test]
    fn attributes_of_all_row_kinds_are_escaped() {
        let options = all_options();
        let hostile = "a&b<c>\"d\"'e'\t\n";
        let gift = event(
            serde_json::json!({
                "cmd": "SEND_GIFT",
                "data": {
                    "uid": 1,
                    "uname": hostile,
                    "giftName": hostile,
                    "num": 1,
                    "coin_type": hostile,
                    "timestamp": 1_767_000_005
                }
            }),
            RawRetention::bounded(8_192),
        );
        assert!(gift.raw.is_some());
        let mut with_raw = options;
        with_raw.raw = true;
        let row = XmlRow::from_event(&gift, 1_234, &with_raw).unwrap();
        let xml = row.to_xml(&with_raw.xml_flags());
        assert_eq!(xml.lines().count(), 1);
        let doc = row_doc(&xml);
        let parsed = parse_rows(&doc);
        assert_eq!(parsed[0].attr("user"), hostile);
        assert_eq!(parsed[0].attr("giftname"), hostile);
        assert_eq!(parsed[0].attr("cointype"), hostile);
        let raw = parsed[0].attr("raw");
        assert!(raw.starts_with('{') && raw.contains("\"uid\":1"));
        assert!(raw.contains("\"giftName\":\"a&b<c>\\\"d\\\"'e'\\t\\n\""), "raw: {raw}");
        // The raw attribute is omitted when the option is off or the parser did
        // not retain raw.
        let row = XmlRow::from_event(&gift, 1_234, &options).unwrap();
        assert!(!row.to_xml(&options.xml_flags()).contains(" raw="));
        let gift_no_raw = event(sample_gift(), RawRetention::off());
        let row = XmlRow::from_event(&gift_no_raw, 1_234, &with_raw).unwrap();
        assert!(!row.to_xml(&with_raw.xml_flags()).contains(" raw="));

        // Guard user/level and SC text/user, room-change title/area/parent.
        let guard = event(
            serde_json::json!({
                "cmd": "GUARD_BUY",
                "data": {"uid": 1, "username": hostile, "guard_level": 3, "num": 1}
            }),
            RawRetention::off(),
        );
        let xml = XmlRow::from_event(&guard, 2_000, &options)
            .unwrap()
            .to_xml(&options.xml_flags());
        assert_eq!(parse_rows(&row_doc(&xml))[0].attr("user"), hostile);

        let sc = event(
            serde_json::json!({
                "cmd": "SUPER_CHAT_MESSAGE",
                "data": {
                    "uid": 1,
                    "user_info": {"uname": hostile},
                    "message": hostile,
                    "price": 30,
                    "time": 60
                }
            }),
            RawRetention::off(),
        );
        let xml = XmlRow::from_event(&sc, 3_000, &options)
            .unwrap()
            .to_xml(&options.xml_flags());
        let parsed = parse_rows(&row_doc(&xml));
        assert_eq!(parsed[0].attr("user"), hostile);
        assert_eq!(parsed[0].text, "a&b<c>\"d\"'e'\t\n");

        let room = event(
            serde_json::json!({
                "cmd": "ROOM_CHANGE",
                "data": {"title": hostile, "area_name": hostile, "parent_area_name": hostile}
            }),
            RawRetention::off(),
        );
        let xml = XmlRow::from_event(&room, 4_000, &options)
            .unwrap()
            .to_xml(&options.xml_flags());
        assert_eq!(parse_rows(&row_doc(&xml))[0].attr("title"), hostile);
        assert_eq!(parse_rows(&row_doc(&xml))[0].attr("area"), hostile);
        assert_eq!(parse_rows(&row_doc(&xml))[0].attr("parent_area"), hostile);
    }

    #[test]
    fn render_document_produces_a_closed_document_with_mixed_rows() {
        let options = all_options();
        let rows = vec![
            XmlRow::from_event(&chat_event("hello & <world>", Some(1_767_000_001_000)), 0, &options)
                .unwrap(),
            XmlRow::from_event(&event(sample_gift(), RawRetention::off()), 1_234, &options).unwrap(),
            XmlRow::from_event(&event(sample_guard(), RawRetention::off()), 2_000, &options).unwrap(),
            XmlRow::from_event(&event(sample_sc(), RawRetention::off()), 3_500, &options).unwrap(),
            XmlRow::from_event(&event(sample_room_change(), RawRetention::off()), 4_000, &options)
                .unwrap(),
        ];
        let header = XmlHeader {
            recording_start_time_ms: 1_767_000_000_000,
            room_id: 5_440,
            session_id: "session".to_owned(),
            segment_id: "segment".to_owned(),
            flags: options.xml_flags(),
        };
        let xml = render_document(&header, &rows);
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<i "));
        assert!(xml.ends_with("</i>\n"));
        let parsed = parse_rows(&xml);
        let names: Vec<&str> = parsed.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, ["d", "gift", "guard", "sc", "roomchange"]);
        assert_eq!(parsed[0].text, "hello & <world>");
        assert_eq!(parsed[0].attr("p"), "0.000,1,25,16777215,1767000001000,0,12345,0");
        // p[0]/ts are non-decreasing when rows are supplied in order.
        let times: Vec<f64> = parsed
            .iter()
            .map(|row| {
                let raw = if row.name == "d" {
                    row.attr("p").split(',').next().unwrap()
                } else {
                    row.attr("ts")
                };
                raw.parse::<f64>().unwrap()
            })
            .collect();
        assert!(times.windows(2).all(|pair| pair[0] <= pair[1]), "{times:?}");
    }

    #[test]
    fn empty_document_is_still_closed_and_header_flags_describe_disabled_kinds() {
        let options = DanmakuCaptureOptions {
            chat: false,
            gift: false,
            super_chat: false,
            guard: false,
            room_changes: false,
            server_timestamp: true,
            raw: false,
        };
        let header = XmlHeader {
            recording_start_time_ms: 1,
            room_id: 2,
            session_id: "s".to_owned(),
            segment_id: "b".to_owned(),
            flags: options.xml_flags(),
        };
        let xml = render_document(&header, &[]);
        assert_eq!(xml.matches("</i>").count(), 1);
        assert!(xml.contains("chat=\"0\" gift=\"0\" super_chat=\"0\" guard=\"0\" room_change=\"0\" server_timestamp=\"1\" raw=\"0\""));
        assert!(parse_rows(&xml).is_empty());
    }

    #[test]
    fn gift_price_cointype_are_optional_and_guard_uses_only_reference_attributes() {
        let options = all_options();
        let gift = event(
            serde_json::json!({
                "cmd": "SEND_GIFT",
                "data": {"uid": 1, "uname": "u", "giftName": "g", "num": 3, "timestamp": 1_767_000_005}
            }),
            RawRetention::off(),
        );
        let xml = XmlRow::from_event(&gift, 5_000, &options)
            .unwrap()
            .to_xml(&options.xml_flags());
        assert_eq!(
            xml,
            "  <gift ts=\"5.000\" uid=\"1\" user=\"u\" giftname=\"g\" giftcount=\"3\" server_ts=\"1767000005000\" ts_src=\"server\" />\n"
        );
        let guard_xml = XmlRow::from_event(&event(sample_guard(), RawRetention::off()), 5_000, &options)
            .unwrap()
            .to_xml(&options.xml_flags());
        // The guard data model keeps gift_name/price, but the BililiveRecorder
        // element intentionally carries only ts/user/uid/level/count (+ our
        // server_ts/ts_src extension).
        assert!(!guard_xml.contains("giftname"));
        assert!(!guard_xml.contains("price"));
    }
}
