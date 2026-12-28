# `bililiveloom-danmaku`

Independent, blocking Bilibili live danmaku engine for BiliLiveLoom. It has
four layers:

1. **Full-content protocol/data layer** — decodes chat, gifts, guards,
   SuperChat, room changes and supporting room/interaction signals; exposes
   `DanmakuCaptureOptions`, deterministic XML rows, the phase-0 header/root
   flags, bounded raw JSON and bounded UID/kind stats; supports opt-in
   authenticated token acquisition for the live transport.
2. **Deterministic segment coordinator/writer** — `DanmakuSegmentCoordinator`
   owns the per-session segment state: temp XML writers, the bounded pre-open
   FIFO, dedup (business ids + reconnect replay guard), sequence/accounting/stats
   and exactly-once terminal sealed/failed records; `DanmakuSegmentActor` adds
   one ordered single-ingress thread; binding/policy-aware
   `recover_temp_xml`/`salvage_temp_xml_bytes` handle crash leftovers. The core
   crate's `danmaku_binding` module wires it to recording sessions.
3. **Live full-content transport** — `DanmakuLiveSession` owns one worker
   thread and at most one WebSocket for a room, obtains a token and advertised
   hosts, parses every notification with the full parser and delivers all
   normalized events to a sink or channel. It reconnects with bounded backoff,
   refreshes the token/host list per attempt, and exposes lifecycle/auth/error/
   counter status.
4. **Shared helpers** — protocol framing, message/token/WBI helpers, XML
   escaping, paths and bounded stats.

There is **no standalone continuous-file recorder** in this crate any more. The
old `Recorder`/`RecorderConfig`/`OutputTarget`/`RecorderEvent`/`RecorderOutcome`/
`StopReason` API and its single-file `XmlWriter` were removed together with the
legacy core `DanmakuCapture` domain, backend helpers and desktop controls.
XML files are created only through the per-video-segment writer driven by the
core session binding: one transport/actor per recording `LiveSession`, one
same-base XML per accepted video segment. See
`docs/phase0-danmaku-binding.md` (§12 records the removal).

This crate is self-contained. Nothing outside `crates/bililiveloom-danmaku/`
(except the workspace member list and `Cargo.lock`) is needed to build or use
it. It has **no dependency on FFmpeg or the video recording pipeline**.

## Features

- Anonymous `wss://` connection using `rustls` (ring provider, webpki roots),
  implemented with a small blocking RFC 6455 client over `std::net::TcpStream`.
- Bilibili auth with `protover: 2` (zlib-compressed JSON notifications), so no
  Brotli dependency is required.
- Anonymous token acquisition when no token is supplied: WBI-signed requests
  to the public `nav` and `getDanmuInfo` HTTPS endpoints, with no cookies or
  user credentials. A caller-supplied token skips these HTTP calls.
- Opt-in authenticated token acquisition for the live transport: a validated
  in-memory `DanmakuCredentials` cookie is sent only on the `getDanmuInfo`
  request; `buvid`/`buvid3` is sent in the auth body and cookie as the
  reference clients do. Token/cookie values are redacted from `Debug` and
  never logged. Core defaults to anonymous; an explicit opt-in biliup
  managed-account lease can supply credentials (see the backend status below).
  A host-provided `LiveCredentialRefresher` can re-lease the cookie at the
  start of each attempt while the session is still authenticated; fresh
  credentials for the same uid are used for that attempt's token fetch, while
  `None`/another uid fail closed and degrade to anonymous.
- Full-content parser: `DANMU_MSG`, `SEND_GIFT`, `GUARD_BUY`,
  `SUPER_CHAT_MESSAGE`, `ROOM_CHANGE`, plus non-XML `INTERACT_WORD`, room
  lifecycle and room-stats events. Known duplicate/aggregate commands
  (`SUPER_CHAT_MESSAGE_JPN`, `COMBO_SEND`) are ignored rather than duplicated.
- `XmlRow`/`XmlHeader`/`render_document` emit BililiveRecorder-style
  `d`/`gift`/`guard`/`sc` rows and the phase-0 `roomchange` extension with
  `server_ts`, `ts_src`, `raw` and root flags. XML escaping and XML 1.0
  character filtering protect every text/attribute value.
