# `bililiveloom-danmaku`

Independent, blocking Bilibili live danmaku engine for BiliLiveLoom. It has two
layers:

1. The **standalone `Recorder`** (existing API, kept compatible): connects to a
   public room's danmaku WebSocket, records text chat as a single
   DanmakuFactory-compatible XML document per session, reconnects with bounded
   backoff and stops cleanly. It still records only `<d>` rows.
2. The **full-content protocol/data layer** (additive): decodes chat, gifts,
   guards, SuperChat, room changes and supporting room/interaction signals;
   exposes `DanmakuCaptureOptions`, deterministic XML rows, the phase-0
   header/root flags, bounded raw JSON and bounded UID/kind stats; and supports
   opt-in authenticated token acquisition. It is **not yet wired** into the
   recorder or the future segment-bound session.

It has **no dependency on FFmpeg or the video recording pipeline**.

This crate is self-contained. Nothing outside `crates/bililiveloom-danmaku/`
(except the workspace member list and `Cargo.lock`) is needed to build or use
it.

## Features

- Anonymous `wss://` connection using `rustls` (ring provider, webpki roots),
  implemented with a small blocking RFC 6455 client over `std::net::TcpStream`.
- Bilibili auth with `protover: 2` (zlib-compressed JSON notifications), so no
  Brotli dependency is required.
- Anonymous token acquisition when no token is supplied: WBI-signed requests
  to the public `nav` and `getDanmuInfo` HTTPS endpoints, with no cookies or
  user credentials. A caller-supplied token skips these HTTP calls.
- Opt-in authenticated token acquisition: a validated in-memory
  `DanmakuCredentials` cookie is sent only on the `getDanmuInfo` request;
  `buvid`/`buvid3` is sent in the auth body and cookie as the reference clients
  do. Token/cookie values are redacted from `Debug` and never logged.
- One capture file per recording session, reserved with create-new semantics.
  Existing files are **never** truncated or overwritten (`_2`, `_3`, ...).
- Bilibili XML rows compatible with the existing DanmakuFactory path, with a
  persisted wall-clock origin and monotonic elapsed times.
- Heartbeats, idle detection, bounded exponential backoff, optional retry
  budget, and immediate wake-up on stop (socket shutdown + condition variable).
- Progress callback and final outcome: connecting, connected, disconnected,
  stopped, final XML path, message count and clock origin.
- Single background thread, no async runtime, no unbounded event/message queue,
  and bounded framing/decompression limits.
- Full-content parser/data layer: `DANMU_MSG`, `SEND_GIFT`, `GUARD_BUY`,
  `SUPER_CHAT_MESSAGE`, `ROOM_CHANGE`, plus non-XML `INTERACT_WORD`, room
  lifecycle and room-stats events. Known duplicate/aggregate commands
  (`SUPER_CHAT_MESSAGE_JPN`, `COMBO_SEND`) are ignored rather than duplicated.
- `XmlRow`/`XmlHeader`/`render_document` emit BililiveRecorder-style
  `d`/`gift`/`guard`/`sc` rows and the phase-0 `roomchange` extension with
  `server_ts`, `ts_src`, `raw` and root flags. XML escaping and XML 1.0
  character filtering follow the existing writer.
- Never reads cookies, keychains, browser data or environment credentials; an
  account cookie is only used when a caller explicitly supplies one.

## Usage

