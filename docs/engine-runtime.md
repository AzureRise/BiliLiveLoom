# Recording engine runtime and fallback contract

Status: embedded recording engine, supervisor wiring, session-bound danmaku
capture and the unified recording store (legacy `live.json` removed) are
implemented (2026-12-28). This document records the runtime contract; remaining
items are listed in section 6.

## 1. Engine family

The product has exactly three recording engines after the v2 removal:

| Engine | Deployment | Source | Containers | Audio-only | FLV repair |
|---|---|---|---|---|---|
| FFmpeg | external binary | FLV / HLS-TS / HLS-fMP4 from Bilibili play-info | Auto (follow source), FLV, TS, MKV, MP4 | yes | no (repair is engine-specific) |
| mesio | external binary (pinned 0.9.3) | FLV-first scope in Loom | FLV only currently | no | yes (`--fix`) |
| 录播姬 | **in-process library** | FLV from Bilibili play-info | FLV only | yes (upstream audio-only rule) | yes (embedded fixer) |

The legacy full BililiveRecorder v2 CLI/HTTP/GraphQL daemon is removed. Its
WebHook receiver and external-program interoperability remain. The transitional
fork `BililiveRecorder.Cli.exe` (`downloader`) engine is deleted; the embedded
library is the only 录播姬 recording path and has no CLI/daemon fallback.

Engine capabilities are declared in
`crates/bililiveloom-core/src/engine.rs`. UI labels, diagnostics and scheduler
decisions must use this single matrix rather than duplicating "FLV only" or
"FFmpeg only" checks.

## 2. Configuration and selection

Resolution order (lowest to highest):

1. `Settings.recorder_engine` — default engine for rooms with no override.
2. `RoomOverrides.engine` — optional per-room preference.

Output format and segmentation follow the same field-level inheritance in
`recording::EffectiveConfig`. The chosen engine is a preference for a room, not
an immutable property of the app.

Monitoring, manual start, retry and recovery all use the room's effective
configuration. A global engine switch changes the default for inheriting rooms;
it must not silently stop a room that explicitly chose another engine. The
supervisor must therefore track the actual engine of every active room rather
than deriving it from the current global setting.

## 3. Incompatibility and fallback

Fallback is a repair of one failed attempt chain, not a second concurrent
recording. It follows these rules:

* Before spawn, the preferred engine is checked against the effective request:
  target container, audio-only, and source format (the FLV-only engines reject
  non-FLV sources).
* A missing/unavailable preferred engine, a start failure, a start that exits
  without usable data, or a live failure after the engine produced usable data
  may trigger the fallback when the room is still live.
* The only fallback target is FFmpeg. FFmpeg never falls back to another
  engine. mesio/录播姬 fall back at most once per fault chain, inside the
  same `LiveSession`. A fallback that also fails ends the chain with an
  explicit error; it must not loop.
* Stop requests, offline transitions, and normal completion with usable output
  are not fallback triggers. FLV repair never falls back.
* History is preserved: a pre-start fallback has no preferred attempt to
  rewrite; a runtime failure records the preferred attempt as `Failed` (or, if
  it produced usable media before an abnormal live exit, keeps it `Completed`
  with that media). The fallback start is a new attempt (trigger `fallback`) in
  the same session, with requested engine, actual engine and the structured
  fallback trigger/reason recorded.
* Only one active recording per room is permitted. A fallback start waits for
  the failed attempt to be fully reaped/finalized; it must not race another
  start or double-emit output-closed events.
* Starting — including the live-confirmation/play-info/fallback preparation
  window — holds a per-room reservation that stop, remove-room and shutdown can
  see. After every blocking network wait the supervisor re-checks shutdown,
  manual-stop, room membership, engine generation and the concurrency slot
  immediately before spawning. A rejected stop must never be followed by a
  recording starting.
* Requests FFmpeg cannot serve (`only_audio` with an explicit target container,
  AV1 video into MPEG-TS) are rejected during validation or preflight before
  any one-shot fallback allowance is consumed. The settings layer must not
  advertise a combination the engine cannot execute.

`engine::FallbackTracker` is the in-memory one-shot allowance keyed by a fault
chain (normally the LiveSession id). Persistent history comes from the attempt
fields, not from the tracker.

