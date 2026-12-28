// BiliLiveLoom danmaku engine — independent implementation.
// This file is part of BiliLiveLoom and is licensed GPL-3.0-or-later.

//! Public-surface integration tests for the deterministic segment coordinator,
//! its streaming writer, dedup/accounting and crash-recovery helpers. Everything
//! here uses only the crate-root API; no network and no sleeps are involved.

use bililiveloom_danmaku::{
    DanmakuCaptureOptions, DanmakuEvent, DanmakuSegmentCoordinator, EventDisposition,
    RawRetention, ReceiveStamp, SegmentOpen, SegmentOpened, SegmentXmlFailure, SegmentXmlState,
    SessionCaptureOptions, SessionStats, XmlRow, parse_notification, recover_temp_xml,
    salvage_temp_xml_bytes, temp_xml_path_for, xml_path_for_video,
};
use quick_xml::Reader;
use quick_xml::events::Event;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const ROOM_ID: u64 = 5_440;
const SESSION_ID: &str = "session-test";
const UNIX_BASE: i64 = 1_767_000_000_000;

#[derive(Debug, Default)]
struct RowXml {
    name: String,
    attrs: Vec<(String, String)>,
    text: String,
}

impl RowXml {
    fn attr(&self, key: &str) -> &str {
        self.attrs
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
            .unwrap_or_else(|| panic!("missing attribute {key} on <{}>", self.name))
    }

    fn has(&self, key: &str) -> bool {
        self.attrs.iter().any(|(name, _)| name == key)
    }
}

fn attributes(element: &quick_xml::events::BytesStart<'_>) -> Vec<(String, String)> {
    element
        .attributes()
        .map(|attribute| {
            let attribute = attribute.expect("valid attribute");
            let key = String::from_utf8(attribute.key.as_ref().to_vec()).expect("attr key");
            let value = attribute
                .normalized_value(quick_xml::XmlVersion::Explicit1_0)
                .expect("valid attribute escape")
                .into_owned();
            (key, value)
        })
        .collect()
}

/// Strictly parse a complete segment XML document and return its top-level
/// rows. A malformed document, bad reference, nested row or missing closing
/// root fails the test.
fn parse_rows(xml: &str) -> Vec<RowXml> {
    let mut reader = Reader::from_str(xml);
    let mut rows = Vec::new();
    let mut current: Option<RowXml> = None;
    let mut root_seen = false;
    let mut root_closed = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(element)) => {
                let name = String::from_utf8(element.name().as_ref().to_vec()).unwrap();
                if name == "i" {
                    assert!(!root_seen, "duplicate root");
                    root_seen = true;
                } else {
                    assert!(root_seen, "row before root");
                    assert!(current.is_none(), "nested row <{name}>");
                    current = Some(RowXml {
                        name,
                        attrs: attributes(&element),
                        text: String::new(),
                    });
                }
            }
            Ok(Event::Empty(element)) => {
                let name = String::from_utf8(element.name().as_ref().to_vec()).unwrap();
                assert_ne!(name, "i");
                assert!(root_seen, "row before root");
                assert!(current.is_none(), "nested row <{name}>");
                rows.push(RowXml {
                    name,
                    attrs: attributes(&element),
                    text: String::new(),
                });
            }
            Ok(Event::Text(text)) => {
                let decoded = text.decode().expect("valid UTF-8 text");
                if let Some(row) = current.as_mut() {
                    row.text.push_str(&decoded);
                } else {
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
                current
                    .as_mut()
                    .expect("entity outside a row")
                    .text
                    .push(character);
            }
            Ok(Event::End(element)) => {
                let name = String::from_utf8(element.name().as_ref().to_vec()).unwrap();
                if name == "i" {
                    assert!(current.is_none(), "root closed inside a row");
                    root_closed = true;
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
    assert!(root_seen && root_closed, "missing root or closing root");
    rows
}

fn parse_rows_from_file(path: &Path) -> Vec<RowXml> {
    parse_rows(&fs::read_to_string(path).unwrap_or_else(|error| panic!("read {path:?}: {error}")))
}

fn elapsed(row: &RowXml) -> f64 {
    let text = if row.name == "d" {
        row.attr("p").split(',').next().unwrap()
    } else {
        row.attr("ts")
    };
    text.parse().unwrap()
}

fn plain(json: &str, tick: u64) -> DanmakuEvent {
    parse_event(json, tick, 1, UNIX_BASE + tick as i64, RawRetention::off())
}

fn parse_event(
    json: &str,
    tick: u64,
    epoch: u32,
    unix_ms: i64,
    retention: RawRetention,
) -> DanmakuEvent {
    parse_notification(
        json.as_bytes(),
        &ReceiveStamp::new(tick, unix_ms).with_transport(epoch, tick),
        retention,
    )
    .into_event()
    .unwrap_or_else(|| panic!("fixture did not parse: {json}"))
}

fn chat_json(text: &str, uid: u64, sent_ms: i64) -> String {
    serde_json::json!({
        "cmd": "DANMU_MSG",
        "info": [[0, 1, 25, 16_777_215u32, sent_ms], text, [uid, "user"]]
    })
    .to_string()
}

fn chat(text: &str, uid: u64, sent_ms: i64, tick: u64) -> DanmakuEvent {
    plain(&chat_json(text, uid, sent_ms), tick)
}

fn chat_in_epoch(
    text: &str,
    uid: u64,
    sent_ms: i64,
    tick: u64,
    epoch: u32,
) -> DanmakuEvent {
    parse_event(
        &chat_json(text, uid, sent_ms),
        tick,
        epoch,
        UNIX_BASE + tick as i64,
        RawRetention::off(),
    )
}

fn gift_json(tid: Option<&str>, uid: u64, gift_name: &str, count: u32, seconds: i64) -> String {
    let mut data = serde_json::json!({
        "uid": uid,
        "uname": "gifter",
        "giftName": gift_name,
        "num": count,
        "price": 100,
        "coin_type": "gold",
        "total_coin": 100,
        "timestamp": seconds,
    });
    if let Some(tid) = tid {
        data["tid"] = serde_json::json!(tid);
    }
    serde_json::json!({"cmd": "SEND_GIFT", "data": data}).to_string()
}

fn super_chat_json(id: Option<u64>, uid: u64, text: &str, seconds: i64) -> String {
    let mut data = serde_json::json!({
        "uid": uid,
        "user_info": {"uname": "sc-user"},
        "message": text,
        "price": 30,
        "time": 60,
        "start_time": seconds,
    });
    if let Some(id) = id {
        data["id"] = serde_json::json!(id);
    }
    serde_json::json!({"cmd": "SUPER_CHAT_MESSAGE", "data": data}).to_string()
}

fn guard_json(id: Option<&str>, uid: u64, level: u8, seconds: i64) -> String {
    let mut data = serde_json::json!({
        "uid": uid,
        "username": "guard-user",
        "guard_level": level,
        "num": 1,
        "price": 198_000,
        "gift_name": "舰长",
        "start_time": seconds,
    });
    if let Some(id) = id {
        data["id"] = serde_json::json!(id);
    }
    serde_json::json!({"cmd": "GUARD_BUY", "data": data}).to_string()
}

fn room_change_json(title: &str) -> String {
    serde_json::json!({
        "cmd": "ROOM_CHANGE",
        "data": {"title": title, "area_name": "虚拟主播", "parent_area_name": "娱乐"}
    })
    .to_string()
}

fn all_content(raw: bool) -> DanmakuCaptureOptions {
    DanmakuCaptureOptions {
        gift: true,
        super_chat: true,
        guard: true,
        room_changes: true,
        server_timestamp: true,
        raw,
    }
}

fn options(raw: bool) -> SessionCaptureOptions {
    SessionCaptureOptions::new(ROOM_ID, SESSION_ID, all_content(raw))
}

fn new_coordinator(options: SessionCaptureOptions) -> DanmakuSegmentCoordinator {
    DanmakuSegmentCoordinator::new(options).expect("coordinator")
}

fn open_request(
    binding_id: &str,
    seq: u64,
    ordinal: u32,
    video: &Path,
    tick: u64,
    has_media: bool,
) -> SegmentOpen {
    SegmentOpen::new(
        binding_id,
        seq,
        ordinal,
        video,
        tick,
        UNIX_BASE + tick as i64,
    )
    .with_has_media(has_media)
}

fn open(
    coordinator: &DanmakuSegmentCoordinator,
    binding_id: &str,
    seq: u64,
    ordinal: u32,
    video: &Path,
    tick: u64,
    has_media: bool,
) -> SegmentOpened {
    coordinator
        .open_segment(open_request(
            binding_id, seq, ordinal, video, tick, has_media,
        ))
        .unwrap_or_else(|error| panic!("open {binding_id}: {error}"))
}

fn video(dir: &TempDir, name: &str) -> PathBuf {
    dir.path().join(name)
}

fn row_weight(event: &DanmakuEvent, options: &SessionCaptureOptions) -> u64 {
    XmlRow::from_event(event, u64::MAX, &options.content)
        .expect("recordable fixture")
        .to_xml(&options.xml_flags())
        .len() as u64
}

fn assert_balanced(stats: &SessionStats) {
    assert_eq!(
        stats.events_received,
        stats.accepted
            + stats.duplicates_suppressed
            + stats.filtered_disabled_kind
            + stats.ignored_non_recordable,
        "classification accounting: {stats:?}"
    );
    assert_eq!(
        stats.accepted,
        stats.written_total
            + stats.pending_rows
            + stats.buffered_rows
            + stats.dropped_buffer_overflow_rows
            + stats.dropped_unassigned_at_end_rows
            + stats.dropped_rejected_segment_rows
            + stats.dropped_empty_segment_rows
            + stats.dropped_writer_failed_rows
            + stats.dropped_session_end_rows,
        "row accounting: {stats:?}"
    );
}

#[test]
fn same_base_naming_temp_lifecycle_and_sealed_record() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        xml_path_for_video(Path::new("foo_part001.mp4")),
        PathBuf::from("foo_part001.xml")
    );
    assert_eq!(
        xml_path_for_video(Path::new("foo.tar.flv")),
        PathBuf::from("foo.tar.xml")
    );
    assert_eq!(
        xml_path_for_video(Path::new("foo")),
        PathBuf::from("foo.xml")
    );
    assert_eq!(
        temp_xml_path_for(Path::new("foo_part001.mp4"), "binding-1").unwrap(),
        PathBuf::from(".loom-danmaku/binding-1.xml.tmp")
    );

    let coordinator = new_coordinator(options(false));
    let video_path = video(&dir, "foo_part001.mp4");
    let expected_xml = dir.path().join("foo_part001.xml");
    let expected_temp = dir.path().join(".loom-danmaku").join("binding-1.xml.tmp");
    assert_eq!(
        temp_xml_path_for(&video_path, "binding-1").unwrap(),
        expected_temp
    );

    // Pre-open event: buffered, no file yet.
    let report = coordinator.on_event(chat("before open", 11, 1_767_000_000_000, 500));
    assert_eq!(
        report.disposition,
        EventDisposition::Buffered { event_seq: 1 }
    );
    assert!(!expected_xml.exists());
    assert!(!expected_temp.exists());

    let opened = open(
        &coordinator,
        "binding-1",
        1,
        0,
        &video_path,
        1_000,
        true,
    );
    assert_eq!(opened.binding_id, "binding-1");
    assert_eq!(opened.video_path, video_path);
    assert_eq!(opened.xml_path, expected_xml);
    assert_eq!(opened.temp_path, expected_temp);
    assert!(opened.temp_created);
    assert!(opened.has_media);
    assert_eq!(opened.buffered_rows_routed, 1);
    // Temp exists, final does not; header/root was flushed immediately.
    assert!(expected_temp.exists());
    assert!(!expected_xml.exists());
    let temp_xml = fs::read_to_string(&expected_temp).unwrap();
    assert!(temp_xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<i "));
    assert!(temp_xml.contains(&format!(
        "recording_start_time_ms=\"{}\"",
        UNIX_BASE + 1_000
    )));
    assert!(temp_xml.contains("room_id=\"5440\""));
    assert!(temp_xml.contains(&format!("session_id=\"{SESSION_ID}\"")));
    assert!(temp_xml.contains("segment_id=\"binding-1\""));
    assert!(temp_xml.contains("loom_version=\"1\""));
    assert!(temp_xml.contains("gift=\"1\" super_chat=\"1\" guard=\"1\" room_change=\"1\" server_timestamp=\"1\" raw=\"0\""));
    assert!(!temp_xml.contains("</i>"));

    let report = coordinator.on_event(chat("after open", 12, 1_767_000_001_000, 1_500));
    assert_eq!(
        report.disposition,
        EventDisposition::Assigned {
            segment_seq: 1,
            event_seq: 2
        }
    );
    assert!(!report.segment_failed);

    let record = coordinator.accept_segment(1, 2_000).unwrap();
    assert_eq!(record.state, SegmentXmlState::Sealed);
    assert!(record.is_sealed());
    assert_eq!(record.failure, None);
    assert_eq!(record.session_id, SESSION_ID);
    assert_eq!(record.binding_id, "binding-1");
    assert_eq!(record.seq, 1);
    assert_eq!(record.ordinal, 0);
    assert_eq!(record.video_path, video_path);
    assert_eq!(record.xml_path, expected_xml);
    assert_eq!(record.temp_path, expected_temp);
    assert!(!record.temp_retained);
    assert_eq!(record.cleanup_error, None);
    assert_eq!(record.rows, 2);
    assert_eq!(record.bytes, fs::metadata(&expected_xml).unwrap().len());
    assert_eq!(record.from_buffer_rows, 1);
    assert_eq!(record.by_kind.chat, 2);
    assert_eq!(record.first_event_seq, Some(1));
    assert_eq!(record.last_event_seq, Some(2));
    assert_eq!(record.opened_tick_ms, 1_000);
    assert_eq!(record.opened_unix_ms, UNIX_BASE + 1_000);
    assert_eq!(record.closed_tick_ms, 2_000);
    // Temp is gone; final is complete and parseable.
    assert!(!expected_temp.exists());
    assert!(expected_xml.exists());
    let rows = parse_rows_from_file(&expected_xml);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.name == "d"));
    assert_eq!(rows[0].text, "before open");
    assert_eq!(rows[1].text, "after open");
    // 500ms pre-open tick is clamped to the anchor (0.000); 1500ms is +0.500.
    assert_eq!(elapsed(&rows[0]), 0.0);
    assert_eq!(elapsed(&rows[1]), 0.5);
    let p: Vec<&str> = rows[0].attr("p").split(',').collect();
    assert_eq!(p.len(), 8);
    assert_eq!(p[0], "0.000");
    assert_eq!(&p[1..], ["1", "25", "16777215", "1767000000000", "0", "11", "0"]);
    // The fixture's chat has a plausible server send time and the frozen
    // options enable server timestamps, so p[4]/ts_src use it.
    assert_eq!(rows[0].attr("ts_src"), "server");

    // The record was emitted once and can be drained/observed deterministically.
    assert_eq!(coordinator.pending_record_count(), 1);
    assert_eq!(coordinator.record_for(1), Some(record.clone()));
    assert_eq!(coordinator.drain_records(), vec![record]);
    assert!(coordinator.drain_records().is_empty());
    let summary = coordinator.session_end(3_000);
    assert!(summary.succeeded);
    let stats = &summary.stats;
    assert_eq!(stats.events_received, 2);
    assert_eq!(stats.accepted, 2);
    assert_eq!(stats.by_kind.chat, 2);
    assert_eq!(stats.sealed_segments, 1);
    assert_eq!(stats.written_total, 2);
    assert_eq!(stats.bytes_written, rows_file_len(&expected_xml));
    assert_eq!(stats.pending_rows, 0);
    assert_eq!(stats.buffered_rows, 0);
    assert_eq!(stats.unique_uids.chat, 2);
    assert_balanced(stats);
    assert_eq!(stats.flush_calls, 2, "header + seal flush");
    assert_eq!(stats.sync_all_calls, 1);
}

