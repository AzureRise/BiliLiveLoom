# Phase 0 — media format and segmentation feasibility

Date: 2026-12-28 (Asia/Shanghai) · Scope: `experiments/phase0-media/` only · No production code, `native/`, `scripts/`, or `reference/` was modified.

## TL;DR

* **Remux is solid.** FFmpeg n7.1.1 copied one video + one AAC audio stream from local FLV, HTTP-FLV, HLS-TS, HLS-fMP4, HEVC/AAC MP4 and AV1/AAC MP4 into FLV, MPEG-TS, MKV and MP4: **24/24 commands exited 0 and every output passed ffprobe + the null-decode command**. A stream-identity check found only **AV1 → MPEG-TS** non-viable: FFmpeg writes the video as a private-data stream that ffprobe reads as `bin_data`, not AV1, and the null-decode skipped it. H.264, HEVC and AV1 all worked in FLV; HEVC/AV1 FLV use **Enhanced-FLV** (FourCC `hvc1` / `av01`).
* **FFmpeg's segment muxer handles time rotation for all four containers**, with exact frame parity (300 video / 863 audio frames in 4 parts) and **no `segment_size` option**. Example flags: `-f segment -segment_time 6 -reset_timestamps 1 -segment_format mkv -segment_list segments.csv <base>_part%03d.mkv`.
* **FFmpeg `-fs` is not size segmentation.** Alone it truncates and stops the process with a very coarse, non-keyframe-aware cut (300,000 requested → 526,388-byte FLV / 14.822 s; only 222/300 video frames); with `-f segment` it had **no effect at all** in this build (full 20 s, all parts). Do not build Loom's size rotation on it.
* **A host-side FLV-pipe splitter is feasible and proven.** `flv_segment_probe.py` consumes FFmpeg's `-f flv pipe:1`, rotates only at video keyframes by time and/or size, and remuxes each closed non-FLV part. **8/8 cases, 29/29 final parts decoded, every part began on a keyframe, and every case preserved all 300 video / 863 audio frames.** FLV intermediate parts are then remuxed to TS/MKV/MP4 with `-c copy`. It is a probe, not production code.
* **mesio 0.9.3 works for local HTTP-FLV recording with `--fix`**, headers, `--no-proxy`, `-o`/`--output-dir`, `--name`, `-d` and `-m`. It also validated `--fix` repair (clean, truncated, HEVC/AV1 Enhanced-FLV) and VOD HLS (TS/fMP4). Important behaviours: **HLS output stays native `.ts`/`.m4s`** (mesio picks the container); **`-m` is not a hard cap** (250 KB → 407,877-byte first file); **URL segmentation naming is only deterministic with `%i`**; local-file repair ignores `--name` and uses `<stem>_pNNN.flv`. No general audio-only flag exists in `--help`, though an audio-only FLV input recorded successfully.
* **Recommended:** use FFmpeg's segment muxer for time-only splitting, and a production Rust host FLV splitter (ported from the probe, extended to Enhanced-FLV) whenever a size limit requires rotation; remux closed parts to the target container. Keep Loom's mesio engine FLV-only unless its output model is expanded for native `.ts`/`.m4s` and its non-index naming.

Reproduce everything with one command (ran successfully under Windows PowerShell 5.1):

```powershell
cd D:\Documents\deepseek-harness\default-workspace\BiliLiveLoom\experiments\phase0-media
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\run_all.ps1 `
  -Python C:\Users\CangLan\.dsh\dsh-runtimes\dsh-primary-runtime\dependencies\python\python.exe
# -> PHASE-0 MEDIA REPRODUCTION OK
```

Full transcript: [`logs/run-all.log`](logs/run-all.log).

## Environment, method and fixtures

| Item | Value |
|---|---|
| FFmpeg / ffprobe | `n7.1.1-5-g276bd388f3-20250322`, bundled at `.dev-toolchains/ffmpeg-bundled/` |
| mesio | `0.9.3`, bundled at `.dev-toolchains/mesio/mesio.exe` |
| Test harness Python | 3.12.14 (DSH bundled runtime; all Python scripts need 3.10+) |
| Shell | Windows PowerShell 5.1 (`powershell.exe`); `run_all.ps1` verified with it |
| Network | Loopback HTTP fixture server only. No public network used. |

Fixtures are regenerated deterministically by [`scripts/generate_fixtures.ps1`](scripts/generate_fixtures.ps1); see [`logs/fixture-generation.log`](logs/fixture-generation.log). The original `native/fixtures/sample20s.flv` was copied read-only.

| Fixture | Content |
|---|---|
| `h264_aac_20s.flv` | 715,999 B; 20.023 s; H.264 160×120 @ 15 fps + AAC mono; 300 video frames, 863 audio frames; 10 keyframes, ~2 s apart (first video keyframe at 23 ms; there are audio tags at 0 ms before it) |
| `audio_only_20s.flv` | 96,306 B; same audio only; 20.038 s |
| `h264_aac_20s_truncated.flv` | first 600,000 bytes of `h264_aac_20s.flv` (cuts the last tags) |
| `hevc_aac_4s.mp4`, `hevc_aac_4s.flv` | 87,035 B MP4 / 88,258 B Enhanced-FLV; 4 s; HEVC 160×120 @ 15 fps + AAC; 60 video / 174 audio frames |
| `av1_aac_4s.mp4`, `av1_aac_4s.flv` | 44,746 B MP4 / 46,339 B Enhanced-FLV; 4 s; AV1 160×120 @ 15 fps + AAC; 60 video / 174 audio frames |
| `hls_ts/index.m3u8` | 5 TS segments: 4×4.000 s + 3.960 s (H.264/AAC) |
| `hls_fmp4/index.m3u8` + `init.mp4` | same timing, 5 `.m4s` fragments + init |

Method: each run records argv, exit code, timing and stderr; each media output gets `ffprobe -count_frames` JSON and a complete `ffmpeg -v error -xerror -i FILE -map 0 -f null NUL` decode. For stream identity we explicitly check the expected video/audio codecs — a decode exit of 0 is not sufficient (see AV1→TS below). For H.264/AAC segmentation, recording and host-pipe tests, decoded video/audio frame totals are compared with the source. HLS is static VOD (with `EXT-X-ENDLIST`) over loopback; no paced live-source tests were performed.

---

## 1. FFmpeg remux matrix

Canonical command (arrays in the evidence JSON contain the exact absolute paths):

```powershell
ffmpeg -hide_banner -nostdin -y -v warning -i INPUT `
  -map 0:v:0 -map 0:a:0? -c copy `
  # one target:
  #   -f flv out.flv
  #   -f mpegts out.ts
  #   -f matroska out.mkv
  #   -movflags +faststart -f mp4 out.mp4