- Never reads cookies, keychains, browser data or environment credentials; an
  account cookie is only used when a caller explicitly supplies one.
- Live transport: one dedicated worker thread and at most one WebSocket per
  room, a fresh room token and advertised host list per attempt (the WBI `nav`
  key is cached), full-parser delivery of every normalized event — including
  kinds with no XML row — to a sink or channel. Raw retention follows the
  frozen `SessionCaptureOptions`; event ticks use the process-wide
  `host_tick_ms()` time base.
- Live reconnect/auth/status: bounded exponential backoff with reset on success,
  advertised-host rotation with configured-endpoint fallback, prompt stop during
  connect/backoff/read (an in-flight token HTTP request and OS DNS lookup are
  not cancelled), retry exhaustion as an explicit
  `LiveStopReason::RetriesExhausted` plus `LiveDisconnectReason`, a session-stable
  `buvid`, and a one-time anonymous fallback on failed authenticated token
  acquisition, a non-zero WebSocket `AUTH_REPLY`, or a WebSocket
  close/EOF/timeout/malformed/protocol-invalid reply after the auth packet was
  sent but before any reply for a credentials-fetched token
  (`LiveAuthMode::Degraded`; a close/EOF after a successful reply reconnects
  normally). `status()` exposes connecting/connected/reconnecting/stopped, auth
  mode, endpoint, last error and counters; `join()` returns the final outcome.
- Deterministic, mutex-serialized `DanmakuSegmentCoordinator` (no background
  thread, no system-clock reads): call-order segment assignment with
  `max(0, recv_tick - open_tick)` positions, overlapping open/draining
  segments, pre-open/post-close buffering, session-end discard, and an explicit
  `succeeded` helper flag that requires at least one sealed segment. The mutex
  is not an ordered ingress; `DanmakuSegmentActor` owns one coordinator on a
  dedicated thread and applies events/commands from one ordered queue
  (fire-and-forget `enqueue_event`, `barrier`, snapshots served as commands).
- Mandatory media probe at accept: `SegmentMediaProbe::MediaPresent` or
  `NoMedia` must be passed. Sealing requires the open's `has_media` **and** an
  explicit `MediaPresent`, so an empty/metadata-only part can never seal as
  success; there is no implicit default accept. `succeeded` is a
  necessary-condition flag, not an attempt-level verdict — the supervisor still
  owns video-attempt success/failure.
- Streaming segment XML writer: temp files only under
  `<final-dir>/.loom-danmaku/<binding>.xml.tmp`; header flushed at open; flush
  every 1 s/64 rows, `sync_data` roughly every 10 s and `sync_all` at seal using
  caller ticks; no-clobber hard-link promotion to the same-base final XML; no
  final `.xml` for rejected/empty/session-end segments. Default caps: 64
  open/draining writers and 1,024 undrained terminal records; opening fails
  closed at either cap and resumes once records are drained.
- Ingestion and dedup: raw JSON is pruned at ingestion — raw option off counts
  the retained raw as stripped, and raw option on with raw larger than
  `raw_max_bytes` drops it whole (never truncates it) and counts
  `raw_events_oversized`; discarded raw is neither buffered nor included in the
  buffer byte weight. Within an epoch only stable business ids suppress
  duplicates; identical chat repeats are kept. Reconnect replay covers business
  ids and fingerprints (bounded 120 s/16,384 entries, per-occurrence
  multiplicity), but fingerprint suppression is **skipped when the event has no
  server timestamp**. Disabled/non-recordable kinds are filtered before dedup
  and excluded from sequence/UID stats.
- Uniqueness/caps: binding id, seq, ordinal and lexically normalized final XML
  path are unique per session (`sub/..` aliases and, on Windows, case aliases
  are detected; symlinks are not resolved). Duplicate ordinal, open cap and
  pending-record cap are distinct `CoordinatorError`s.
- Structured terminal `SegmentXmlRecord`s (`Sealed` or `Failed` with reason,
  rows, bytes, paths, ticks/seqs, temp-retention/cleanup info) are delivered
  **exactly once** by `drain_records`; accept/reject return only
  `Result<(), CoordinatorError>` and `record_for` is an inspection snapshot.
  Writer failures found asynchronously by `on_event`/`tick` are queued the same
  way and never duplicated. This is distinct from video `FileClosed`.
