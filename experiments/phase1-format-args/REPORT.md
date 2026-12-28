# Phase 1 — FFmpeg/mesio format and segmentation argument layer

Date: 2026-12-28 (Asia/Shanghai) · Branch: `feat/format-segment-args` (isolated worktree) · Scope: command/path layer only.

This phase adds the argv and path helpers the supervisor needs for explicit output containers and time-based segmentation. It does **not** wire the supervisor/backend, change the engine compatibility matrix, emit multi-part domain events, or implement the host FLV-pipe size splitter. Production changes are limited to [`ffmpeg_recorder.rs`](../../crates/bililiveloom-core/src/ffmpeg_recorder.rs) and [`mesio.rs`](../../crates/bililiveloom-core/src/mesio.rs); everything under this experiment directory is evidence.

## TL;DR

* **FFmpeg containers are verified for direct output and time segmentation.** Ten FFmpeg cases (server-backed FLV/H.264+AAC source): direct FLV/TS/MKV/MP4 and six-second time segments for each container, plus an audio-only Auto case and an overwrite caveat case. **All exits 0, every output fully decoded, and frame parity was exact: 300 video + 863 audio frames** (audio-only: 0 video + 863 audio).
* **Final segment naming is `<base>_part%03d.<ext>`, starting at `000`.** The builder passes FFmpeg's default `-segment_start_number` (0) and does not use `-segment_list`; the host predicts parts with `ffmpeg_recorder::segment_output_path(single_file_path, container, index)`.
* **MP4 is fragmented in both modes.** Direct MP4 uses `-movflags +frag_keyframe+empty_moov+default_base_moof -f mp4`. MP4 segment parts get the same flags through **`-segment_format_options movflags=+frag_keyframe+empty_moov+default_base_moof`** (a plain `-movflags` before `-f segment` would configure the outer muxer). Observed: direct MP4 has 10 `moof` boxes with `moov@32` before the first `mdat@2378`; MP4 parts have 4/4/4/2 `moof` boxes with `moov@32` before `mdat@2378/2362/2362/2338`. Phase-0's plain (non-fragmented) MP4 segments also decoded; fragmented parts were chosen so an active part stays playable while recording, consistent with non-segmented MP4.
* **FFmpeg `-n` does not protect segment part files.** With a pre-existing `existing_part000.flv` sentinel, the segment run exited 0 and overwrote it (same four parts, exact frames). Callers must reserve a collision-free base; `ffmpeg_recorder::unique_segment_output_path` does that. Do not use single-file `unique_path` for Time mode.
* **Pre-spawn validation is exposed separately from argv building.** `ffmpeg_recorder::validate_record_request` rejects **AV1 → MPEG-TS** (explicit TS or Auto on a `ts` source) and **`only_audio` with an explicit target container**. `only_audio` + `Auto` keeps following the source and was re-verified with a segmented FLV output.
* **Size segmentation is not in these argument builders.** The FFmpeg builder rejects `RecorderSegmentMode::Size`; mesio keeps `-m` out too. FFmpeg `-fs` is not segmentation (phase-0: truncation/early stop; ignored under `-f segment`), and mesio `-m` overshot a 250 KB limit to ~402–408 KB files. The supervisor must route size-limited rooms to the host FLV-pipe splitter (and remux closed parts for non-FLV targets) or disable segmentation.
* **mesio time segmentation works with deterministic names:** `--fix … --name=<base>_part%i -d <seconds>s`. `%i` expands to a zero-based index padded to at least three digits, so parts are exactly `<base>_part000.flv`, `<base>_part001.flv`, … (nine mesio cases, all exit 0 and decode with 300/863 frames).
* **mesio naming has two traps, both verified and handled in helpers:**
  1. Without `%i`, `-d` emits `title.flv`, `title-001.flv`, … (not a uniform pattern).
  2. mesio sanitizes and caps the **expanded** stem at 200 UTF-8 bytes. A 193-character ASCII base + `_part000` became `…_par....flv` (the suffix was truncated to `...`) and later parts collided into `…_par...-dup0001..0003.flv`. `mesio_segment_stem` therefore reserves ten index digits: `200 − len("_part") − 10 = 185` bytes for the base. A real 185-byte reserved base produced `_part000..003.flv` with exact frames.
  3. A pre-existing `title_part000.flv` stayed untouched and mesio wrote the colliding first part as `title_part000-dup0001.flv`. `mesio::unique_segment_output_path` avoids this by choosing another base; a real run with `title (2).flv` as that base emitted `title (2)_part000..003.flv` with no `-dup` names.