```

| Input | Target FLV | Target TS | Target MKV | Target MP4 |
|---|---|---|---|---|
| local FLV (H.264/AAC) | OK | OK | OK | OK |
| HTTP-FLV (H.264/AAC) | OK | OK | OK | OK |
| HTTP HLS-TS (H.264/AAC) | OK | OK | OK | OK |
| HTTP HLS-fMP4 (H.264/AAC) | OK | OK | OK | OK |
| local HEVC/AAC MP4 | OK, Enhanced-FLV | OK | OK | OK |
| local AV1/AAC MP4 | OK, Enhanced-FLV | **not usable** (see below) | OK | OK |

All 24 commands exited 0 and every output completed the null-decode command. For AV1→TS that command skipped the unrecognized video stream, which is why the explicit codec-preservation check matters. For the H.264/AAC 20 s inputs, FLV/TS/MKV/MP4 outputs were 715,999 / 820,620 / 703,241 / 705,971 bytes (local-FLV row; HTTP-FLV was byte-identical). HLS-TS/HLS-fMP4 remuxes differed only by small metadata differences and all decoded with 300 video / 863 audio frames. Evidence: [`evidence/ffmpeg-summary.json`](evidence/ffmpeg-summary.json) → `groups.remux`, per-case logs in `logs/ffmpeg/remux/`.

### Codec/container constraints found

| Codec | FLV | MPEG-TS | MKV | MP4 |
|---|---|---|---|---|
| H.264 + AAC | Yes (legacy FLV) | Yes | Yes | Yes |
| HEVC + AAC | Yes, **Enhanced-FLV** | Yes | Yes | Yes |
| AV1 + AAC | Yes, **Enhanced-FLV** | **No — private-data stream** | Yes | Yes |

* FFmpeg n7.1.1's FLV muxer accepted HEVC and AV1 **without** `-strict unofficial`. The first video tag payload begins `0x90 68 76 63 31…` (`hvc1`) for HEVC and `0x90 61 76 30 31…` (`av01`) for AV1; H.264 uses legacy tag `0x17` (keyframe + AVC). See [`evidence/flv-tag-inspection.log`](evidence/flv-tag-inspection.log). HEVC→FLV had a duration discrepancy (ffprobe 4.133 s for the 4.023 s source; all 60 frames still decoded). Treat Enhanced-FLV player/tool interoperability beyond FFmpeg and mesio as unverified.
* **AV1 → MPEG-TS:** FFmpeg logs `Stream 0, codec av1, is muxed as a private data stream and may not be recognized upon reading.` ffprobe shows only a data stream (`bin_data`, stream_type 6) plus AAC — no AV1 video stream. The `-map 0` null-decode therefore returned 0 while not decoding video. The matrix's codec-preservation check flags this as **known incompatibility**, not success. Exclude AV1→TS (or transcode, untested) in Loom.
* mesio 0.9.3 also successfully repairs both Enhanced-FLV fixtures (see §5). Still, H.264/AAC remains the safest FLV target for broad compatibility.
* Only single-video + single-AAC fixtures were tested. Not tested: multiple audio tracks, subtitles/data, Opus/MP3, 10-bit/HDR, encrypted HLS, DASH, non-Windows.

### Live / non-seekable output flags

Tested with a finite local FLV. For MP4, `pipe:1` is genuinely non-seekable; this exercises the same constraint as a live pipe.

| Target | Finalized file | Non-seekable pipe / live (`pipe:1`) | Result |
|---|---|---|---|
| FLV | `-c copy -f flv` | `-c copy -f flv pipe:1`; optional `-flvflags no_duration_filesize` | Both pipe variants exit 0, probe and decode. Sizes 715,999 vs 715,961 B; ffprobe duration 19.956 s. `no_duration_filesize` is recommended for live so placeholders are not implied. |
| MPEG-TS | `-c copy -f mpegts` | `-c copy -f mpegts pipe:1` | Exit 0, 820,620 B, decodes. No extra mux flags required. Start time 1.4 s (TS default mux delay). |
| MKV | `-c copy -f matroska` | `-c copy [-live 1] -f matroska pipe:1` | Both plain and `-live 1` exit 0 and decode; byte-identical 703,170 B in this finite test. ffprobe reports no format duration for these pipe outputs. `-live 1` is accepted but was not required here; true open-ended live behaviour was not tested. |
| MP4 | `-c copy -movflags +faststart -f mp4` (faststart used for web-friendly finalized files) | plain `-f mp4 pipe:1` → **fails**: `muxer does not support non seekable output`; use fragmentation, e.g. `-movflags +frag_keyframe+empty_moov+default_base_moof -f mp4 pipe:1` | Plain pipe failed. `+frag_keyframe` alone, `+empty_moov` alone, `+frag_keyframe+empty_moov`, and `+frag_keyframe+empty_moov+default_base_moof` all exited 0, probed and decoded. Recommended live set: **`+frag_keyframe+empty_moov+default_base_moof`** (705,037 B) or at minimum `+frag_keyframe+empty_moov` (705,205 B). These were finite-pipe tests; an open-ended live-readiness test remains phase-1 work. |

HEVC/AV1 Enhanced-FLV over a stdout pipe was also tested and decoded (88,258 B / 46,339 B). Other notes:

* HTTP-FLV and HLS inputs worked with the same target flags; HLS's segmented nature is hidden by FFmpeg's demuxer.
* HLS fMP4 required `init.mp4` to be present beside the playlist. FFmpeg's HLS muxer wrote a relative `-hls_fmp4_init_filename init.mp4` in the process CWD when generating fixtures; that is a fixture-generation gotcha, not an input limitation.
* `-map 0:v:0 -map 0:a:0?` deliberately limits remuxing to the first video and optional first audio stream.

---

## 2. Time segmentation with FFmpeg's segment muxer

Command used for each target (target format explicit; `segments.csv` is a CSV segment list):

```powershell
ffmpeg -hide_banner -nostdin -y -v warning -i fixtures\h264_aac_20s.flv `
  -map 0:v:0 -map 0:a:0? -c copy `
  -f segment -segment_time 6 -reset_timestamps 1 -segment_format <FORMAT> `
  -segment_list <DIR>\segments.csv -segment_list_type csv `
  <DIR>\<target>_part%03d.<ext>
