#!/usr/bin/env python3
"""Phase-1 experiment: verify the FFmpeg/mesio command and path layer.

This script is evidence, not production code. It launches the bundled FFmpeg,
ffprobe and mesio with the same argv shapes as the Rust builders:

  crates/bililiveloom-core/src/ffmpeg_recorder.rs
      build_record_args_for_output / build_record_args_for_request
  crates/bililiveloom-core/src/mesio.rs
      record_args / record_args_with_options

The fixture (native/fixtures/sample20s.flv) is served over a loopback-only HTTP
server so the "live URL" argv used in production is exercised, including the
User-Agent/Referer header options. Every media output is checked with ffprobe
(frame counts, format) and a full null decode; time-segmented outputs are also
checked for frame parity against the source (300 video / 863 audio frames).

Generated media and logs go to the ignored output/ and logs/ directories. A
compact UTF-8 summary is written to evidence/summary.json. No third-party Python
modules are required.

Run from anywhere:
    python experiments/phase1-format-args/scripts/verify_phase1.py
"""

from __future__ import annotations

import functools
import http.server
import json
import os
import re
import shutil
import subprocess
import sys
import threading
import time
from datetime import datetime, timezone
from pathlib import Path

HERE = Path(__file__).resolve().parent
EXPERIMENT_DIR = HERE.parent  # experiments/phase1-format-args
REPO = EXPERIMENT_DIR.parents[1]  # BiliLiveLoom-format-segment worktree
WORKSPACE = REPO.parent  # default-workspace
FIXTURES = REPO / "native" / "fixtures"
FFMPEG = WORKSPACE / ".dev-toolchains" / "ffmpeg-bundled" / "ffmpeg.exe"
FFPROBE = WORKSPACE / ".dev-toolchains" / "ffmpeg-bundled" / "ffprobe.exe"
MESIO = WORKSPACE / ".dev-toolchains" / "mesio" / "mesio.exe"
OUTPUT = EXPERIMENT_DIR / "output"
LOGS = EXPERIMENT_DIR / "logs"
EVIDENCE = EXPERIMENT_DIR / "evidence"

UA = (
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 "
    "(KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36"
)
HEADERS = "Referer: https://live.bilibili.com/\r\nOrigin: https://live.bilibili.com\r\n"
# Keep in sync with ffmpeg_recorder::MP4_LIVE_MOVFLAGS.
MP4_LIVE_MOVFLAGS = "+frag_keyframe+empty_moov+default_base_moof"
EXPECTED_VIDEO = 300
EXPECTED_AUDIO = 863

CURRENT_URL = ""
CURRENT_PORT = 0
STAMP = datetime.now(timezone.utc).isoformat(timespec="seconds")


# --------------------------------------------------------------------------- #
# Infrastructure
# --------------------------------------------------------------------------- #

class QuietHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, fmt: str, *args: object) -> None:
        pass


def start_server() -> tuple[http.server.ThreadingHTTPServer, str, int]:
    handler = functools.partial(QuietHandler, directory=str(FIXTURES))
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    port = server.server_address[1]
    return server, f"http://127.0.0.1:{port}/sample20s.flv", port


def extended_path(path: Path) -> str:
    """Absolute path usable by Python/ffprobe/ffmpeg beyond MAX_PATH on Windows."""
    resolved = str(path.resolve())
    if sys.platform == "win32" and not resolved.startswith("\\\\?\\"):
        return "\\\\?\\" + resolved
    return resolved


def list_dir_files(directory: Path) -> list[str]:
    target = extended_path(directory)
    try:
        with os.scandir(target) as entries:
            return sorted(entry.name for entry in entries if entry.is_file())
    except OSError:
        return []


def normalize_text(text: str) -> str:
    text = text.replace(str(WORKSPACE), "<workspace>")
    text = text.replace(CURRENT_URL, "http://127.0.0.1:<port>/sample20s.flv")
    return text


def normalize_argv(argv: list[str]) -> list[str]:
    return [normalize_text(part) for part in argv]


def run_tool(argv: list[str], log_stem: str, timeout: int = 180) -> tuple[subprocess.CompletedProcess, float]:
    started = time.time()
    result = subprocess.run(
        argv,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=timeout,
    )
    elapsed = round(time.time() - started, 3)
    LOGS.mkdir(parents=True, exist_ok=True)
    log = [
        f"argv: {json.dumps(normalize_argv(argv), ensure_ascii=False)}",
        f"exit: {result.returncode}",
        f"elapsed: {elapsed}s",
        "--- stdout ---",
        result.stdout,
        "--- stderr ---",
        result.stderr,
    ]
    (LOGS / f"{log_stem}.log").write_text("\n".join(log), encoding="utf-8")
    return result, elapsed


