// BiliLiveLoom danmaku engine — independent implementation.
//
// Bilibili packet framing and bounded zlib decoding concepts follow biliup's
// danmaku crate (https://github.com/biliup/biliup,
// crates/danmaku/src/protocols/bilibili.rs), dual-licensed MIT OR Apache-2.0.
// No source code is copied verbatim. This file is part of BiliLiveLoom and is
// licensed GPL-3.0-or-later.

//! Bilibili live danmaku binary protocol.
//!
//! Every packet starts with a 16-byte big-endian header:
//!
//! | offset | size | field |
//! |--------|------|-------|
//! | 0      | 4    | total packet length, including the header |
//! | 4      | 2    | header length (16 for the packets we send) |
//! | 6      | 2    | protocol version |
//! | 8      | 4    | operation code |
//! | 12     | 4    | sequence number (1 for the packets we send) |
//!
//! Version `0`/`1` leaves are directly readable (JSON notifications or a
//! big-endian popularity counter). Version `2` carries a zlib stream whose
//! decompressed bytes are themselves a sequence of packets and are decoded
//! recursively. We ask for `protover: 2` in the auth payload. Version `3`
//! (Brotli) and unknown versions are skipped: they are never requested, and
//! skipping them keeps a protocol surprise from discarding a whole capture.
//!
//! Decoding is bounded at every level: input size, per-packet size, nesting
//! depth, total decompressed bytes per WebSocket message and the number of
//! packets visited. Every failure is reported as a typed [`ProtocolError`] so
//! the recorder can drop a corrupt connection instead of spinning on it.

use crate::config::DanmakuIdentity;
use flate2::{Decompress, FlushDecompress, Status};
use serde_json::json;
use std::fmt;

/// Size of the fixed part of a Bilibili packet header.
pub const HEADER_LEN: usize = 16;

/// Client heartbeat operation.
pub const OP_HEARTBEAT: u32 = 2;
/// Server heartbeat reply operation (body: four-byte popularity count).
pub const OP_HEARTBEAT_REPLY: u32 = 3;
/// Server notification operation (body: JSON when uncompressed).
pub const OP_NOTIFICATION: u32 = 5;
/// Client authentication operation.
pub const OP_AUTH: u32 = 7;
/// Server authentication reply operation (body: `{"code":0}` on success).
pub const OP_AUTH_REPLY: u32 = 8;

/// Uncompressed JSON packet version (used by auth/heartbeat replies and raw
/// notifications).
pub const PROTOCOL_VERSION_RAW_JSON: u16 = 0;
/// Uncompressed "popularity" packet version (heartbeat replies).
pub const PROTOCOL_VERSION_POPULARITY: u16 = 1;
/// zlib-compressed packet version; the decompressed bytes hold more packets.
pub const PROTOCOL_VERSION_ZLIB: u16 = 2;
/// Brotli-compressed packet version. Never requested by this crate and skipped
/// during decoding.
pub const PROTOCOL_VERSION_BROTLI: u16 = 3;

/// `protover` sent in the auth payload. `2` keeps compressed notifications on
/// zlib, which the cached `flate2` dependency can decode without pulling in a
/// Brotli implementation.
pub const AUTH_PROTOVER: u8 = 2;

/// Heartbeat request body used by the web client and the reference clients.
/// (15 bytes, so the complete heartbeat packet is 31 bytes as in the reference
/// header.)
pub const HEARTBEAT_BODY: &[u8] = b"[object Object]";

/// Largest complete WebSocket message accepted from the server.
pub const MAX_MESSAGE_SIZE: usize = 8 * 1024 * 1024;
/// Largest single Bilibili packet (compressed or decompressed) accepted.
pub const MAX_PACKET_SIZE: usize = 4 * 1024 * 1024;
/// Total decompressed bytes allowed per WebSocket message, across all packets.
pub const MAX_DECOMPRESSED_SIZE: usize = 8 * 1024 * 1024;
/// Maximum number of zlib layers inside one packet.
pub const MAX_DECODE_DEPTH: u8 = 4;
/// Maximum number of packets visited in one WebSocket message.
pub const MAX_PACKETS_PER_MESSAGE: usize = 16 * 1024;