fn rows_file_len(path: &Path) -> u64 {
    fs::metadata(path).unwrap().len()
}

#[test]
fn preopen_fifo_preserves_order_and_clamps_or_keeps_positive_offsets() {
    let dir = tempfile::tempdir().unwrap();
    let coordinator = new_coordinator(options(false));
    // Buffered while no target exists: first is before the anchor, second is
    // after the anchor in wall time but processed before open.
    assert_eq!(
        coordinator
            .on_event(chat("stale", 1, 1_767_000_000_000, 100))
            .disposition,
        EventDisposition::Buffered { event_seq: 1 }
    );
    assert_eq!(
        coordinator
            .on_event(chat("late-preopen", 2, 1_767_000_000_000, 1_500))
            .disposition,
        EventDisposition::Buffered { event_seq: 2 }
    );
    assert_eq!(coordinator.stats().buffered_rows, 2);
    assert!(coordinator.stats().buffered_bytes > 0);

    let ack = open(
        &coordinator,
        "b",
        1,
        0,
        &video(&dir, "part.mp4"),
        1_000,
        true,
    );
    assert_eq!(ack.buffered_rows_routed, 2);
    assert_eq!(coordinator.stats().buffered_rows, 0);
    assert_eq!(
        coordinator
            .on_event(chat("direct", 3, 1_767_000_000_000, 1_700))
            .disposition,
        EventDisposition::Assigned {
            segment_seq: 1,
            event_seq: 3
        }
    );
    let record = coordinator.accept_segment(1, 2_000).unwrap();
    assert!(record.is_sealed());
    let rows = parse_rows_from_file(&record.xml_path);
    let texts: Vec<&str> = rows.iter().map(|row| row.text.as_str()).collect();
    assert_eq!(texts, ["stale", "late-preopen", "direct"]);
    let times: Vec<f64> = rows.iter().map(elapsed).collect();
    assert_eq!(times, [0.0, 0.5, 0.7]);
    assert!(times.windows(2).all(|pair| pair[0] <= pair[1]));
    let stats = coordinator.session_end(2_100).stats;
    assert_eq!(stats.accepted, 3);
    assert_balanced(&stats);
}

#[test]
fn overlapping_segments_route_by_call_order_and_seal_independently() {
    let dir = tempfile::tempdir().unwrap();
    let coordinator = new_coordinator(options(false));
    let video_a = video(&dir, "a.mp4");
    let video_b = video(&dir, "b.flv");
    open(&coordinator, "a", 10, 0, &video_a, 1_000, true);
    assert_eq!(
        coordinator
            .on_event(chat("for-a", 1, 1_767_000_000_000, 1_200))
            .disposition,
        EventDisposition::Assigned {
            segment_seq: 10,
            event_seq: 1
        }
    );
    // Open B while A is the current target: A becomes draining.
    open(&coordinator, "b", 20, 1, &video_b, 1_300, true);
    assert_eq!(
        coordinator
            .on_event(chat("for-b-1", 2, 1_767_000_000_000, 1_400))
            .disposition,
        EventDisposition::Assigned {
            segment_seq: 20,
            event_seq: 2
        }
    );
    // Closing the non-target seals A without moving B's target.
    let record_a = coordinator.accept_segment(10, 1_500).unwrap();
    assert!(record_a.is_sealed());
    assert_eq!(record_a.rows, 1);
    assert_eq!(
        coordinator
            .on_event(chat("for-b-2", 3, 1_767_000_000_000, 1_600))
            .disposition,
        EventDisposition::Assigned {
            segment_seq: 20,
            event_seq: 3
        }
    );
    let record_b = coordinator.accept_segment(20, 1_700).unwrap();
    assert!(record_b.is_sealed());
    assert_eq!(record_b.rows, 2);
    let rows_a = parse_rows_from_file(&record_a.xml_path);
    let rows_b = parse_rows_from_file(&record_b.xml_path);
    assert_eq!(
        rows_a.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(),
        ["for-a"]
    );
    assert_eq!(
        rows_b.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(),
        ["for-b-1", "for-b-2"]
    );
    // Offsets are relative to each segment's own anchor.
    assert_eq!(elapsed(&rows_a[0]), 0.2);
    assert_eq!(elapsed(&rows_b[0]), 0.1);
    assert_eq!(elapsed(&rows_b[1]), 0.3);
    let stats = coordinator.session_end(1_800).stats;
    assert_eq!(stats.sealed_segments, 2);
    assert_eq!(stats.written_total, 3);
    assert_eq!(stats.dropped_writer_failed_rows, 0);
    assert_balanced(&stats);
}