def run_version(argv: list[str]) -> str:
    try:
        result = subprocess.run(argv, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=30)
        text = (result.stdout or result.stderr).strip().splitlines()
        return text[0] if text else ""
    except Exception as exc:  # pragma: no cover - environment problem
        return f"unavailable: {exc}"


def ffprobe_media(path: Path) -> dict:
    target = extended_path(path)
    result = subprocess.run(
        [
            str(FFPROBE), "-v", "error", "-count_frames", "-show_entries",
            "format=format_name,duration,size:stream=codec_type,codec_name,nb_read_frames",
            "-of", "json", target,
        ],
        capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=120,
    )
    try:
        data = json.loads(result.stdout)
    except json.JSONDecodeError:
        return {"probe_error": result.stderr.strip()[:300]}
    streams = data.get("streams", [])
    fmt = data.get("format", {})
    video = [(s.get("codec_name"), int(s.get("nb_read_frames", 0) or 0)) for s in streams if s.get("codec_type") == "video"]
    audio = [(s.get("codec_name"), int(s.get("nb_read_frames", 0) or 0)) for s in streams if s.get("codec_type") == "audio"]
    return {
        "format": fmt.get("format_name"),
        "duration": round(float(fmt.get("duration", 0) or 0), 3),
        "size": int(fmt.get("size", 0) or 0),
        "video": video,
        "audio": audio,
        "vframes": sum(count for _, count in video),
        "aframes": sum(count for _, count in audio),
    }


def full_decode(path: Path) -> tuple[int, str]:
    target = extended_path(path)
    result = subprocess.run(
        [str(FFMPEG), "-v", "error", "-xerror", "-i", target, "-map", "0", "-f", "null", "NUL"],
        capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=120,
    )
    return result.returncode, result.stderr.strip()[:300]


def collect_parts(directory: Path, names: list[str], skip: set[str] | None = None) -> list[dict]:
    skip = skip or set()
    parts = []
    for name in names:
        if name in skip:
            continue
        path = directory / name
        info = ffprobe_media(path)
        decode_exit, decode_err = full_decode(path)
        part = {
            "name": name,
            **info,
            "decode_exit": decode_exit,
            "decode_err": decode_err,
        }
        if name.endswith(".mp4"):
            # Fragmented MP4 writes moov up front and moof+mdat per keyframe
            # fragment. Record that layout as evidence for live-safe output.
            data = (directory / name).read_bytes()
            part["mp4_boxes"] = {
                "moof_count": data.count(b"moof"),
                "moov_offset": data.find(b"moov"),
                "mdat_offset": data.find(b"mdat"),
            }
        parts.append(part)
    return parts


# --------------------------------------------------------------------------- #
# FFmpeg argv (mirrors ffmpeg_recorder.rs)
# --------------------------------------------------------------------------- #

FFMPEG_SEGMENT_FORMATS = {"flv": "flv", "ts": "mpegts", "mkv": "matroska", "mp4": "mp4"}
FFPROBE_FORMAT_NEEDLES = {"flv": "flv", "ts": "mpegts", "mkv": "matroska", "mp4": "mp4"}


def ffmpeg_prefix(url: str, only_audio: bool) -> list[str]:
    args = [
        "-hide_banner", "-loglevel", "info", "-nostats",
        "-user_agent", UA,
        "-headers", HEADERS,
        "-i", url,
    ]
    if only_audio:
        args += ["-map", "0:a?"]
    else:
        args += ["-map", "0:v?", "-map", "0:a?"]
    args += ["-c", "copy"]
    return args


def ffmpeg_direct_args(url: str, only_audio: bool, container: str, output: Path) -> list[str]:
    args = ffmpeg_prefix(url, only_audio)
    if container == "mp4":
        args += ["-movflags", MP4_LIVE_MOVFLAGS, "-f", "mp4"]
    else:
        args += ["-f", FFMPEG_SEGMENT_FORMATS[container]]
    return args + ["-n", str(output)]


def ffmpeg_segment_args(url: str, only_audio: bool, container: str, pattern: Path, seconds: int) -> list[str]:
    args = ffmpeg_prefix(url, only_audio)
    args += [
        "-f", "segment",
        "-segment_time", str(seconds),
        "-reset_timestamps", "1",
        "-segment_format", FFMPEG_SEGMENT_FORMATS[container],
    ]
    if container == "mp4":
        args += ["-segment_format_options", "movflags=" + MP4_LIVE_MOVFLAGS]
    return args + ["-n", str(pattern)]