```

| Target | Files produced | ffprobe durations (s) | Total frames (video/audio) | Full decode |
|---|---|---|---|---|
| FLV | `flv_part000.flv` … `flv_part003.flv` | 6.037, 6.004, 6.018, 2.015 | 300/300, 863/863 | 4/4 OK |
| TS | `ts_part000.ts` … `ts_part003.ts` | 6.022667, 5.999667, 5.999667, 1.999667 | 300/300, 863/863 | 4/4 OK |
| MKV | `mkv_part000.mkv` … `mkv_part003.mkv` | 6.037, 6.004, 6.018, 2.015 | 300/300, 863/863 | 4/4 OK |
| MP4 | `mp4_part000.mp4` … `mp4_part003.mp4` | 6.036757, 6.003515, 6.017732, 2.014694 | 300/300, 863/863 | 4/4 OK |

* Four parts per container; the 6 s target with 2 s GOP split at roughly 6/6/6/2 s. Parts are regular, finalized files; normal (non-fragmented) MP4 segments play. `-reset_timestamps 1` made FLV/MKV/MP4 start at 0; TS retained its usual ~1.4 s mux-delay offset while restarting relative timestamps.
* `-segment_format` was set explicitly (`flv`, `mpegts`, `matroska`, `mp4`). No extra MP4 live flags were needed for segment files. Exact `-f segment` help output is saved; it exposes `-segment_time`, `-segment_times`, `-segment_frames`, `-segment_format`, `-segment_list`, etc., and **no size option** ([`logs/ffmpeg-h-muxer-segment.txt`](logs/ffmpeg-h-muxer-segment.txt)).
* Segment list CSV entries matched actual files (4 = 4 each). Example `segments.csv`:
  `flv_part000.flv,0.000000,6.022000` … `flv_part003.flv,18.023000,20.022000`.
  The prefix is the output pattern; a unified naming pattern (`<base>_part%03d.<ext>`) works directly. Indices start at 0 (`-segment_start_number` default 0).
* **Recommendation for time-only limits:** use this path. It produced every tested container with exact frame parity and no intermediate file.

---

## 3. What FFmpeg `-fs` actually does

`-fs <limit_size>` help text: “set the limit file size in bytes”.

| Case | Requested | Result | Video frames | Decode |
|---|---|---|---|---|
| FLV, `-fs` alone | 100,000 B | 100,418 B, 2.889 s | 43 | exit 0 |
| FLV, `-fs` alone | 300,000 B | **526,388 B**, 14.822 s | 222 / 300 | exit 0 |
| FLV, `-fs` alone | 500,000 B | **526,388 B**, 14.822 s | 222 / 300 | exit 0 |
| FLV, `-fs` alone | 700,000 B | 715,999 B, full 20.038 s | 300 / 300 | exit 0 |
| TS, `-fs` alone | 300,000 B | 526,588 B, 12.890 s | 193 / 300 | exit 0 |
| FLV, `-fs 300000 -f segment -segment_time 100` | 300,000 B | **one 715,999 B file, full 20.038 s** | 300 / 300 | exit 0 |
| FLV, `-fs 300000 -f segment -segment_time 4` | 300,000 B | **five full parts, total 20 s** (141,748 / 146,851 / 139,533 / 142,888 / 146,663 B) | 300 / 300 | 5/5 exit 0 |

Conclusions from this build:

1. Alone, `-fs` stops the whole FFmpeg process, with a coarse cut that is far past the requested limit in some cases and can end mid-GOP (222 of 300 video frames). It does not rotate into a new file.
2. With `-f segment`, `-fs` did **not** stop or rotate at all in these runs; the segment muxer ignores the limit. This refines the prior observation “`-fs` ends the process”: that was true for `-fs` alone, not for the combined segment command here.
3. There is no `-segment_size` (or equivalent) in the segment muxer. `-fs` cannot implement Loom's “max size per part” feature. Evidence: [`evidence/ffmpeg-summary.json`](evidence/ffmpeg-summary.json) → `groups.fs`; [`logs/ffmpeg-h-muxer-segment.txt`](logs/ffmpeg-h-muxer-segment.txt).

---

## 4. Host-side FLV-pipe segmentation proof

### Design proven

`flv_segment_probe.py` (Python, ~500 lines, intentionally not production) launches:

```text
ffmpeg -i INPUT -map 0:v:0 -map 0:a:0? -c copy -f flv -flvflags no_duration_filesize pipe:1
```

It parses the FLV tag stream incrementally and:

1. Buffers the initial `onMetaData`/codec-config tags and the first video keyframe (audio frames before that keyframe are kept, not dropped).
2. Before admitting each **video keyframe** to the current part, rotates if the current part has reached the time target (`keyframe_ts - part_start_ts >= target`) or its byte count is already at/over the size target. Otherwise it appends.
   * Time rotation therefore occurs at the first keyframe at/after the target.
   * Size rotation occurs before the first keyframe after the current part is already at/over the target, so a non-final part can overshoot by at most one GOP.
3. Rewrites FLV timestamps relative to each part and writes a **fresh** `onMetaData` (duration from last relative tag, correct filesize). A fixed 512-byte metadata tag payload is reserved at part open and patched at close, so source metadata/keyframe offsets are never copied. (Duration is last-tag based, not frame-rounded; ffprobe uses the metadata duration.)
4. Names direct FLV outputs `<base>_partNNN.flv`. For TS/MKV/MP4 it writes the intermediate FLV under `_intermediate/` and remuxes it immediately when the part closes:

```text
ffmpeg -i partNNN.flv -map 0:v:0 -map 0:a:0? -c copy [container flags] <base>_partNNN.<ext>
```

### Results

All cases: every final part starts with a video keyframe (verified from first video packet flags, including MP4 boxes and TS via ffprobe packet flags), passes full decode, and sums to **300 video / 863 audio frames**. Final names are exactly `test_partNNN.<ext>`.

| Case | Target | Parts | Observed output |
|---|---|---|---|
| `time-flv` | FLV, 6 s | 4 | durations 6.014 / 5.981 / 5.995 / 1.992 s; `close_reason=time,time,time,eof` |
| `time-ts` | TS, 6 s | 4 | ffprobe durations 6.022667 / 5.999667 / 5.999667 / 1.999667 s; probe/decode OK |
| `time-mkv` | MKV, 6 s | 4 | 6.037 / 6.004 / 6.018 / 2.015 s |
| `time-mp4` | MP4, 6 s | 4 | 6.037 / 6.004 / 6.018 / 2.015 s; `-movflags +faststart` |
| `size-flv` | FLV, 250,000 B | 3 | FLV bytes 288,378 / 282,200 / 146,883; durations 8.011 / 7.999 / 3.992 s; all non-final ≥ target |
| `size-mp4` | MP4, 250,000 B | 3 | final MP4 bytes 284,775 / 278,594 / 145,478; intermediate FLV bytes 288,378 / 282,200 / 146,883 |
| `time-size-flv` | FLV, time 6 s + size 300,000 B | 4 | time triggered at 6 s; size threshold not reached |
| `size-wins-flv` | FLV, time 10 s + size 250,000 B | 3 | size triggered at ~8 s before the 10 s time target |

Evidence: [`evidence/flv-split-summary.json`](evidence/flv-split-summary.json), per-case logs in `logs/flv-split/`, and source `scripts/flv_segment_probe.py` / `scripts/run_flv_split_suite.py`. Original probe summaries are in `output/flv-split/<case>/summary.json`.

Key size-nuance: the threshold is applied to the **intermediate FLV**, not the final container. For example, a 250,000-byte target yielded MP4 parts of 284,775 / 278,594 / 145,478 bytes; a TS target would have different overhead again (a size-target-to-TS case was not run). If Loom advertises a hard per-file size cap for non-FLV, the host would need post-remux validation/resplitting; otherwise the limit is “approximate FLV-byte target, keyframe-aligned”.

### Resource cost (small synthetic fixture; not a benchmark)

* FFmpeg direct remux of the 20 s file took roughly 60–75 ms locally; the segment muxer took about 60 ms. The host probe took about 60–65 ms for time-only FLV, and about 0.25–0.30 s for time target to TS/MKV/MP4, including one FFmpeg process per part (~50–70 ms each). That is a ~4–5× wall-time increase for a 20 s file, still far faster than real time. Exact timings are in the evidence JSON.
* **Disk/write amplification:** FLV intermediate parts plus final parts. For `time-ts`, all final parts sum to 821,372 B and intermediate FLV parts to 718,082 B; with both retained that is 1,539,454 B for a 715,999 B source (~2.15×). For `time-mp4`, final + intermediate ≈ 1.43 MB (~2×). The probe keeps intermediates; production can delete each intermediate after its remux, but roughly one extra full copy is still written and read for non-FLV targets. TS targets are ~15% larger than FLV; MP4/MKV slightly smaller for this snapshot.
* The probe performs no decoding/encoding (copy only), buffers only prefix/config plus current part (metadata fixed 512 B), and does synchronous per-part remux (could stall ingestion if remux is slower than real time). Production should put remux jobs behind a bounded worker queue. Memory/CPU profiling of a Rust implementation was not done.
* Pros: proven keyframe-aligned size rotation; uniform `_partNNN` naming; write target FLV directly; per-part remux enables TS/MKV/MP4 even when FFmpeg's segment muxer cannot size-split; handles early pre-keyframe audio.
* Cons/limits: new parser/segmenter code; remux subprocess overhead and temp disk; final target size approximate; legacy AVC/AAC only in this probe. See below.

### Prototype limitations (all relevant for phase 1)

* **Legacy AVC/AAC only.** It explicitly rejects Enhanced-FLV video tags. FFmpeg n7.1.1 emits Enhanced-FLV (`hvc1`/`av01`) for HEVC/AV1, and mesio 0.9.3 repairs those files, so production size segmentation for HEVC/AV1 requires Enhanced-FLV parsing (or a different intermediate).
* It assumes the first media keyframe exists, supports audio-only input not at all, and has only minimal handling of audio tags before the first keyframe.
* It was tested with a local FLV input, sequential tags, no reconnects, no timestamp discontinuities/resets, no mid-stream codec/resolution changes, and no B-frame-specific logic beyond copy/rebasing. The pipe can be HTTP/HLS in production, but that end-to-end host-pipe path was not run here (FFmpeg HTTP/HLS→FLV remux itself passed).
* It does not test crash behavior or open-ended live streams. The unfinished current part is not finalized until close. Metadata duration is derived from the last tag, not frame-accurately rounded.
* `remux` output is synchronous and intermediates are kept; no hard per-target file-size enforcement.

---

## 5. mesio 0.9.3

All cases used a loopback-only server. Unless noted, commands used `--fix --disable-log-file --no-proxy` plus `-o <case>/out` (one case used `--output-dir=<dir>`). All 23 cases ran; **22 expected-success cases all exited 0, all outputs probed and full-decoded, and frame parity was exact** (300/863 for H.264/AAC sources; audio-only 0/863; HEVC/AV1 repair 60/174). The intentionally header-less case exited 1 as expected. Evidence: [`evidence/mesio-summary.json`](evidence/mesio-summary.json); stdout/stderr and outputs under `output/mesio/<case>/`.

### HTTP-FLV recording results

| Case | Command variation | Actual result |
|---|---|---|
| protected URL + header | `--name protected_basic -H "X-Phase0-Auth: phase0-secret"` | 1 file `protected_basic.flv`, 835,718 B, 20.023 s, 300/863 frames, decode OK. Server request log shows the header. |
| protected URL, no header | — | **exit 1**, HTTP 403 from server, zero media files. Confirms `-H` is what makes the protected case work. |
| long output-dir | `--output-dir=<dir>` | `longout_000.flv`; alias behaves like `-o`. |
| `-d 5s` | `--name dur_%i -d 5s` | 4 files `dur_000.flv`…`dur_003.flv`; durations 6.023/6.000/6.000/2.000 s; 300/863 total frames. It **rotated through the whole 20 s; it did not stop after 5 s**. Mesio logs: split at 6023 ms, 6000 ms, 6000 ms. 5 s limit with ~2 s keyframes → 6 s parts. |
| bare `-d 5` | `--name dbare_%i -d 5` | Same 4 parts as `-d 5s` → no unit means seconds. |
| `-m 250KB` | `--name size_%i -m 250KB` | Parsed `max_file_size: 256000 bytes`; 3 files `size_000.flv`…`size_002.flv`, **407,877 / 401,699 / 266,382 B**, durations 8.023/8.000/4.000 s, 300/863 frames total. Mesio's own split diagnostic: `Splitting stream at size=293233 bytes, duration=8023ms` for part 1 and `281821 bytes, 8000ms` for part 2. Output files exceed the 256,000 B limit; see discussion below. |
| no `--fix` (raw), `-d 5s` | `--name raw_%i -d 5s` | One `raw_000.flv`, 716,538 B, full 20.023 s. **`-d` had no effect without `--fix`** (raw download mode). `-m` alone was not tested in raw mode. |
| default name + default log | no `--name`, no `--disable-log-file` | Output `h264_aac_20s<YYYYMMDD>_<HHMMSS>_p000.flv` (the exact generated name is in the evidence JSON), 835,718 B, 300/863. A dated log file `mesio.log.<YYYY-MM-DD>` was created in the **working directory**. All flag-disabled cases had no `mesio.log*`. |
| no `%i`, multi-part | `--name fixedname -d 5s` | 4 files: `fixedname.flv`, `fixedname-001.flv`, `fixedname-002.flv`, `fixedname-003.flv` (not `fixedname_000`). |
| template contains extension | `--name withext_%i.flv` | `withext_000.flv.flv` — mesio always appends the container extension; pass a stem, not a filename. |
| timestamp tokens + `%i` | `--name "loom_%Y%m%d_%H%M%S_part%i" -d 5s` | 4 files `loom_<YYYYMMDD>_<HHMMSS>_part000.flv`…`_part003.flv`; the date/time tokens were identical on every part (evaluated at recording start; exact names in the evidence JSON). `%i` is zero-based, 3 digits. |
| audio-only FLV input | `--name audio_%i` | `audio_000.flv`, 96,945 B, 20.038 s; ffprobe streams: audio only; 863 audio frames; decode OK. |

Why `--fix` FLV output is much larger than the source: the H.264/AAC 20 s clean file goes from 715,999 B to 835,718 B (+119,719 B) in `--fix` mode. The per-file metadata/keyframe-index area is large; audio-only went from 96,306 B to 96,945 B only. This overhead is in addition to keyframe-granularity overshoot and explains why `-m 250KB` files are ~402–408 KB. Do not treat `-m` as a hard cap, and account for per-part metadata before displaying sizes.

### Naming and output discovery (`%i`, actual files)

* URL + `--name "<stem>"` (no `%i`): a **single** part is `<stem>.flv` — this is the current Loom one-file invocation and it matched. With multiple parts mesio switches to `<stem>.flv`, `<stem>-001.flv`, …; these do not follow a unified `_partNNN` pattern.
* URL + `--name "<stem>_part%i"`: parts are `<stem>_part000.flv`, `<stem>_part001.flv`, … (zero-based, 3 digits). The extension is always appended; keep it out of the template. Date/time tokens are expanded once at recording start, not per segment.
* Local-file inputs: `--name` is **ignored**; repair outputs are `<input stem>_pNNN.flv` (`_p000`, …). With no `-o`, output goes to `./fix` relative to CWD.
* HLS inputs: the extension is chosen by stream type — `.ts` for HLS-TS, `.m4s` for HLS-fMP4 — not `.flv`. `%i` still works (`hls_000.ts`, `loom...` etc.). `--name` does not force a container.
* **Discovery evidence:** mesio's log lines contain `Opening segment path=<abs path>` / `Closed segment path=<abs path>` and a final `files_created=N` (FLV) or `files=N` (HLS). In every case the logged Opening paths and counts matched the actual files on disk. There is no manifest/JSON output observed. These human-readable logs are not an API contract; Loom should enumerate outputs from the directory using the known template (or watch its own/finalized files) and treat logs as diagnostics only. If using `--name` without `%i` for multi-part, Loom's expected path will be wrong.
* Current Loom code (read only, not changed) passes `--name=<stem>` without `%i` and restricts mesio to FLV/Auto (`crates/bililiveloom-core/src/mesio.rs`). That is correct for the tested single-file FLV case. Adding `-d`/`-m` without adding `%i` would break its path prediction for parts after the first. HLS output extensions also do not fit that module's FLV-only assumptions.
* Default log: without `--disable-log-file`, mesio wrote `mesio.log.YYYY-MM-DD` in **CWD** (not the output dir); `--disable-log-file` suppressed it in every flagged case. Keep the flag to avoid stray logs.

### Local repair

| Input | Result |
|---|---|
| clean `h264_aac_20s.flv` | `h264_aac_20s_p000.flv`, 835,718 B, 20.023 s, 300/863 frames, decode OK. |
| clean input + `--name rep_%i` | Still `h264_aac_20s_p000.flv` — `--name` ignored for local-file repair. |
| truncated 600,000 B FLV | `h264_aac_20s_truncated_p000.flv`, 718,017 B, **16.757 s**, 251 video / 722 audio frames, full decode OK. Mesio recovered the readable prefix. |
| Enhanced-FLV HEVC | `hevc_aac_4s_p000.flv`, 207,977 B, 4.040 s, video `hevc`, audio `aac`, 60/174 frames, decode OK. |
| Enhanced-FLV AV1 | `av1_aac_4s_p000.flv`, 166,058 B, 4.023 s, video `av1`, audio `aac`, 60/174 frames, decode OK. |
| no `-o` | Output in `./fix` relative to CWD: `fix\h264_aac_20s_p000.flv`. |

### HLS input (static VOD, loopback)

| Case | Result |
|---|---|
| HLS-TS auto-detect | `hls_000.ts` from `--name hls_%i`; 762,340 B, 20.0227 s; ffprobe `mpegts`; 300/863 frames; decode OK. Log: `Detected HLS stream type: TS. Saving with .ts extension.` |
| HLS-fMP4 with `--protocol hls` | `hls_000.m4s`; 708,305 B, 20.022 s; ffprobe `mov,mp4,m4a,3gp,3g2,mj2`; 300/863 frames; decode OK. Log: `Detected HLS stream type: M4S. Saving with .m4s extension.` |
| HLS-TS, `-d 5s` | 5 `.ts` files, **one per source HLS segment**, 4.0227 + 4×3.9997 s; start times 1.4, 5.423, 9.423, 13.423, 17.423 s (not reset to zero); 300/863 total frames. It did not group into ~5 s parts. |
| HLS-TS, `-d 9s` | 3 `.ts` files: 8.0227, 7.9997, 3.9997 s (2, 2, 1 source segments); 300/863 total frames. Duration caps are applied at HLS-segment boundaries. |
| HLS-fMP4, `-d 5s` | 5 `.m4s` files; ffprobe reports cumulative start/duration (0/4.04, 4.022/8.05, 8.022/12.04, 12.022/16.05, 16.022/20.06) and each output decoded with 60 video / 172–174 audio frames. Byte sizes are 1,334 B (the init segment) larger than each source fragment; every part starts with the init bytes. Evidence: [`evidence/hls-fmp4-init-prefix-check.txt`](evidence/hls-fmp4-init-prefix-check.txt). |

Implications:

* HLS **VOD** works, but mesio produces the native HLS container (`.ts` or self-contained fragmented `.m4s`), not Loom's requested output format. It also preserves source timing offsets and groups/splits at HLS segment boundaries. This is outside current FLV-only Loom assumptions; do not expose HLS in Loom's mesio engine without extending model/output naming/format expectations.
* HLS live/manifest refresh, DASH, CDN auth, disconnects and real long-running rooms were not tested. The fixtures end with `#EXT-X-ENDLIST` and `live=false` in mesio logs.
* `--protocol hls` forced fMP4 detection; HLS-TS auto-detection worked. Both protocols were not exhaustively cross-tested.