- Binding/policy-aware crash recovery: `recover_temp_xml` requires the expected
  session/segment binding and an explicit policy; only
  `InterruptedAcceptedVideo` may publish a normal final and
  `FailedOrRejectedDiagnostic` writes a `.failed[.N]` sibling. It rejects
  temp/final aliases and symlinks/non-regular paths, streams bounded lines to a
  fresh sibling, fsyncs, no-clobber promotes, and quarantines with no-replace
  naming. `salvage_temp_xml_bytes` remains the pure in-memory salvage helper.

## Usage

The production shape is: one `SessionCaptureOptions`, one
`DanmakuSegmentActor` fed by one `DanmakuLiveSession`, with the supervisor
opening/closing video segments on the same actor.

```rust
use bililiveloom_danmaku::{
    DanmakuCaptureOptions, DanmakuLiveSession, DanmakuSegmentActor,
    LiveSessionConfig, SessionCaptureOptions,
};
use std::sync::Arc;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = SessionCaptureOptions::new(
        5440,
        "live-session-id",
        DanmakuCaptureOptions {
            gift: true,
            ..DanmakuCaptureOptions::default()
        },
    );
    let actor = Arc::new(DanmakuSegmentActor::spawn(options.clone())?);
    let sink_actor = Arc::clone(&actor);
    let session = DanmakuLiveSession::start(
        LiveSessionConfig::new(options),
        move |event| {
            // Fire-and-forget: queue order is the actor's ingress order.
            let _ = sink_actor.enqueue_event(event);
        },
    )?;

    // The supervisor opens a segment when the video part opens (binding id,
    // seq, ordinal, reserved final video path, host ticks and wall anchor):
    //   let opened = actor.open_segment(SegmentOpen::new(...))?;
    // and closes it when the video part is accepted or rejected:
    //   actor.accept_segment(opened.seq, closed_tick_ms, SegmentMediaProbe::MediaPresent)?;
    //   // or actor.reject_segment_at(opened.seq, closed_tick_ms, "reason")?;
    // Terminal records are drained exactly once:
    //   for record in actor.drain_records()? { /* persist/emit */ }

    session.stop();
    let outcome = session.join();
    let _ = outcome;
    Ok(())
}
```

All ticks (`event.recv_tick_ms`, `SegmentOpen::opened_tick_ms`, accept/reject
closing ticks and `actor.tick(now)`) must come from the same
`host_tick_ms()` monotonic clock. Every position is
`max(0, recv_tick - opened_tick)` rendered as the `p[0]`/`ts` seconds field;
platform send time is never used for placement (only as the flagged auxiliary
`p[4]`/`server_ts`).

### API summary

| Item | Purpose |
|---|---|
| `DanmakuLiveSession` | Worker thread + at most one WebSocket; `start(config, sink)`, `stop()`, `join()`, `status()`, `is_running()`, `is_connected()`. |
| `LiveSessionConfig` | `new(capture: SessionCaptureOptions)` + `with_retry`, `with_timeouts`, `with_endpoints`, `with_identity`, `with_credentials`, `with_anonymous_fallback`, `with_credential_refresher`, `validate`. |
| `SessionCaptureOptions` | Frozen per-session capture: `room_id`, `session_id`, `content: DanmakuCaptureOptions`, raw bound, buffer/dedup/timing limits, open-writer and pending-record caps. |
| `DanmakuSegmentActor` | Spawns one coordinator on one thread: `enqueue_event`, `barrier`, `open_segment`, `accept_segment`, `reject_segment[_at]`, `tick`, `session_end`, `drain_records`, `record_for`, `stats`, `summary`, `options`. |
| `DanmakuSegmentCoordinator` | Deterministic core behind the actor; same operations without a background thread. |
| `SegmentOpen` / `SegmentMediaProbe` | Open command (binding id, seq, ordinal, reserved final video path, anchor ticks, `has_media`) and mandatory accept probe (`MediaPresent` / `NoMedia`). |
| `SegmentOpened` / `SegmentXmlRecord` | Open receipt (assigned ordinal/seq/anchor) and exactly-once terminal record (`Sealed`/`Failed`, rows, bytes, paths, temp-retention/cleanup). |
| `DanmakuCaptureOptions` | Frozen content switches: `gift`, `super_chat`, `guard`, `room_changes`, `server_timestamp`, `raw`; `raw_retention()`. |
| `DanmakuIdentity` / `DanmakuCredentials` / `LiveCredentialRefresher` | Optional caller-supplied token identity, in-memory account cookie and per-attempt credential refresh callback; all redacted from `Debug` (`<callback>` for the refresher). |
| `parse_notification` / `DanmakuEvent` | Full-content parser and normalized event with host receive tick/wall time, epoch/seq and optional bounded raw JSON. |
| `XmlHeader` / `XmlRow` / `render_document` | Deterministic row and document rendering with root/row flags. |
| `recover_temp_xml` / `salvage_temp_xml_bytes` | Binding/policy-aware crash recovery and pure salvage. |