/// Bounds applied while decoding one WebSocket message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeLimits {
    /// Maximum input message length.
    pub max_message_size: usize,
    /// Maximum length of any packet, compressed or decompressed.
    pub max_packet_size: usize,
    /// Total decompressed bytes allowed per message.
    pub max_decompressed_size: usize,
    /// Maximum zlib nesting depth.
    pub max_depth: u8,
    /// Maximum number of packets visited (raw leaves and compressed containers).
    pub max_packets: usize,
}

impl Default for DecodeLimits {
    fn default() -> Self {
        Self {
            max_message_size: MAX_MESSAGE_SIZE,
            max_packet_size: MAX_PACKET_SIZE,
            max_decompressed_size: MAX_DECOMPRESSED_SIZE,
            max_depth: MAX_DECODE_DEPTH,
            max_packets: MAX_PACKETS_PER_MESSAGE,
        }
    }
}

/// A decoded leaf packet. Bodies of compressed packets are replaced by the
/// packets they contain; `version` is the leaf's own protocol version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    /// Operation code (`OP_NOTIFICATION`, `OP_AUTH_REPLY`, ...).
    pub operation: u32,
    /// Leaf protocol version (`PROTOCOL_VERSION_RAW_JSON` or
    /// `PROTOCOL_VERSION_POPULARITY`).
    pub version: u16,
    /// Packet body (for notifications: JSON bytes).
    pub body: Vec<u8>,
}

/// Why a WebSocket message could not be decoded as Bilibili packets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    /// The whole message is longer than `max_message_size`.
    MessageTooLarge { len: usize, limit: usize },
    /// Fewer than 16 bytes remain where a packet header was expected.
    TruncatedHeader { offset: usize, remaining: usize },
    /// The header declares more bytes than the message contains.
    TruncatedPacket {
        offset: usize,
        declared: usize,
        remaining: usize,
    },
    /// Header length is below 16 or exceeds the declared packet length.
    InvalidHeader {
        offset: usize,
        packet_len: usize,
        header_len: usize,
    },
    /// A packet is longer than `max_packet_size`.
    PacketTooLarge {
        offset: usize,
        len: usize,
        limit: usize,
    },
    /// More packets were visited than `max_packets`.
    TooManyPackets { limit: usize },
    /// zlib nesting exceeded `max_depth`.
    NestingTooDeep { limit: u8 },
    /// Decompression would exceed the remaining decompressed-byte budget.
    DecompressedTooLarge { limit: usize },
    /// zlib data is corrupt, truncated, or followed by unexpected bytes.
    InvalidCompression,
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MessageTooLarge { len, limit } => write!(
                f,
                "Bilibili message is {len} bytes, exceeding the {limit}-byte limit"
            ),
            Self::TruncatedHeader { offset, remaining } => write!(
                f,
                "truncated Bilibili packet header at offset {offset}: {remaining} trailing bytes"
            ),
            Self::TruncatedPacket {
                offset,
                declared,
                remaining,
            } => write!(
                f,
                "truncated Bilibili packet at offset {offset}: header declares {declared} bytes but only {remaining} remain"
            ),
            Self::InvalidHeader {
                offset,
                packet_len,
                header_len,
            } => write!(
                f,
                "invalid Bilibili packet header at offset {offset}: packet_len={packet_len}, header_len={header_len}"
            ),
            Self::PacketTooLarge { offset, len, limit } => write!(
                f,
                "Bilibili packet at offset {offset} is {len} bytes, exceeding the {limit}-byte limit"
            ),
            Self::TooManyPackets { limit } => {
                write!(f, "Bilibili message contains more than {limit} packets")
            }
            Self::NestingTooDeep { limit } => write!(
                f,
                "Bilibili compressed packet nesting exceeds {limit} levels"
            ),
            Self::DecompressedTooLarge { limit } => write!(
                f,
                "decompressed Bilibili packet data exceeds the {limit}-byte limit"
            ),
            Self::InvalidCompression => {
                f.write_str("invalid or truncated zlib data in Bilibili packet")
            }
        }
    }
}

impl std::error::Error for ProtocolError {}