### Audio-only and help findings

* `mesio --help` has **no general `--audio-only` flag**. The audio-related switches are DASH-specific (`--dash-video-quality`, `--dash-audio-quality`, `--dash-audio-lang`, `--dash-no-audio`, `--dash-no-video`). DASH was not tested; do not claim those flags work for FLV/HLS.
* Recording an already audio-only FLV worked (above), producing a video-less FLV. That is not the same as selecting only audio from an audio+video FLV; no flag for that was found.

---

## 6. Unified capability matrix

Legend: ✅ tested and works · ⚠️ tested with an important caveat · ❌ tested and not viable/not supported · — not tested or not applicable.

| Capability | FFmpeg remux (final file) | FFmpeg segment muxer | Host FLV-pipe proof | mesio 0.9.3 |
|---|---|---|---|---|
| FLV target | ✅ H.264/AAC, HEVC/AAC, AV1/AAC | ✅ time split | ✅ all tested targets in proof | ✅ with `--fix` |
| TS target | ✅ H.264/AAC, HEVC/AAC; ❌ AV1 | ✅ time split | ✅ remuxed parts from FLV | ❌ no container override from FLV; native HLS-TS only via HLS input |
| MKV target | ✅ all tested codecs | ✅ time split | ✅ remuxed parts | — (no target override) |
| MP4 target | ✅ all tested codecs | ✅ time split | ✅ remuxed parts | — (no target override) |
| HLS VOD input | ✅ TS/fMP4 → all four targets (FFmpeg) | — | — (FFmpeg HLS→FLV pipe not run end-to-end) | ⚠️ works, but output remains native `.ts`/`.m4s` |
| Non-seekable/live pipe | ✅ FLV, TS, MKV, fMP4 flags tested on finite pipes | — | ✅ stdout pipe is the design | n/a (records itself) |
| Time rotation | — | ✅ all four; exact frame parity | ✅ 6 s target, 4 parts; exact parity | ✅ FLV `-d`; HLS `-d` at HLS segment boundaries; HLS live not tested |
| Size rotation | ❌ `-fs` alone / with segment | ❌ no size option; `-fs` ignored | ✅ keyframe-aligned, FLV-bytes threshold | ⚠️ FLV `-m` keyframe-aligned but not a hard cap |
| Combined time+size | — | ❌ | ✅ (either condition triggers) | — (not tested) |
| Naming control | — | ✅ `<base>_part%03d` pattern | ✅ `<base>_partNNN` direct | ⚠️ only URL + `--name ...%i`; local uses `<stem>_pNNN`; default differs |
| Repair local FLV | — | — | — | ✅ clean/truncated/HEVC/AV1 Enhanced-FLV |
| Headers / no-proxy / log control | — | — | — | ✅ `-H`, `--no-proxy`, `--disable-log-file` tested |
| Audio-only recording | — | — | ❌ for a keyframe splitter unless extended | ⚠️ audio-only source works; no strip-video flag |