## 4. Embedded 录播姬 library

### 4.1 ABI

The managed facade and vendored upstream sources live under `native/`. The C ABI
is documented in `native/BililiveFlvEngine/blf_engine.h` (ABI 2):

* `blf_engine_start/stop/cut/wait/release` for a session.
* `blf_engine_repair` for synchronous FLV repair.
* Monotonic handle ids; stale/double release is rejected.
* Callbacks may fire before `start` returns and are serialized except for
  same-thread nested events caused by calling stop from a callback.
* Release returns `BUSY` instead of freeing while a callback or completion is
  still in flight; the host may only drop callback state after release returns
  `OK`.
* ABI 2 has additive event metadata: `severity`, `fatal`, `endReason` and, for
  repair results, per-output `outputHasMedia`. The Rust host requires the
  hardened semantics: a missing `fatal` field fails closed (treated as fatal),
  so engine and host must ship as a pair. `endReason` is `error` (fatal failure;
  precedence over a later cleanup stop), `user-stop`, `watchdog`, or
  `upstream-ended`. Recoverable file-close diagnostics are warnings, not fatal.
* Empty parts are flagged (`hasMedia: false`) rather than silently deleted. The
  supervisor decides whether to register or remove them; an empty part must
  never create an orphan XML.

Evidence and remaining native gaps (including NativeAOT prerequisites and
reflection work) are tracked in `native/PHASE0.md`. NativeAOT is the release
goal; a hostfxr + app-local runtime layout is a verified development/fallback
layout.

### 4.2 Rust host

`crates/bililiveloom-core/src/native_engine.rs` loads either:

* a native library exporting `blf_*` directly (NativeAOT), or
* a managed engine assembly with `.runtimeconfig.json` plus a hostfxr/runtime
  layout under the engine directory or a configured runtime root.

The host caches one engine/runtime per location. It provides a safe
`NativeRecording` event-pump worker with stop/cut commands, ordered callbacks,
coalesced progress samples (memory bound), panic containment for supervisor
callbacks, completion signalling, error/end-reason reporting, and an explicit
`join` for orderly shutdown. Dropping a session or handle is deliberately
bounded and leaks rather than freeing state while a callback could still run;
normal shutdown must use `shutdown`/`join`.

Runtime asset layout expected by the loader:

```
tools/bililive-engine/          # packaged engine directory (setting may point elsewhere)
  BililiveFlvEngine.dll         # NativeAOT library OR managed assembly
  BililiveFlvEngine.runtimeconfig.json  # present only for hostfxr layout
  ...engine dependencies
  runtime/ or host/fxr/<ver>/hostfxr.dll + shared/Microsoft.NETCore.App/<ver>/  # hostfxr
```

Asset resolution order is: explicit `Settings::bililive_engine_dir`;
`BILILIVELOOM_NATIVE_ENGINE_DIR` (dev/CI); `<exe dir>/tools/bililive-engine`;
then repository development outputs (`native/dist/engine/win-x64/aot`, then
`.../hostfxr/engine`, then `native/BililiveFlvEngine/bin/Release/net10.0` with an
optional `native/artifacts/runtime-bundle`). An explicitly configured invalid
directory is an error, not a silent fallthrough. hostfxr uses
`BILILIVELOOM_NATIVE_RUNTIME_DIR` or `<engine dir>/runtime`; NativeAOT ignores a
runtime root. Packaging copies the selected dist layout to
`tools/bililive-engine` (AOT preferred) and fails unless `-AllowMissingEngine`.
The single engine must be embedded/loaded in the Loom process; no child
CLI/daemon is part of the production 录播姬 engine.

## 5. Containers, segmentation and repair boundaries

Phase-0 measurements are in `experiments/phase0-media/REPORT.md`:

* FFmpeg copy remux works for FLV/TS/MKV/MP4 across FLV, HLS-TS and HLS-fMP4
  sources, except AV1 → MPEG-TS (reported as private data). MP4 needs live-safe
  fragmented flags while recording; a final normal MP4 can be produced later by
  remux if desired.