## Environment and reproduction

| Item | Value |
|---|---|
| FFmpeg / ffprobe | `n7.1.1-5-g276bd388f3-20250322` (bundled, `.dev-toolchains/ffmpeg-bundled/`) |
| mesio | `0.9.3` (bundled, `.dev-toolchains/mesio/mesio.exe`) |
| Harness Python | 3.12.14, standard library only |
| Input | [`native/fixtures/sample20s.flv`](../../native/fixtures/sample20s.flv), 715,999 bytes, H.264 160×120 @ 15 fps + AAC mono, 300 video / 863 audio frames |
| Transport | loopback HTTP only (`127.0.0.1`, ephemeral port); no public network |

Reproduce:

```powershell
$py = "C:\Users\CangLan\.dsh\dsh-runtimes\dsh-primary-runtime\dependencies\python\python.exe"
& $py D:\Documents\deepseek-harness\default-workspace\BiliLiveLoom-format-segment\experiments\phase1-format-args\scripts\verify_phase1.py
# -> ALL_OK=True   (19 cases: 10 FFmpeg + 9 mesio)
```

The script starts its own loopback fixture server, runs the cases, probes every output with `ffprobe -count_frames`, runs a full null decode (`ffmpeg -v error -xerror -i FILE -map 0 -f null NUL`), checks frame totals, and writes the compact summary to [`evidence/summary.json`](evidence/summary.json) (UTF-8). Generated media go to the git-ignored `output/`; per-case argv/stdout/stderr go to the git-ignored `logs/`. The committed summary is the authoritative per-case record; absolute paths there are shortened to `<workspace>` and the loopback port is masked.

## FFmpeg: final argv

Base prefix (unchanged from the existing recorder, with legacy stream maps kept):

```text
-hide_banner -loglevel info -nostats
-user_agent <RECORD_USER_AGENT> -headers <Referer/Origin headers>
[-reconnect 1 -reconnect_streamed 1 -reconnect_delay_max 3]   # only when protocol == http_hls
-i <url>
-map 0:v? -map 0:a? -c copy                                   # or: -map 0:a? -c copy when only_audio
```

Direct output (`segment_time_secs = None`):

```text
# FLV / TS / MKV
-f flv        -n <output>
-f mpegts     -n <output>
-f matroska   -n <output>
# MP4
-movflags +frag_keyframe+empty_moov+default_base_moof -f mp4 -n <output>
```

Time rotation (`segment_time_secs = Some(seconds)`):

```text
-f segment -segment_time <seconds> -reset_timestamps 1
-segment_format flv | mpegts | matroska | mp4
[-segment_format_options movflags=+frag_keyframe+empty_moov+default_base_moof]   # MP4 only
-n <parent>/<stem>_part%03d.<ext>
```

* `Auto` resolves `flv` → FLV, `ts` → MPEG-TS, `fmp4`/anything else → MP4. The result is exposed as `OutputContainer` and drives both `-f`/`-segment_format` and the segment extension. The mapping matches the existing `recording_extension` (unknown source formats map to MP4 there too; note `engine::source_extension` maps unknown to `flv`, so the supervisor should use `ffmpeg_recorder::resolved_extension` for this path).
* Time threshold is passed in whole seconds. `build_record_args_for_request` converts the settings-style `segment_minutes` (validated 1–1440) with `minutes * 60`; `build_record_args_for_output` takes `Option<u64>` seconds directly and rejects `Some(0)`.
* The legacy entry points (`build_record_args`, `build_record_args_with_options`) keep their signatures and are infallible; they call the same builder with `Auto` and no segmentation. As a consequence their Auto+fMP4 argv now uses the verified flag set above (no `separate_moof`, no `-min_frag_duration 10000000`). They intentionally do not apply the new pre-spawn validation, so the supervisor should adopt the fallible entry points.