```rust
use bililiveloom_danmaku::{Recorder, RecorderConfig, RecorderEvent, RetryPolicy};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let retry = RetryPolicy {
        initial_backoff: std::time::Duration::from_secs(1),
        max_backoff: std::time::Duration::from_secs(30),
        multiplier: 2.0,
        jitter: 0.2,
        max_retries: None, // retry until stopped; set Some(n) to bound retries
    };
    let config = RecorderConfig::new(6, "直播间显示名", "recordings")
        .with_retry(retry)
        .with_output_file("recordings/custom.xml"); // optional explicit target

    // The capture file and its XML header exist when this returns.
    let recorder = Recorder::start_with_callback(config, |event| match event {
        RecorderEvent::Connecting { attempt, endpoint, .. } => {
            eprintln!("connecting (attempt {attempt}) to {endpoint}");
        }
        RecorderEvent::Connected { file_path, .. } => {
            eprintln!("connected, recording to {}", file_path.display());
        }
        RecorderEvent::Disconnected { reason, retry_in, .. } => {
            eprintln!("disconnected: {reason} (retry in {retry_in:?})");
        }
        RecorderEvent::Stopped { file_path, messages, .. } => {
            eprintln!("stopped: {messages} danmaku in {}", file_path.display());
        }
    })?;

    // ... later, when the video recorder stops ...
    recorder.stop();                 // non-blocking request
    let outcome = recorder.join();   // wait for Stopped and the final XML path
    println!("{} rows in {}", outcome.messages_recorded, outcome.file_path.display());
    Ok(())
}
```

`Recorder::start(config)` is the same without a callback. Dropping an unjoined
`Recorder` stops and joins the worker, so the XML document is finalized even if
`join` is never called. `join` always requests a stop first; to observe a
natural `RetriesExhausted`/`Fatal` ending, wait for
`RecorderEvent::Stopped` (or poll `is_running`) before joining.

### API summary

| Item | Purpose |
| --- | --- |
| `RecorderConfig` | Room id/display name, `OutputTarget::{Directory, File}`, `RetryPolicy`, `Timeouts`, ordered `wss://` endpoints, `DanmakuIdentity`, optional `credentials` and `anonymous_fallback`. `new(...)` plus `with_*` builders. |
| `Recorder` | `start`, `start_with_callback`, `stop`, `join`, `output_path`, `origin_unix_ms`, `is_running`, `is_connected`, `messages_recorded`, `attempts`, `room_id`, `room_name`, `auth_degraded`. |
| `RecorderEvent` | `Connecting`, `Connected`, `Disconnected { reason, retry_in }`, `Stopped { file_path, messages, reason, last_error, .. }`. |
| `DisconnectReason` | `Connection`, `AuthRejected { code }`, `Protocol`, `UpstreamClosed`, `IdleTimeout`, `Writer` (fatal). |
| `StopReason` | `Requested`, `RetriesExhausted`, `Fatal`. |
| `RecorderOutcome` | Final path, origin, row count, attempts, stop reason, last error, `auth_degraded`. |
| `DanmakuMessage` | Normalized text chat: `text`, `uid`, `username`, `color`, `mode`, `font_size`, `sent_at_ms`, `received_at_ms`; `from_notification`, `from_json_str`, `from_json_slice`. |
| `DanmakuEvent`, `DanmakuEventKind`, `parse_notification`, `parse_notification_value` | Full normalized events and their classification as event / ignored duplicate / unsupported / malformed. Includes host receive stamps, validated `server_ts_ms`, and optional bounded raw JSON. |
| `DanmakuCaptureOptions`, `XmlFlags`, `RowSkip` | Gift/SuperChat/guard/room-change/server-timestamp/raw switches (with the phase-0 defaults) and root flags; conversion reports disabled kinds vs kinds with no XML row. |
| `XmlRow`, `XmlRowKind`, `XmlHeader`, `render_document` | Deterministic rows (`d`, `gift`, `guard`, `sc`, `roomchange`), dedup key, element-specific fields, and root header/flags for the future segment writer. |
| `DanmakuCredentials`, `TokenSource`, `DanmuToken` | Opt-in authenticated `getDanmuInfo` request builder/fetch (WBI plus Cookie header), redacted debug output, server `host_list` parsing. |
| `UniqueUidTracker`, `KindCounts`, `UniqueUidCounts` | Bounded per-kind distinct non-zero uid sets and per-kind accepted counters. |
| `protocol` module | `Packet`, `DecodeLimits`, `ProtocolError`, `decode_message`, `encode_packet`, `auth_packet`, `heartbeat_packet` and operation/version constants. |

