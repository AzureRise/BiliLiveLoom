// BiliLiveLoom danmaku engine — independent implementation.
//
// The XML row layout and escaping/character-filtering rules follow biliup's
// danmaku crate (https://github.com/biliup/biliup,
// crates/danmaku/src/output/xml.rs), dual-licensed MIT OR Apache-2.0, and the
// Bilibili live XML conventions used by BililiveRecorder. No source code is
// copied verbatim. This file is part of BiliLiveLoom and is licensed
// GPL-3.0-or-later.

//! XML escaping and XML 1.0 character filtering for the segment XML writer.
//!
//! The per-segment document lifecycle (temp file, header, rows, seal, salvage)
//! lives in [`crate::segment`] and [`crate::row`]; this module only provides
//! the shared escaping rules. Characters that XML 1.0 cannot represent are
//! dropped; tabs, newlines and carriage returns are written as numeric
//! character references so each row stays on one physical line and round-trips
//! exactly.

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
pub(crate) fn escape_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    escape_into(&mut out, input, false);
    out
}

/// Escape a value for a double-quoted XML attribute.
pub(crate) fn escape_attr(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    escape_into(&mut out, input, true);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
