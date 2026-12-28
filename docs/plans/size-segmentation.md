# FFmpeg / mesio size segmentation — implementation design

Status (2026-12-28): **Round 1 implemented** as designed, with one deviation:
the mesio `-O stdout` spike succeeded (valid live FLV on stdout, logs only on
stderr, incremental delivery, hard-kill partial FLV whose truncated final tag
the splitter discards), so mesio Size is native through the same host splitter
instead of falling back to FFmpeg. FFmpeg Size covers FLV/TS/MKV/MP4; mesio
Size covers FLV. `FFmpeg.size_segmentation` and `Mesio.size_segmentation` are
both true. Implemented in `flv_split.rs` (pure splitter), `split_recording.rs`
(reader/pump/remux runtime), `ffmpeg_recorder.rs`/`mesio.rs` (stdout argv),
`backend.rs` (per-part rows/events/XML, reap/stop/finalize, startup cleanup)
and the desktop Size hints. See the Round 1 commit and `docs/engine-runtime.md`
§5 for the exact contract and recovery behavior.

Post-review corrections (the original design text below is kept as history):
intermediates and remux temps now live directly under
`<records root>/.loom-split/<session>/` (startup cleanup also walks
name-rule/owner subdirectories for legacy sessions and only removes UUID
session directories); part `opened_at`/XML anchors use the splitter's media
start (including pre-roll); row/event durations use the splitter media
duration; closed finals are re-stat'ed and a lost final marks the row Missing;
and a stop/cancel/shutdown drain timeout no longer finalizes the attempt or
its open rows — a background completion path owns the pipeline until it
finishes. `docs/engine-runtime.md` §5 is authoritative for these details.

The original design text follows. Size rotation used to work only for the
embedded BililiveRecorder engine; explicit FFmpeg/mesio Size requests failed
before start and an embedded Size attempt that fell back to FFmpeg degraded to
no segmentation with a warning. Measurements behind the design are in
`experiments/phase0-media/REPORT.md` and the prototype
`experiments/phase0-media/scripts/flv_segment_probe.py`.

## Recommendation

One engine-agnostic **host FLV-pipe splitter**. FFmpeg is the first producer
(all four output containers, via per-part remux). mesio joins through its
`-O stdout` pipe only after a spike; until then mesio Size becomes a routing
capability gap that takes the existing one-shot FFmpeg fallback with Size
**preserved** (no degrade).

### Producers

* **FFmpeg:** recording argv = existing `copy_record_prefix` (headers, input,
  maps, `-c copy`) + `-f flv -flvflags no_duration_filesize pipe:1`. Phase-0
  used exactly this and decoded FLV/TS/MKV/MP4 parts, including HEVC/AV1
  Enhanced-FLV over the pipe (`REPORT.md:162-214`, probe `:323-351`). Keep
  `-nostats` and stdin piped (`q` stop relies on it).
* **mesio:** pinned 0.9.3 exposes `-O, --output-format <file|stdout|stderr>`
  (`experiments/phase0-media/logs/mesio-help.txt:19-27`), never exercised in
  phase 0. Expected invocation: existing `--fix --disable-log-file` +
  timeouts + headers + `-O stdout` + URL, with no `-o/--name/-d/-m`. If logs
  and media interleave, try `-O stderr`. **Spike before committing** (§6).
* **mesio alternatives if the pipe fails:** keep mesio Size unsupported and
  let it fall back to FFmpeg (recommended); do not use mesio `-m` with a
  `--name` template as a "size" implementation (phase-0: 250 KB target →
  ~402 KB parts, `REPORT.md:231-239`), and do not rotate by killing/restarting
  mesio (gaps, no keyframe guarantee).

## Splitter state machine (new pure module `flv_split.rs`)

* Parse the FLV header (9 B + DataOffset extra + PreviousTagSize0). `flags`
  0x01 video / 0x04 audio decides the mode: video streams wait for the **first
  video keyframe**; audio-only starts at the first audio media tag and rotates
  at audio tag boundaries.
* Maintain prefix = latest video sequence header + latest audio config (AAC
  AudioSpecificConfig); enhanced colour-info metadata may be carried too. A new
  part = FLV header + fresh `onMetaData` placeholder + prefix tags + media.
  Config updates mid-stream go into the current part and become the next
  parts' prefix.