The host proof covers TS/MKV/MP4 timing: for 20 s, 300 video / 863 audio frames were preserved in every case; H.264/AAC was the proof's input. FFmpeg can produce Enhanced-FLV for HEVC/AV1 into the same pipe, but the prototype parser does not accept it yet.

---

## 7. Recommended implementation approach

### 7.1 Split the problem into two paths

1. **No size limit set (time-only, or no segmentation):** let FFmpeg produce the target container directly. For time limits use the segment muxer with a deterministic pattern:

   ```text
   ffmpeg ... -map 0:v:0 -map 0:a:0? -c copy
     -f segment -segment_time <seconds> -reset_timestamps 1
     -segment_format <flv|mpegts|matroska|mp4>
     -segment_list <list.csv> -segment_list_type csv
     <output-dir>/<base>_part%03d.<ext>
   ```

   For live streams whose container is written directly, MP4 must be fragmented; FLV/TS/MKV need only their normal mux flags (and FLV should use `-flvflags no_duration_filesize` for pipes). Keep `-c copy`. For finalized MP4 files use `+faststart` if web download matters.

2. **A size limit is set (with or without time):** FFmpeg has no working implementation. Use the host FLV-pipe splitter model:
   * FFmpeg copies the source to streamable FLV on stdout; the host parses tags and rotates only at keyframes. A time limit rotates at the first keyframe at/after it; a size limit rotates at the first keyframe after the FLV part has reached the target. Document the one-GOP overshoot and keyframe granularity to users.
   * Write FLV parts directly when target=FLV, regenerating/patched for correct metadata (do not inherit source `onMetaData`/keyframe offsets). For TS/MKV/MP4, write the closed FLV to a hidden temp location, remux (`-c copy`) to `<base>_partNNN.<ext>`, and remove the temp. Use a bounded worker queue for remux; never let remux backpressure the recording parser. Both targets use zero-based `_partNNN` from the host.
   * **Extend the Rust parser to Enhanced-FLV** (HEVC/AV1) before advertising size splitting for those codecs, or explicitly reject size splitting for them. In this environment FFmpeg n7.1.1 (and mesio) already produce/accept Enhanced-FLV, so a legacy-AVC-only segmenter would silently exclude modern formats. Do not rely on transcoding.
   * Keep the proof's target rules: no AV1→TS. Also validate the source codec/target combination before recording starts.
   * Size semantics: advertise the limit as approximate for non-FLV because the threshold applies to the FLV intermediate. If a hard cap on final bytes is required, implement post-remux check/resplit (requires enough keyframe data/another file) or add a conservative margin; do not claim the current proof guarantees it.
   * Generalize for audio-only/HEVC/AV1 only after the parser work above; define behavior for streams with no video keyframes. Handle timestamp discontinuities/resets, mid-stream config changes, reconnects, and incomplete current parts in phase 1. The probe assumes a clean sequential FLV stream.