/// Encode one Bilibili packet with a 16-byte header and sequence number 1.
///
/// # Panics
///
/// Panics if `header length + body length` does not fit in the 32-bit length
/// field (a body of roughly 4 GiB). Received data is never encoded, and all
/// caller-supplied bodies in this crate are small JSON payloads.
pub fn encode_packet(operation: u32, version: u16, body: &[u8]) -> Vec<u8> {
    let packet_len = body
        .len()
        .checked_add(HEADER_LEN)
        .and_then(|len| u32::try_from(len).ok())
        .expect("Bilibili packet body exceeds the 32-bit packet length field");
    let mut packet = Vec::with_capacity(packet_len as usize);
    packet.extend_from_slice(&packet_len.to_be_bytes());
    packet.extend_from_slice(&(HEADER_LEN as u16).to_be_bytes());
    packet.extend_from_slice(&version.to_be_bytes());
    packet.extend_from_slice(&operation.to_be_bytes());
    packet.extend_from_slice(&1u32.to_be_bytes());
    packet.extend_from_slice(body);
    packet
}

/// Build the auth packet for `room_id` and `identity`.
///
/// The body is JSON with `uid`, `roomid`, `protover: 2`, `platform: "web"`,
/// `type: 2` and `key`. When [`DanmakuIdentity::buvid`] is non-empty it is sent
/// as `buvid`, matching BililiveRecorder's auth body. Anonymous mode uses
/// `uid: 0` and an empty `key`.
pub fn auth_packet(room_id: u64, identity: &DanmakuIdentity) -> Vec<u8> {
    let mut body = json!({
        "uid": identity.uid,
        "roomid": room_id,
        "protover": AUTH_PROTOVER,
        "platform": "web",
        "type": 2,
        "key": identity.token,
    });
    if !identity.buvid.is_empty() {
        body["buvid"] = json!(identity.buvid);
    }
    // Serializing a `Value` made only of strings, integers and booleans cannot
    // fail.
    let body = serde_json::to_vec(&body).expect("auth payload serialization cannot fail");
    encode_packet(OP_AUTH, PROTOCOL_VERSION_POPULARITY, &body)
}

/// Build the heartbeat packet (operation 2, version 1, body
/// [`HEARTBEAT_BODY`]).
pub fn heartbeat_packet() -> Vec<u8> {
    encode_packet(OP_HEARTBEAT, PROTOCOL_VERSION_POPULARITY, HEARTBEAT_BODY)
}

/// Decode one WebSocket message into its leaf packets.
///
/// Raw packets are returned in order. zlib packets are recursively replaced by
/// their contents. Version 3 (Brotli) and unknown versions are skipped, so a
/// protocol-version surprise does not necessarily fail the message.
pub fn decode_message(data: &[u8], limits: &DecodeLimits) -> Result<Vec<Packet>, ProtocolError> {
    if data.len() > limits.max_message_size {
        return Err(ProtocolError::MessageTooLarge {
            len: data.len(),
            limit: limits.max_message_size,
        });
    }
    let mut packets = Vec::new();
    let mut decompression_budget = limits.max_decompressed_size;
    let mut visited = 0usize;
    decode_packets_at_depth(
        data,
        0,
        limits,
        &mut decompression_budget,
        &mut visited,
        &mut packets,
    )?;
    Ok(packets)
}