* **Rotation rule** (proven probe `:425-433`): only before admitting a video
  keyframe, and only if the current part already has media and
  `bytes_written >= target_bytes` (target = `segment_size_mb * 1024 * 1024`).
  Every non-final part is ≥ target, overshooting by at most one GOP plus the
  target keyframe's tag. Audio-only: same check before each audio media tag.
  The first part is never rotated before its first keyframe, even if that
  keyframe exceeds the target.
* **Keyframe classification** (container bits only, no NAL parsing):
  legacy video byte0 → FrameType `b>>4 == 1`; Enhanced-FLV (`b & 0x80`) →
  FrameType `(b>>4)&7 == 1`, PacketType `b & 0x0f` ∈ {1 CodedFrames,
  3 CodedFramesX}. PacketType 0 is SequenceStart (prefix), 4 metadata,
  2 SequenceEnd; FrameType 5 is command/metadata. The prototype's AVC-only IDR
  scan is dropped (a wrong NALU scan silently stops rotation).
* **Enhanced-FLV facts from the fixtures:** `0x90 'hvc1'...` / `0x90 'av01'...`
  are SequenceStart; HEVC PacketType 1 carries a 3-byte composition time before
  NAL lengths, PacketType 3 has none; AV1 has none; `0xd4` is colour metadata.
  `onMetaData.videocodecid` for FFmpeg Enhanced-FLV is the numeric FourCC
  (`hvc1` = 1752589105, `av01` = 1635135537), not 7:
  the placeholder must be codec-aware (legacy AVC 7, audiocodecid 10 for AAC).
* **Metadata:** fixed reserve (probe used 512 B; use 1024 B and verify the
  baseline fits), patched at close with duration (last relative tag, ms) and
  filesize; header flags patched from observed tag types. A placeholder
  (duration/filesize 0) remains valid after a crash.
* **Timestamps:** rewrite only the 32-bit tag timestamp; preserve payload
  bytes, so AVC/HEVC composition-time offsets (including negative 24-bit
  values) are untouched. Relative = wrapping difference from the part's start
  tag; negative relative clamps to 0. A backwards jump beyond tolerance (> 1.5 s
  or 32-bit wrap) is a discontinuity: add a per-part offset so later tags
  continue from the previous timestamp. Forward gaps are preserved. Reconnects:
  HTTP-FLV ends the FFmpeg process → close part at EOF → normal reap/retry/
  fallback; HLS reconnects inside FFmpeg → timestamp offset plus next keyframe.
  A reconnect that never yields a keyframe cannot be repaired without
  re-encoding.
* **Tags/IO:** unknown tag types skipped, script tags (18) skipped without
  buffering, sequence-end tags skipped. A truncated final tag at EOF is
  discarded; preceding complete tags stay (crash-safe parts).

## Naming, remux, final paths

* Final path known at open and never renamed: `<base>_part{index:03}.{ext}`
  using existing zero-based helpers (`ffmpeg_recorder::segment_output_path`,
  `existing_segment_outputs`), matching the Time pattern. Reserve the base
  with `unique_segment_output_path`; base selection must also treat
  `<base>_partNNN.xml` as occupied (session-bound danmaku binding, R7).
* FLV target writes the final file directly (create-new). TS/MKV/MP4 targets
  write an intermediate FLV under a hidden sibling dir, e.g.
  `<dir>/.loom-split/<session-id>/<base>_partNNN.flv` (never discoverable by
  `existing_segment_outputs`), and remux each closed part:
  `ffmpeg -hide_banner -nostdin -y -v error -i <part.flv> -map 0:v? -map 0:a? -c copy [-movflags +faststart] -f <muxer> <tmp>`
  → check final absent → rename. Use `-map 0:v? -map 0:a?` so audio-only parts
  remux. Delete intermediate/tmp after success; keep a bounded stderr tail.
  AV1→TS stays rejected by `validate_record_request`.
* Retire the Size rejection in `supports_direct_segment_mode` and the Size arm
  of `build_record_args_for_request` in favor of a new
  `build_size_split_args(choice, only_audio, target)` returning pipe argv +
  resolved container (validated by `validate_record_request`).