Callbacks run synchronously on the recorder thread; keep them short. A panicking
callback is caught and does not stop the recording.

## Capture format

```xml
<?xml version="1.0" encoding="UTF-8"?>
<i recording_start_time_ms="1700000000000">
  <d p="0.123,1,25,16777215,1700000000123,0,12345,0" user="name">hello</d>
</i>
```

- `recording_start_time_ms` is the session clock origin in Unix milliseconds.
  It is generated once, flushed with the header, returned by
  `Recorder::origin_unix_ms()` and repeated in `Connected`/`Stopped` events and
  `RecorderOutcome`.
- `p[0]` is elapsed seconds since that origin, measured with a monotonic
  `Instant` (so system clock changes do not affect it). `p[1]` mode, `p[2]`
  font size, `p[3]` color, `p[4]` server send time in Unix milliseconds (or the
  local receive time when absent/implausible), `p[5]` pool `0`, `p[6]` uid,
  `p[7]` row id `0`.
- `user` is the escaped sender name. Text is XML-escaped; characters illegal in
  XML 1.0 are dropped, and tab/LF/CR are written as `&#9;`/`&#10;`/`&#13;` so
  every row stays on one physical line.
- While connected, buffered rows are flushed within about one second even when
  no further rows arrive (the worker checks a timer on every read poll,
  including idle read timeouts), or after 64 rows, and always when the document
  is finalized. Finalization is idempotent; `Drop` performs it if the worker
  did not.
- Directory target: `<sanitized room name>_<YYYYMMDD-HHMMSS>.xml` using local
  time. Explicit file target: the given path if free. On collision both append
  `_2`, `_3`, ... to the stem and reserve the name with `create_new`, so a
  concurrent writer can never be overwritten.
- Empty room names (or names consisting only of dots/spaces/illegal
  characters) fall back to `room-<id>`; reserved Windows device names are
  prefixed with `_`; stems are capped at 80 characters.

The standalone `Recorder` described above still records only text `DANMU_MSG`
notifications; it ignores gifts, SuperChats, guards, enter messages and room
status and does not use the full-content options. That is intentional
compatibility for the current backend capture path. The additive data layer
below provides the full parser/XML support that the future segment-bound
session will use.

## Full-content data layer (additive, not wired to `Recorder` yet)

`parse_notification(bytes, &ReceiveStamp, RawRetention)` returns a
`ParsedNotification` whose `outcome` is one of:

- `Event(DanmakuEvent)` — a recognized, valid notification;
- `Ignored(reason)` — `SUPER_CHAT_MESSAGE_JPN`/`_JP` (translation duplicate) or
  `COMBO_SEND` (gift aggregate); never produces a row;
- `Unsupported` — e.g. protobuf `SEND_GIFT_V2` or a future command;
- `Malformed { reason }` — a recognized command with missing/invalid fields, or
  input that is not UTF-8 JSON / not an object with a string `cmd`.

Supported commands and exact XML mapping (verified against
BililiveRecorder's `BasicDanmakuWriter.cs` and the bundled DanmakuFactory
2.1.2):

| Command | XML row |
| --- | --- |
| `DANMU_MSG` (any `:suffix`) | `<d p="elapsed,type,size,color,ts,0,uid,0" user="..." ts_src="server\|host">text</d>` |
| `SEND_GIFT` | `<gift ts="..." uid="..." user="..." giftname="..." giftcount="..." [price cointype server_ts] ts_src="server\|host" />` |
| `GUARD_BUY` | `<guard ts="..." uid="..." user="..." level="1..3" count="..." [server_ts] ts_src="server\|host" />` |
| `SUPER_CHAT_MESSAGE` | `<sc ts="..." uid="..." user="..." price="..." time="..." [server_ts] ts_src="server\|host">text</sc>` |
| `ROOM_CHANGE` | `<roomchange ts="..." title="..." area="..." parent_area="..." ts_src="server\|host" />` |