### Verification matrix (FFmpeg)

All cases below used the loopback fixture URL and the production headers. `Decode` is the full null decode of every output file.

| Case | Output files | Durations (s) | Video / audio frames | Decode |
|---|---|---|---|---|
| direct-flv | `2026 标题.flv` | 20.038 | 300 / 863 | 1/1 OK, 715,999 B |
| direct-ts | `2026 标题.ts` | 20.023 | 300 / 863 | 1/1 OK, 820,620 B |
| direct-mkv | `2026 标题.mkv` | 20.038 | 300 / 863 | 1/1 OK, 703,241 B |
| direct-mp4 | `2026 标题.mp4` | 20.038 | 300 / 863 | 1/1 OK, 705,037 B; 10 `moof`, `moov@32` |
| time-flv (6 s) | `2026 标题_part000..003.flv` | 6.037, 6.004, 6.018, 2.015 | 300 / 863 | 4/4 OK |
| time-ts (6 s) | `2026 标题_part000..003.ts` | 6.023, 6.000, 6.000, 2.000 | 300 / 863 | 4/4 OK |
| time-mkv (6 s) | `2026 标题_part000..003.mkv` | 6.037, 6.004, 6.018, 2.015 | 300 / 863 | 4/4 OK |
| time-mp4 (6 s) | `2026 标题_part000..003.mp4` | 6.037, 6.005, 6.018, 2.015 | 300 / 863 | 4/4 OK; `moof` 4/4/4/2, `moov@32` |
| time-audio-auto-flv (6 s, `-map 0:a?`) | `audio_part000..003.flv` | 6.014, 5.990, 6.014, 2.020 | 0 / 863 | 4/4 OK |
| time-flv-existing-part (negative control) | `existing_part000..003.flv` (sentinel part000 replaced) | 6.037, 6.004, 6.018, 2.015 | 300 / 863 | 4/4 OK; `sentinel_overwritten=true` |

`evidence/summary.json` holds the exact argv (normalized), every part's probe data, decode exit code and the MP4 box layout for the MP4 cases.

### FFmpeg notes and rejected combinations

* **`-n` caveat:** single-file `-n` still prevents overwriting; for `-f segment` FFmpeg checks the literal `%03d` template path (which does not exist), and the segment muxer then opens each part by itself. Existing parts are truncated/overwritten with exit 0. `unique_segment_output_path(output, container)` returns a single-file-shaped candidate whose own file and any `<stem>_part*` entry are unused (case-insensitive prefix check, " (2)", " (3)" suffixes). The builder still passes `-n` consistently, but it is not a protective mechanism for parts.
* **`only_audio`:** explicit target containers are rejected by `validate_record_request`; `Auto` + `only_audio` was verified with segmented FLV output in `time-audio-auto-flv`. The mapping and container behavior otherwise match the previous recorder (`-map 0:a?`).
* **AV1 → MPEG-TS:** rejected when the resolved container is TS and `choice.codec` is `av1` (case-insensitive). This covers both `target = Ts` and `Auto` with a `ts` source. AV1 remains accepted for FLV (Enhanced-FLV), MKV and MP4. H.264/HEVC into TS remain accepted.
* **Size mode:** `build_record_args_for_request` returns an error for `RecorderSegmentMode::Size` (mentions `-fs` and the host FLV-pipe splitter); `build_record_args_for_output` has no size parameter at all. `supports_direct_segment_mode` is true only for `Off` and `Time`. No `-fs` or fake `-segment_size` is emitted. The supervisor is expected to use the host FLV-pipe splitter (target non-FLV: split FLV intermediates and remux closed parts; final container size is inherently approximate) and to track part completion itself: a just-created part file is not a finished part.
* **Part completion/discovery:** FFmpeg's segment outputs are regular finalized files for FLV/TS/MKV/MP4 after rotation. While a part is active, MP4 parts are fragmented (playable without a final seek); for FLV/TS/MKV the current part is directly muxed. Path prediction is pure naming; the supervisor owns "which parts are complete".

## mesio: final argv, naming and helpers

Base argv (unchanged options, now name/limit-shaped):