* **Size contract:** threshold applies to intermediate FLV bytes; TS is ~+15%,
  MP4/MKV slightly smaller than the FLV in phase 0 (`REPORT.md:185-198`). Not a
  hard cap; keyframe-granular. Document in UI and `docs/engine-runtime.md`.

## Supervisor integration (`crates/bililiveloom-core/src/backend.rs`)

Suggested split: `flv_split.rs` (pure parser/splitter, no processes) and
`split_recording.rs` (reader thread, bounded update channel + event pump
thread, bounded remux queue/worker, snapshot/join).

```rust
pub struct SplitPolicy { pub target_bytes: u64 }
pub enum SplitUpdate {
    Opened { index: u32, final_path: PathBuf, opened_at: DateTime<Utc>, opened_tick_ms: u64 },
    Closed { index: u32, final_path: PathBuf, size_bytes: u64, duration_ms: u64, partial: bool },
    Failed { index: u32, final_path: PathBuf, reason: String },
    Fatal  { error: String },
}
pub fn run<R: Read>(input: R, plan: &SplitPlan, policy: SplitPolicy, sink: &mut impl SplitSink) -> SplitSummary;
```

* Reader thread opens the file, writes header/metadata/prefix, writes the first
  media tag, then emits **Opened** (so empty parts never register). **Closed**
  after FLV metadata patch, or for non-FLV after remux succeeds; a failed remux
  emits **Failed**. A part with no media tags is deleted, no row/event.
* Sink = Backend methods on an event-pump thread (like `native_engine.rs`): no
  store I/O on the pipe reader; bounded channel backpressures; pump catches
  panics. Snapshot: part index/path/opened_at/closed/size/duration/outcome,
  total bytes, fatal error. `is_finished()` only after the pump applied the
  last update. Keep a final filesystem scan as safety net.

Integration points:

1. **Capability routing:** `engine.rs` `FFmpeg.size_segmentation = true` once
   the full matrix works; mesio stays false until `-O stdout` lands; embedded
   true. Give `engine_routing::capability_reason` a `segment_mode` argument:
   unsupported engine → normal pre-start one-shot FFmpeg fallback with Size
   preserved (no ad-hoc error). Remove the Size pre-spawn rejection and the
   embedded Size fallback degrade warning. Result: mesio Size is transparently
   served by FFmpeg when permitted.
2. **Naming:** in `start_engine_attempt` use the segment base whenever
   `segment_mode != Off`; reserve the XML sibling. `uses_part_files()` becomes
   true for Size too.
3. **Args/spawn:** Size+FFmpeg → split args; Size+mesio native later →
   `mesio::record_args_streaming`. Spawn with `stdout(Stdio::piped())`, stderr
   to the log file. Start the split reader only after the attempt row exists.
   Add `split: Option<SplitRecording>` to `FfmpegActive`, `split_report` to
   `PartContext`; `initial_media` stays `None` for Size.
4. **Rows/events:** Opened → create MediaFile via `recording_reconcile_part`
   with close=false, actual open wall time, segment_index; emit
   `recording.output.opened` only when the row was created. Closed → close the
   row with final size + media duration, emit `recording.output.closed`.
   Failed → mark row Failed, no close event, attempt warning/error. Deterministic
   event ids keep opens/closes exactly-once. Session-bound danmaku binding must
   see Opened after the row exists and Closed after the final outcome; the
   existing binding hooks (`open_binding_for_video`/`close_binding_for_video` or
   their successors) should be used.
5. **Observation/finalize:** `observe_parts` gets a Size/split branch returning
   snapshot parts (open + closed); `finalize_recording_parts` joins the
   split/pump then reconciles snapshot + filesystem scan; `PartSummary.total_bytes`
   from accepted final files. Existing Time paths unchanged.
6. **Start/stop/cancel:** `ffmpeg_reap_finished` treats a split runtime as
   finished only when `child.try_wait()` is `Some` AND `split.is_finished()`;
   fold split error into result. `stop_active_gracefully`: after child exit
   wait for splitter drain (final non-FLV part may remux); on timeout set
   `stop_incomplete` and skip finalization, leaving recovery to resolve rows.
   `ffmpeg_stop_active`, commit-cancel and `stop_orphan_runtime` must stop/join
   the splitter before finalize; never join while holding `ffmpeg_active`/store
   locks.