## Capture format

Each accepted video segment gets one XML document at the video's same-base
path (`foo_part001.mp4` → `foo_part001.xml`). A segment that opens, closes and
is accepted with no rows still gets a valid closed document; a rejected command
produces no final `.xml` (its temp is removed and rows counted as dropped).

```xml
<?xml version="1.0" encoding="UTF-8"?>
<i recording_start_time_ms="1700000000000" room_id="6"
   session_id="live-session-id" segment_id="binding-id"
   loom_version="1" gift="1" super_chat="1" guard="1"
   room_change="1" server_timestamp="1">
  <d p="0.123,1,25,16777215,1700000000123,0,12345,0" user="name" ts_src="server">hello</d>
  <gift ts="1.234" uid="12345" user="name" giftname="辣条" giftcount="1" />
</i>
```

`recording_start_time_ms` is the segment's open anchor (not the session origin
and not the first-row time). `p[0]`/`ts` are generated from integer
milliseconds; `p[4]` is the server send timestamp when the event had a
plausible one and `server_timestamp` is enabled, otherwise the local receive
Unix milliseconds. Row `ts_src` is `"server"` or `"host"` accordingly. The
root flags record which kinds were enabled so a consumer can tell "no gift
occurred" from "gift capture was disabled".

Full-content XML mapping (verified against references):

| Command | Element | Notes |
|---|---|---|
| `DANMU_MSG` (any `:suffix`) | `<d p user ts_src [raw]>text</d>` | `p` keeps the 8-field layout |
| `SEND_GIFT` | `<gift ts uid user giftname giftcount [price cointype server_ts ts_src raw] />` | `SEND_GIFT_V2` is unsupported |
| `GUARD_BUY` | `<guard ts uid user level count [server_ts ts_src raw] />` | level must be 1..=3 |
| `SUPER_CHAT_MESSAGE` | `<sc ts uid user price time [server_ts ts_src raw]>text</sc>` | `_JPN` duplicate is ignored |
| `ROOM_CHANGE` | `<roomchange ts title area parent_area ts_src [raw] />` | extension accepted by DanmakuFactory |

`INTERACT_WORD` (follow/share/enter), `PREPARING`/`LIVE`/`WARNING`/`CUT_OFF`
and `ROOM_REAL_TIME_MESSAGE_UPDATE` are parsed as non-XML signals; the parser
never invents an XML element for them. Raw JSON is only retained when
`raw`/`RawRetention` is enabled and is bounded per string (oversized raw is
omitted, never truncated into invalid JSON).

## Segment coordinator and ordered ingress

`DanmakuSegmentCoordinator` is deterministic but mutex-serialized: concurrent
calls are ordered by lock acquisition, not engine order. For production wiring
use `DanmakuSegmentActor`, which owns one coordinator on one thread and applies
every event/command in one queue order. The actor does **not** choose engine
order between a transport thread and a supervisor thread: the backend must
enqueue transport events and supervisor Open/Close commands from one ordered
dispatcher (the core's `danmaku_binding` does this with a prioritized control
queue and a bounded drop-oldest ingress ring; see below).

Key lifecycle rules:

* Messages received while no segment is open (before the first open, between
  segments, or after the last close) go into a bounded FIFO and are attached to
  the next opened segment at offset clamped to zero. At session end they are
  dropped and counted as unassigned.
* Accepting requires an explicit probe; rows assigned to a rejected/empty
  segment are discarded and counted, never re-homed to a later segment.