#[test]
fn events_after_close_buffer_for_the_next_segment_without_rehoming() {
    let dir = tempfile::tempdir().unwrap();
    let coordinator = new_coordinator(options(false));
    let first = open(
        &coordinator,
        "first",
        1,
        0,
        &video(&dir, "part1.mp4"),
        1_000,
        true,
    );
    let report = coordinator.on_event(chat("one", 1, 1_767_000_000_000, 1_100));
    assert!(matches!(report.disposition, EventDisposition::Assigned { .. }));
    let record1 = coordinator.accept_segment(1, 1_200).unwrap();
    assert!(record1.is_sealed());

    // Post-close/pre-open event: buffered, not added to the sealed XML.
    assert_eq!(
        coordinator
            .on_event(chat("between", 2, 1_767_000_000_000, 1_300))
            .disposition,
        EventDisposition::Buffered { event_seq: 2 }
    );
    assert_eq!(coordinator.stats().buffered_rows, 1);
    assert_eq!(parse_rows_from_file(&first.xml_path).len(), 1);

    let second = open(
        &coordinator,
        "second",
        2,
        1,
        &video(&dir, "part2.mp4"),
        1_400,
        true,
    );
    assert_eq!(second.buffered_rows_routed, 1);
    assert_eq!(
        coordinator
            .on_event(chat("after", 3, 1_767_000_000_000, 1_500))
            .disposition,
        EventDisposition::Assigned {
            segment_seq: 2,
            event_seq: 3
        }
    );
    let record2 = coordinator.accept_segment(2, 1_600).unwrap();
    let rows1 = parse_rows_from_file(&record1.xml_path);
    let rows2 = parse_rows_from_file(&record2.xml_path);
    assert_eq!(
        rows1.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(),
        ["one"]
    );
    assert_eq!(
        rows2.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(),
        ["between", "after"]
    );
    assert_eq!(rows2[0].attr("p").split(',').next(), Some("0.000"));
    assert_eq!(rows2[1].attr("p").split(',').next(), Some("0.100"));
    assert!(first.xml_path.exists());
    let stats = coordinator.session_end(1_700).stats;
    assert_eq!(stats.accepted, 3);
    assert_eq!(stats.written_total, 3);
    assert_eq!(stats.dropped_unassigned_at_end_rows, 0);
    assert_balanced(&stats);
}

#[test]
fn empty_or_metadata_only_segments_never_promote_and_never_resurrect() {
    let dir = tempfile::tempdir().unwrap();
    let coordinator = new_coordinator(options(false));
    let video_empty = video(&dir, "metadata.mp4");
    let ack = open(&coordinator, "empty", 1, 0, &video_empty, 1_000, false);
    assert!(!ack.temp_created);
    assert!(!ack.temp_path.exists());
    // Rows received while the empty part is the target are assigned to it and
    // counted, not buffered for the next segment.
    assert_eq!(
        coordinator
            .on_event(chat("discard with empty", 1, 1_767_000_000_000, 1_100))
            .disposition,
        EventDisposition::Assigned {
            segment_seq: 1,
            event_seq: 1
        }
    );
    let record = coordinator.accept_segment(1, 1_200).unwrap();
    assert_eq!(record.state, SegmentXmlState::Failed);
    assert_eq!(record.failure, Some(SegmentXmlFailure::EmptyMedia));
    assert_eq!(record.rows, 1);
    assert_eq!(record.bytes, 0);
    assert!(!record.temp_retained);
    assert_eq!(record.cleanup_error, None);
    assert!(!record.xml_path.exists());
    assert!(!ack.temp_path.exists());
    let stats = coordinator.stats();
    assert_eq!(stats.dropped_empty_segment_rows, 1);
    assert_eq!(stats.failed_segments, 1);
    assert_eq!(stats.sealed_segments, 0);
    assert!(!stats.succeeded());

    // Optimistic open, then a late media probe at accept says empty: the temp
    // is removed and rows are discarded, no final XML.
    let video_late = video(&dir, "late-empty.flv");
    let ack2 = open(&coordinator, "late", 2, 1, &video_late, 1_300, true);
    assert!(ack2.temp_path.exists());
    coordinator.on_event(chat("late row", 2, 1_767_000_000_000, 1_400));
    let record2 = coordinator
        .accept_segment_with_media(2, 1_500, false)
        .unwrap();
    assert_eq!(record2.failure, Some(SegmentXmlFailure::EmptyMedia));
    assert_eq!(record2.rows, 1);
    assert!(!record2.xml_path.exists());
    assert!(!ack2.temp_path.exists());
    assert!(!record2.temp_retained);
    assert_eq!(coordinator.stats().dropped_empty_segment_rows, 2);

    // A segment suppressed at open can never be resurrected by accept(true).
    let ack3 = open(
        &coordinator,
        "still-empty",
        3,
        2,
        &video(&dir, "still-empty.mp4"),
        1_600,
        false,
    );
    let record3 = coordinator
        .accept_segment_with_media(3, 1_700, true)
        .unwrap();
    assert_eq!(record3.failure, Some(SegmentXmlFailure::EmptyMedia));
    assert!(!record3.xml_path.exists());
    let summary = coordinator.session_end(1_800);
    assert!(!summary.succeeded);
    assert_eq!(summary.stats.sealed_segments, 0);
    assert_eq!(summary.stats.failed_segments, 3);
    assert_eq!(summary.stats.accepted, 2);
    assert_eq!(summary.stats.dropped_empty_segment_rows, 2);
    assert_eq!(summary.stats.dropped_writer_failed_rows, 0);
    assert_eq!(summary.stats.dropped_session_end_rows, 0);
    assert_balanced(&summary.stats);
    let _ = ack3;
}

#[test]
fn rejected_segment_discards_rows_without_rehoming_and_reject_releases_target() {
    let dir = tempfile::tempdir().unwrap();
    let coordinator = new_coordinator(options(false));
    let video_a = video(&dir, "a.mp4");
    let ack_a = open(&coordinator, "a", 1, 0, &video_a, 1_000, true);
    coordinator.on_event(chat("lost with rejected video", 1, 1_767_000_000_000, 1_100));
    coordinator.on_event(chat("also lost", 2, 1_767_000_000_000, 1_150));
    let record = coordinator
        .reject_segment_at(1, 1_200, "video was rejected by the supervisor")
        .unwrap();
    assert_eq!(record.state, SegmentXmlState::Failed);
    assert_eq!(
        record.failure,
        Some(SegmentXmlFailure::Rejected {
            reason: "video was rejected by the supervisor".to_owned()
        })
    );
    assert_eq!(record.rows, 2);
    assert_eq!(record.bytes, 0);
    assert!(!record.temp_retained);
    assert!(!record.xml_path.exists());
    assert!(!ack_a.temp_path.exists());
    assert_eq!(record.closed_tick_ms, 1_200);

    // Post-reject event buffers for the next segment and the rejected rows are
    // not re-homed into it.
    assert_eq!(
        coordinator
            .on_event(chat("survivor", 3, 1_767_000_000_000, 1_300))
            .disposition,
        EventDisposition::Buffered { event_seq: 3 }
    );
    open(
        &coordinator,
        "b",
        2,
        1,
        &video(&dir, "b.mp4"),
        1_400,
        true,
    );
    coordinator.on_event(chat("new row", 4, 1_767_000_000_000, 1_500));
    let record_b = coordinator.accept_segment(2, 1_600).unwrap();
    assert!(record_b.is_sealed());
    let rows_b = parse_rows_from_file(&record_b.xml_path);
    assert_eq!(
        rows_b
            .iter()
            .map(|row| row.text.as_str())
            .collect::<Vec<_>>(),
        ["survivor", "new row"]
    );
    let stats = coordinator.stats();
    assert_eq!(stats.dropped_rejected_segment_rows, 2);
    assert_eq!(stats.accepted, 4);
    assert_eq!(stats.pending_rows, 0);
    assert_eq!(stats.written_total, 2);
    assert_eq!(stats.sealed_segments, 1);
    assert_eq!(stats.failed_segments, 1);
    assert_eq!(stats.buffered_rows, 0);
    assert_balanced(&stats);
    let summary = coordinator.session_end(1_700);
    assert!(summary.succeeded);
    assert_balanced(&summary.stats);
}

#[test]
fn session_end_discards_open_segments_and_post_roll_then_ignores_later_events() {
    let dir = tempfile::tempdir().unwrap();
    let coordinator = new_coordinator(options(false));
    open(
        &coordinator,
        "still-open",
        7,
        0,
        &video(&dir, "part.mp4"),
        1_000,
        true,
    );
    coordinator.on_event(chat("open row", 1, 1_767_000_000_000, 1_100));
    // Second open means the first is draining; both are still open.
    open(
        &coordinator,
        "draining",
        8,
        1,
        &video(&dir, "part2.mp4"),
        1_200,
        true,
    );
    let summary = coordinator.session_end(1_300);
    assert!(!summary.succeeded);
    assert_eq!(summary.stats.failed_segments, 2);
    assert_eq!(summary.stats.dropped_session_end_rows, 1);
    assert_eq!(summary.stats.sealed_segments, 0);
    assert_eq!(summary.stats.pending_rows, 0);
    assert_eq!(summary.stats.buffered_rows, 0);
    assert_balanced(&summary.stats);
    let records = coordinator.drain_records();
    assert_eq!(records.len(), 2);
    assert!(records.iter().all(|record| {
        record.state == SegmentXmlState::Failed
            && record.failure == Some(SegmentXmlFailure::SessionEnded)
            && !record.xml_path.exists()
            && !record.temp_path.exists()
    }));
    // Deterministic emission order by seq.
    assert_eq!(records[0].seq, 7);
    assert_eq!(records[1].seq, 8);
    assert!(!video(&dir, "part.xml").exists());
    assert!(!video(&dir, "part2.xml").exists());
    // Idempotent: nothing new emitted or counted.
    let again = coordinator.session_end(1_400);
    assert_eq!(again.stats.failed_segments, 2);
    assert!(coordinator.drain_records().is_empty());
    // Events after end are not part of the session counters.
    let report = coordinator.on_event(chat("too late", 2, 1_767_000_000_000, 1_500));
    assert_eq!(report.disposition, EventDisposition::SessionEnded);
    let stats = coordinator.stats();
    assert_eq!(stats.events_received, 1);
    assert_eq!(stats.accepted, 1);
    assert_eq!(stats.events_after_end, 1);
    assert_eq!(coordinator.pending_record_count(), 0);
    assert!(coordinator.open_segment(open_request(
        "after-end",
        9,
        2,
        &video(&dir, "part3.mp4"),
        1_600,
        true
    ))
    .is_err());
    assert!(coordinator.reject_segment(7, "late").is_err());
    assert!(coordinator.accept_segment(7, 1_700).is_err());
}