def run_ffmpeg_case(
    label: str,
    argv: list[str],
    case_dir: Path,
    expected_names: list[str],
    container: str,
    expect_video: int,
    expect_audio: int,
    note: str | None = None,
) -> dict:
    result, elapsed = run_tool([str(FFMPEG), *argv], f"ffmpeg-{label}")
    names = list_dir_files(case_dir)
    parts = collect_parts(case_dir, names)
    total_video = sum(part.get("vframes", 0) for part in parts)
    total_audio = sum(part.get("aframes", 0) for part in parts)
    problems: list[str] = []
    if result.returncode != 0:
        problems.append(f"ffmpeg exit {result.returncode}")
    if names != sorted(expected_names):
        problems.append(f"files {names} != expected {sorted(expected_names)}")
    needle = FFPROBE_FORMAT_NEEDLES[container]
    for part in parts:
        if part.get("decode_exit") != 0:
            problems.append(f"{part['name']}: decode exit {part.get('decode_exit')} {part.get('decode_err')}")
        if needle not in (part.get("format") or ""):
            problems.append(f"{part['name']}: container {part.get('format')!r} lacks {needle!r}")
        if container == "mp4":
            boxes = part.get("mp4_boxes") or {}
            if boxes.get("moof_count", 0) < 1:
                problems.append(f"{part['name']}: no moof boxes (MP4 target is expected to be fragmented)")
            if not (0 <= boxes.get("moov_offset", -1) < boxes.get("mdat_offset", -1)):
                problems.append(f"{part['name']}: moov is not written before mdat: {boxes}")
    if total_video != expect_video:
        problems.append(f"video frames {total_video} != {expect_video}")
    if total_audio != expect_audio:
        problems.append(f"audio frames {total_audio} != {expect_audio}")
    entry = {
        "label": label,
        "note": note,
        "argv": normalize_argv([str(FFMPEG), *argv]),
        "exit": result.returncode,
        "elapsed_secs": elapsed,
        "files": names,
        "parts": parts,
        "total_video_frames": total_video,
        "total_audio_frames": total_audio,
        "all_decoded": bool(parts) and all(part.get("decode_exit") == 0 for part in parts),
        "ok": not problems,
        "problems": problems,
    }
    print(f"[ffmpeg] {label}: exit={result.returncode} files={len(names)} v={total_video} a={total_audio} ok={entry['ok']}")
    if problems:
        print("         " + "; ".join(problems))
    return entry


# --------------------------------------------------------------------------- #
# mesio argv (mirrors mesio.rs)
# --------------------------------------------------------------------------- #

def mesio_args(url: str, output_dir: Path, name: str, segment_seconds: int | None) -> list[str]:
    args = [
        "--fix", "--disable-log-file",
        "--flv-stall-timeout", "8s",
        "--hls-max-stall", "8s",
        "--connect-timeout", "8",
        "--hls-playlist-fetch-timeout", "8",
        "--no-proxy",
        "-H", f"User-Agent: {UA}",
        "-H", "Referer: https://live.bilibili.com/",
        f"--output-dir={output_dir}",
        f"--name={name}",
    ]
    if segment_seconds is not None:
        args += ["-d", f"{segment_seconds}s"]
    return args + [url]


def basename_any(path_text: str) -> str:
    return re.split(r"[\\/]", path_text.rstrip())[-1]


def segment_paths_from_logs(stdout: str) -> list[str]:
    names = []
    for match in re.finditer(
        r"(?:Opening|Closed) segment path=(.+?)(?: (?:tags|index|input)=|\r?$)",
        stdout,
        flags=re.MULTILINE,
    ):
        name = basename_any(match.group(1).strip())
        if name not in names:
            names.append(name)
    return names