Why not rely on mesio's `-m` for all of this? It is useful for mesio's FLV engine, but it also overshoots and adds a per-part metadata area, it cannot remux parts to Loom's non-FLV targets, and its naming depends on URL mode and `%i`. The host splitter is needed for the FFmpeg engine and gives Loom full control of target container/naming.

### 7.2 Naming and discovery

* Use **one host-side naming rule**: `<base>_partNNN.<ext>`, zero-based, 3 digits. FFmpeg's segment pattern and the host splitter can both produce it directly (tested). Keep temp/intermediate names distinct from final names and only expose/finish a part when closed (for non-FLV: when remux succeeds).
* Discover FFmpeg segment outputs from the known pattern or `-segment_list` CSV. Track active/finalized parts in the supervisor; do not infer completeness by scanning files alone (the currently open part is not final).
* For mesio URL recording with limits, pass `--name "<base>_part%i"` (no extension). For single-file mesio output, current `--name <stem>` remains correct. Do not add `-d`/`-m` to mesio without changing its naming/path logic. For local repair, expect `<stem>_pNNN.flv` and ignore `--name`.
* mesio's segment log paths can support diagnostics, but output discovery should use actual files/template; no manifest was found. HLS mesio outputs need `.ts`/`.m4s` awareness and native-timing handling if Loom ever enables them.