#[test]
fn post_roll_buffer_is_dropped_at_session_end_while_prior_seals_remain_successful() {
    let dir = tempfile::tempdir().unwrap();
    let coordinator = new_coordinator(options(false));
    open(
        &coordinator,
        "sealed",
        1,
        0,
        &video(&dir, "ok.mp4"),
        1_000,
        true,
    );
    coordinator.on_event(chat("inside", 1, 1_767_000_000_000, 1_100));
    let sealed = coordinator.accept_segment(1, 1_200).unwrap();
    assert!(sealed.is_sealed());
    assert_eq!(
        coordinator
            .on_event(chat("post roll", 2, 1_767_000_000_000, 1_300))
            .disposition,
        EventDisposition::Buffered { event_seq: 2 }
    );
    assert_eq!(coordinator.stats().buffered_rows, 1);
    let summary = coordinator.session_end(1_400);
    assert!(summary.succeeded);
    assert_eq!(summary.stats.buffered_rows, 0);
    assert_eq!(summary.stats.dropped_unassigned_at_end_rows, 1);
    assert!(summary.stats.dropped_unassigned_at_end_bytes > 0);
    assert_eq!(summary.stats.written_total, 1);
    assert_eq!(summary.stats.sealed_segments, 1);
    assert_balanced(&summary.stats);
    // No post-roll XML was created and the sealed XML is untouched.
    let entries: Vec<_> = fs::read_dir(dir.path().join(".loom-danmaku"))
        .map(|iter| iter.map(|entry| entry.unwrap().file_name()).collect())
        .unwrap_or_default();
    assert!(entries.is_empty(), "unexpected temp files: {entries:?}");
    assert_eq!(parse_rows_from_file(&sealed.xml_path).len(), 1);
}

#[test]
fn preopen_fifo_overflow_drops_oldest_by_rows_and_bytes_and_keeps_newest() {
    let dir = tempfile::tempdir().unwrap();
    // Row-count bound.
    let coordinator = new_coordinator(options(false).with_buffer_limits(2, 1 << 20));
    let e1 = chat("one", 1, 1_767_000_000_000, 100);
    let e2 = chat("two", 2, 1_767_000_000_000, 200);
    let e3 = chat("three", 3, 1_767_000_000_000, 300);
    for event in [e1, e2, e3] {
        let report = coordinator.on_event(event);
        assert!(matches!(
            report.disposition,
            EventDisposition::Buffered { .. } | EventDisposition::DroppedBufferOverflow
        ));
    }
    let stats = coordinator.stats();
    assert_eq!(stats.accepted, 3);
    assert_eq!(stats.buffered_rows, 2);
    assert_eq!(stats.buffer_peak_rows, 2);
    assert_eq!(stats.dropped_buffer_overflow_rows, 1);
    assert!(stats.dropped_buffer_overflow_bytes > 0);
    open(
        &coordinator,
        "rows",
        1,
        0,
        &video(&dir, "rows.mp4"),
        1_000,
        true,
    );
    let record = coordinator.accept_segment(1, 1_100).unwrap();
    let rows = parse_rows_from_file(&record.xml_path);
    assert_eq!(
        rows.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(),
        ["two", "three"]
    );
    let summary = coordinator.session_end(1_200);
    assert_eq!(summary.stats.written_total, 2);
    assert_eq!(summary.stats.dropped_buffer_overflow_rows, 1);
    assert_balanced(&summary.stats);

    // Byte bound: keep the newest record when the oldest no longer fits.
    let byte_options = options(false);
    let short = chat("s", 1, 1_767_000_000_000, 100);
    let long = chat(&"L".repeat(400), 2, 1_767_000_000_000, 200);
    let weight_short = row_weight(&short, &byte_options);
    let weight_long = row_weight(&long, &byte_options);
    assert!(weight_long > weight_short);
    let coordinator = new_coordinator(
        byte_options.with_buffer_limits(100, weight_short + weight_long - 1),
    );
    assert_eq!(
        coordinator.on_event(short).disposition,
        EventDisposition::Buffered { event_seq: 1 }
    );
    assert_eq!(
        coordinator.on_event(long).disposition,
        EventDisposition::Buffered { event_seq: 2 }
    );
    let stats = coordinator.stats();
    assert_eq!(stats.buffered_rows, 1);
    assert_eq!(stats.dropped_buffer_overflow_rows, 1);
    assert_eq!(stats.dropped_buffer_overflow_bytes, weight_short);
    open(
        &coordinator,
        "bytes",
        1,
        0,
        &video(&dir, "bytes.mp4"),
        1_000,
        true,
    );
    let record = coordinator.accept_segment(1, 1_100).unwrap();
    let rows = parse_rows_from_file(&record.xml_path);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text.len(), 400);
    let summary = coordinator.session_end(1_200);
    assert_eq!(summary.stats.accepted, 2);
    assert_eq!(summary.stats.dropped_buffer_overflow_rows, 1);
    assert_balanced(&summary.stats);

    // A single row larger than the byte bound is dropped with the same counter.
    let oversized = chat(&"X".repeat(100), 3, 1_767_000_000_900, 300);
    let oversized_options = options(false);
    let weight = row_weight(&oversized, &oversized_options);
    let coordinator = new_coordinator(oversized_options.with_buffer_limits(100, weight - 1));
    let report = coordinator.on_event(oversized);
    assert_eq!(report.disposition, EventDisposition::DroppedBufferOverflow);
    let stats = coordinator.stats();
    assert_eq!(stats.accepted, 1);
    assert_eq!(stats.buffered_rows, 0);
    assert_eq!(stats.dropped_buffer_overflow_rows, 1);
    assert_balanced(&stats);
}

#[test]
fn disabled_kinds_and_non_recordable_events_are_filtered_before_dedup_and_uid_stats() {
    let dir = tempfile::tempdir().unwrap();
    let content = DanmakuCaptureOptions {
        gift: false,
        super_chat: true,
        guard: true,
        room_changes: false,
        server_timestamp: true,
        raw: false,
    };
    let coordinator = new_coordinator(SessionCaptureOptions::new(
        ROOM_ID,
        SESSION_ID,
        content,
    ));
    open(
        &coordinator,
        "filter",
        1,
        0,
        &video(&dir, "filter.mp4"),
        1_000,
        true,
    );
    // Disabled gift: filtered, no seq/XML/UID stat.
    let report = coordinator.on_event(plain(
        &gift_json(Some("g1"), 41, "辣条", 1, 1_767_000_005),
        1_100,
    ));
    assert_eq!(report.disposition, EventDisposition::FilteredDisabledKind);
    // Non-recordable interaction: ignored, no seq/XML/UID stat.
    let report = coordinator.on_event(plain(
        r#"{"cmd":"INTERACT_WORD","data":{"uid":42,"uname":"u","msg_type":2}}"#,
        1_200,
    ));
    assert_eq!(report.disposition, EventDisposition::IgnoredNotRecordable);
    // Disabled room change: filtered.
    assert_eq!(
        coordinator
            .on_event(plain(&room_change_json("title"), 1_300))
            .disposition,
        EventDisposition::FilteredDisabledKind
    );
    // Enabled chat: accepted.
    assert_eq!(
        coordinator
            .on_event(chat("kept", 43, 1_767_000_000_000, 1_400))
            .disposition,
        EventDisposition::Assigned {
            segment_seq: 1,
            event_seq: 1
        }
    );
    // A second disabled gift with the same business id still only counts as
    // filtered (filtering happens before dedup).
    assert_eq!(
        coordinator
            .on_event(plain(
                &gift_json(Some("g1"), 41, "辣条", 1, 1_767_000_005),
                1_500
            ))
            .disposition,
        EventDisposition::FilteredDisabledKind
    );
    let record = coordinator.accept_segment(1, 1_600).unwrap();
    assert!(record.is_sealed());
    let rows = parse_rows_from_file(&record.xml_path);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "kept");
    let xml = fs::read_to_string(&record.xml_path).unwrap();
    // Root flags reflect the frozen options, and the disabled kinds are absent.
    assert!(xml.contains("gift=\"0\" super_chat=\"1\" guard=\"1\" room_change=\"0\""));
    assert!(!xml.contains("<gift"));
    assert!(!xml.contains("<roomchange"));
    // The options value is frozen for the session; mutating a returned clone
    // cannot change later headers/filtering.
    let mut snapshot = coordinator.options();
    snapshot.session_id = "changed".to_owned();
    snapshot.content.gift = true;
    assert_eq!(coordinator.options().session_id, SESSION_ID);
    assert!(!coordinator.options().content.gift);
    let summary = coordinator.session_end(1_700);
    let stats = &summary.stats;
    assert_eq!(stats.events_received, 5);
    assert_eq!(stats.filtered_disabled_kind, 3);
    assert_eq!(stats.ignored_non_recordable, 1);
    assert_eq!(stats.accepted, 1);
    assert_eq!(stats.duplicates_suppressed, 0);
    assert_eq!(stats.by_kind.chat, 1);
    assert_eq!(stats.by_kind.gift, 0);
    assert_eq!(stats.unique_uids.chat, 1);
    assert_eq!(stats.unique_uids.gift, 0);
    assert_eq!(stats.unique_uids.guard, 0);
    assert_eq!(stats.unique_uids.super_chat, 0);
    assert!(!stats.unique_uids.truncated);
    assert_balanced(stats);
}