def run_mesio_case(
    label: str,
    name_template: str,
    segment_seconds: int | None,
    expected_names: list[str],
    precreate: dict[str, bytes] | None = None,
    expect_video: int = EXPECTED_VIDEO,
    expect_audio: int = EXPECTED_AUDIO,
    note: str | None = None,
) -> dict:
    case_dir = OUTPUT / "mesio" / label
    if case_dir.exists():
        shutil.rmtree(extended_path(case_dir))
    case_dir.mkdir(parents=True)
    precreate = precreate or {}
    for file_name, content in precreate.items():
        (case_dir / file_name).write_bytes(content)
    argv = [str(MESIO), *mesio_args(CURRENT_URL, case_dir, name_template, segment_seconds)]
    result, elapsed = run_tool(argv, f"mesio-{label}", timeout=120)
    names = list_dir_files(case_dir)
    unchanged = {
        name for name, content in precreate.items()
        if (case_dir / name).exists() and (case_dir / name).read_bytes() == content
    }
    media_names = [name for name in names if name not in unchanged]
    parts = collect_parts(case_dir, media_names)
    total_video = sum(part.get("vframes", 0) for part in parts)
    total_audio = sum(part.get("aframes", 0) for part in parts)
    logged = segment_paths_from_logs(result.stdout)
    problems: list[str] = []
    if result.returncode != 0:
        problems.append(f"mesio exit {result.returncode}")
    if names != sorted(expected_names):
        problems.append(f"files {names} != expected {sorted(expected_names)}")
    if logged and sorted(logged) != sorted(media_names):
        problems.append(f"logged segment paths {logged} != media files {media_names}")
    for part in parts:
        if part.get("decode_exit") != 0:
            problems.append(f"{part['name']}: decode exit {part.get('decode_exit')} {part.get('decode_err')}")
        if "flv" not in (part.get("format") or ""):
            problems.append(f"{part['name']}: container {part.get('format')!r} is not FLV")
    if total_video != expect_video:
        problems.append(f"video frames {total_video} != {expect_video}")
    if total_audio != expect_audio:
        problems.append(f"audio frames {total_audio} != {expect_audio}")
    entry = {
        "label": label,
        "note": note,
        "argv": normalize_argv(argv),
        "exit": result.returncode,
        "elapsed_secs": elapsed,
        "files": names,
        "logged_segment_paths": logged,
        "precreated_unchanged": sorted(unchanged),
        "parts": parts,
        "total_video_frames": total_video,
        "total_audio_frames": total_audio,
        "all_decoded": bool(parts) and all(part.get("decode_exit") == 0 for part in parts),
        "ok": not problems,
        "problems": problems,
    }
    if result.returncode != 0:
        entry["stderr_tail"] = normalize_text(result.stderr[-800:])
    print(f"[mesio ] {label}: exit={result.returncode} files={len(names)} v={total_video} a={total_audio} ok={entry['ok']}")
    if problems:
        print("         " + "; ".join(problems))
    return entry


# --------------------------------------------------------------------------- #
# Cases
# --------------------------------------------------------------------------- #

def run_ffmpeg_cases() -> list[dict]:
    entries: list[dict] = []
    root = OUTPUT / "ffmpeg"
    if root.exists():
        shutil.rmtree(root)
    root.mkdir(parents=True)

    # 1. Direct (non-segmented) explicit containers.
    for container in ("flv", "ts", "mkv", "mp4"):
        label = f"direct-{container}"
        case_dir = root / label
        case_dir.mkdir(parents=True)
        output = case_dir / f"2026 标题.{container}"
        argv = ffmpeg_direct_args(CURRENT_URL, False, container, output)
        note = "MP4 uses -movflags +frag_keyframe+empty_moov+default_base_moof with direct file output." if container == "mp4" else None
        entries.append(run_ffmpeg_case(label, argv, case_dir, [output.name], container, EXPECTED_VIDEO, EXPECTED_AUDIO, note))

    # 2. Time segmentation (6 s target on the 20 s fixture -> four parts).
    for container in ("flv", "ts", "mkv", "mp4"):
        label = f"time-{container}"
        case_dir = root / label
        case_dir.mkdir(parents=True)
        pattern = case_dir / ("2026 标题_part%03d." + container)
        argv = ffmpeg_segment_args(CURRENT_URL, False, container, pattern, 6)
        expected = [f"2026 标题_part{index:03}.{container}" for index in range(4)]
        note = "segment parts carry -segment_format_options movflags=... (fragmented, live-safe)." if container == "mp4" else None
        entries.append(run_ffmpeg_case(label, argv, case_dir, expected, container, EXPECTED_VIDEO, EXPECTED_AUDIO, note))

    # 3. Auto + only_audio + time segmentation (source FLV -> FLV parts).
    label = "time-audio-auto-flv"
    case_dir = root / label
    case_dir.mkdir(parents=True)
    pattern = case_dir / "audio_part%03d.flv"
    argv = ffmpeg_segment_args(CURRENT_URL, True, "flv", pattern, 6)
    expected = [f"audio_part{index:03}.flv" for index in range(4)]
    entries.append(run_ffmpeg_case(
        label, argv, case_dir, expected, "flv", 0, EXPECTED_AUDIO,
        "Only -map 0:a? is passed; the container follows the FLV source (Auto + only_audio).",
    ))

    # 4. Negative control: -n does not protect existing segment parts.
    label = "time-flv-existing-part"
    case_dir = root / label
    case_dir.mkdir(parents=True)
    existing = case_dir / "existing_part000.flv"
    existing.write_bytes(b"sentinel")
    pattern = case_dir / "existing_part%03d.flv"
    argv = ffmpeg_segment_args(CURRENT_URL, False, "flv", pattern, 6)
    expected = [f"existing_part{index:03}.flv" for index in range(4)]
    entry = run_ffmpeg_case(
        label, argv, case_dir, expected, "flv", EXPECTED_VIDEO, EXPECTED_AUDIO,
        "Negative control: a pre-existing part000 is overwritten even though -n is passed; callers must reserve a fresh base.",
    )
    entry["sentinel_overwritten"] = existing.read_bytes() != b"sentinel"
    if not entry["sentinel_overwritten"]:
        entry["ok"] = False
        entry["problems"].append("sentinel was not overwritten; the -n caveat no longer holds for this FFmpeg build")
    entries.append(entry)
    return entries