* FFmpeg's native segment muxer handles time rotation for all four containers
  and preserves frames. `-fs` is not a size-rotation implementation.
* Size rotation uses a host FLV-pipe splitter at keyframes with per-part remux
  for non-FLV targets. The implemented Rust splitter (`flv_split.rs`) handles
  legacy and Enhanced-FLV (HEVC/AV1) video tags, audio-only streams, pre-roll
  audio before the first keyframe, mid-stream config/metadata updates, 32-bit
  timestamp wrapping and reconnect/discontinuity jumps, and a truncated final
  tag at EOF. It classifies keyframes from FLV container bits only (no NALU
  parsing), replays the latest video/audio config prefix (plus Enhanced colour
  metadata) in every part, and writes a fixed 1024-byte `onMetaData`
  placeholder patched at close. The reserve is validated against the encoder's
  worst case (both codec ids present), and the placeholder is built before the
  part file is created so a metadata failure leaves no partial part. Enhanced
  frame type 4 is treated as inter, not a split anchor (FFmpeg does not emit it
  for these streams; an unknown frame type never opens an undecodable part).
* mesio's `-d` is keyframe-granular; `-m` is not a hard size cap. Its emitted
  names must be predictable by enumerating the configured template, not by
  parsing localized logs.
* FLV repair is a separate task path aligned with BiliLive-Tools: only `.flv`
  input/output, and only the embedded BililiveRecorder fixer or mesio `--fix`.
  FFmpeg repair is removed, and old queued Repair specs with `.mp4` input or
  output fail validation with an explicit message (no silent conversion to FLV
  and no FFmpeg fallback). The embedded repair ABI is synchronous (no
  cancellation/progress handle yet); mesio repair is a cancellable subprocess.
  Every run creates its own random-UUID workspace beside the destination with
  create-new semantics and removes only that workspace on success, error and
  cancellation; pre-existing directories are never reused or deleted. Each
  output is structurally validated before publication (9-byte header, version,
  flag bits, data offset, `PreviousTagSize0`, a full tag walk with matching
  `PreviousTagSize` values, and at least one plausible audio/video tag; leading
  script tags are allowed). `overwrite` applies only to the primary output:
  secondary parts are published first under the next free `(2)`, `(3)`, ...
  name without replacing any existing file, the primary is published last, and
  a failure removes only the secondary files created by that run. Embedded runs
  also log a bounded summary of the library's `FixResult` statistics/comments.
* The embedded 录播姬 engine has native time/size/manual-cut callbacks. Its
  `<base>_PARTnnn.flv` names are final: the supervisor never renames them (a
  single-part Off recording is therefore `<base>_PART000.flv`). Each valid part
  is a MediaFile row under the same session/attempt with its ordinal and its
  own opened/closed events; empty/`hasMedia=false`/zero-byte parts produce no
  rows or events. The core session binding creates one same-base `.xml`
  `MediaFile`/`DanmakuBinding` per accepted non-empty part using the retained
  open fact; empty parts never get XML.
* Time segmentation is wired: FFmpeg writes `<base>_partNNN.<ext>` through its
  segment muxer, mesio writes `<base>_partNNN.flv` through `-d`/`--name`. Off
  remains the single-file path. The supervisor discovers parts, registers one
  MediaFile per part and emits per-part opened/closed events.
* Size segmentation is wired for every engine. FFmpeg records the existing copy
  prefix plus `-f flv -flvflags no_duration_filesize pipe:1` (stdout piped,
  stderr to the per-room log); mesio streams repaired FLV with `-O stdout` (logs
  stay on stderr; no `-o/--name/-d/-m`). A phase-1 loopback spike verified
  mesio's stdout payload (20.023 s H.264/AAC FLV, 300/863 frames, exact packet
  parity with the source, incremental delivery, raw bytes on stdout with logs
  only on stderr, and a valid partial FLV after a hard kill whose truncated
  final tag the splitter discards). The supervisor's splitter runtime
  (`split_recording.rs`) reads the pipe on a reader thread, applies updates to
  the store on a bounded pump thread, and (for non-FLV targets) remuxes each
  closed intermediate part on a bounded worker.