#[test]
fn within_one_epoch_only_business_ids_are_deduplicated_and_chat_repeats_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let coordinator = new_coordinator(options(false));
    open(
        &coordinator,
        "dedup",
        1,
        0,
        &video(&dir, "dedup.mp4"),
        1_000,
        true,
    );
    let sent = 1_767_000_000_000;
    // Three byte-identical chat notifications in one epoch are all accepted:
    // chat has no stable business id and must never be deduped by fingerprint
    // inside one connection.
    for (index, tick) in [1_100u64, 1_200, 1_300].into_iter().enumerate() {
        assert_eq!(
            coordinator
                .on_event(chat("same chat", 42, sent, tick))
                .disposition,
            EventDisposition::Assigned {
                segment_seq: 1,
                event_seq: index as u64 + 1
            }
        );
    }
    // Same SuperChat business id twice (even with different text).
    let sc_first = plain(&super_chat_json(Some(900), 50, "first text", 1_767_000_006), 1_400);
    let sc_second = plain(&super_chat_json(Some(900), 50, "other text", 1_767_000_006), 1_500);
    assert!(matches!(
        coordinator.on_event(sc_first).disposition,
        EventDisposition::Assigned { .. }
    ));
    assert_eq!(
        coordinator.on_event(sc_second).disposition,
        EventDisposition::DuplicateSuppressed
    );
    // Same gift transaction id twice.
    let gift_first = plain(&gift_json(Some("g-1"), 51, "辣条", 1, 1_767_000_005), 1_600);
    let gift_second = plain(&gift_json(Some("g-1"), 51, "辣条", 2, 1_767_000_005), 1_700);
    assert!(matches!(
        coordinator.on_event(gift_first).disposition,
        EventDisposition::Assigned { .. }
    ));
    assert_eq!(
        coordinator.on_event(gift_second).disposition,
        EventDisposition::DuplicateSuppressed
    );
    // Same guard business id twice.
    let guard_first = plain(&guard_json(Some("gu-1"), 52, 3, 1_767_000_007), 1_800);
    let guard_second = plain(&guard_json(Some("gu-1"), 52, 3, 1_767_000_007), 1_900);
    assert!(matches!(
        coordinator.on_event(guard_first).disposition,
        EventDisposition::Assigned { .. }
    ));
    assert_eq!(
        coordinator.on_event(guard_second).disposition,
        EventDisposition::DuplicateSuppressed
    );
    // Same chat text/uid/color/mode with a different server timestamp is a
    // different message and is accepted.
    assert!(matches!(
        coordinator
            .on_event(chat("same chat", 42, sent + 1, 2_000))
            .disposition,
        EventDisposition::Assigned { .. }
    ));

    let record = coordinator.accept_segment(1, 3_000).unwrap();
    assert!(record.is_sealed());
    let rows = parse_rows_from_file(&record.xml_path);
    let names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
    assert_eq!(names, ["d", "d", "d", "sc", "gift", "guard", "d"]);
    assert_eq!(rows[0].text, "same chat");
    assert_eq!(rows[1].text, "same chat");
    assert_eq!(rows[2].text, "same chat");
    assert_eq!(rows[3].text, "first text");
    assert_eq!(rows[6].text, "same chat");
    let summary = coordinator.session_end(3_100);
    let stats = &summary.stats;
    assert!(summary.succeeded);
    assert_eq!(stats.events_received, 10);
    assert_eq!(stats.accepted, 7);
    assert_eq!(stats.duplicates_suppressed, 3);
    assert_eq!(stats.duplicates_within_epoch, 3);
    assert_eq!(stats.duplicates_replay_business_id, 0);
    assert_eq!(stats.duplicates_replay_fingerprint, 0);
    assert_eq!(stats.duplicates_by_kind.chat, 0);
    assert_eq!(stats.duplicates_by_kind.super_chat, 1);
    assert_eq!(stats.duplicates_by_kind.gift, 1);
    assert_eq!(stats.duplicates_by_kind.guard, 1);
    assert_eq!(stats.by_kind.chat, 4);
    assert_eq!(stats.by_kind.super_chat, 1);
    assert_eq!(stats.by_kind.gift, 1);
    assert_eq!(stats.by_kind.guard, 1);
    assert_eq!(stats.unique_uids.chat, 1);
    assert_eq!(stats.unique_uids.gift, 1);
    assert_eq!(stats.unique_uids.guard, 1);
    assert_eq!(stats.unique_uids.super_chat, 1);
    assert_eq!(stats.written_total, 7);
    assert_balanced(stats);
}

#[test]
fn reconnect_replay_guard_uses_fingerprint_multiplicity_and_never_dedups_new_server_timestamps() {
    let dir = tempfile::tempdir().unwrap();
    let coordinator = new_coordinator(options(false));
    open(
        &coordinator,
        "replay",
        1,
        0,
        &video(&dir, "replay.mp4"),
        0,
        true,
    );
    let sent = 1_767_000_000_000;
    // Epoch 1: two identical chat events (accepted; chat has no business id).
    for tick in [100u64, 200] {
        assert!(matches!(
            coordinator
                .on_event(chat_in_epoch("replayed", 7, sent, tick, 1))
                .disposition,
            EventDisposition::Assigned { .. }
        ));
    }
    // Epoch 2: the first two copies are suppressed (multiplicity 2); the next
    // two are legitimate repeats within the new epoch and are accepted.
    for tick in [300u64, 400] {
        assert_eq!(
            coordinator
                .on_event(chat_in_epoch("replayed", 7, sent, tick, 2))
                .disposition,
            EventDisposition::DuplicateSuppressed
        );
    }
    for tick in [500u64, 600] {
        assert!(matches!(
            coordinator
                .on_event(chat_in_epoch("replayed", 7, sent, tick, 2))
                .disposition,
            EventDisposition::Assigned { .. }
        ));
    }
    // Epoch 3 snapshots epoch 2's two accepted copies; the first two are
    // suppressed, the third is accepted.
    for tick in [700u64, 800] {
        assert_eq!(
            coordinator
                .on_event(chat_in_epoch("replayed", 7, sent, tick, 3))
                .disposition,
            EventDisposition::DuplicateSuppressed
        );
    }
    assert!(matches!(
        coordinator
            .on_event(chat_in_epoch("replayed", 7, sent, 900, 3))
            .disposition,
        EventDisposition::Assigned { .. }
    ));
    // Same text/uid but a different server timestamp is never deduped across
    // a reconnect.
    assert!(matches!(
        coordinator
            .on_event(chat_in_epoch("replayed", 7, sent + 1, 1_000, 3))
            .disposition,
        EventDisposition::Assigned { .. }
    ));
    let record = coordinator.accept_segment(1, 1_100).unwrap();
    assert_eq!(record.rows, 6);
    let rows = parse_rows_from_file(&record.xml_path);
    assert_eq!(rows.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(), vec!["replayed"; 6]);
    let times: Vec<f64> = rows.iter().map(elapsed).collect();
    assert!(times.windows(2).all(|pair| pair[0] <= pair[1]), "{times:?}");
    let stats = coordinator.session_end(1_200).stats;
    assert_eq!(stats.events_received, 10);
    assert_eq!(stats.accepted, 6);
    assert_eq!(stats.duplicates_suppressed, 4);
    assert_eq!(stats.duplicates_replay_fingerprint, 4);
    assert_eq!(stats.duplicates_replay_business_id, 0);
    assert_eq!(stats.duplicates_within_epoch, 0);
    assert_eq!(stats.duplicates_by_kind.chat, 4);
    assert_eq!(stats.unique_uids.chat, 1);
    assert_eq!(stats.written_total, 6);
    assert_balanced(&stats);
}

#[test]
fn replay_guard_expires_old_entries_and_business_ids_replay_and_dedup_per_epoch() {
    // Replay window expiry: the same old-epoch fingerprint is accepted once
    // the new epoch is more than the configured window later.
    let coordinator = new_coordinator(options(false).with_dedup(16_384, 5_000));
    let sent = 1_767_000_000_000;
    let old = parse_event(
        &chat_json("old", 9, sent),
        100,
        1,
        UNIX_BASE + 100,
        RawRetention::off(),
    );
    assert!(matches!(
        coordinator.on_event(old).disposition,
        EventDisposition::Buffered { .. }
    ));
    let late = parse_event(
        &chat_json("old", 9, sent),
        10_000,
        2,
        UNIX_BASE + 10_000,
        RawRetention::off(),
    );
    assert!(
        matches!(
            coordinator.on_event(late).disposition,
            EventDisposition::Buffered { .. }
        ),
        "an entry older than the replay window must not suppress a new event"
    );
    let stats = coordinator.session_end(10_100).stats;
    assert_eq!(stats.duplicates_suppressed, 0);
    assert_eq!(stats.accepted, 2);
    assert_eq!(stats.dropped_unassigned_at_end_rows, 2);
    assert_balanced(&stats);

    // Business ids replay across reconnects and are then deduped within the
    // new epoch.
    let dir = tempfile::tempdir().unwrap();
    let coordinator = new_coordinator(options(false));
    open(
        &coordinator,
        "sc",
        1,
        0,
        &video(&dir, "sc.mp4"),
        0,
        true,
    );
    let epoch1 = parse_event(
        &super_chat_json(Some(900), 50, "epoch1", 1_767_000_006),
        100,
        1,
        UNIX_BASE + 100,
        RawRetention::off(),
    );
    assert!(matches!(
        coordinator.on_event(epoch1).disposition,
        EventDisposition::Assigned { .. }
    ));
    let replay = parse_event(
        &super_chat_json(Some(900), 50, "replay", 1_767_000_006),
        200,
        2,
        UNIX_BASE + 200,
        RawRetention::off(),
    );
    assert_eq!(
        coordinator.on_event(replay).disposition,
        EventDisposition::DuplicateSuppressed
    );
    let again = parse_event(
        &super_chat_json(Some(900), 50, "new in epoch2", 1_767_000_006),
        300,
        2,
        UNIX_BASE + 300,
        RawRetention::off(),
    );
    assert!(
        matches!(
            coordinator.on_event(again).disposition,
            EventDisposition::Assigned { .. }
        ),
        "after the replay multiplicity is consumed, a new-epoch event is accepted"
    );
    let within = parse_event(
        &super_chat_json(Some(900), 50, "duplicate in epoch2", 1_767_000_006),
        400,
        2,
        UNIX_BASE + 400,
        RawRetention::off(),
    );
    assert_eq!(
        coordinator.on_event(within).disposition,
        EventDisposition::DuplicateSuppressed
    );
    let record = coordinator.accept_segment(1, 500).unwrap();
    let rows = parse_rows_from_file(&record.xml_path);
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row.name == "sc"));
    assert_eq!(rows[0].text, "epoch1");
    assert_eq!(rows[1].text, "new in epoch2");
    let stats = coordinator.session_end(600).stats;
    assert_eq!(stats.accepted, 2);
    assert_eq!(stats.duplicates_suppressed, 2);
    assert_eq!(stats.duplicates_replay_business_id, 1);
    assert_eq!(stats.duplicates_within_epoch, 1);
    assert_eq!(stats.duplicates_replay_fingerprint, 0);
    assert_eq!(stats.duplicates_by_kind.super_chat, 2);
    assert_eq!(stats.written_total, 2);
    assert_balanced(&stats);
}