`ts_src` is emitted on every row; it is `server` only when
`DanmakuCaptureOptions.server_timestamp` is on and a plausible platform
timestamp exists. For `<d>`, `p[4]` is the server time when
`ts_src="server"`, else the host receive Unix time. Extended rows always place
by `ts` (host-relative) and only include `server_ts` under the same condition.
Host-relative placement is integer milliseconds formatted as `seconds.mmm`
(the caller supplies `elapsed_ms`; no clock is read by the row layer).

`ROOM_CHANGE`'s `<roomchange>` element is a phase-0 extension beyond
BililiveRecorder. DanmakuFactory 2.1.2 accepted a sample containing it without
error (it renders `d`/`gift`/`guard`/`sc` and silently ignores `roomchange`);
the XML declaration/root remains a normal `<i>` document. Consumers that
strictly reject unknown elements would need the phase-0 R9 fallback (separate
sidecar); that is not implemented.

`INTERACT_WORD` (`data.msg_type` 1 enter / 2 follow / 3 share / 4 special
follow / 5 mutual follow / other preserved), `PREPARING`, `LIVE`, `WARNING`,
`CUT_OFF` and `ROOM_REAL_TIME_MESSAGE_UPDATE` are parsed into normalized
`DanmakuEventKind` variants for future session signals. They have
`xml_element() == None`, are always rejected as `RowSkip::NotRecordable`, and
are not part of the documented XML row counters. `GUARD_MSG`, `GIFT` and other
unrecognized/WIP commands are `Unsupported`, not invented mappings.

Root header and rows:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<i recording_start_time_ms="1767000004321" room_id="5440" session_id="session-id" segment_id="segment-id" loom_version="1" gift="1" super_chat="1" guard="1" room_change="1" server_timestamp="1" raw="0">
  <d p="0.000,1,25,16777215,1767000001200,0,12345,0" user="alice" ts_src="host">hello</d>
  <gift ts="1.234" uid="12345" user="alice" giftname="辣条" giftcount="1" server_ts="1767000005000" ts_src="server" />
  <guard ts="2.000" uid="12345" user="alice" level="3" count="1" server_ts="1767000006000" ts_src="server" />
  <sc ts="3.500" uid="12345" user="alice" price="30" time="60" server_ts="1767000007000" ts_src="server">super chat text</sc>
  <roomchange ts="4.000" title="new title" area="虚拟主播" parent_area="娱乐" ts_src="host" />
</i>
```

`DanmakuCaptureOptions` defaults: gift off, SuperChat on, guard on,
room-change on, server timestamp on, raw off. Mapping of the existing settings
is documented on the type. `RawRetention`/`options.raw` controls raw JSON:
the XML `raw` attribute mirrors BililiveRecorder (`info` for chat, `data` for
the other rows), and the full compact notification JSON is available alongside
the event when retained. Each retained raw string is capped at
`DEFAULT_RAW_MAX_BYTES` (8 KiB) per parse; oversized raw is omitted
(`ParsedNotification::raw_omitted`), never truncated into invalid JSON.

`DanmakuEvent::business_id()` (gift `tid`, guard `data.id`, SuperChat
`data.id`), `fingerprint()` and `dedup_key()` provide bounded dedup inputs.
Chat fingerprints follow `(uid, sent_at_ms, text, color, mode)`; other kinds
hash their validated server timestamp and business fields with field-length
prefixing. Business ids longer than 64 chars are hashed. These are keys only:
the actor/sequence/dedup state machine from phase-0 is not implemented in this
crate. `UniqueUidTracker`/`KindCounts` cover bounded UID and per-kind stats
for accepted events; full accounting remains the actor's job.

## Protocol choices

- Endpoint: `wss://broadcastlv.chat.bilibili.com/sub` by default; the caller
  may supply additional `wss://` endpoints and retries rotate through them. An
  omitted endpoint path defaults to `/sub`.