fn decode_packets_at_depth(
    data: &[u8],
    depth: u8,
    limits: &DecodeLimits,
    decompression_budget: &mut usize,
    visited: &mut usize,
    packets: &mut Vec<Packet>,
) -> Result<(), ProtocolError> {
    let mut offset = 0usize;
    while offset < data.len() {
        let remaining = data.len() - offset;
        if remaining < HEADER_LEN {
            return Err(ProtocolError::TruncatedHeader { offset, remaining });
        }
        let header = &data[offset..offset + HEADER_LEN];
        let packet_len =
            u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let header_len = u16::from_be_bytes([header[4], header[5]]) as usize;
        let version = u16::from_be_bytes([header[6], header[7]]);
        let operation = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);

        if header_len < HEADER_LEN || packet_len < header_len {
            return Err(ProtocolError::InvalidHeader {
                offset,
                packet_len,
                header_len,
            });
        }
        if packet_len > limits.max_packet_size {
            return Err(ProtocolError::PacketTooLarge {
                offset,
                len: packet_len,
                limit: limits.max_packet_size,
            });
        }
        if packet_len > remaining {
            return Err(ProtocolError::TruncatedPacket {
                offset,
                declared: packet_len,
                remaining,
            });
        }
        if *visited >= limits.max_packets {
            return Err(ProtocolError::TooManyPackets {
                limit: limits.max_packets,
            });
        }
        *visited += 1;

        let body = &data[offset + header_len..offset + packet_len];
        match version {
            PROTOCOL_VERSION_RAW_JSON | PROTOCOL_VERSION_POPULARITY => packets.push(Packet {
                operation,
                version,
                body: body.to_vec(),
            }),
            PROTOCOL_VERSION_ZLIB => {
                if depth >= limits.max_depth {
                    return Err(ProtocolError::NestingTooDeep {
                        limit: limits.max_depth,
                    });
                }
                let decompressed = decompress_zlib(body, *decompression_budget)?;
                *decompression_budget = (*decompression_budget).saturating_sub(decompressed.len());
                decode_packets_at_depth(
                    &decompressed,
                    depth + 1,
                    limits,
                    decompression_budget,
                    visited,
                    packets,
                )?;
            }
            // Version 3 is Brotli. We never request it (protover 2 is sent), so
            // skipping it is safer than failing a capture on an unexpected
            // protocol upgrade. Unknown versions are skipped for the same
            // reason; packet framing above still validates their bounds.
            _ => {}
        }
        offset += packet_len;
    }
    Ok(())
}