#[test]
fn unique_uid_stats_are_bounded_and_count_only_accepted_events() {
    let dir = tempfile::tempdir().unwrap();
    let coordinator = new_coordinator(options(false).with_unique_uid_limit(1));
    open(
        &coordinator,
        "uids",
        1,
        0,
        &video(&dir, "uids.mp4"),
        1_000,
        true,
    );
    // Two distinct chat senders; only one uid fits the per-kind cap.
    coordinator.on_event(chat("one", 100, 1_767_000_000_000, 1_100));
    coordinator.on_event(chat("two", 200, 1_767_000_000_000, 1_200));
    // Duplicate business id (suppressed) must not add its uid again, and a
    // filtered-disabled kind's uid is never counted.
    let sc = super_chat_json(Some(5), 300, "u", 1_767_000_006);
    coordinator.on_event(plain(&sc, 1_300));
    coordinator.on_event(plain(&sc, 1_400));
    let mut content = all_content(false);
    content.gift = false;
    let filtered = new_coordinator(SessionCaptureOptions::new(ROOM_ID, SESSION_ID, content));
    filtered.on_event(plain(&gift_json(Some("g"), 400, "g", 1, 1_767_000_005), 100));
    let record = coordinator.accept_segment(1, 1_500).unwrap();
    assert!(record.is_sealed());
    let stats = coordinator.session_end(1_600).stats;
    assert_eq!(stats.accepted, 3);
    assert_eq!(stats.unique_uids.chat, 1);
    assert_eq!(stats.unique_uids.super_chat, 1);
    assert!(stats.unique_uids.truncated);
    assert_eq!(stats.duplicates_suppressed, 1);
    assert_balanced(&stats);
    assert_eq!(filtered.stats().accepted, 0);
    assert_eq!(filtered.stats().unique_uids.gift, 0);
}

#[test]
fn raw_flags_and_row_attributes_follow_the_one_frozen_options_value() {
    let dir = tempfile::tempdir().unwrap();
    let sent = 1_767_000_000_000;
    let json_events = [
        chat_json("raw chat", 1, sent),
        gift_json(Some("g-raw"), 2, "辣条", 1, 1_767_000_005),
        super_chat_json(Some(7), 3, "raw sc", 1_767_000_006),
        guard_json(Some("gu-raw"), 4, 3, 1_767_000_007),
    ];

    // A: raw option on and the parser retained raw. Every row carries raw and
    // the root says raw="1".
    let raw_options = options(true);
    let coordinator = new_coordinator(raw_options.clone());
    open(
        &coordinator,
        "raw-on",
        1,
        0,
        &video(&dir, "raw-on.mp4"),
        1_000,
        true,
    );
    for (index, json) in json_events.iter().enumerate() {
        let event = parse_event(
            json,
            1_100 + index as u64 * 100,
            1,
            UNIX_BASE + 1_100 + index as i64 * 100,
            raw_options.raw_retention(),
        );
        assert!(event.raw.is_some());
        assert!(matches!(
            coordinator.on_event(event).disposition,
            EventDisposition::Assigned { .. }
        ));
    }
    let record = coordinator.accept_segment(1, 2_000).unwrap();
    let xml = fs::read_to_string(&record.xml_path).unwrap();
    assert!(xml.contains("gift=\"1\" super_chat=\"1\" guard=\"1\" room_change=\"1\" server_timestamp=\"1\" raw=\"1\""));
    let rows = parse_rows_from_file(&record.xml_path);
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|row| row.has("raw")));
    assert!(rows[0].attr("raw").starts_with("[[0,1,25,"));
    assert!(rows[0].attr("raw").contains("\"raw chat\""));
    assert!(rows[1].attr("raw").contains("\"giftName\":\"辣条\""));
    assert!(rows[2].attr("raw").contains("\"message\":\"raw sc\""));
    assert!(rows[3].attr("raw").contains("\"guard_level\":3"));
    let stats = coordinator.session_end(2_100).stats;
    assert_eq!(stats.accepted, 4);
    assert_eq!(stats.raw_events_with_raw, 4);
    assert_eq!(stats.raw_events_stripped, 0);
    assert_eq!(stats.raw_events_unavailable, 0);
    assert_balanced(&stats);

    // B: raw option off even though the parser retained raw: rows and root have
    // no raw, and all four accepted events are counted as stripped.
    let no_raw_options = options(false);
    let coordinator = new_coordinator(no_raw_options.clone());
    open(
        &coordinator,
        "raw-off",
        1,
        0,
        &video(&dir, "raw-off.mp4"),
        1_000,
        true,
    );
    for (index, json) in json_events.iter().enumerate() {
        let event = parse_event(
            json,
            1_100 + index as u64 * 100,
            1,
            UNIX_BASE + 1_100 + index as i64 * 100,
            RawRetention::bounded(8_192),
        );
        assert!(event.raw.is_some());
        coordinator.on_event(event);
    }
    let record = coordinator.accept_segment(1, 2_000).unwrap();
    let xml = fs::read_to_string(&record.xml_path).unwrap();
    assert!(xml.contains("raw=\"0\""));
    let rows = parse_rows_from_file(&record.xml_path);
    assert!(rows.iter().all(|row| !row.has("raw")));
    // Only the root's raw="0" remains; no row carries a raw attribute.
    assert_eq!(xml.matches(" raw=\"").count(), 1);
    let stats = coordinator.session_end(2_100).stats;
    assert_eq!(stats.accepted, 4);
    assert_eq!(stats.raw_events_with_raw, 0);
    assert_eq!(stats.raw_events_stripped, 4);
    assert_eq!(stats.raw_events_unavailable, 0);
    assert_balanced(&stats);

    // C: raw option on but the parser did not retain raw: root advertises
    // raw="1", rows cannot carry raw, and the events are counted unavailable.
    let coordinator = new_coordinator(options(true));
    open(
        &coordinator,
        "raw-missing",
        1,
        0,
        &video(&dir, "raw-missing.mp4"),
        1_000,
        true,
    );
    for (index, json) in json_events.iter().enumerate() {
        let event = parse_event(
            json,
            1_100 + index as u64 * 100,
            1,
            UNIX_BASE + 1_100 + index as i64 * 100,
            RawRetention::off(),
        );
        assert!(event.raw.is_none());
        coordinator.on_event(event);
    }
    let record = coordinator.accept_segment(1, 2_000).unwrap();
    let xml = fs::read_to_string(&record.xml_path).unwrap();
    assert!(xml.contains("raw=\"1\""));
    assert_eq!(xml.matches(" raw=\"").count(), 1);
    let stats = coordinator.session_end(2_100).stats;
    assert_eq!(stats.accepted, 4);
    assert_eq!(stats.raw_events_with_raw, 0);
    assert_eq!(stats.raw_events_stripped, 0);
    assert_eq!(stats.raw_events_unavailable, 4);
    assert_balanced(&stats);
}

#[test]
fn flush_and_sync_timers_are_driven_by_caller_ticks_not_system_time() {
    let dir = tempfile::tempdir().unwrap();
    let coordinator = new_coordinator(options(false));
    let ack = open(
        &coordinator,
        "timers",
        1,
        0,
        &video(&dir, "timers.mp4"),
        0,
        true,
    );
    let temp = ack.temp_path.clone();
    // The header was flushed at open; rows are not on disk until a timer/tick.
    let on_disk = fs::read_to_string(&temp).unwrap();
    assert!(on_disk.starts_with("<?xml"));
    assert!(!on_disk.contains("hello"));
    assert_eq!(coordinator.stats().flush_calls, 1);

    assert!(matches!(
        coordinator
            .on_event(chat("hello", 1, 1_767_000_000_000, 0))
            .disposition,
        EventDisposition::Assigned { .. }
    ));
    assert!(!fs::read_to_string(&temp).unwrap().contains("hello"));
    coordinator.tick(999);
    assert!(!fs::read_to_string(&temp).unwrap().contains("hello"));
    assert_eq!(coordinator.stats().flush_calls, 1);
    coordinator.tick(1_000);
    assert!(
        fs::read_to_string(&temp).unwrap().contains("hello"),
        "the 1 s flush timer must flush the buffered row"
    );
    assert_eq!(coordinator.stats().flush_calls, 2);
    assert_eq!(coordinator.stats().sync_data_calls, 0);

    coordinator.tick(9_999);
    assert_eq!(coordinator.stats().sync_data_calls, 0);
    coordinator.tick(10_000);
    assert_eq!(
        coordinator.stats().sync_data_calls,
        1,
        "the ~10 s timer must call sync_data even for an already-flushed row"
    );
    assert!(matches!(
        coordinator
            .on_event(chat("later", 2, 1_767_000_000_000, 10_500))
            .disposition,
        EventDisposition::Assigned { .. }
    ));
    let record = coordinator.accept_segment(1, 11_000).unwrap();
    assert!(record.is_sealed());
    let rows = parse_rows_from_file(&record.xml_path);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].text, "hello");
    assert_eq!(rows[1].text, "later");
    let stats = coordinator.session_end(11_100).stats;
    assert_eq!(stats.sync_all_calls, 1);
    assert_balanced(&stats);
}