* Size contract: the threshold is compared with the intermediate FLV bytes
  before admitting the next keyframe (or audio media tag for audio-only
  streams). It is keyframe-granular and therefore not a hard per-file cap; a
  non-final part is at least the threshold and can overshoot by one GOP plus
  the rotating keyframe tag. For TS/MKV/MP4 the threshold is measured on the
  hidden intermediate FLV under the effective records root
  (`<records root>/.loom-split/<session>/<base>_partNNN.flv`), not under the
  name-rule output parent: the default `{owner}/{year}-...` rule would
  otherwise hide the session in `<records root>/<owner>/.loom-split/` where a
  root-level cleanup scan cannot see it. The published container size differs
  (TS usually ~15% larger, MP4/MKV slightly smaller). Final names are
  `<base>_partNNN.<ext>` for FFmpeg/mesio and `<base>_PARTnnn.flv` for the
  embedded engine. Non-FLV parts are remuxed with
  `-map 0:v? -map 0:a? -c copy` (MP4 gets `-movflags +faststart`) to a hidden
  temp inside the private session directory, then published no-clobber; the
  intermediate is removed after success or failure and the session directory
  (including any temp left by a killed remux) is removed when the worker
  drains. AV1 → MPEG-TS stays rejected before spawn. Manual cut is not
  available for FFmpeg/mesio Size.
* Size supervisor integration: each part opens a video `MediaFile` row at its
  first media tag with `segment_index` and a callback-grade anchor. The
  splitter reports the wall time of the part's relative PTS 0 (callback time
  minus the output timestamp of the first announced media tag): for the first
  video part that is earlier than the keyframe callback by any pre-rolled
  audio, and the same time is stored as the row `opened_at` and used for the
  same-base XML anchor. Row duration and the closed event use the splitter's
  media duration (`Closed.duration_ms`), not wall-clock open/close; wall time
  is only the fallback where no media timeline exists. A closed part's final
  path is re-stat'ed on every observation: the actual length is used for
  events/`PartSummary`, and a gone/empty/non-file final marks the row Missing
  (even if it was already Closed), invalidates a Sealed binding and its XML
  row in the same store transaction (the XML file is retained for manual
  recovery) and reports the loss once without creating a new close event.
  The row/binding otherwise closes only on the final outcome (after per-part
  remux for non-FLV). A failed remux marks that part's row Failed, closes its
  binding as NoMedia (no XML file remains), adds an attempt warning and keeps
  recording the remaining parts. Empty/zero-media streams produce no rows,
  events or XML. Reap treats a Size runtime as finished only when the child
  exited and the splitter pipeline finished; the supervisor finish path waits
  for that drain.
* Size stop/cancel/shutdown: the child is killed or asked to quit, then the
  splitter is given a bounded synchronous drain (15 s for stop, 10 s for a
  cancelled start, shared 3 s + drain for shutdown). If the pipeline is still
  running at the deadline, the attempt, LiveSession and all its open rows are
  deliberately left non-terminal and the pipeline is handed to a background
  completion thread that owns it until the snapshot finishes (final remux
  included), then runs the normal final registration and attempt finish.
  Completion waits at most 390 s (the current remux plus the bounded queue
  of 3 × 120 s `REMUX_TIMEOUT` and margin); beyond that the non-terminal rows
  are left for startup recovery and the pipeline is detached. No path closes
  or fails rows from incomplete files on a drain timeout. While a deferred
  pipeline owns its session, the session-bound danmaku runtime is kept alive
  (stopped by the completion finish path) so the final part's XML can still
  seal; a real process exit leaves those sessions/runtimes to startup
  recovery instead of failing the bindings early.