- Anonymous token: current Bilibili servers close a WebSocket whose auth
  `key` is empty, so with an empty token each attempt first performs two
  public HTTPS calls. `GET https://api.bilibili.com/x/web-interface/nav` yields
  the WBI key URLs (accepted even though the anonymous response says "not
  logged in"); their stems are mixed with the standard permutation table and
  cached for two hours in the session. Then `getDanmuInfo` is called with
  `id`, `type=0`, `web_location=444.8`, `wts` and `w_rid = md5(sorted,`
  `percent-encoded query + mixin_key)`. The returned token goes into the auth
  packet `key`. Anonymous token requests carry only
  User-Agent/Referer/Origin/Accept headers and never a `Cookie` header. An
  authenticated token request (only when a caller supplies
  `DanmakuCredentials`) adds `Cookie: buvid3=...; <account cookies>` (OAuth
  `refresh_token` entries are stripped); anonymous-mode requests never send
  cookies. The WebSocket upgrade/authenticated socket handshake never carries
  cookies. The returned `host_list` is parsed and exposed on `DanmuToken` but
  endpoint selection still uses the configured list. A caller-supplied token
  skips both HTTP calls.
- Packet: 16-byte big-endian header (`packet_len`, `header_len`, `version`,
  `operation`, `sequence`). Auth (`op=7`) and heartbeat (`op=2`) use version 1
  and sequence 1. Notifications are `op=5`; auth replies are `op=8`; heartbeat
  replies are `op=3`.
- Auth body: `{"uid":0,"roomid":<id>,"protover":2,"platform":"web","type":2,"key":"<token>"}`
  plus `"buvid":"<buvid3>"` when available/generated (the recorder always adds
  one when the caller did not supply it; BililiveRecorder and rust-srec send a
  `buvid` too). `protover: 2` keeps compressed notifications on zlib. The auth
  reply must be JSON with a numeric `code`; `0` succeeds, any other value is
  `AuthRejected { code }`.
- Heartbeat body: `[object Object]` (15 bytes, 31-byte packet). One heartbeat
  is sent immediately after authentication (live checks showed some edges only
  delivered notifications after the first heartbeat), then every
  `timeouts.heartbeat` (default 30 s). Any inbound message counts as liveness;
  no message for `timeouts.idle` (default 90 s) reconnects.
- Version 3 (Brotli) packets and unknown versions are skipped rather than
  failing the message; they are never requested. Malformed zlib, truncated
  framing, oversized packets and oversized messages drop the connection and
  trigger a normal reconnect.
- Invalid or non-text notification JSON is ignored (one odd message does not
  end the recording).

### Bounds (defaults)

| Bound | Value |
| --- | --- |
| WebSocket frame payload | 4 MiB |
| WebSocket message (reassembled, including fragments) | 8 MiB |
| Bilibili packet (compressed or decompressed leaf) | 4 MiB |
| Total decompressed bytes per message | 8 MiB |
| zlib nesting depth | 4 |
| Packets visited per message (containers and leaves) | 16,384 |
| Heap event queues | none; one message at a time |

`protocol::DecodeLimits` exposes these for direct protocol use; the recorder
uses the defaults. They are intentionally fixed in this round so a recording
cannot grow memory without bound.

## Lifecycle and threading

1. `start` validates the configuration, reserves the capture file, writes and
   flushes the XML header and clock origin, then spawns one worker thread.
2. The worker cycles through: `Connecting` → anonymous token fetch when the
   identity has no token → TCP connect (per-address `timeouts.connect`) → TLS
   handshake → WebSocket upgrade → auth → `Connected`. DNS/connect/TLS/
   handshake/token failures become `Disconnected` and a retry after the
   computed backoff.
3. After authentication, each failed connection uses the backoff sequence
   `min(max_backoff, initial_backoff * multiplier^(failures-1))`, plus up to
   `jitter * base` random extra, always capped at `max_backoff`. `max_retries`
   bounds consecutive retries (`Some(0)` means no retry); a successful auth
   resets the failure count. Exhaustion emits `Disconnected { retry_in: None }`
   followed by `Stopped { reason: RetriesExhausted }`.
4. `stop()` raises a flag, wakes a backoff wait and shuts down the current
   socket. A connected session sends a WebSocket close frame, the XML is
   finalized and flushed, and one `Stopped` event is emitted. No `Disconnected`
   is emitted for a requested stop.
5. A writer or finalization failure is fatal (`StopReason::Fatal`); the session
   is not retried because a new connection would write to the same broken file.

One session = one worker + one XML writer + one clock origin, across any
number of reconnects. `stop()` is safe to call repeatedly and from any thread.
The stop-path socket clone stays registered for the entire authenticated
attempt, and WebSocket reads check the stop flag and their deadline before
every read. A peer that trickles a partial frame therefore cannot delay
`stop`/`join`/`Drop` or extend the auth/idle deadlines beyond their configured
values.

**DNS caveat:** the operating system's DNS lookup (`ToSocketAddrs`, used for
WebSocket hosts and inside the token HTTP client) cannot be cancelled or given
a deadline through the standard library. This crate does not bound that lookup:
`stop()` still returns immediately, but `join()`/`Drop` may wait for DNS
resolution to return. `timeouts.connect` bounds each TCP connect after
resolution, not the lookup itself. An in-flight anonymous-token HTTP request is
also not interrupted by `stop()`; it uses the `ureq` request timeout derived
from `timeouts.connect`/`timeouts.handshake`, but any DNS lookup inside it has
the same limitation. A custom bounded resolver is not implemented in this
round.