7. **Size/status:** `active_output_size`/`existing_part_files` use the split
   snapshot; `ffmpeg_tick` started detection then works unchanged; keep
   reconcile as an idempotent backup.
8. **Fallback:** `runtime_fallback_reason_for`/`start_fallback_attempt` need no
   policy change; the fallback FFmpeg builds Size args. Keep Ts/Auto preflight
   validation before consuming the allowance.
9. **Recovery:** add a startup pass beside `recover_embedded_parts` (same
   "supervisor not running" guard) removing leftover `.loom-split/<session>/`
   dirs. FLV target: the open part is a valid FLV and recovers as a partial
   Closed part (duration placeholder may be 0). Non-FLV target: the open part
   has no final file → recovery marks it Missing; optional later increment
   salvages by remuxing the intermediate.
10. **Manual cut** stays unsupported for FFmpeg/mesio; a splitter `Cut` command
    (rotate at next keyframe) is a natural later extension.
11. **UI/docs/tests:** update Size hints in `settings.rs`/`live.rs`, docs, and
    tests that currently assert Size rejection/degrade.

## Memory, backpressure and failure bounds

* Stream every tag payload in fixed 64 KiB chunks; classify from at most the
  first 5 payload bytes; never allocate `DataSize`. Script tags skipped
  unbuffered. Only small config tags retained as prefix (cap ~1 MiB) and a
  fixed 1024 B metadata reserve.
* Pre-roll audio before the first keyframe buffered as complete tags with a
  hard bound (e.g. 8 MiB / 4096 tags); overflow drops oldest and counts. If the
  header advertises video and no keyframe ever arrives, no part opens.
* Bounded update channel (64) and bounded remux queue (2). Closed parts wait on
  disk, not RAM. When the remux queue is full the reader blocks → OS pipe fills
  → normal backpressure. Memory stays constant.
* Disk write/flush/patch errors are fatal for the attempt: stop reading (drop
  ChildStdout gives EPIPE), close current part best-effort, emit Failed, report
  the error, let reap finalize completed parts. A remux failure is per-part
  (row Failed, warning, continue recording). Bounded stderr tail.
* The event pump does store I/O; the reader never does. If the pump stalls, only
  event delivery lags and the bounded channel backpressures. Finalization/reap
  waits for the pump to drain so no row mutates after session end.

## Phasing

**Round 1 (recommended next implementation round; two commits):**
* Commit A: `flv_split.rs` parser/tag classifier/part writer/metadata/timestamps/
  rotation (~700–900 LOC + tests), `split_recording.rs` reader/update
  pump/snapshot/join (~350–500 LOC), FFmpeg pipe argv builder (+~60 LOC),
  supervisor wiring for FFmpeg Size/FLV only (or full matrix if remux lands in
  the same commit), capability routing, removal of Size rejection/degrade,
  fallback preflight, tests, docs.
* Commit B: per-part remux worker (same FFmpeg binary; temp→rename, hidden
  intermediates, audio-only mapping, bounded queue; ~150–250 LOC), enable
  TS/MKV/MP4, set `FFmpeg.size_segmentation=true`, UI hints, recovery cleanup.
* Files: `src/{lib.rs,ffmpeg_recorder.rs,engine.rs,engine_routing.rs,backend.rs}`,
  desktop `pages/{settings.rs,live.rs}`, `docs/engine-runtime.md`, tests.

**Round 2 (mesio native, gated on a spike):** `mesio.rs` streaming args builder,
`size_segmentation=true`, arg/naming tests; splitter/remux untouched. If the
spike fails, keep the Round 1 fallback and document mesio Size unsupported
natively. (Done in Round 1: the spike passed and mesio Size is native via
`-O stdout`.)

**Later:** manual cut via splitter; non-FLV recovery/salvage of intermediate
parts; optional hard-cap validation; combined time+size; HLS long-run
hardening; mesio `-O stderr` variant if needed.

## Test plan

* Unit (`flv_split`, no tools, CI-always): crafted tag builders → in-memory
  reader. Audio-only; AVC/AAC multi-GOP (every part starts keyframe, frames
  preserved, rebooted timestamps, metadata filesize/duration, config prefix in
  every part); Enhanced HEVC (0x91/0xA3, sequence start, CTS bytes untouched)
  and AV1; threshold boundaries; huge tags (~2 MiB keyframe/script) streamed;
  truncated mid-tag; bad header/version; unknown tags; pre-roll cap/drop
  counters; mid-stream config change; non-keyframe video; negative/backwards
  timestamps + 32-bit wrap; zero-media stream → no parts; final names and no
  leftover partial tags.