/// Decompress one zlib stream while never producing more than `limit` bytes.
///
/// The stream must end exactly at the end of `data`: truncation, garbage and
/// trailing bytes are all rejected as [`ProtocolError::InvalidCompression`].
fn decompress_zlib(data: &[u8], limit: usize) -> Result<Vec<u8>, ProtocolError> {
    let mut inflater = Decompress::new(true);
    let mut out: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 16 * 1024];

    loop {
        let consumed_before = inflater.total_in() as usize;
        let produced_before = inflater.total_out() as usize;
        let input = data
            .get(consumed_before..)
            .ok_or(ProtocolError::InvalidCompression)?;
        let status = inflater
            .decompress(input, &mut chunk, FlushDecompress::Finish)
            .map_err(|_| ProtocolError::InvalidCompression)?;
        let produced = (inflater.total_out() as usize).saturating_sub(produced_before);
        if produced > limit.saturating_sub(out.len()) {
            return Err(ProtocolError::DecompressedTooLarge { limit });
        }
        out.extend_from_slice(&chunk[..produced.min(chunk.len())]);

        match status {
            Status::StreamEnd => {
                if inflater.total_in() as usize != data.len() {
                    // Bytes after the zlib trailer are not part of the stream.
                    return Err(ProtocolError::InvalidCompression);
                }
                return Ok(out);
            }
            Status::Ok | Status::BufError => {
                let consumed = (inflater.total_in() as usize).saturating_sub(consumed_before);
                if produced == 0 && consumed == 0 {
                    // No progress and the stream has not ended: truncated input
                    // or a malformed deflate block.
                    return Err(ProtocolError::InvalidCompression);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn zlib(data: &[u8]) -> Vec<u8> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn raw_packet(version: u16, operation: u32, body: &[u8]) -> Vec<u8> {
        encode_packet(operation, version, body)
    }

    /// Wrap `inner` (one or more complete packets) in one version-2 packet.
    fn compressed(inner: &[u8]) -> Vec<u8> {
        raw_packet(PROTOCOL_VERSION_ZLIB, OP_NOTIFICATION, &zlib(inner))
    }

    fn notification(json: &str) -> Vec<u8> {
        raw_packet(PROTOCOL_VERSION_RAW_JSON, OP_NOTIFICATION, json.as_bytes())
    }

    fn decode(data: &[u8]) -> Result<Vec<Packet>, ProtocolError> {
        decode_message(data, &DecodeLimits::default())
    }

    #[test]
    fn packet_header_is_big_endian_and_round_trips() {
        let packet = encode_packet(OP_NOTIFICATION, PROTOCOL_VERSION_ZLIB, b"abc");
        assert_eq!(packet.len(), 19);
        assert_eq!(&packet[0..4], &[0, 0, 0, 19]);
        assert_eq!(&packet[4..6], &[0, 16]);
        assert_eq!(&packet[6..8], &[0, 2]);
        assert_eq!(&packet[8..12], &[0, 0, 0, 5]);
        assert_eq!(&packet[12..16], &[0, 0, 0, 1]);
        assert_eq!(&packet[16..], b"abc");

        let decoded = decode(&notification(r#"{"cmd":"DANMU_MSG"}"#)).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].operation, OP_NOTIFICATION);
        assert_eq!(decoded[0].version, PROTOCOL_VERSION_RAW_JSON);
        assert_eq!(decoded[0].body, br#"{"cmd":"DANMU_MSG"}"#);
    }

    #[test]
    fn multiple_raw_packets_and_extended_headers_are_handled() {
        let mut message = notification("one");
        message.extend_from_slice(&raw_packet(
            PROTOCOL_VERSION_POPULARITY,
            OP_HEARTBEAT_REPLY,
            &[0, 0, 0, 42],
        ));
        // Hand-build a packet with a 20-byte header: four extension bytes.
        let body = b"hello";
        let mut extended = Vec::new();
        extended.extend_from_slice(&(20u32 + body.len() as u32).to_be_bytes());
        extended.extend_from_slice(&20u16.to_be_bytes());
        extended.extend_from_slice(&0u16.to_be_bytes());
        extended.extend_from_slice(&OP_NOTIFICATION.to_be_bytes());
        extended.extend_from_slice(&1u32.to_be_bytes());
        extended.extend_from_slice(b"EXT!");
        extended.extend_from_slice(body);
        message.extend_from_slice(&extended);

        let decoded = decode(&message).unwrap();
        assert_eq!(decoded.len(), 3);
        assert_eq!(decoded[0].body, b"one");
        assert_eq!(decoded[1].operation, OP_HEARTBEAT_REPLY);
        assert_eq!(decoded[1].version, PROTOCOL_VERSION_POPULARITY);
        assert_eq!(decoded[1].body, [0, 0, 0, 42]);
        assert_eq!(decoded[2].body, b"hello");
    }

    #[test]
    fn empty_message_and_empty_bodies_are_allowed() {
        assert!(decode(&[]).unwrap().is_empty());
        let decoded = decode(&raw_packet(0, OP_NOTIFICATION, b"")).unwrap();
        assert_eq!(decoded.len(), 1);
        assert!(decoded[0].body.is_empty());
    }

    #[test]
    fn truncated_headers_and_packets_are_rejected() {
        let mut message = notification("one");
        message.extend_from_slice(&[0, 0, 0, 20, 0, 16, 0]);
        assert!(matches!(
            decode(&message),
            Err(ProtocolError::TruncatedHeader { remaining: 7, .. })
        ));

        let mut truncated = raw_packet(0, OP_NOTIFICATION, b"hello world");
        truncated.truncate(20);
        assert!(matches!(
            decode(&truncated),
            Err(ProtocolError::TruncatedPacket {
                declared: 27,
                remaining: 20,
                ..
            })
        ));

        // A header that declares fewer bytes than the header itself is invalid.
        let mut undersized = notification("x");
        undersized[0..4].copy_from_slice(&12u32.to_be_bytes());
        assert!(matches!(
            decode(&undersized),
            Err(ProtocolError::InvalidHeader {
                packet_len: 12,
                header_len: 16,
                ..
            })
        ));
        let mut zero_len = vec![0u8; 16];
        zero_len[4..6].copy_from_slice(&16u16.to_be_bytes());
        assert!(matches!(
            decode(&zero_len),
            Err(ProtocolError::InvalidHeader { .. })
        ));
        let mut small_header = notification("x");
        small_header[4..6].copy_from_slice(&8u16.to_be_bytes());
        assert!(matches!(
            decode(&small_header),
            Err(ProtocolError::InvalidHeader {
                header_len: 8,
                ..
            })
        ));
    }

    #[test]
    fn oversized_packets_are_rejected_from_the_header_before_the_body_arrives() {
        let mut header_only = vec![0u8; HEADER_LEN];
        header_only[0..4].copy_from_slice(&100u32.to_be_bytes());
        header_only[4..6].copy_from_slice(&16u16.to_be_bytes());
        let limits = DecodeLimits {
            max_packet_size: 50,
            ..DecodeLimits::default()
        };
        match decode_message(&header_only, &limits) {
            Err(ProtocolError::PacketTooLarge { len: 100, limit: 50, .. }) => {}
            other => panic!("expected PacketTooLarge, got {other:?}"),
        }

        // A packet over the limit fails as too large even when the message is
        // also too short for the declared body.
        let mut full_but_over = raw_packet(0, OP_NOTIFICATION, &[b'x'; 60]);
        full_but_over.truncate(20);
        assert!(matches!(
            decode_message(&full_but_over, &limits),
            Err(ProtocolError::PacketTooLarge { .. })
        ));
    }

    #[test]
    fn message_size_limit_is_checked_before_parsing() {
        let limits = DecodeLimits {
            max_message_size: 32,
            ..DecodeLimits::default()
        };
        let message = notification("a message longer than thirty-two bytes");
        assert!(message.len() > 32);
        assert!(matches!(
            decode_message(&message, &limits),
            Err(ProtocolError::MessageTooLarge { limit: 32, .. })
        ));
        let ok = notification("1234567890");
        assert!(ok.len() <= 32);
        assert!(decode_message(&ok, &limits).is_ok());
    }

    #[test]
    fn zlib_json_notifications_decode_recursively() {
        let json = r#"{"cmd":"DANMU_MSG","info":[[0,1,25,16777215,1700000000000],"hello",[7,"user"]]}"#;
        let mut inner = notification(json);
        inner.extend_from_slice(&raw_packet(0, OP_HEARTBEAT_REPLY, &[0, 0, 0, 7]));
        let message = compressed(&inner);
        let decoded = decode(&message).unwrap();
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].operation, OP_NOTIFICATION);
        assert_eq!(decoded[0].version, PROTOCOL_VERSION_RAW_JSON);
        assert_eq!(decoded[0].body, json.as_bytes());
        assert_eq!(decoded[1].operation, OP_HEARTBEAT_REPLY);
    }

    #[test]
    fn nested_zlib_layers_decode_up_to_the_depth_limit() {
        // One nested layer: raw -> zlib -> zlib -> raw.
        let inner = compressed(&notification("nested"));
        let decoded = decode(&inner).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].body, b"nested");

        let deep = compressed(&inner);
        assert_eq!(decode(&deep).unwrap()[0].body, b"nested");

        let limits = DecodeLimits {
            max_depth: 1,
            ..DecodeLimits::default()
        };
        // One layer is allowed at depth 0; the inner layer is at depth 1 and
        // exceeds max_depth = 1.
        assert!(decode_message(&inner, &limits).is_ok());
        assert!(matches!(
            decode_message(&deep, &limits),
            Err(ProtocolError::NestingTooDeep { limit: 1 })
        ));

        // max_depth = 0 rejects even the first zlib layer.
        let no_layers = DecodeLimits {
            max_depth: 0,
            ..DecodeLimits::default()
        };
        assert!(matches!(
            decode_message(&compressed(&notification("x")), &no_layers),
            Err(ProtocolError::NestingTooDeep { limit: 0 })
        ));
    }

    #[test]
    fn empty_decompressed_payload_yields_nothing() {
        let message = raw_packet(PROTOCOL_VERSION_ZLIB, OP_NOTIFICATION, &zlib(b""));
        assert!(decode(&message).unwrap().is_empty());
    }

    #[test]
    fn corrupt_truncated_and_trailing_zlib_data_is_rejected() {
        let good = zlib(&notification("payload payload payload"));
        let mut corrupt = good.clone();
        corrupt[good.len() / 2] ^= 0xFF;
        assert!(decode(&raw_packet(2, OP_NOTIFICATION, &corrupt)).is_err());

        let truncated = &good[..good.len() - 1];
        assert_eq!(
            decode(&raw_packet(2, OP_NOTIFICATION, truncated)),
            Err(ProtocolError::InvalidCompression)
        );
        let mut one_byte_short = good.clone();
        one_byte_short.truncate(good.len() - 3);
        assert!(decode(&raw_packet(2, OP_NOTIFICATION, &one_byte_short)).is_err());

        let mut trailing = good.clone();
        trailing.extend_from_slice(b"garbage");
        assert_eq!(
            decode(&raw_packet(2, OP_NOTIFICATION, &trailing)),
            Err(ProtocolError::InvalidCompression)
        );

        assert_eq!(
            decode(&raw_packet(2, OP_NOTIFICATION, b"")),
            Err(ProtocolError::InvalidCompression)
        );
        assert_eq!(
            decode(&raw_packet(2, OP_NOTIFICATION, b"not zlib at all")),
            Err(ProtocolError::InvalidCompression)
        );
    }

    #[test]
    fn decompression_bombs_are_stopped_at_the_byte_limit() {
        // 200 KiB of zeros compresses to a few hundred bytes. The decompressed
        // size limit is 4 KiB, so decoding must fail without materialising the
        // whole payload.
        let bomb = zlib(&vec![0u8; 200 * 1024]);
        assert!(bomb.len() < 4096, "test bomb should stay small");
        let limits = DecodeLimits {
            max_decompressed_size: 4096,
            max_packet_size: 64 * 1024,
            ..DecodeLimits::default()
        };
        assert!(matches!(
            decode_message(&raw_packet(2, OP_NOTIFICATION, &bomb), &limits),
            Err(ProtocolError::DecompressedTooLarge { limit: 4096 })
        ));
    }

    #[test]
    fn decompression_budget_is_shared_across_all_packets_in_a_message() {
        // Each compressed packet expands to one valid raw packet of 416 bytes
        // (16-byte header + 400-byte body). Two fit in a 700-byte budget only
        // if the budget were reset per packet; it is not.
        let leaf = raw_packet(0, OP_NOTIFICATION, &[b'a'; 400]);
        let compressed_leaf = compressed(&leaf);
        let mut message = compressed_leaf.clone();
        message.extend_from_slice(&compressed_leaf);
        let limits = DecodeLimits {
            max_decompressed_size: 700,
            max_packet_size: 1024,
            max_message_size: 4096,
            ..DecodeLimits::default()
        };
        assert!(matches!(
            decode_message(&message, &limits),
            Err(ProtocolError::DecompressedTooLarge { .. })
        ));
        let enough = DecodeLimits {
            max_decompressed_size: 832,
            ..limits
        };
        assert_eq!(decode_message(&message, &enough).unwrap().len(), 2);
    }

    #[test]
    fn packet_count_limit_covers_containers_and_leaves() {
        let mut message = Vec::new();
        for _ in 0..4 {
            message.extend_from_slice(&raw_packet(0, OP_NOTIFICATION, b""));
        }
        let limits = DecodeLimits {
            max_packets: 3,
            ..DecodeLimits::default()
        };
        assert!(matches!(
            decode_message(&message, &limits),
            Err(ProtocolError::TooManyPackets { limit: 3 })
        ));
        let limits = DecodeLimits {
            max_packets: 4,
            ..DecodeLimits::default()
        };
        assert_eq!(decode_message(&message, &limits).unwrap().len(), 4);

        // Compressed containers count as visited packets too, so a message
        // full of tiny empty containers cannot spin the decoder.
        let empty_container = compressed(&[]);
        let mut containers = Vec::new();
        for _ in 0..3 {
            containers.extend_from_slice(&empty_container);
        }
        let limits = DecodeLimits {
            max_packets: 2,
            ..DecodeLimits::default()
        };
        assert!(matches!(
            decode_message(&containers, &limits),
            Err(ProtocolError::TooManyPackets { limit: 2 })
        ));
    }

    #[test]
    fn decompressed_leaves_must_still_respect_the_packet_limit() {
        let oversized_leaf = raw_packet(0, OP_NOTIFICATION, &[b'x'; 200]);
        let message = compressed(&oversized_leaf);
        let limits = DecodeLimits {
            max_packet_size: 100,
            max_decompressed_size: 1024,
            ..DecodeLimits::default()
        };
        // The outer compressed packet is tiny and passes; its leaf does not.
        assert!(matches!(
            decode_message(&message, &limits),
            Err(ProtocolError::PacketTooLarge {
                len: 216,
                limit: 100,
                ..
            })
        ));
    }

    #[test]
    fn unsupported_and_unknown_versions_are_skipped_without_losing_later_packets() {
        let brotli_like = raw_packet(PROTOCOL_VERSION_BROTLI, OP_NOTIFICATION, b"not brotli");
        let unknown = raw_packet(99, OP_NOTIFICATION, b"future");
        let mut message = brotli_like;
        message.extend_from_slice(&unknown);
        message.extend_from_slice(&notification("kept"));
        let decoded = decode(&message).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].body, b"kept");
    }

    #[test]
    fn auth_packet_requests_protover_two_and_carries_identity() {
        let packet = auth_packet(12345, &DanmakuIdentity::anonymous());
        assert_eq!(&packet[4..6], &[0, 16]);
        assert_eq!(&packet[6..8], &[0, 1]);
        assert_eq!(&packet[8..12], &OP_AUTH.to_be_bytes());
        assert_eq!(&packet[12..16], &1u32.to_be_bytes());
        assert_eq!(packet.len(), 16 + packet.len() - 16);
        assert_eq!(u32::from_be_bytes(packet[0..4].try_into().unwrap()) as usize, packet.len());
        let body: serde_json::Value = serde_json::from_slice(&packet[16..]).unwrap();
        assert_eq!(
            body,
            json!({
                "uid": 0,
                "roomid": 12345,
                "protover": 2,
                "platform": "web",
                "type": 2,
                "key": "",
            })
        );

        let identity = DanmakuIdentity::authenticated(777, "fixture-token");
        let packet = auth_packet(42, &identity);
        let body: serde_json::Value = serde_json::from_slice(&packet[16..]).unwrap();
        assert_eq!(body["uid"], 777);
        assert_eq!(body["roomid"], 42);
        assert_eq!(body["protover"], 2);
        assert_eq!(body["type"], 2);
        assert_eq!(body["key"], "fixture-token");
        assert!(body.get("buvid").is_none(), "an empty buvid is omitted");

        // A buvid3 supplied by the caller/account is sent as the reference
        // clients' `buvid` auth field.
        let identity = DanmakuIdentity::authenticated(777, "fixture-token")
            .with_buvid("FIXTURE-BUVID3-infoc");
        let packet = auth_packet(42, &identity);
        let body: serde_json::Value = serde_json::from_slice(&packet[16..]).unwrap();
        assert_eq!(body["uid"], 777);
        assert_eq!(body["buvid"], "FIXTURE-BUVID3-infoc");
        assert_eq!(body["key"], "fixture-token");
    }

    #[test]
    fn heartbeat_packet_matches_the_reference_shape() {
        let packet = heartbeat_packet();
        assert_eq!(packet.len(), 31);
        assert_eq!(&packet[0..4], &31u32.to_be_bytes());
        assert_eq!(&packet[4..6], &16u16.to_be_bytes());
        assert_eq!(&packet[6..8], &1u16.to_be_bytes());
        assert_eq!(&packet[8..12], &OP_HEARTBEAT.to_be_bytes());
        assert_eq!(&packet[12..16], &1u32.to_be_bytes());
        assert_eq!(&packet[16..], b"[object Object]");
        assert_eq!(packet, encode_packet(OP_HEARTBEAT, 1, b"[object Object]"));
    }

    #[test]
    fn protocol_errors_have_actionable_messages() {
        assert!(ProtocolError::InvalidCompression.to_string().contains("zlib"));
        assert!(ProtocolError::NestingTooDeep { limit: 4 }.to_string().contains('4'));
        assert!(ProtocolError::TooManyPackets { limit: 7 }.to_string().contains('7'));
        let err: Box<dyn std::error::Error> = Box::new(ProtocolError::InvalidCompression);
        assert!(err.source().is_none());
    }
}