* Opening a new segment while another is open moves the old one to `Draining`;
  closing a non-target segment seals/fails it independently. At most one
  `Open` binding exists per session.
* Writer failures (create/write/flush/sync/seal/rename) fail only that binding:
  no final XML is published, the target clears, and later rows buffer for the
  next segment. A final XML that already exists is never overwritten.
* Temp/final aliases and non-regular paths are rejected by recovery; only an
  explicitly attested accepted non-empty video may publish a final `.xml`.

## Live transport session

`DanmakuLiveSession` is the transport/parser for one room; it never owns a
path, an XML writer or a segment.

* One worker thread, one active WebSocket at a time; reconnect only after
  transport failures with bounded exponential backoff. A successful
  authentication resets the backoff; retry exhaustion ends the session with
  `LiveStopReason::RetriesExhausted` and the last `LiveDisconnectReason`.
* Each attempt (unless a caller token is supplied) fetches a fresh
  `getDanmuInfo` token and advertised host list. Advertised hosts are preferred
  and rotated; the configured endpoint list is the fallback. WBI keys are
  cached, tokens are not.
* Both a caller-supplied token and live credentials are optional; the core
  backend is anonymous by default and can supply credentials only through its
  explicit opt-in biliup account lease. A host-provided
  `LiveCredentialRefresher` (`with_credential_refresher`) is called at the
  start of every attempt while `auth_mode == Authenticated`, no caller token
  is configured and `credentials` are present. Some fresh credentials for the
  same uid replace the cookie for that attempt's token fetch and auth body;
  `None`, a panic or credentials for another uid are treated as unavailable
  (fail closed, never switch accounts) and degrade to anonymous when
  `anonymous_fallback` is enabled (or fail the attempt when it is disabled).
  The refresher is never called for a caller token, without credentials, or
  after degradation. Without a refresher the configured credentials are
  reused every attempt. The session-stable `buvid` chosen at start is kept; a
  refreshed `buvid3` is not adopted mid-session. With credentials and
  `anonymous_fallback` enabled, a failed authenticated token fetch or a
  WebSocket `AuthRejected` of a credentials-fetched token degrades once to the
  anonymous flow and reports `LiveAuthMode::Degraded`. A WebSocket that
  closes/EOFs/times out/sends a malformed or protocol-invalid reply after the
  auth packet was sent but before any `AUTH_REPLY` is treated the same way for
  a credentials-fetched token (Bilibili commonly rejects by closing the socket);
  a close after a successful reply is a normal post-connect drop and reconnects
  as before.
* Every delivered `DanmakuEvent` carries `recv_tick_ms` (process-wide
  `host_tick_ms()`), `recv_unix_ms`, `transport_epoch` (increments per
  authenticated connection) and `transport_seq` (counts every processed
  notification in that epoch). All notifications in one WebSocket message share
  the tick stamped when the message was read.
* `stop()` sets a flag, wakes backoff waits and shuts down the current TCP
  socket promptly. An in-flight OS DNS lookup or token HTTP request is not
  cancellable; `join()`/`Drop` can wait for those calls (bounded by
  `timeouts.connect`/`timeouts.handshake`, not by the DNS lookup).
  The first degrade reason is exposed as
  `LiveAuthDegradeReason { CredentialUnavailable, TokenFetchFailed,
  AuthRejected }` in `status.auth_degrade_reason` and
  `outcome.auth_degrade_reason`; it is sticky (first degrade wins).
* `status()` returns a consistent lifecycle/auth/endpoint/error/counter
  snapshot; `join()` returns `LiveSessionOutcome { room_id, stop_reason,
  auth_mode, auth_degrade_reason, stats, last_error }`.

## Authentication

Anonymous is the default and needs no caller input: an empty token makes the
session fetch an anonymous token from the public `getDanmuInfo` endpoint (WBI
signed, no cookies) for each attempt. Some server edges require a `buvid` in
the auth body and a first heartbeat; the session sends both.

This crate never reads cookies, keychains, browser data or environment
credentials. A caller may optionally supply:

* a pre-fetched token via `DanmakuIdentity::authenticated(uid, token)` and
  `LiveSessionConfig::with_identity`, optionally with `DanmakuIdentity::with_buvid`;