* Size recovery: FLV targets write final part files directly, so an open part
  at crash time is a valid partial FLV that recovers as a Closed/partial row
  (placeholder metadata duration may be 0). Non-FLV targets have no final file
  for an open or queued part at crash time: that row recovers as Missing; crash
  salvage of a leftover intermediate is not implemented. On supervisor start
  (only while no supervisor runtime, start reservation, stopping/shutdown
  window or registered splitter pipeline — including one detached for
  background completion — is unfinished) the records tree is scanned
  (bounded depth/entries, symlinks/junctions not followed, never descending
  into a hidden tree) for `.loom-split` directories. This finds both the
  current root-level `<records root>/.loom-split/<session>/` sessions and
  legacy `<output parent>/.loom-split/<session>/` trees under name-rule
  subdirectories such as the default `<records root>/<owner>/`. Only
  UUID-named session directories are deleted (intermediates and remux temps
  inside them); files and non-session directories are never touched, so a
  user name rule containing a literal `.loom-split` component keeps its
  finals. The once-per-process flag is set only after an actual pass: a call
  skipped by any guard (for example the first supervisor start while a manual
  Size recording is active) does not consume it, and a later start retries.
  Final FLV/TS/MKV/MP4 parts are never touched.
* Size capability routing: embedded Size is native; FFmpeg and mesio Size are
  native through the host splitter; an embedded-preferred room that falls back
  to FFmpeg keeps Size (no degraded-segmentation warning); mesio requests that
  are outside its scope (HLS/fMP4 sources, TS/MKV/MP4 targets, audio-only) fall
  back to FFmpeg with Size preserved; an explicit FFmpeg room never falls back.
* Manual cut is wired only for the active embedded session
  (`Backend::cut_recording`). FFmpeg/mesio return a clear unsupported error.

Formats/segmentation and manual cut are only complete when: settings/room
overrides are wired to engine arguments; MediaFile rows are created per part;
the attempt succeeds with at least one valid part; and same-base danmaku XML
follows each accepted video part. The danmaku contract is in
`docs/phase0-danmaku-binding.md`.

## 6. Current implementation checkpoints

At the time of this document:

* execution pause gates for upload/automation/subscription — implemented;
* full v2 CLI engine removal — implemented;
* engine capability matrix and per-room `engine` override — implemented;
* FFmpeg/mesio output-container, time-segment and size-segment arguments and
  runtimes are wired; the supervisor uses the format-aware builders, the host
  FLV-pipe splitter for FFmpeg/mesio Size, per-part rows/events/XML and
  per-part remux for non-FLV targets;
* Rust embedded-engine host — implemented and tested via hostfxr (eight host
  tests including the product embedded adapter, embedded FLV repair task and
  manual cut); NativeAOT build/CI is wired and its first linked GitHub Actions
  run passed on 2026-12-29 (Native FLV engine run 52334148342: NativeAOT
  engine, hostfxr fallback layout and pinned upstream patch-set jobs). Real
  live-room recordings through the hostfxr layout AND the CI-built NativeAOT
  artifact (downloaded locally) are verified by the opt-in
  `real_backend_e2e` (2026-12-29, room 47867);
* supervisor per-room selection, one-shot fallback, embedded runtime transport,
  native final-part registration/events (no rename), crash recovery,
  per-segment MediaFile rows, manual cut and start hand-off reservations —
  implemented. Embedded→FFmpeg fallback preserves both Time and Size (Size
  continues through the host splitter);
* full message-type danmaku protocol, optional auth helpers, and a deterministic
  segment XML coordinator/writer/actor with crash recovery — implemented in the
  danmaku crate. The core session binding is wired end to end: one recording
  `LiveSession` owns one `DanmakuSession`, one WebSocket (anonymous by default;
  an explicit biliup account lease can supply credentials) and one ordered
  actor; every accepted non-empty video segment gets a same-base XML
  through a persisted `DanmakuBinding`; segment switches, retries and engine
  fallback reuse the same connection. The store is schema 2 and normalizes
  schema-1 files by dropping legacy standalone capture rows while preserving
  video history. The legacy standalone `Recorder`/`DanmakuCapture` code, manual
  APIs and UI are removed. Real-network backend E2E pairing is verified by the
  opt-in `tests/real_backend_e2e.rs` (one live room, anonymous danmaku) for
  all three recording engines, selected with `BLT_REAL_BACKEND_ENGINE`:
  FFmpeg (2026-12-28), then FFmpeg, mesio and the embedded BililiveRecorder
  engine against room 47867 on 2026-12-29 (15 s runs, no FFmpeg fallback);
  a real logged-in account run was not verified here;
