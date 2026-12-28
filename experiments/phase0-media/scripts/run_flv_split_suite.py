#!/usr/bin/env python3
"""Run the host-side FLV splitter proof across targets and limits, then verify.

This is a test harness around flv_segment_probe.py. It validates every final
part with ffprobe plus a full FFmpeg decode and compares frame counts with the
source fixture. Results go to ../evidence/flv-split-summary.json.
"""

from __future__ import annotations

import json
import shutil
import subprocess
import sys
import time
from pathlib import Path

from run_ffmpeg_matrix import frame_count, full_decode, probe, run_capture


CASES = [
    {"id": "time-flv", "target": "flv", "time": 6, "size": 0, "expected": "time"},
    {"id": "time-ts", "target": "ts", "time": 6, "size": 0, "expected": "time"},
    {"id": "time-mkv", "target": "mkv", "time": 6, "size": 0, "expected": "time"},
    {"id": "time-mp4", "target": "mp4", "time": 6, "size": 0, "expected": "time"},
    {"id": "size-flv", "target": "flv", "time": 0, "size": 250000, "expected": "size"},
    {"id": "size-mp4", "target": "mp4", "time": 0, "size": 250000, "expected": "size"},
    {
        "id": "time-size-flv",
        "target": "flv",
        "time": 6,
        "size": 300000,
        "expected": "time",
    },
    {
        "id": "size-wins-flv",
        "target": "flv",
        "time": 10,
        "size": 250000,
        "expected": "size",
    },
]


def first_video_packet_key(ffprobe: str, path: Path):
    command = [
        ffprobe,
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-read_intervals",
        "%+#1",
        "-show_entries",
        "packet=pts_time,flags",
        "-of",
        "json",
        str(path),
    ]
    returncode, _, output, stderr = run_capture(command, timeout=60)
    if returncode != 0:
        return None, stderr.strip()
    try:
        packets = json.loads(output or "{}").get("packets", [])
    except json.JSONDecodeError as exc:
        return None, str(exc)
    if not packets:
        return None, "no video packets"
    flags = packets[0].get("flags", "")
    return {"key": "K" in flags, "flags": flags, "pts_time": packets[0].get("pts_time")}, ""