```text
--fix --disable-log-file
--flv-stall-timeout 8s --hls-max-stall 8s
--connect-timeout 8 --hls-playlist-fetch-timeout 8
--no-proxy -H "User-Agent: …" -H "Referer: …"
--output-dir=<dir> --name=<name> [-d <seconds>s] <url>
```

* `Off`: `--name=<output file stem>` (same as legacy `record_args`), no `-d`; mesio writes `<stem>.flv`. The new builder rejects stems containing `%` because mesio would expand them as template tokens; callers should pass `unique_final_output_path(candidate)` (or another already neutralized path). `unique_final_output_path` now returns a stem that mesio's sanitizer leaves unchanged (a `...` cap marker would itself be trimmed on mesio's second pass), so the file mesio opens equals the path the host records for long titles too.
* `Time` (`RecorderSegmentMode::Time`): `--fix` is present (required for `-d` to rotate) and the builder emits `--name=<base>_part%i -d <segment_minutes * 60>s` before the URL. `base` is `mesio_segment_stem(output.file_stem())`; `segment_minutes` must be 1–1440. `-d` is keyframe-granular: the 20 s fixture with `-d 6s` produced 6.023 + 6.000 + 6.000 + 2.000 s parts and a 5 s limit would similarly end at the first keyframe at/after the target. It is **not** a hard duration cap.
* `Auto`: only FLV scoped. `validate_record_request` rejects TS/MKV/MP4 targets, `only_audio`, and non-FLV sources for both `Auto` and explicit `Flv`. HLS/fMP4 output containers and naming remain out of scope. Local-file repair ignores `--name` (`<input stem>_pNNN.flv`) and is not covered by these naming helpers.
* `Size`: rejected with an explicit error. `-m` was not added to the builder; phase-0 showed a 250 KB limit produced 407,877 / 401,699 / 266,382 B parts (boundary is keyframe-aligned and every part carries a large metadata/keyframe-index area). Exposing it would need product copy stating "approximate, may substantially exceed"; the recommendation is to fall back to FFmpeg/the host splitter or disable segmentation rather than silently treat `-m` as a cap.

### Naming details (verified with mesio 0.9.3)

| Case | `--name` + option | Actual files |
|---|---|---|
| off | `2026 标题` | `2026 标题.flv` |
| time, builder form | `2026 标题_part%i -d 60s` | `2026 标题_part000.flv` (fixture shorter than 60 s, so one part) |
| time, rotation | `title_part%i -d 6s` (experiment-only 6 s threshold; settings minimum is 60 s) | `title_part000.flv` … `title_part003.flv` |
| time, no `%i` (negative) | `title -d 6s` | `title.flv`, `title-001.flv`, `title-002.flv`, `title-003.flv` |
| collision (negative) | `title_part%i -d 6s`, pre-existing `title_part000.flv` | sentinel stays; `title_part000-dup0001.flv`, `title_part001..003.flv` |
| collision avoided | `title (2)_part%i -d 6s`, pre-existing `title_part000.flv` | sentinel stays; `title (2)_part000..003.flv` (no `-dup`) |
| long base, raw (negative) | 193 × `a` + `_part%i`, `-d 6s` | `<193a>_par....flv`, `<193a>_par...-dup0001..0003.flv` (suffix truncated) |
| long base, reserved | 182 × `a` + `...` + `_part%i`, `-d 6s` | `<base>_part000..003.flv`, all resolved |
| long single file, stable | 65 × `标` (195 bytes), off | `标…标.flv` (65 chars, 199-byte file name), exact original frames |

All mesio cases exited 0 and every media output fully decoded with 300 video + 863 audio frames. In each case the actual files matched the expected list; the emitted paths that mesio logged (`Opening/Closed segment path=…`) matched the media files on disk. The compact record, including the logged basenames and the preserved sentinel names, is in [`evidence/summary.json`](evidence/summary.json).

Why the reserved base is 185 bytes: mesio expands `%i` as `{index:03}` (at least 3 digits, more for indices ≥ 1000), then sanitizes/caps the whole expanded stem at 200 UTF-8 bytes (200 minus the 3-byte `...` marker, cut on a character boundary). Reserving ten digits (every `u32` index) plus the five-byte `_part` infix leaves 185 bytes for the base. `mesio_segment_stem` applies the same percent-neutralization/invalid-character replacement as `mesio_final_stem`, trims leading dots/spaces (mesio trims the expanded name), and caps at 185; a trailing `...` in the base is safe because the `_partNNN` suffix follows it in the expanded name. The helpers:

```rust
pub fn mesio_segment_stem(stem: &str) -> String;                       // base for --name
pub fn segment_name_template(candidate: &Path) -> String;             // "<base>_part%i"
pub fn segment_output_path(candidate: &Path, index: u32) -> PathBuf;  // "<base>_partNNN.flv"
pub fn segment_output_paths(candidate: &Path, count: u32) -> Vec<PathBuf>;
pub fn existing_segment_outputs(candidate: &Path) -> Vec<PathBuf>;    // all strict matches, sorted by index; gaps preserved
pub fn unique_segment_output_path(candidate: &Path) -> PathBuf;       // collision-free base with reserved room
```

`candidate` is the single-file output path the supervisor would have used (its file stem, sanitized by `mesio_segment_stem`, is the base). `existing_segment_outputs` matches only `<base>_part<digits>.flv` where `<digits>` is exactly mesio's `{index:03}` rendering; `-dupNNNN`, `-001` names, other extensions and unrelated files are ignored. A listed file may still be the part mesio is currently writing; use supervisor state to decide completion, not directory presence alone. `-dupNNNN` naming and `{index:03}` were also consistent with the checked-out rust-srec source in `reference/rust-srec`, corroborating the 0.9.3 observations.

## Public APIs added (additive)

`crates/bililiveloom-core/src/ffmpeg_recorder.rs`:

```rust
pub const MP4_LIVE_MOVFLAGS: &str; // "+frag_keyframe+empty_moov+default_base_moof"
pub enum OutputContainer { Flv, Ts, Mkv, Mp4 }
impl OutputContainer {
    pub fn extension(self) -> &'static str;
    pub fn muxer(self) -> &'static str; // "flv" | "mpegts" | "matroska" | "mp4"
}
pub fn resolve_output_container(choice: &StreamChoice, target: RecorderOutputFormat) -> OutputContainer;
pub fn resolved_extension(choice: &StreamChoice, target: RecorderOutputFormat) -> &'static str;
pub fn validate_record_request(choice: &StreamChoice, only_audio: bool, target: RecorderOutputFormat)
    -> Result<OutputContainer, String>;
pub fn supports_direct_segment_mode(mode: RecorderSegmentMode) -> bool;
pub fn segment_output_pattern(output: &Path, container: OutputContainer) -> PathBuf; // %03d template
pub fn segment_output_path(output: &Path, container: OutputContainer, index: u32) -> PathBuf;
pub fn segment_output_paths(output: &Path, container: OutputContainer, count: u32) -> Vec<PathBuf>;
pub fn unique_segment_output_path(output: &Path, container: OutputContainer) -> PathBuf;
pub fn build_record_args_for_output(
    choice: &StreamChoice, output: &Path, only_audio: bool,
    target: RecorderOutputFormat, segment_time_secs: Option<u64>,
) -> Result<Vec<String>, String>;
pub fn build_record_args_for_request(
    choice: &StreamChoice, output: &Path, only_audio: bool,
    target: RecorderOutputFormat, segment_mode: RecorderSegmentMode, segment_minutes: u32,
) -> Result<Vec<String>, String>;
// unchanged signatures, now delegating: build_record_args, build_record_args_with_options
```

`crates/bililiveloom-core/src/mesio.rs`:

```rust
pub fn validate_record_request(choice: &StreamChoice, only_audio: bool, target: RecorderOutputFormat)
    -> Result<(), String>;
pub fn supports_segment_mode(mode: RecorderSegmentMode) -> bool; // Off/Time only
pub fn record_args_with_options(
    choice: &StreamChoice, output: &Path, only_audio: bool,
    target: RecorderOutputFormat, segment_mode: RecorderSegmentMode, segment_minutes: u32,
) -> Result<Vec<String>, String>;
pub fn mesio_segment_stem(stem: &str) -> String;
pub fn segment_name_template(candidate: &Path) -> String;
pub fn segment_output_path(candidate: &Path, index: u32) -> PathBuf;
pub fn segment_output_paths(candidate: &Path, count: u32) -> Vec<PathBuf>;
pub fn existing_segment_outputs(candidate: &Path) -> Vec<PathBuf>;
pub fn unique_segment_output_path(candidate: &Path) -> PathBuf;
// unchanged: record_args; final_output_path / unique_final_output_path / supports_stream_format
```