* FLV repair aligned with BiliLive-Tools — FLV-only input/output, selectable
  embedded BililiveRecorder fixer or mesio `--fix`, per-run UUID workspace,
  full structural FLV validation, primary-only overwrite with secondary-first /
  primary-last publication and rollback of newly created secondaries, and
  `FixResult` summary logging are implemented; old `.mp4` repair tasks fail
  explicitly; embedded repair still has no ABI progress/cancellation handle.
  CI fetches the pinned mesio asset from `tools.lock.json` and runs the real
  mesio repair test with no-skip enforcement;
* WebHook inbound DDTV/oneLiveRec adapters — implemented (see
  `docs/webhook-ingress.md`); outbound WebHook deliveries remain limited;
* unified recording storage — implemented: the legacy `live.json` store,
  `AppSnapshot.live` and `apply_event_to_live_store` are removed; WebHook
  idempotency uses a bounded metadata-only `webhook-ledger.json` (raw payloads
  stay in memory), the History tab/room "last recorded"/dashboard stats read
  the recording domain store, and an existing `live.json` is imported once as
  ended history and archived as `live.legacy-*.json` (see
  `docs/webhook-ingress.md`). The store schema is 2 with schema-1 normalization;
* FFmpeg/mesio size segmentation — implemented through the host FLV-pipe
  splitter (FFmpeg `pipe:1`, mesio `-O stdout`); keyframe-granular threshold on
  intermediate FLV bytes, FLV direct and TS/MKV/MP4 per-part remux via FFmpeg,
  per-part MediaFile/event/XML binding, fallback preserves Size. Remaining:
  manual cut for FFmpeg/mesio, combined time+size, crash salvage of non-FLV
  intermediates; a real-network HLS long run is now verified only for natural
  playlist refreshes/segment fetches (180 s, room 5050, 2026-12-29; see the
  real-network E2E bullet below), not for a forced network outage/reconnect;