### 7.3 mesio scope recommendation

* Keep the mesio engine **FLV-only (Auto/FLV/FlvOnly)** as currently coded. The tested `--name=<stem>` path works single-file. If per-file limits are later exposed through mesio, add `%i` naming and accept mesio's keyframe-granular, non-hard `-m`/`-d` semantics; document that final FLV bytes can substantially exceed the target because of keyframe quantization and metadata.
* Do not widen to HLS based on this spike without product/domain changes: mesio returned `.ts`/`.m4s` and did not let `--name` force a container. HLS live behaviour and DASH were not tested. Do not claim audio-only extraction from mixed AV via mesio; there is no such flag. `--dash-no-video` is DASH-only and untested.
* mesio's local repair is capable (clean, truncated, Enhanced-FLV), but its naming cannot be controlled by `--name`; if Loom adds a repair UI via mesio, plan for `<stem>_pNNN.flv`.

### 7.4 Concrete flag recipes (from tested commands)

| Goal | Recipe |
|---|---|
| H.264/AAC or HEVC/AV1 → finalized FLV | `-map 0:v:0 -map 0:a:0? -c copy -f flv out.flv` |
| FLV to live pipe | `... -c copy -flvflags no_duration_filesize -f flv pipe:1` |
| TS (file or pipe) | `... -c copy -f mpegts out.ts` or `pipe:1` |
| MKV (file or pipe) | `... -c copy -f matroska out.mkv`; `-live 1` optional and tested for pipe |
| MP4 finalized file | `... -c copy -movflags +faststart -f mp4 out.mp4` |
| MP4 live/non-seekable | `... -c copy -movflags +frag_keyframe+empty_moov+default_base_moof -f mp4 pipe:1` (plain pipe fails; both flags also tested) |
| FFmpeg time segments | `... -c copy -f segment -segment_time 6 -reset_timestamps 1 -segment_format <fmt> -segment_list <csv> -segment_list_type csv <base>_part%03d.<ext>` |
| mesio FLV recording | `--fix --disable-log-file --no-proxy -o <dir> --name "<base>_part%i"` + URL; `-d`, `-m`, `-H` as needed (all tested; current Loom's extra timeout flags were not exercised here) |
| mesio local repair | `--fix --disable-log-file -o <dir> <input.flv>` (expect `<stem>_pNNN.flv`) |

---

## 8. Blockers, decisions and unverified areas

**No blocker** to remuxing H.264/AAC, HEVC/AAC or AV1/AAC (except AV1→TS) or to time-only segmentation for the four tested containers.

**Before implementing size rotation in production:**

1. Add Enhanced-FLV parsing (or explicitly reject HEVC/AV1 size-split). The current proof handles only legacy AVC/AAC even though FFmpeg n7.1.1 and mesio 0.9.3 already support Enhanced-FLV.
2. Decide the size-limit contract for non-FLV targets. Intermediate FLV bytes/different container overhead means a target-byte limit is not guaranteed; hard caps need design beyond this proof.
3. Define handling for audio-only/video-less streams, keyframe-less periods, timestamp resets/discontinuities, mid-stream parameter changes and reconnects; none were exercised. A keyframe-based timer behaves differently if the source makes no video keyframes.
4. If HLS→host-pipe is in scope, test FFmpeg HLS→FLV pipe feeding the segmenter. FFmpeg HLS→FLV file output and HTTP-FLV/HLS remux passed, but the host proof fed a local FLV.
5. mesio HLS/live behaviour, DASH, real-time live-edge stalls, long-run memory/disk, crash/restart and concurrency remain untested. Loom's mesio timeout flags (`--connect-timeout`, `--flv-stall-timeout`, HLS stall/fetch options) and proxy-enabled modes were not exercised either. Keep these out of claims until tested.

**Smaller decisions for the lead:**

* Whether Enhanced-FLV output is acceptable for HEVC/AV1 in FLV target (FFmpeg/mesio tested; other players and Windows players were not).
* Whether mesio's size/time limits should be exposed at all given overshoot and naming constraints, or only the host/FFmpeg path should implement limits.
* Whether to keep `-movflags +faststart` for finalized MP4 (used here; no cross-player test) and whether `default_base_moof` is required by Loom's playback stack (outputs with and without it both probed/decoded here).
* Whether to make time-only segmentation use the host splitter for a single code path, accepting extra remux/disk cost; this spike recommends the simpler FFmpeg segment muxer for time-only because it is validated and no intermediate is needed.

---

## 9. Evidence index and reproduction

Deliverables are under `experiments/phase0-media/`:

| Path | Content |
|---|---|
| [`scripts/run_all.ps1`](scripts/run_all.ps1) | One-command reproduction (fixtures → FFmpeg matrix → host proof → mesio matrix). |
| [`scripts/generate_fixtures.ps1`](scripts/generate_fixtures.ps1) | Regenerates all fixtures (including correct fMP4 init placement). |
| [`scripts/run_ffmpeg_matrix.py`](scripts/run_ffmpeg_matrix.py) | 24 remux cases, 12 pipe cases, time segmentation for 4 containers, 7 `-fs` cases; ffprobe/decode/codec checks. |
| [`scripts/flv_segment_probe.py`](scripts/flv_segment_probe.py) | Host FLV keyframe splitter proof (legacy AVC/AAC). |
| [`scripts/run_flv_split_suite.py`](scripts/run_flv_split_suite.py) | 8 host-proof cases + ffprobe/decode/keyframe/frame-parity validation. |
| [`scripts/run_mesio_matrix.py`](scripts/run_mesio_matrix.py) | 23 mesio cases, loopback server, headers/log/files/ffprobe/decode validation. |
| [`scripts/http_fixture_server.py`](scripts/http_fixture_server.py) | Loopback static fixture server with JSONL request logging and `/protected/` header gate. |
| [`scripts/inspect_flv_tags.py`](scripts/inspect_flv_tags.py) | FLV tag header inspection used for Enhanced-FLV evidence. |
| [`evidence/ffmpeg-summary.json`](evidence/ffmpeg-summary.json) | Commands, exit codes, timings, ffprobe data, decode results, codec checks, FS results; per-case logs referenced. |
| [`evidence/flv-split-summary.json`](evidence/flv-split-summary.json) | Host proof results (all 29 final parts). |
| [`evidence/mesio-summary.json`](evidence/mesio-summary.json) | mesio case results, output discovery paths, requests/headers, logs. |
| [`evidence/flv-tag-inspection.log`](evidence/flv-tag-inspection.log) | Legacy-AVC vs Enhanced-FLV payload evidence. |
| [`evidence/hls-fmp4-init-prefix-check.txt`](evidence/hls-fmp4-init-prefix-check.txt) | HLS fMP4 parts start with the init segment. |
| [`logs/run-all.log`](logs/run-all.log) | Last full reproduction transcript. |
| [`logs/tool-versions.txt`](logs/tool-versions.txt), [`logs/mesio-help.txt`](logs/mesio-help.txt) | Exact versions and mesio help snapshot. |
| [`logs/ffmpeg-h-muxer-segment.txt`](logs/ffmpeg-h-muxer-segment.txt), `logs/ffmpeg-h-muxer-*.txt` | Muxer option evidence. |
| `output/remux`, `output/pipe`, `output/segmentation`, `output/fs`, `output/flv-split`, `output/mesio` | Generated media files, organized by case. |
| `logs/ffmpeg/...`, `logs/flv-split/...` | Per-case stderr/probe harness logs. |

Re-run individual pieces:

```powershell
# from experiments/phase0-media
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\scripts\generate_fixtures.ps1
& <python> .\scripts\run_ffmpeg_matrix.py
& <python> .\scripts\run_flv_split_suite.py
& <python> .\scripts\run_mesio_matrix.py
```

Only files under `experiments/phase0-media/` were added/created by this spike. The production source, native projects, root scripts and reference tree were left untouched.