def main() -> int:
    here = Path(__file__).resolve().parent
    root = here.parent
    workspace = root.parents[2]
    ffmpeg = str(workspace / ".dev-toolchains" / "ffmpeg-bundled" / "ffmpeg.exe")
    ffprobe = str(workspace / ".dev-toolchains" / "ffmpeg-bundled" / "ffprobe.exe")
    fixture = root / "fixtures" / "h264_aac_20s.flv"
    probe_script = here / "flv_segment_probe.py"
    output_root = root / "output" / "flv-split"
    logs = root / "logs" / "flv-split"
    evidence = root / "evidence"
    logs.mkdir(parents=True, exist_ok=True)
    evidence.mkdir(exist_ok=True)
    output_root.mkdir(parents=True, exist_ok=True)

    source_video = frame_count(ffprobe, fixture, "v:0")
    source_audio = frame_count(ffprobe, fixture, "a:0")
    summary = {
        "fixture": str(fixture),
        "source_video_frames": source_video,
        "source_audio_frames": source_audio,
        "cases": [],
        "validation_failures": [],
    }
    failures = summary["validation_failures"]
    started = time.perf_counter()
    for case in CASES:
        directory = output_root / case["id"]
        if directory.exists():
            shutil.rmtree(directory)
        directory.mkdir(parents=True)
        command = [
            sys.executable,
            str(probe_script),
            "--ffmpeg",
            ffmpeg,
            "--input",
            str(fixture),
            "--output-dir",
            str(directory),
            "--base",
            "test",
            "--target",
            case["target"],
            "--time",
            str(case["time"]),
            "--size",
            str(case["size"]),
        ]
        log_path = logs / f"{case['id']}.log"
        completed = subprocess.run(command, capture_output=True, text=True)
        log_path.write_text(
            "COMMAND: " + " ".join(command) + "\n\nSTDOUT:\n" + completed.stdout
            + "\nSTDERR:\n" + completed.stderr,
            encoding="utf-8",
        )
        entry = {
            "id": case["id"],
            "target": case["target"],
            "time_target_seconds": case["time"],
            "size_target_bytes": case["size"],
            "expected_trigger": case["expected"],
            "command": command,
            "exit": completed.returncode,
            "log": str(log_path),
            "parts": [],
        }
        if completed.returncode != 0 or not (directory / "summary.json").exists():
            failures.append(
                {"case": case["id"], "reason": "probe failed", "stderr": completed.stderr[-1000:]}
            )
            summary["cases"].append(entry)
            continue
        probe_summary = json.loads(
            (directory / "summary.json").read_text(encoding="utf-8")
        )
        entry["probe_elapsed_seconds"] = probe_summary["elapsed_seconds"]
        entry["probe_part_count"] = probe_summary["part_count"]
        entry["probe_keyframes"] = probe_summary.get("total_keyframes")
        entry["keyframe_counts"] = entry["probe_keyframes"]
        final_paths = []
        for info in probe_summary["parts"]:
            final = Path(info.get("remuxed_file", info["file"]))
            final_paths.append(final)
            validation = probe(ffprobe, final)
            validation.update(full_decode(ffmpeg, final))
            validation["video_frames"] = frame_count(ffprobe, final, "v:0")
            validation["audio_frames"] = frame_count(ffprobe, final, "a:0")
            first_packet, first_error = first_video_packet_key(ffprobe, final)
            entry["parts"].append(
                {
                    "index": info["index"],
                    "file": str(final),
                    "bytes": final.stat().st_size if final.exists() else 0,
                    "intermediate_flv": info["file"],
                    "intermediate_bytes": info["bytes"],
                    "close_reason": info["close_reason"],
                    "duration_from_last_tag_seconds": info[
                        "duration_from_last_tag_seconds"
                    ],
                    "first_video_packet": first_packet,
                    "first_video_packet_error": first_error,
                    "probe_ok": validation["probe_ok"],
                    "decode_ok": validation["decode_ok"],
                    "format_duration": validation.get("format_duration"),
                    "format_start_time": validation.get("format_start_time"),
                    "probe_stderr": validation.get("probe_stderr"),
                    "decode_stderr": validation.get("decode_stderr"),
                    "video_frames": validation["video_frames"],
                    "audio_frames": validation["audio_frames"],
                }
            )
        entry["part_count"] = len(final_paths)
        entry["sum_video_frames"] = sum(
            part["video_frames"] or 0 for part in entry["parts"]
        )
        entry["sum_audio_frames"] = sum(
            part["audio_frames"] or 0 for part in entry["parts"]
        )
        entry["all_decode_ok"] = all(part["decode_ok"] for part in entry["parts"])
        entry["all_probe_ok"] = all(part["probe_ok"] for part in entry["parts"])
        entry["all_parts_start_on_keyframe"] = all(
            (part["first_video_packet"] or {}).get("key") for part in entry["parts"]
        )
        entry["part_names"] = [Path(p["file"]).name for p in entry["parts"]]
        if entry["probe_part_count"] != entry["part_count"]:
            failures.append({"case": case["id"], "reason": "part count mismatch"})
        for part in entry["parts"]:
            if not part["probe_ok"] or not part["decode_ok"]:
                failures.append(
                    {"case": case["id"], "reason": "probe/decode failed", "file": part["file"]}
                )
            if not (part["first_video_packet"] or {}).get("key"):
                failures.append(
                    {"case": case["id"], "reason": "part does not start on keyframe", "file": part["file"]}
                )
        if entry["sum_video_frames"] != source_video or entry["sum_audio_frames"] != source_audio:
            failures.append(
                {
                    "case": case["id"],
                    "reason": "frame count mismatch",
                    "video": [entry["sum_video_frames"], source_video],
                    "audio": [entry["sum_audio_frames"], source_audio],
                }
            )
        non_final = [p for p in entry["parts"] if p["index"] < entry["part_count"] - 1]
        if case["expected"] == "size":
            if any(p["bytes"] < case["size"] for p in non_final):
                failures.append(
                    {"case": case["id"], "reason": "non-final part below size threshold"}
                )
            if any(p["close_reason"] != "size" for p in non_final):
                failures.append(
                    {"case": case["id"], "reason": "expected size trigger on non-final parts"}
                )
        if case["expected"] == "time":
            if any("time" not in p["close_reason"] for p in non_final):
                failures.append(
                    {"case": case["id"], "reason": "expected time trigger on non-final parts"}
                )
        summary["cases"].append(entry)
        print(
            f"{case['id']}: exit={entry['exit']} parts={entry['part_count']} "
            f"names={entry['part_names']} video={entry['sum_video_frames']}/{source_video} "
            f"audio={entry['sum_audio_frames']}/{source_audio} "
            f"key_starts={entry['all_parts_start_on_keyframe']} decode_ok={entry['all_decode_ok']}"
        )
    summary["elapsed_seconds"] = round(time.perf_counter() - started, 3)
    summary_path = evidence / "flv-split-summary.json"
    summary_path.write_text(
        json.dumps(summary, indent=2, ensure_ascii=False), encoding="utf-8"
    )
    print(f"Summary: {summary_path}")
    print(f"Failures: {len(failures)}")
    return 0 if not failures else 1


if __name__ == "__main__":
    sys.exit(main())