## Anonymous mode and authentication

`DanmakuIdentity::default()` is `uid = 0` with an empty token. That triggers
the anonymous token fetch described under Protocol choices. The crate never
reads cookies, keychains, browser data or environment credentials, and the
WebSocket handshake never sends cookies. Two opt-in paths exist:

1. **Caller-supplied token.** Pass `DanmakuIdentity::authenticated(uid, token)`
   via `RecorderConfig::with_identity`; the recorder uses that token as-is and
   does not call `nav`/`getDanmuInfo`. A non-zero uid must match the token's
   account (config validation rejects a non-zero uid with an empty token). An
   optional `buvid` can be attached with `DanmakuIdentity::with_buvid`; the
   recorder otherwise generates a local `buvid3` for the auth body. Tokens
   appear only in the auth packet `key` and are redacted from `Debug`.
2. **Account cookie.** Build `DanmakuCredentials::from_cookie(cookie)` and pass
   it with `RecorderConfig::with_credentials`. The cookie must contain a
   non-empty `SESSDATA` and a positive numeric `DedeUserID` (conflicting or
   invalid values are rejected without echoing the cookie). Each connection
   attempt then calls `TokenSource::authenticated_danmu_token(room_id,
   &credentials)`: the WBI-signed `getDanmuInfo` query is unchanged, and the
   request adds the account cookies plus a `buvid3` as a `Cookie` header. The
   returned token is paired with `uid = DedeUserID` and the account/request
   `buvid3` in the auth body. The cookie is held only in memory, is not
   serializable, and is redacted from `Debug`.

   If authenticated token acquisition fails and `anonymous_fallback` is true
   (the default), the attempt retries token acquisition anonymously and
   `RecorderOutcome::auth_degraded` becomes `true` (also readable via
   `Recorder::auth_degraded()`). With fallback disabled the attempt fails with
   a normal connection/retry error. Error strings never contain the cookie or
   token.