#[test]
fn sixty_four_rows_flush_without_any_tick() {
    let dir = tempfile::tempdir().unwrap();
    let coordinator = new_coordinator(options(false));
    let ack = open(
        &coordinator,
        "rows",
        1,
        0,
        &video(&dir, "rows.mp4"),
        0,
        true,
    );
    let sent = 1_767_000_000_000;
    for index in 0..63u64 {
        assert!(matches!(
            coordinator
                .on_event(chat(
                    &format!("row-{index}"),
                    index + 1,
                    sent,
                    0
                ))
                .disposition,
            EventDisposition::Assigned { .. }
        ));
    }
    assert!(
        !fs::read_to_string(&ack.temp_path)
            .unwrap()
            .contains("row-62"),
        "63 rows must still be below the 64-row flush threshold"
    );
    coordinator.on_event(chat("row-63", 64, sent, 0));
    assert!(
        fs::read_to_string(&ack.temp_path)
            .unwrap()
            .contains("row-63"),
        "the 64th row must trigger a flush at the same tick"
    );
    let record = coordinator.accept_segment(1, 100).unwrap();
    assert_eq!(record.rows, 64);
    assert_eq!(parse_rows_from_file(&record.xml_path).len(), 64);
    let stats = coordinator.session_end(200).stats;
    assert_eq!(stats.accepted, 64);
    assert_eq!(stats.written_total, 64);
    assert_eq!(stats.sync_all_calls, 1);
    assert_balanced(&stats);
}

#[test]
fn collisions_invalid_arguments_and_terminal_reuse_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let coordinator = new_coordinator(options(false));
    let sent = 1_767_000_000_000;

    // Argument/API errors are Err and leave no files behind.
    assert!(matches!(
        coordinator.open_segment(open_request(
            "../escape",
            1,
            0,
            &video(&dir, "x.mp4"),
            0,
            true
        )),
        Err(bililiveloom_danmaku::CoordinatorError::InvalidBindingId(_))
    ));
    assert!(matches!(
        coordinator.open_segment(open_request(
            "bad-video",
            1,
            0,
            &video(&dir, "already.xml"),
            0,
            true
        )),
        Err(bililiveloom_danmaku::CoordinatorError::InvalidFinalVideoPath(_))
    ));
    assert!(matches!(
        coordinator.open_segment(open_request(
            "missing-dir",
            1,
            0,
            &dir.path().join("does-not-exist").join("v.mp4"),
            0,
            true
        )),
        Err(bililiveloom_danmaku::CoordinatorError::FinalVideoDirectoryMissing(_))
    ));
    assert!(matches!(
        coordinator.accept_segment(99, 0),
        Err(bililiveloom_danmaku::CoordinatorError::UnknownSegment(99))
    ));
    assert!(matches!(
        coordinator.reject_segment(99, "nope"),
        Err(bililiveloom_danmaku::CoordinatorError::UnknownSegment(99))
    ));

    // Final XML already exists at open: never overwrite, no temp created.
    let collide_video = video(&dir, "collide.mp4");
    let collide_xml = dir.path().join("collide.xml");
    fs::write(&collide_xml, "precious final").unwrap();
    assert!(matches!(
        coordinator.open_segment(open_request(
            "collide",
            1,
            0,
            &collide_video,
            0,
            true
        )),
        Err(bililiveloom_danmaku::CoordinatorError::FinalXmlExists(_))
    ));
    assert_eq!(fs::read_to_string(&collide_xml).unwrap(), "precious final");
    assert!(!dir
        .path()
        .join(".loom-danmaku")
        .join("collide.xml.tmp")
        .exists());

    // Stale temp at open: never truncate it.
    let stale_temp_dir = dir.path().join(".loom-danmaku");
    fs::create_dir_all(&stale_temp_dir).unwrap();
    let stale_temp = stale_temp_dir.join("stale.xml.tmp");
    fs::write(&stale_temp, "stale temp").unwrap();
    assert!(matches!(
        coordinator.open_segment(open_request(
            "stale",
            1,
            0,
            &video(&dir, "stale.mp4"),
            0,
            true
        )),
        Err(bililiveloom_danmaku::CoordinatorError::TempXmlExists(_))
    ));
    assert_eq!(fs::read_to_string(&stale_temp).unwrap(), "stale temp");
    assert!(!dir.path().join("stale.xml").exists());

    // Open a valid segment, then verify duplicate binding/seq/final-path
    // requests are rejected without disturbing it.
    let video_ok = video(&dir, "ok.mp4");
    let ack = open(&coordinator, "ok", 2, 0, &video_ok, 1_000, true);
    assert!(matches!(
        coordinator.open_segment(open_request(
            "ok",
            3,
            1,
            &video(&dir, "other.mp4"),
            1_000,
            true
        )),
        Err(bililiveloom_danmaku::CoordinatorError::DuplicateBindingId(_))
    ));
    assert!(matches!(
        coordinator.open_segment(open_request(
            "other-seq",
            2,
            1,
            &video(&dir, "other2.mp4"),
            1_000,
            true
        )),
        Err(bililiveloom_danmaku::CoordinatorError::DuplicateSegmentSeq(2))
    ));
    assert!(matches!(
        coordinator.open_segment(open_request(
            "other-path",
            3,
            1,
            &video_ok,
            1_000,
            true
        )),
        Err(bililiveloom_danmaku::CoordinatorError::DuplicateFinalXmlPath(_))
    ));
    coordinator.on_event(chat("kept", 1, sent, 1_100));
    let sealed = coordinator.accept_segment(2, 1_200).unwrap();
    assert!(sealed.is_sealed());
    assert!(ack.xml_path.exists());
    assert!(matches!(
        coordinator.accept_segment(2, 1_300),
        Err(bililiveloom_danmaku::CoordinatorError::SegmentAlreadyClosed(2))
    ));
    assert!(matches!(
        coordinator.reject_segment(2, "late"),
        Err(bililiveloom_danmaku::CoordinatorError::SegmentAlreadyClosed(2))
    ));

    // A final XML that appears after open (race) makes accept fail closed. The
    // foreign file is untouched and the temp is retained for diagnosis per R4.
    let race_video = video(&dir, "race.mp4");
    let race_xml = dir.path().join("race.xml");
    let race_ack = open(&coordinator, "race", 4, 1, &race_video, 1_300, true);
    coordinator.on_event(chat("discarded by collision", 2, sent, 1_400));
    fs::write(&race_xml, "foreign final").unwrap();
    let failed = coordinator.accept_segment(4, 1_500).unwrap();
    assert_eq!(failed.state, SegmentXmlState::Failed);
    assert_eq!(failed.failure, Some(SegmentXmlFailure::FinalXmlExists));
    assert_eq!(failed.rows, 1);
    assert_eq!(failed.bytes, 0);
    assert!(failed.temp_retained);
    assert_eq!(failed.cleanup_error, None);
    assert!(race_ack.temp_path.exists());
    assert_eq!(fs::read_to_string(&race_xml).unwrap(), "foreign final");
    let stats = coordinator.stats();
    assert_eq!(stats.sealed_segments, 1);
    assert_eq!(stats.failed_segments, 1);
    assert_eq!(stats.dropped_writer_failed_rows, 1);
    assert!(stats.succeeded());
    assert_balanced(&stats);
    let drained = coordinator.drain_records();
    assert_eq!(drained.len(), 2);
    assert!(drained.iter().any(|record| record.seq == 4
        && record.failure == Some(SegmentXmlFailure::FinalXmlExists)));
    assert!(coordinator.session_end(1_600).succeeded);
    // Collision diagnostics temp remains under .loom-danmaku after session end.
    assert!(race_ack.temp_path.exists());
}