* recording-account credential bridge — Phase 0+1+2a+2b implemented: explicit
  global `recorder_danmaku_account_id` selecting a biliup managed account
  (never `biliup_account` or biliup's active account), read-only
  `accounts/<name>.json` provider with UID/size/symlink checks, one in-memory
  lease per LiveSession, anonymous fallback, persisted non-secret auth status,
  settings picker/delete warning/live badges. Phase 2a adds per-room
  `danmaku_account` tri-state (inherit global / explicit anonymous / explicit
  account) with validation, resolved into `AttemptConfigSnapshot` and used for
  the session-start lease (a room's unknown/unusable account degrades to
  anonymous for that room only, never falling back to the global account), and
  the room config sheet control. Phase 2b adds per-attempt credential
  re-lease through a crate refresher callback: at the start of every
  connection attempt of an authenticated session, the core re-resolves the
  same frozen application account against current account metadata and the
  biliup credential file (`Weak<Inner>`; transient metadata copy plus at most
  one bounded local read, no network or store/settings persistence), accepts
  fresh credentials only for the same uid, and otherwise fail-closes to
  anonymous with `credential_unavailable`; token-fetch/auth failures map to
  `auth_failed`; `LiveAuthDegradeReason` makes the first degrade reason sticky
  in status and outcome. Refresh/revocation latency is the next connection
  attempt after a reconnect (no mid-connection or timer-based refresh).
  Remaining: keyring/export/app-owned login and a real logged-in account run
  (no real-account E2E; refresh/revocation verified only with fixtures and
  mock transport). Design record:
  `docs/plans/danmaku-account-bridge.md`;
* per-room monitor modes and configuration snapshots — implemented:
  Auto/Manual/Off modes, persisted skip-current-live keyed by Bilibili
  `live_time`, Off keeps the active attempt and its one-shot fallback,
  stop-monitoring without stopping recording, frozen `AttemptConfigSnapshot`
  per new LiveSession copied to fallback attempts, desktop badges/menu/monitor
  tab/attempt summaries. Phase 3 adds a "监控方式" block in the room config
  sheet (saved as a separate `set_room_monitor_mode` call, not a RoomOverride),
  applied immediately: Off keeps the active recording, Auto clears the
  current-live skip, Manual still polls and notifies. A dedicated backend test
  covers the fresh HTTPS→HTTP retry snapshot
  (`https_http_retry_snapshots_fresh_settings_and_keeps_parent_snapshot`).
  A global default mode is deliberately not added (design decision 3: mode is
  explicit per-room intent; changing a default must not silently re-enable
  recording). Screenshots 34/07 were regenerated for the new block. Design
  record: `docs/plans/monitor-modes.md`;
* real-network backend E2E (supervisor + recording store + live anonymous
  danmaku rows + sealed same-base XML + no FFmpeg fallback) — implemented as
  the opt-in `crates/bililiveloom-core/tests/real_backend_e2e.rs`
  (`BLT_E2E_NETWORK=1`, engine chosen with `BLT_REAL_BACKEND_ENGINE`).
  FFmpeg passed against room 47867 on 2026-12-28: 35.7 s H.264/AAC recording,
  21 danmaku rows in a 2,432-byte XML, FFprobe ok; DanmakuFactory 2.1.2
  converted it to 21 dialogue events. On 2026-12-29 the same test passed for
  all three engines against room 47867 (15 s recording each): FFmpeg 16.5 s
  H.264/AAC 1280x720, 8 rows / 8 dialogue lines; mesio 15.0 s H.264/AAC,
  8 rows / 8 dialogue lines; embedded BililiveRecorder (hostfxr layout)
  15.0 s H.264/AAC, one `<base>_PART000.flv` part, 25 rows / 25 dialogue
  lines. Each completed attempt reported the requested engine
  (`engine`/`requested_engine` equal, no `fallback_reason`, no FFmpeg
  fallback attempt). mesio is still not bundled and remains experimental;
  the CI-built NativeAOT layout was additionally downloaded and run through
  the same test on 2026-12-29: 12.0 s H.264/AAC 1280x720, one
  `<base>_PART000.flv` part, 9 rows / 9 dialogue lines, no fallback. The real
  logged-in account path and the crate-level real-room smoke remain separate
  opt-in checks. `BLT_REAL_BACKEND_STREAM_FORMAT` (`auto` default; `flv`,
  `hls`, `fmp4`, `flv_only`, `hls_only`, `fmp4_only`) sets
  `settings.recorder_stream_format`; non-FFmpeg engines skip on a non-auto
  value (FLV-only). For FFmpeg HLS preference/forced modes the test reads the
  FFmpeg logs under `<data_dir>/logs`: `.m3u8` playlist references and/or HLS
  segment openings must be present and `Input #0, flv` must be absent.
  On 2026-12-29 (01:03–01:06 +08:00) a 180 s FFmpeg `hls_only` run against
  live room 5050 passed with output container `Auto` (HLS-TS source -> TS):
  started recording, still recording after 180 s, stop Ok, session Ended,
  attempt Ffmpeg/requested Ffmpeg/Completed with no `fallback_reason`; one
  Closed video row (35,349,452 bytes, FFprobe 188.5 s H.264/AAC 1280x720),
  210 danmaku rows in the same-base XML (Sealed binding rows = 210),
  DanmakuFactory 2.1.2 produced 210 dialogue lines (21,665-byte ASS). The
  FFmpeg log `logs/ffmpeg-recorder-5050.log` (334 lines) held 42 `.m3u8`
  references (1 `Input #0, hls` URL + 41 playlist `Opening` refreshes) and 48
  `.ts` segment openings, with 0 `Input #0, flv` lines. This verifies natural
  playlist refresh/segment fetch, not a forced network outage or reconnect.
  A 20 s `hls_only` run (28.1 s `.ts`, 38 XML rows / 38 dialogue lines, 5
  `.m3u8` lines, 8 segment openings) and an 8 s default `auto` run (11.5 s
  `.flv`, 9 dialogue lines) also passed with no fallback.
* operator automation — `scripts/fetch-tools.ps1` was executed on 2026-12-29:
  it downloaded mesio 0.9.3 from the URL in `tools.lock.json`, verified the
  pinned SHA256 (`a7c21b33…`, 8,997,376 bytes) and the binary reports
  `mesio 0.9.3`. The `Upstream watch` workflow was dispatched for the first
  time on 2026-12-29 (run 52341819731) and succeeded with the pins current
  (no tracking issue was needed).