* an in-memory account cookie via `DanmakuCredentials::from_cookie` and
  `LiveSessionConfig::with_credentials` (validated `SESSDATA` +
  `DedeUserID`; sent only as the `Cookie` header on `getDanmuInfo`; never
  persisted; redacted from `Debug`);
* an optional `LiveCredentialRefresher` via
  `LiveSessionConfig::with_credential_refresher` that re-leases the account
  cookie at the start of each attempt (see the reconnect semantics above).

Tokens appear only in auth requests and are redacted from `Debug` output. The
account choice and credential storage remain the host's responsibility; the
crate only enforces that refreshed credentials stay on the session's original
uid. The core backend wires an explicit global biliup managed-account
selection plus a per-room tri-state override (Phase 0+1+2a) and a Phase 2b
refresher (one lease at session start from the frozen selection, then
re-resolution of that same frozen account at the start of every connection
attempt against current metadata and the biliup credential file; anonymous
fallback; fresh credentials accepted only for the same uid). Refresh/revocation
takes effect at the next connection attempt after a reconnect — there is no
mid-connection refresh and no timer-based refresh; without a reconnect nothing
changes until the next attempt. Anonymous remains the default.

## Testing

```powershell
# All offline tests (unit + in-crate mock HTTP/TLS/WebSocket servers + doctests)
cargo test -p bililiveloom-danmaku --locked
```

The optional real-room smoke test proves the anonymous live transport → segment
actor → same-base XML path on real traffic. It is `ignored` because it needs
network access and a room that is currently live:

```powershell
$env:BILILIVELOOM_DANMAKU_LIVE_ROOM = "<real room id>"   # real id, not the short id
cargo test -p bililiveloom-danmaku --test live_session_public_room -- --ignored --nocapture
```

It does not cover the core backend binding, recording supervisor,
authentication, or a full recording session. The legacy `live_public_room.rs`
smoke test was removed with the standalone recorder.

## Out of scope / known limitations

* No standalone/independent capture: without a recording `LiveSession` (and a
  video segment) there is no socket, no XML and no manual API. The old
  continuous-file recorder is deleted, not kept compatible.
* One WebSocket per session; reconnects only on transport failure, never on a
  segment switch, attempt retry or engine fallback. After retry exhaustion no
  further socket opens for that session.
* `SEND_GIFT_V2`/protobuf gift decoding, logged-in account lease wiring,
  DanmakuFactory-specific extension validation beyond the documented design,
  and per-kind/per-room overrides beyond `danmaku_enabled` are follow-ups.
* Transport stop is prompt during backoff/socket read, but an in-progress TCP
  connect or token HTTP request waits for its configured timeout and OS DNS is
  not interruptible.
* Raw counters: with `raw` off the coordinator's `raw_events_stripped` stays 0
  and oversized parsed raw is reported as `raw_events_unavailable` because raw
  is pruned before the actor. These raw counters are not surfaced in the core
  persisted session summary.
* The core backend stores only counter/UID summaries and binding metadata, not
  every event; crash recovery salvages XML bytes but cannot reconstruct exact
  UID/dedup statistics.
* Real-network backend E2E (live room through supervisor + backend store) and a
  DanmakuFactory conversion run are not automated here; the crate-level live
  smoke above and the core offline/fake-transport tests are the evidence.
* A strict third-party XML consumer may ignore the extension elements
  (`<gift>/<guard>/<sc>/<roomchange>`, `ts_src`, `raw`, root flags); the standard
  `<d>` `p` layout is unchanged.

## Attribution and license

Protocol, message-parsing and XML concepts are derived from
[biliup](https://github.com/biliup/biliup) (`crates/danmaku/src/protocols/bilibili.rs`,
`crates/danmaku/src/output/xml.rs`), which is dual-licensed MIT OR Apache-2.0.
The WBI signing and anonymous `getDanmuInfo` token flow follow biliup's WBI
signer and BililiveRecorder's public auth flow. The XML row conventions also
follow Bilibili live XML as produced by BililiveRecorder. No reference source
code is copied verbatim; attribution headers are present in the source files.
This crate is part of BiliLiveLoom and is licensed GPL-3.0-or-later.

## Backend wiring status (core session-bound capture)

The core crate (`crates/bililiveloom-core/src/danmaku_binding.rs`) owns the
session-bound capture end to end; this crate's library APIs are the transport,
parser, segment writer and recovery used by that wiring.