#[test]
fn crash_recovery_salvages_temp_quarantines_bad_header_and_never_clobbers() {
    let sent = 1_767_000_000_000;

    // 1. A crashed session leaves header + complete rows, no closing root.
    let dir = tempfile::tempdir().unwrap();
    let coordinator = new_coordinator(options(false));
    let ack = open(
        &coordinator,
        "crash",
        1,
        0,
        &video(&dir, "crash.mp4"),
        1_000,
        true,
    );
    coordinator.on_event(chat("one", 1, sent, 1_100));
    coordinator.on_event(chat("two", 2, sent, 1_200));
    coordinator.tick(2_000);
    drop(coordinator);
    let partial = fs::read_to_string(&ack.temp_path).unwrap();
    assert!(partial.contains("one") && partial.contains("two"));
    assert!(!partial.contains("</i>"));
    assert!(!ack.xml_path.exists());
    let salvaged = recover_temp_xml(&ack.temp_path, &ack.xml_path).unwrap();
    match salvaged {
        bililiveloom_danmaku::TempRecoveryOutcome::Salvaged {
            final_path,
            size_bytes,
            rows,
            dropped_torn_bytes,
        } => {
            assert_eq!(final_path, ack.xml_path);
            assert_eq!(rows, 2);
            assert_eq!(dropped_torn_bytes, 0);
            assert_eq!(size_bytes, fs::metadata(&final_path).unwrap().len());
        }
        other => panic!("expected salvaged, got {other:?}"),
    }
    assert!(!ack.temp_path.exists());
    let final_xml = fs::read_to_string(&ack.xml_path).unwrap();
    assert!(final_xml.ends_with("</i>\n"));
    let rows = parse_rows(&final_xml);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].text, "one");
    assert_eq!(rows[1].text, "two");
    // Second recovery is idempotent and adopts the already-complete final.
    let adopted = recover_temp_xml(&ack.temp_path, &ack.xml_path).unwrap();
    assert!(matches!(
        adopted,
        bililiveloom_danmaku::TempRecoveryOutcome::AdoptedExisting { rows: 2, .. }
    ));
    assert_eq!(fs::read_to_string(&ack.xml_path).unwrap(), final_xml);

    // 2. A torn last row is dropped exactly at the line boundary; complete rows
    // survive and the final is still a closed, parseable document.
    let dir = tempfile::tempdir().unwrap();
    let coordinator = new_coordinator(options(false));
    let ack = open(
        &coordinator,
        "torn",
        1,
        0,
        &video(&dir, "torn.mp4"),
        1_000,
        true,
    );
    coordinator.on_event(chat("good one", 1, sent, 1_100));
    coordinator.on_event(chat("good two", 2, sent, 1_200));
    coordinator.tick(2_000);
    drop(coordinator);
    let torn_line =
        "  <d p=\"0.900,1,25,16777215,0,0,9,0\" user=\"x\">TORN_TAIL_MARKER";
    let before = fs::read_to_string(&ack.temp_path).unwrap();
    fs::write(&ack.temp_path, format!("{before}{torn_line}")).unwrap();
    let result = recover_temp_xml(&ack.temp_path, &ack.xml_path).unwrap();
    match result {
        bililiveloom_danmaku::TempRecoveryOutcome::Salvaged {
            rows,
            dropped_torn_bytes,
            ..
        } => {
            assert_eq!(rows, 2);
            assert_eq!(dropped_torn_bytes, torn_line.len());
        }
        other => panic!("expected salvaged, got {other:?}"),
    }
    let rows = parse_rows_from_file(&ack.xml_path);
    assert_eq!(
        rows.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(),
        ["good one", "good two"]
    );
    assert!(!fs::read_to_string(&ack.xml_path)
        .unwrap()
        .contains("TORN_TAIL_MARKER"));

    // 3. A temp with an incomplete header is quarantined, never promoted.
    let dir = tempfile::tempdir().unwrap();
    let temp_dir = dir.path().join(".loom-danmaku");
    fs::create_dir_all(&temp_dir).unwrap();
    let temp_path = temp_dir.join("garbage.xml.tmp");
    let garbage = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<i recording_start_time_ms=\"1\"";
    fs::write(&temp_path, garbage).unwrap();
    let final_path = dir.path().join("garbage.xml");
    let outcome = recover_temp_xml(&temp_path, &final_path).unwrap();
    match outcome {
        bililiveloom_danmaku::TempRecoveryOutcome::Quarantined {
            temp_path: quarantined_from,
            quarantine_path,
        } => {
            assert_eq!(quarantined_from, temp_path);
            assert!(
                !quarantine_path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .ends_with(".xml")
            );
            assert!(quarantine_path.exists());
            assert_eq!(fs::read_to_string(&quarantine_path).unwrap(), garbage);
        }
        other => panic!("expected quarantined, got {other:?}"),
    }
    assert!(!temp_path.exists());
    assert!(!final_path.exists());

    // 4. Existing final: adopt only if complete; an invalid final is never
    // overwritten and a valid one is left byte-for-byte unchanged.
    let dir = tempfile::tempdir().unwrap();
    let coordinator = new_coordinator(options(false));
    let ack = open(
        &coordinator,
        "existing",
        1,
        0,
        &video(&dir, "existing.mp4"),
        1_000,
        true,
    );
    coordinator.on_event(chat("existing final", 1, sent, 1_100));
    let record = coordinator.accept_segment(1, 1_200).unwrap();
    assert!(record.is_sealed());
    drop(coordinator);
    let original = fs::read(&record.xml_path).unwrap();
    fs::write(&ack.temp_path, b"leftover temp").unwrap();
    let adopted = recover_temp_xml(&ack.temp_path, &record.xml_path).unwrap();
    assert!(matches!(
        adopted,
        bililiveloom_danmaku::TempRecoveryOutcome::AdoptedExisting { rows: 1, .. }
    ));
    assert_eq!(fs::read(&record.xml_path).unwrap(), original);
    assert!(!ack.temp_path.exists());

    let bad_final = dir.path().join("bad-final.xml");
    fs::write(&bad_final, "not a complete document").unwrap();
    let bad_temp = dir.path().join("bad-final.xml.tmp");
    fs::write(&bad_temp, "also junk").unwrap();
    let conflict = recover_temp_xml(&bad_temp, &bad_final).unwrap();
    assert!(matches!(
        conflict,
        bililiveloom_danmaku::TempRecoveryOutcome::FinalConflict { .. }
    ));
    assert_eq!(fs::read_to_string(&bad_final).unwrap(), "not a complete document");
    assert_eq!(fs::read_to_string(&bad_temp).unwrap(), "also junk");

    // 5. Nothing to recover.
    let nothing = recover_temp_xml(&dir.path().join("nope.tmp"), &dir.path().join("nope.xml"))
        .unwrap();
    assert_eq!(nothing, bililiveloom_danmaku::TempRecoveryOutcome::Nothing);

    // 6. Pure salvage rejects clearly unusable buffers.
    assert!(salvage_temp_xml_bytes(b"").is_err());
    assert!(salvage_temp_xml_bytes(b"not xml at all").is_err());
    let complete = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<i recording_start_time_ms=\"1\">\n</i>\n"
    );
    let parsed = salvage_temp_xml_bytes(complete.as_bytes()).unwrap();
    assert!(parsed.complete);
    assert!(parsed.had_closing_root);
    assert_eq!(parsed.rows, 0);
    assert_eq!(parsed.dropped_bytes, 0);
    assert_eq!(parsed.xml, complete);
}

#[test]
fn later_call_with_earlier_receive_tick_goes_to_current_target_and_clamps_position() {
    let dir = tempfile::tempdir().unwrap();
    let coordinator = new_coordinator(options(false));
    open(
        &coordinator,
        "clamp",
        1,
        0,
        &video(&dir, "clamp.mp4"),
        1_000,
        true,
    );
    // The open anchor is later than both receive ticks; position clamps to 0
    // but both events still belong to the current target (call order wins).
    assert_eq!(
        coordinator
            .on_event(chat("older tick", 1, 1_767_000_000_000, 800))
            .disposition,
        EventDisposition::Assigned {
            segment_seq: 1,
            event_seq: 1
        }
    );
    assert_eq!(
        coordinator
            .on_event(chat("anchor tick", 2, 1_767_000_000_000, 1_000))
            .disposition,
        EventDisposition::Assigned {
            segment_seq: 1,
            event_seq: 2
        }
    );
    let record = coordinator.accept_segment(1, 1_100).unwrap();
    let rows = parse_rows_from_file(&record.xml_path);
    assert_eq!(
        rows.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(),
        ["older tick", "anchor tick"]
    );
    assert_eq!(rows[0].attr("p").split(',').next(), Some("0.000"));
    assert_eq!(rows[1].attr("p").split(',').next(), Some("0.000"));
    let stats = coordinator.session_end(1_200).stats;
    assert_eq!(stats.accepted, 2);
    assert_eq!(stats.written_total, 2);
    assert_balanced(&stats);
}

#[test]
fn reject_segment_convenience_uses_last_observed_tick_and_releases_the_target() {
    let dir = tempfile::tempdir().unwrap();
    let coordinator = new_coordinator(options(false));
    open(
        &coordinator,
        "reject-convenience",
        1,
        0,
        &video(&dir, "reject.mp4"),
        1_000,
        true,
    );
    coordinator.on_event(chat("lost", 1, 1_767_000_000_000, 1_700));
    let record = coordinator.reject_segment(1, "trimmed").unwrap();
    assert_eq!(
        record.failure,
        Some(SegmentXmlFailure::Rejected {
            reason: "trimmed".to_owned()
        })
    );
    assert_eq!(record.closed_tick_ms, 1_700);
    assert!(!record.xml_path.exists());
    assert!(!record.temp_path.exists());
    // No target remains; the next event buffers for the next segment.
    assert_eq!(
        coordinator
            .on_event(chat("buffered", 2, 1_767_000_000_000, 1_800))
            .disposition,
        EventDisposition::Buffered { event_seq: 2 }
    );
    let summary = coordinator.session_end(1_900);
    assert!(!summary.succeeded);
    assert_eq!(summary.stats.dropped_rejected_segment_rows, 1);
    assert_eq!(summary.stats.dropped_unassigned_at_end_rows, 1);
    assert_balanced(&summary.stats);
}

#[test]
fn non_empty_accepted_segment_with_zero_rows_still_seals_an_empty_closed_xml() {
    let dir = tempfile::tempdir().unwrap();
    let coordinator = new_coordinator(options(false));
    let ack = open(
        &coordinator,
        "zero-rows",
        1,
        0,
        &video(&dir, "zero-rows.mp4"),
        1_000,
        true,
    );
    let record = coordinator.accept_segment(1, 2_000).unwrap();
    assert!(record.is_sealed());
    assert_eq!(record.rows, 0);
    assert_eq!(record.from_buffer_rows, 0);
    assert_eq!(record.first_event_seq, None);
    assert_eq!(record.last_event_seq, None);
    assert!(record.bytes > 0);
    assert_eq!(record.bytes, fs::metadata(&record.xml_path).unwrap().len());
    assert!(!ack.temp_path.exists());
    let xml = fs::read_to_string(&record.xml_path).unwrap();
    assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<i "));
    assert!(xml.ends_with("</i>\n"));
    assert!(parse_rows_from_file(&record.xml_path).is_empty());
    let summary = coordinator.session_end(2_100);
    assert!(summary.succeeded);
    assert_eq!(summary.stats.sealed_segments, 1);
    assert_eq!(summary.stats.written_total, 0);
    assert_eq!(summary.stats.bytes_written, record.bytes);
    assert_balanced(&summary.stats);
}
