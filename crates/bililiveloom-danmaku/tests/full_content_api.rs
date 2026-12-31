// BiliLiveLoom danmaku engine — independent implementation.
// This file is part of BiliLiveLoom and is licensed GPL-3.0-or-later.

//! Public-surface regression test for the additive full-content data layer.
//! Every item used here is imported from the crate root, so a missing
//! re-export or an accidental breaking change to the new API fails the test.

use bililiveloom_danmaku::{
    DanmakuCaptureOptions, DanmakuCredentials, DanmuToken, KindCounts, NotificationOutcome,
    RawRetention, ReceiveStamp, RowSkip, TokenSource, UniqueUidTracker, XmlHeader, XmlRow,
    XmlRowKind, parse_notification, parse_notification_value, render_document,
};

fn stamp() -> ReceiveStamp {
    ReceiveStamp::new(1_000, 1_767_000_000_000).with_transport(1, 1)
}

fn payloads() -> [(&'static str, u64); 5] {
    [
        (
            r#"{"cmd":"DANMU_MSG","info":[[0,1,25,16777215,1767000001200],"hello & <world>",[12345,"alice"]]}"#,
            0,
        ),
        (
            r#"{"cmd":"SEND_GIFT","data":{"uid":12345,"uname":"alice","giftName":"辣条","num":1,"price":100,"coin_type":"gold","total_coin":100,"tid":"gift-1","timestamp":1767000005}}"#,
            1_234,
        ),
        (
            r#"{"cmd":"GUARD_BUY","data":{"uid":12345,"username":"alice","guard_level":3,"num":1,"price":198000,"gift_name":"舰长","start_time":1767000006}}"#,
            2_000,
        ),
        (
            r#"{"cmd":"SUPER_CHAT_MESSAGE","data":{"uid":12345,"user_info":{"uname":"alice"},"message":"super chat text","price":30,"time":60,"id":99,"start_time":1767000007}}"#,
            3_500,
        ),
        (
            r#"{"cmd":"ROOM_CHANGE","data":{"title":"new title","area_name":"虚拟主播","parent_area_name":"娱乐"}}"#,
            4_000,
        ),
    ]
}

#[test]
fn public_full_content_api_builds_the_phase_zero_xml_document() {
    let options = DanmakuCaptureOptions {
        chat: true,
        gift: true,
        super_chat: true,
        guard: true,
        room_changes: true,
        server_timestamp: true,
        raw: true,
    };
    let retention = options.raw_retention();
    let mut rows = Vec::new();
    for (payload, elapsed_ms) in payloads() {
        let parsed = parse_notification(payload.as_bytes(), &stamp(), retention);
        assert!(!parsed.raw_omitted);
        let event = parsed.into_event().expect("fixture event");
        let row = event
            .to_xml_row(elapsed_ms, &options)
            .expect("recordable event");
        rows.push(row);
    }
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0].element_name(), "d");
    assert!(rows[0].dedup_key.starts_with("chat:fp:"));
    assert_eq!(rows[0].dedup_key.len(), "chat:fp:".len() + 32);
    assert!(rows[1].is_gift() && rows[2].is_guard() && rows[3].is_super_chat());
    assert!(rows[4].is_room_change());
    assert!(matches!(rows[1].kind, XmlRowKind::Gift { .. }));
    assert!(rows[0].raw.is_some() && rows[0].text() == Some("hello & <world>"));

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
    assert!(xml.contains("recording_start_time_ms=\"1767000000000\""));
    assert!(xml.contains("room_id=\"5440\""));
    assert!(xml.contains("loom_version=\"1\""));
    assert!(xml.contains("chat=\"1\" gift=\"1\" super_chat=\"1\" guard=\"1\" room_change=\"1\" server_timestamp=\"1\" raw=\"1\""));
    assert!(xml.contains("hello &amp; &lt;world&gt;</d>"));
    assert!(xml.contains("<gift ts=\"1.234\""));
    assert!(xml.contains("<guard ts=\"2.000\""));
    assert!(xml.contains("<sc ts=\"3.500\""));
    assert!(xml.contains("<roomchange ts=\"4.000\""));
    // The same-base/segment binding is the future writer's job; this layer
    // only renders the header + rows it is given.
    assert!(xml.contains(" raw=\""));
}

#[test]
fn public_api_classifies_inputs_filters_kinds_and_tracks_bounded_uids() {
    let stamp = stamp();
    let retention = RawRetention::off();
    let parsed = parse_notification(b"not json", &stamp, retention);
    assert!(matches!(
        parsed.outcome,
        NotificationOutcome::Malformed { .. }
    ));
    assert_eq!(
        parse_notification_value(
            &serde_json::json!({"cmd": "COMBO_SEND", "data": {}}),
            &stamp,
            retention
        )
        .outcome,
        NotificationOutcome::Ignored(bililiveloom_danmaku::IgnoreReason::GiftComboAggregate)
    );
    assert_eq!(
        parse_notification_value(
            &serde_json::json!({"cmd": "SEND_GIFT_V2", "data": {"pb": "AA=="}}),
            &stamp,
            retention
        )
        .outcome,
        NotificationOutcome::Unsupported
    );

    // A disabled gift kind is filtered before XML, and an interaction event has
    // no XML row at all; both outcomes are distinct for the actor's stats.
    let defaults = DanmakuCaptureOptions::default();
    let gift = parse_notification(payloads()[1].0.as_bytes(), &stamp, retention)
        .into_event()
        .unwrap();
    assert_eq!(
        XmlRow::from_event(&gift, 0, &defaults),
        Err(RowSkip::DisabledKind)
    );
    let interact = parse_notification(
        br#"{"cmd":"INTERACT_WORD","data":{"uid":9,"uname":"bob","msg_type":2}}"#,
        &stamp,
        retention,
    )
    .into_event()
    .unwrap();
    assert_eq!(
        XmlRow::from_event(&interact, 0, &defaults),
        Err(RowSkip::NotRecordable)
    );

    let mut counts = KindCounts::default();
    let mut uids = UniqueUidTracker::new(2);
    for payload in payloads() {
        if let Some(event) =
            parse_notification(payload.0.as_bytes(), &stamp, retention).into_event()
        {
            counts.record(&event);
            uids.observe(&event);
        }
    }
    assert_eq!(counts.xml_recordable(), 5);
    assert_eq!(counts.chat, 1);
    assert_eq!(uids.counts().chat, 1);
    assert!(!uids.is_truncated());

    // Credentials are opt-in, validated, and redacted without touching the
    // network.
    let credentials = DanmakuCredentials::from_cookie(
        "SESSDATA=FIXTURE_SESSDATA; DedeUserID=12345; buvid3=FIXTURE-BUVID3-infoc",
    )
    .unwrap();
    assert_eq!(credentials.uid(), 12345);
    assert_eq!(credentials.buvid3(), Some("FIXTURE-BUVID3-infoc"));
    assert!(!format!("{credentials:?}").contains("FIXTURE_SESSDATA"));
    let _source = TokenSource::new(&bililiveloom_danmaku::Timeouts::default());
    // `DanmuToken` is the public return type of the token methods.
    let _type_check: fn(DanmuToken) -> bililiveloom_danmaku::DanmakuIdentity =
        |token| token.into_identity(0);
}