### Implemented in core

- One `DanmakuLiveSession` transport and one `DanmakuSegmentActor` per
  recording `LiveSession` while the effective `danmaku_enabled` flag is on.
  Transport connects are anonymous by default; an explicit opt-in biliup
  managed-account lease can supply credentials for one LiveSession (Phase 1),
  with anonymous fallback. Since Phase 2b an authenticated lease also gets a
  credential refresher that re-resolves the same frozen application account
  against current account metadata and the biliup credential file at the
  start of each connection attempt (`Weak<Inner>`; no network/persistence in
  the callback, at most one bounded local read); fresh credentials are
  accepted only for the same uid, otherwise the session degrades to anonymous
  with `credential_unavailable`. The transport is started at LiveSession creation and
  only reconnects on transport failure (R1) — never on segment switch, attempt
  retry or engine fallback.
- One ordered dispatcher thread per runtime owns every actor mutation:
  supervisor `open`/`accept`/`session_end` commands are prioritized in send
  order, transport rows arrive through a **bounded drop-oldest ingress ring**
  (8,192 rows), and the dispatcher ticks the actor with `host_tick_ms()` every
  250 ms so quiet rooms flush/`sync_data`. Rows dropped by ring overflow are
  counted in `DanmakuSessionCounters::dropped_transport_overflow_events`
  (persisted with the other session counters and shown in the session stats).
  A `Barrier` snapshots the ingress sequence total when enqueued and only
  waits for rows accepted before that snapshot, so a continuous producer
  cannot block it. Rows lost when `enqueue_event`/`barrier` fails because the
  actor stopped are counted too (batch remainder + ring remainder). Drained
  terminal records are retained until their store write succeeds and retried on
  later dispatcher passes; failed `DanmakuFileClosed` subscriber calls are
  surfaced in `state_error`.
  Control priority means an `Open`/`Accept` queued while rows wait in the ring
  is applied before those not-yet-forwarded rows; the rows then land in the
  new target/buffer with offsets clamped to zero. Memory is bounded by the
  ring plus one 256-row batch waiting in the actor's own queue.
- Per-video-segment bindings: binding + same-base XML `MediaFile` are
  persisted before the temp XML is created; the temp is
  `<final-dir>/.loom-danmaku/<binding-id>.xml.tmp`; sealing uses the mandatory
  `SegmentMediaProbe` (`MediaPresent` only for an accepted non-empty video,
  `NoMedia` for empty/rejected parts). Each terminal record is drained exactly
  once and persisted as `DanmakuBinding` state plus the internal
  `LoomEvent::Danmaku(DanmakuFileClosed)` event, distinct from the video-only
  `FileClosed` WebHook event. No XML is published for an empty/metadata-only
  part. Embedded parts get their video row + binding + temp XML at `PartOpened`
  (rows are routed to them immediately); an opened part that turns out empty
  at `PartClosed` has those provisional rows retracted and its rows counted in
  the empty-segment drop bucket. A closed empty record with no row (never
  observed open) is a no-op and never drains the shared pre-open FIFO. The
  binding anchor tick is derived from the anchor wall time
  (`observation_tick - max(0, observation_wall - anchor_wall)`), so
  `recv_tick - anchor_tick` and the XML root's `recording_start_time_ms`
  describe the same instant (embedded `PartOpened`, file creation, or attempt
  start). Off/single-file attempts bind at attempt start; the finish path also
  backfills a binding for any Closed non-empty video without one.
- Completion barrier: a failed XML seal/failure is visible (binding error,
  `state_error`, internal event) and never blocks the video `FileClosed` or
  attempt completion; a completed attempt always has every binding terminal
  (`Sealed`/`Failed`), enforced by store validation, and (when the LiveSession
  has session-bound danmaku) every Closed non-empty video it owns has a
  binding. An Ended LiveSession's DanmakuSession must be Stopped with
  `ended_at`/`stop_reason` and terminal bindings; stopped sessions always carry
  `ended_at`/`stop_reason`. Sessions without a `danmaku_session` and old stores
  are unaffected.