def run_mesio_cases() -> list[dict]:
    entries: list[dict] = []
    root = OUTPUT / "mesio"
    if root.exists():
        shutil.rmtree(extended_path(root))
    root.mkdir(parents=True)

    # Off mode: legacy single-file naming.
    entries.append(run_mesio_case(
        "off", "2026 标题", None, ["2026 标题.flv"],
        note="Off mode: --name=<sanitized single-file stem>, no -d, one <stem>.flv.",
    ))

    # Off mode with the stable long stem unique_final_output_path() selects:
    # mesio's own sanitize pass must leave it unchanged (no '...' is added).
    long_stable_stem = "标" * 65  # 195 UTF-8 bytes; longer than this gets capped.
    entries.append(run_mesio_case(
        "off-long-stable", long_stable_stem, None, [long_stable_stem + ".flv"],
        note="Off mode with the stem unique_final_output_path() returns for a 300-byte CJK title: mesio writes exactly <stem>.flv.",
    ))

    # Time mode exactly as the builder emits it for 1 minute (fixture is shorter).
    entries.append(run_mesio_case(
        "time60-builder", "2026 标题_part%i", 60, ["2026 标题_part000.flv"],
        note="Time mode argv: --name=<base>_part%i -d 60s (1 minute); a stream shorter than the threshold yields one _part000.flv.",
    ))

    # Time mode rotation: 6 s crosses the fixture's keyframes so rotation is observable.
    entries.append(run_mesio_case(
        "time6-rotation", "title_part%i", 6,
        [f"title_part{index:03}.flv" for index in range(4)],
        note="Experiment-only 6 s threshold (settings minimum is 1 minute) so the 20 s fixture rotates: zero-based _part000.._part003.",
    ))

    # Negative control: no %i gives mesio's non-uniform legacy multi-file names.
    entries.append(run_mesio_case(
        "time6-no-percent-i", "title", 6,
        ["title.flv", "title-001.flv", "title-002.flv", "title-003.flv"],
        note="Negative control: -d without %i emits title.flv, title-001.flv, ...; the host cannot use one _partNNN prediction.",
    ))

    # A pre-existing part makes mesio rename the emitted part with -dupNNNN.
    entries.append(run_mesio_case(
        "collision-part000", "title_part%i", 6,
        ["title_part000.flv", "title_part000-dup0001.flv", "title_part001.flv", "title_part002.flv", "title_part003.flv"],
        precreate={"title_part000.flv": b"sentinel"},
        note="Negative control: pre-existing title_part000.flv stays untouched and mesio writes the first part as title_part000-dup0001.flv; unique_segment_output_path() avoids this.",
    ))

    # The same collision, but using the base unique_segment_output_path() picks.
    entries.append(run_mesio_case(
        "collision-avoided", "title (2)_part%i", 6,
        ["title_part000.flv", "title (2)_part000.flv", "title (2)_part001.flv", "title (2)_part002.flv", "title (2)_part003.flv"],
        precreate={"title_part000.flv": b"sentinel"},
        note="With title_part000.flv present, unique_segment_output_path(title.flv) returns title (2).flv; mesio then emits title (2)_part000..003.flv with no -dup names.",
    ))

    # Negative control: a base at the old 200-byte stem limit loses the suffix.
    raw_base = "a" * 193
    truncated_stem = (raw_base + "_part000")[:197] + "..."
    entries.append(run_mesio_case(
        "long-base-raw-193", raw_base + "_part%i", 6,
        [
            truncated_stem + ".flv",
            truncated_stem + "-dup0001.flv",
            truncated_stem + "-dup0002.flv",
            truncated_stem + "-dup0003.flv",
        ],
        note="Negative control: 193-byte base + _part000 exceeds mesio's 200-byte stem cap; the suffix is truncated to '...' and later parts collide (-dup0001..0003).",
    ))

    # Reserved base: 185 bytes + _part + 3 digits = 193 <= 200, so the suffix survives.
    reserved_base = "a" * 182 + "..."
    entries.append(run_mesio_case(
        "long-base-reserved-185", reserved_base + "_part%i", 6,
        [f"{reserved_base}_part{index:03}.flv" for index in range(4)],
        note="Reserved base (185 bytes, as mesio_segment_stem returns for long titles) keeps the _partNNN suffix and yields predictable names.",
    ))
    return entries