* Real FFmpeg integration (`tests/size_segmentation_e2e.rs`, gated like
  `e2e_tools.rs` / `BLT_E2E=1`): deterministic lavfi sources with forced short
  GOP; H.264/AAC FLV, AAC-only FLV (HEVC/AV1 optional or reuse
  `experiments/phase0-media/fixtures/{hevc,av1}_aac_4s.flv`); FFmpeg pipe run
  through the splitter with small thresholds (64–128 KiB); for each target
  FLV/TS/MKV/MP4 ffprobe every part, first video packet keyframe, full
  null-decode, total frame parity, non-final parts ≥ threshold, metadata,
  MP4 faststart, intermediates removed. AV1→TS rejected pre-spawn. Loopback
  HTTP source + paced fixture for live-ish behavior.
* Supervisor/store: completed Size run creates one MediaFile per part
  (`segment_index`, final path, size, Closed), exactly one
  FileOpening/FileClosed per part, attempt Completed, session ended; no base
  single-file. Stop/cancel/graceful `q` closes current part; stop during remux
  completes or sets `stop_incomplete`; fallback tests (embedded Size→FFmpeg
  keeps Size; mesio Size→FFmpeg keeps Size; explicit FFmpeg Size no fallback);
  zero valid parts fails. Crash recovery: rows Opening/Writing with files
  present/absent → Closed/Failed/Missing; leftover `.loom-split` cleanup; FLV
  partial survives; non-FLV open Missing. Session-bound XML: each part gets a
  same-base XML bound at Open and sealed on close; empty/failed remux gets no
  XML.
* Determinism/runtime: unit tests pure and fast; E2E uses 4–20 s 160×120
  sources, 1–2 s GOP, small thresholds, `-threads 1`; phase-0 suite as evidence,
  not CI.

## Risks / spike checklist

1. **mesio `-O stdout` live FLV (highest unknown):** valid FLV header/tags/
   PreviousTagSize, sequence headers, keyframe FrameType bits (Enhanced too),
   logs on stderr not stdout, no files/logs created, works with `--fix` and
   headers, kill gives clean EOF/partial tag, no `-o/--name` required. If logs
   interleave, test `-O stderr`. If unusable, no mesio native Size; Round 1
   fallback stands.
2. **FFmpeg live pipe:** `q` stop and kill with a reader attached; open-ended
   multi-minute run; HLS→FLV pipe; HLS reconnect/timestamp resets; mid-stream
   sequence-header changes; older FFmpeg versions may not emit Enhanced-FLV.
3. **Keyframe trust:** verify FFmpeg sets FrameType==1 exactly on real Bilibili
   AVC/HEVC/AV1 keyframes; legacy AVC could validate IDR without rejecting on
   parse failure.
4. **Pipe/stop/thread lifecycle:** reader must always drain (or close pipe) to
   avoid child deadlock; killing process tree with buffered stdout; bounded
   joins; no join under locks; pump panic containment.
5. **Store/pump concurrency:** row creation at open vs tick reconcile races are
   idempotent by owner/path; XML coordinator sees Opened after row exists and
   Closed after final outcome; base/XML path reservation shared.
6. **Disk/remux:** non-FLV write amplification (~2× in phase 0) and remux
   throughput; stop latency for a large final part; crash window for an open/
   queued non-FLV part (final Missing); bounded queues.
7. **Naming/scale:** 1000+ parts (`_part1000`) still match helpers; 32-bit
   timestamp wrap handles; 16 MiB FLV tag ceiling for huge keyframes.

## Explicitly out of scope / documented approximations

No hard per-file cap (keyframe granularity; threshold measured on the FLV
intermediate for non-FLV targets); AV1→TS; manual cut for FFmpeg/mesio; combined
time+size mode; only single video + single AAC audio (no subtitles/data/
multi-audio/DRM/transcode); mesio HLS/audio-only; Enhanced-FLV interoperability
beyond FFmpeg/ffprobe; crash-time remux salvage of an open non-FLV part.