Notes on semantics the supervisor must observe:

* In both modules `output`/`candidate` is the single-file path including the extension the supervisor will store. For Time mode the builder derives the base from its parent + file stem and uses the resolved container's extension for parts (FFmpeg) or `.flv` (mesio). Build the candidate with the resolved extension first (`ffmpeg_recorder::resolved_extension`, or FLV for mesio), then call the matching unique helper.
* `ffmpeg_recorder::unique_segment_output_path(output, container)` returns a fresh single-file-shaped base to pass to the builder; `mesio::unique_segment_output_path(candidate)` does the same for mesio. In `Off` mode keep using `fsutil::unique_path` (FFmpeg) / `mesio::unique_final_output_path` (mesio), as before.
* Validation is side-effect free and should be called (or the fallible builder should be used) before spawning. The supervisor still owns engine fallback, output discovery/completion, retries and domain events.

## Tests and checks

Ran in the isolated worktree with the provided toolchain and shared `CARGO_TARGET_DIR`:

| Command | Result |
|---|---|
| `cargo test -p bililiveloom-core --lib ffmpeg_recorder` | **10 passed, 0 failed** (6 new tests + 4 existing) |
| `cargo test -p bililiveloom-core --lib mesio` | **13 passed, 0 failed** (11 `mesio::tests` + 2 existing backend tests whose names contain "mesio") |
| `cargo test -p bililiveloom-core --lib mesio::tests` | **11 passed, 0 failed** (7 new tests + 4 existing) |
| `cargo check -p bililiveloom-core --all-targets` | **exit 0**; one pre-existing warning (`field wait_ms is never read`) unrelated to these files |
| `git diff --check` | clean |
| `scripts/verify_phase1.py` | **19/19 cases ok, ALL_OK=True** |

New unit tests cover: explicit muxer/flag argv per container; Auto resolution; legacy entry-point equality; segment argv and zero-based path prediction; AV1→TS and `only_audio`+explicit rejections; Off/Time/Size request mapping; collision-safe bases and reserved suffix room; stable single-file naming; `%` template neutralization; mesio format/audio/source rejection; mesio time argv + `%i` prediction; enumeration ignoring `-dup`/non-matching names.

rustfmt and clippy are not available in this environment, so they were not run. `Cargo.lock` was restored after cargo runs, which rewrote registry checksum entries unrelated to this change; it is not part of the commit.

## Unsupported combinations / follow-ups for the supervisor

| Request | FFmpeg builder | mesio builder |
|---|---|---|
| Explicit FLV/TS/MKV/MP4, video | supported | only FLV; TS/MKV/MP4 rejected |
| `only_audio` + `Auto` | supported (incl. Time; FLV case re-verified) | rejected |
| `only_audio` + explicit target | rejected by validation | rejected |
| AV1 → explicit TS or Auto on TS source | rejected by validation | n/a (non-FLV source rejected) |
| HEVC → TS | supported by this layer (phase-0 verified; not re-run in phase 1) | n/a |
| Time segmentation, any target | supported (`-f segment`, 0-based parts) | FLV only (`-d`, keyframe-granular) |
| Size segmentation | rejected (no `-fs`); host FLV-pipe splitter required | rejected (`-m` not a hard cap); fall back to FFmpeg/host splitter or disable |
| HLS/fMP4 source | supported for FFmpeg (not re-run in phase 1) | rejected (FLV-only scope kept) |
| Local repair | n/a | existing behavior untouched; `--name` ignored by mesio (`<stem>_pNNN.flv`) |

Follow-ups outside this task: supervisor/backend adoption, multi-part domain events, the host FLV-pipe splitter (including Enhanced-FLV parsing and final-size semantics), and an active-part/complete-part model for both engines.