# --------------------------------------------------------------------------- #
# Main
# --------------------------------------------------------------------------- #

def write_summary(summary: dict) -> None:
    EVIDENCE.mkdir(parents=True, exist_ok=True)
    path = EVIDENCE / "summary.json"
    path.write_text(json.dumps(summary, ensure_ascii=False, indent=1) + "\n", encoding="utf-8")
    print(f"\nsummary: {path}")


def main() -> int:
    global CURRENT_URL, CURRENT_PORT
    for tool in (FFMPEG, FFPROBE, MESIO, FIXTURES / "sample20s.flv"):
        if not tool.exists():
            print(f"missing required tool/fixture: {tool}", file=sys.stderr)
            return 2
    OUTPUT.mkdir(parents=True, exist_ok=True)
    LOGS.mkdir(parents=True, exist_ok=True)

    server, CURRENT_URL, CURRENT_PORT = start_server()
    try:
        print(f"loopback fixture server: {CURRENT_URL}")
        ffmpeg_entries = run_ffmpeg_cases()
        mesio_entries = run_mesio_cases()
    finally:
        server.shutdown()
        server.server_close()

    all_entries = ffmpeg_entries + mesio_entries
    summary = {
        "generated_at": STAMP,
        "scope": "Phase-1 command/path layer verification; generated with scripts/verify_phase1.py",
        "environment": {
            "ffmpeg": run_version([str(FFMPEG), "-version"]),
            "ffprobe": run_version([str(FFPROBE), "-version"]),
            "mesio": run_version([str(MESIO), "--version"]),
            "python": sys.version.split()[0],
            "platform": sys.platform,
            "fixture": "native/fixtures/sample20s.flv",
            "fixture_bytes": (FIXTURES / "sample20s.flv").stat().st_size,
            "fixture_expected_frames": {"video": EXPECTED_VIDEO, "audio": EXPECTED_AUDIO},
        },
        "builder_mirror": {
            "mp4_live_movflags": MP4_LIVE_MOVFLAGS,
            "ffmpeg_direct": "prefix -c copy; flv: -f flv; ts: -f mpegts; mkv: -f matroska; mp4: -movflags <movflags> -f mp4; -n <output>",
            "ffmpeg_segment": "prefix -c copy; -f segment -segment_time <seconds> -reset_timestamps 1 -segment_format <flv|mpegts|matroska|mp4> [mp4: -segment_format_options movflags=<movflags>] -n <base>_part%03d.<ext>",
            "mesio_off": "--fix --disable-log-file --flv-stall-timeout 8s --hls-max-stall 8s --connect-timeout 8 --hls-playlist-fetch-timeout 8 --no-proxy -H ... --output-dir=<dir> --name=<stem> <url>",
            "mesio_time": "same, with --name=<base>_part%i -d <minutes*60>s before the URL",
            "note": "The script hard-codes the same argv shapes as the Rust builders; the Rust unit tests assert the builder output itself.",
        },
        "ffmpeg": ffmpeg_entries,
        "mesio": mesio_entries,
        "all_ok": all(entry["ok"] for entry in all_entries),
        "failed_cases": [entry["label"] for entry in all_entries if not entry["ok"]],
    }
    write_summary(summary)
    print(f"ALL_OK={summary['all_ok']}")
    return 0 if summary["all_ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