- Recovery: `RecordingStore::recover_danmaku_bindings` runs at startup after
  the media-state pass. Non-terminal bindings whose video is a verified
  accepted non-empty file go through `recover_temp_xml`
  (`InterruptedAcceptedVideo` — salvage or adopt an existing complete final);
  missing/empty/unaccepted videos fail the binding, delete the temp and never
  publish XML. Retained failed temps get one diagnostic `.failed` sibling;
  unreferenced `.loom-danmaku/*.xml.tmp` orphans are removed; pruning a
  finished session also removes retained temps of its failed bindings (only
  regular `*.xml.tmp` files directly inside `.loom-danmaku`). The pass is
  idempotent.
- All video sources go through the same hooks: embedded parts
  (row+binding at `PartOpened`, metadata-only suppression/retraction and manual
  cuts), FFmpeg/mesio time segments, and single-file FFmpeg/mesio (Off bound at
  attempt start). Size mode gets XML like any other accepted segment. Engine
  fallback keeps the same LiveSession/`DanmakuSession` and ordinals are
  session-wide.
- Embedded part discovery/naming (`embedded_engine::part_paths`,
  `unique_output_path`, `recover_leftover_parts`) is case-insensitive for the
  `_PART` marker and `.flv`/`.FLV`; the supervisor keys part tracking and
  media-row dedupe by a case-folded path key (on Windows) while storing the
  on-disk spelling. Duplicate `PartClosed`/case-variant reports are counted
  once.
- Global settings: `recorder_danmaku` is the enable source inherited by the
  per-room `danmaku_enabled` override (inherit/enable/disable in the desktop
  room config sheet). The global `recorder_danmaku_account_id` is the account
  source inherited by the per-room `danmaku_account` override
  (inherit/anonymous/explicit account; invalid ids rejected; resolved into the
  attempt snapshot and frozen for the session). `recorder_danmaku_gift/superchat/guard/room_change/
  server_timestamp` all default on and `recorder_danmaku_raw` defaults off;
  these content switches are global and frozen at LiveSession start, so changes
  apply to the next session. The desktop settings card and room sheet expose
  these controls.

### Remaining / not done here

- **Auth bridge Phase 2b shipped; Phase 3 pending.** Phase 0+1+2a provide an explicit global
  biliup account selection, per-room tri-state `danmaku_account` (inherit
  global / explicit anonymous / explicit account) frozen in the session's
  attempt snapshot, a read-only credential provider, one lease per
  LiveSession, anonymous fallback and persisted auth status. Phase 2b adds
  per-attempt re-lease through a crate refresher callback: at the start of
  each connection attempt of an authenticated session the core re-resolves
  the same frozen account and accepts fresh credentials only for the same
  uid; revocation/deletion/expiry or a rotated cookie take effect at the next
  connection attempt after a reconnect (no mid-connection or timer-based
  refresh), and the crate's `LiveAuthDegradeReason` maps to the persisted
  `credential_unavailable` / `auth_failed` reason. Keyring/export/app-owned
  login remain future work; no real-account authenticated run or
  real-network re-lease has been verified (fixtures and mock transport only).
  The crate's one-time anonymous degradation covers a credential-token attempt
  whose socket closes/EOFs/times out/fails before any `AUTH_REPLY`;
  caller-supplied identities and fallback-disabled sessions keep their normal
  retry behavior.
- **Real-network backend E2E pending.** A live Bilibili room through the
  recording supervisor and backend store, plus a DanmakuFactory conversion run,
  were not executed here. The crate-level `live_session_public_room` smoke is
  opt-in and covers only transport → actor → XML.
- **History sidecars.** The desktop Attempts view lists `Danmaku` media as
  same-base XML beside the paired video. The History tab reads the recording
  domain store but lists video media only; it does not show Danmaku sidecars
  yet.
- **Transport limitations:** `stop`/`join`/`Drop` are prompt during backoff/
  socket read but not during an in-progress TCP connect or token HTTP request
  (bounded by the connect/timeout values, not cancellable); OS DNS lookup is
  likewise not interruptible.
- **Raw counters semantics:** with `raw` off the coordinator's
  `raw_events_stripped` stays 0 and oversized parsed raw is reported as
  `raw_events_unavailable` because parsed raw is pruned before reaching the
  actor. These raw counters are not surfaced in the persisted session summary.
- Automation/upload/subscription execution stay paused; the
  `DanmakuFileClosed` event is delivered to in-process subscribers but runs no
  rules.