`TokenSource::anonymous_danmu_token` and `TokenSource::authenticated_danmu_token`
are public blocking helpers returning `DanmuToken` (redacted `Debug`; token
accessor is a credential). They are the crate-side request builder for a
future host account/lease provider: the host still owns choosing the account,
refreshing/revoking it, and releasing it at session end. The `getDanmuInfo`
`Cookie`/WBI shape follows current reference clients; if Bilibili changes the
endpoint, `TokenSource` and `DanmakuCredentials::request_cookie` are the single
adaptation points. Live end-to-end verification of an authenticated account
was not performed in this round (no account was available); the request
construction, cookie validation, redaction, query signing and auth-body shape
are covered with fake fixture values.

## Testing

```sh
# All offline tests (unit + in-crate mock TLS/WebSocket server + doctest)
cargo test --locked -p bililiveloom-danmaku
```

Coverage highlights:

- packet framing/encoding, header validation, multiple/extended headers;
- zlib JSON decoding, nested layers, corrupt/truncated/trailing data, bombs,
  shared decompression budget, depth/packet/size limits;
- RFC 6455 accept-key vector, handshake parser (status, case-insensitive
  headers, masking direction, extensions/subprotocols, oversized/incomplete/
  folded/duplicate headers), frame lengths, fragmentation, control frames,
  UTF-8 validation, close codes and limits;
- XML escaping, illegal XML 1.0 characters, attribute/text round-trip through
  quick-xml, origin persistence, idempotent finalization and `Drop`;
- unique file naming for directory/file targets and no-overwrite behavior;
- retry/backoff sequence, reset, retry budget, jitter bounds and overflow;
- MD5 RFC 1321 vectors, WBI key extraction/mixing/signing against independently
  computed values, `nav`/`getDanmuInfo` JSON parsing, error handling and token
  redaction;
- full-content parser: every supported command and payload field, guard-level
  and timestamp validation, count clamping, `_JPN`/`COMBO_SEND` ignore
  classification, unknown commands, invalid UTF-8/JSON and malformed
  envelopes, bounded raw retention, and dedup key/fingerprint stability and
  length bounds;
- XML rows/header: reference `d`/`gift`/`guard`/`sc` attribute layout,
  `roomchange` extension, `ts_src`/`server_ts`/`p[4]` under the server-flag
  combinations, optional gift/guard fields, integer-ms offset formatting,
  strict XML round-trip of hostile user/attribute text and illegal XML 1.0
  characters, raw-attribute gating, root flags and closed empty documents;
- authentication helpers: cookie validation/redaction, `refresh_token`
  stripping, local `buvid3` shape, signed `getDanmuInfo` query, `host_list`
  validation/bounding and `buvid` in the auth body;
- bounded UID stats: per-kind uid sets, uid 0/non-uid exclusion and per-kind
  cap/truncation behavior, plus per-kind counters;
- end-to-end against a local TLS/WebSocket mock (using a caller-supplied
  fixture token so it stays offline): anonymous auth body, compressed
  notifications, event order, reconnect into the same XML, prompt stop, `Drop`
  finalization, auth rejection/connection-refused retry exhaustion,
  protocol-error recovery and panic-safe callbacks;
- reliability regressions: a peer that authenticates and then trickles a
  never-completing partial frame (or stops reading) cannot make `stop`/`join`
  or `Drop` wait (asserted under 1 s); trickled partial frames during auth and
  after auth cannot extend the handshake or idle deadlines; a single row
  written before a quiet period is visible on disk within the timer-flush
  window while the session is still connected and not finalized;
- malformed Bilibili frames are answered with a best-effort WebSocket close
  1002; the production `webpki-roots` store rejects the self-signed mock
  certificate; tens of thousands of tiny frames decode in order while the
  frame-buffer cursor preserves partial frames across compaction.

Manual compatibility check: a generated document containing all five row kinds
was converted with the bundled DanmakuFactory 2.1.2
(`-i sample.xml -o sample.ass --ignore-warnings --force`) both with and without
`raw="1"`/raw attributes. Both conversions exited 0; `d`, `gift`, `guard` and
`sc` were rendered (including the Chinese gift/guard names and SuperChat
text), while `roomchange` and the extra attributes were silently ignored.

The real-network smoke test is ignored by default and additionally gated by an
environment variable:

```sh
BILILIVELOOM_DANMAKU_LIVE_ROOM=<real room id> \
  cargo test -p bililiveloom-danmaku --test live_public_room -- --ignored --nocapture
# optional: BILILIVELOOM_DANMAKU_LIVE_SECONDS=15   (clamped to 3..=60)
# optional diagnostic: BILILIVELOOM_DANMAKU_LIVE_TOKEN=<pre-fetched token>
#   skips the automatic anonymous-token fetch and exercises the supplied-token path
```

It needs network access to a currently live public room, records for a short
window, then checks connection success, clean finalization, origin persistence
and row count. It is not part of the required offline suite and its success
depends on Bilibili being reachable and the room being live.

Local verification on 2026-12-28 (Windows, rustc 1.101.0, public Bilibili
endpoints reachable):

- `cargo test --locked -p bililiveloom-danmaku`: 145 unit/mock tests, 2 public
  full-content API integration tests and 1 doctest passed; the live test is
  ignored by default.
- Earlier standalone-recorder verification (before the full-content API
  addition): the ignored live test against public room 22490788 connected on
  attempt 1 using the automatic anonymous-token flow, reported
  `StopReason::Requested` and left a finalized XML file. The 10 s window
  contained 0 text rows; an earlier 12 s run with a caller-supplied token
  recorded 1 real `DANMU_MSG` (masked user name, uid 0). These are smoke
  results only: sustained anonymous message throughput was not established,
  and an empty-token auth (without the token fetch) was closed by the server
  before any auth reply. No live authenticated-account run was performed for
  the new cookie path.

The mock tests use a test-only self-signed loopback certificate under
`tests/fixtures/` (see its README). Production code trusts only the bundled
`webpki-roots` store; there is no API to inject test roots.

## Out of scope for this round

- Wiring the full-content parser/XML rows/options into the standalone
  `Recorder`, the backend live-session binding, or the settings UI. The legacy
  `Recorder` deliberately remains chat-only for compatibility.
- Protobuf `SEND_GIFT_V2`, `GUARD_MSG`/other commands not listed above,
  aggregate/combo rows, and actor-level dedup/sequence/accounting state
  machines (only dedup keys/fingerprints, bounded UID/kind stats and XML
  header/row renderers are provided here).
- Brotli (`protover: 3`) decoding.
- A host account lease (choosing/refreshing/revoking an account), using the
  `getDanmuInfo` `host_list` for endpoint selection, HTTP proxies, and caching
  anonymous tokens across sessions. Cookie-based room-token acquisition and
  `buvid` handling are implemented and unit-tested with fixture values, but no
  live authenticated-account capture was run.
- A fallback for strict DanmakuFactory consumers that reject `<roomchange>`
  (phase-0 R9): the extension is accepted/ignored by the bundled version but
  not yet separated into a sidecar.
- A bounded/injectable DNS resolver: OS DNS lookup is not cancelled or bounded
  by `stop()`/`timeouts.connect` (see the caveat under Lifecycle).
- Resuming/appending to an earlier capture, multiple files per session, or
  deleting empty captures after a total connection failure (an empty but
  well-formed XML document is left behind).
- Live progress events for individual messages (use `messages_recorded()`), and
  a full WebSocket server/general-purpose HTTP client.

## Attribution and license

Protocol, message-parsing and XML concepts are derived from
[biliup](https://github.com/biliup/biliup) (`crates/danmaku/src/protocols/bilibili.rs`,
`crates/danmaku/src/output/xml.rs`), which is dual-licensed MIT OR Apache-2.0.
The WBI signing and anonymous `getDanmuInfo` token flow follow biliup's WBI
signer and BililiveRecorder's public auth flow. The XML row conventions also
follow Bilibili live XML as produced by BililiveRecorder. No reference source
code is copied verbatim; attribution headers are present in the source files.
This crate is part of BiliLiveLoom and is licensed GPL-3.0-or-later.
