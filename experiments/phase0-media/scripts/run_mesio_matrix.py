#!/usr/bin/env python3
"""Run mesio 0.9.3 against local FLV/HLS fixtures and record real behaviour.

Every case runs in its own work/output directory against a loopback fixture
server. The script records argv, exit code, stdout/stderr logs, request
headers, actual files, ffprobe/full-decode results and segment-open paths
from mesio's log. Summary: ../evidence/mesio-summary.json.
"""

from __future__ import annotations

import argparse
import json
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

from run_ffmpeg_matrix import frame_count, full_decode, probe


SERVER_ENV_LOG = "mesio-server"


def read_jsonl(path: Path) -> list[dict]:
    if not path.exists():
        return []
    entries = []
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            entries.append(json.loads(line))
        except json.JSONDecodeError:
            entries.append({"raw": line})
    return entries


def path_from_log(raw: str, workdir: Path) -> str:
    path = Path(raw.strip())
    if not path.is_absolute():
        path = workdir / path
    try:
        return str(path.resolve())
    except OSError:
        return str(path)


def run_process(command: list[str], workdir: Path, timeout: int):
    started = time.perf_counter()
    process = subprocess.Popen(
        command,
        cwd=str(workdir),
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    timed_out = False
    try:
        stdout, stderr = process.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        timed_out = True
        process.kill()
        stdout, stderr = process.communicate()
    elapsed_ms = round((time.perf_counter() - started) * 1000, 2)
    return process.returncode, stdout, stderr, timed_out, elapsed_ms


def build_cases() -> list[dict]:
    fix = ["--fix", "--disable-log-file", "--no-proxy"]
    protected = ("http", "protected/h264_aac_20s.flv")
    http = ("http", "h264_aac_20s.flv")
    audio = ("http", "audio_only_20s.flv")
    hls_ts = ("http", "hls_ts/index.m3u8")
    hls_fmp4 = ("http", "hls_fmp4/index.m3u8")
    clean = ("file", "h264_aac_20s.flv")
    truncated = ("file", "h264_aac_20s_truncated.flv")
    return [
        {
            "id": "http-fix-header-single",
            "input": protected,
            "options": fix
            + ["--name", "protected_basic", "-H", "X-Phase0-Auth: phase0-secret"],
            "name_regex": r"^protected_basic\.flv$",
            "expected_count": 1,
            "requires_header": True,
            "notes": "Tests -H, --fix, --name without %i and a single-part output.",
        },
        {
            "id": "http-header-missing",
            "input": protected,
            "options": fix + ["--name", "nohdr_%i"],
            "expect_success": False,
            "notes": "Negative control for -H: protected URL without the header.",
        },
        {
            "id": "http-long-output-dir",
            "input": http,
            "options": fix + ["--name", "longout_%i"],
            "name_regex": r"^longout_000\.flv$",
            "expected_count": 1,
            "long_output_dir": True,
            "notes": "Long --output-dir=<dir> form, matching Loom's existing invocation.",
        },
        {
            "id": "http-fix-duration-5s",
            "input": http,
            "options": fix + ["--name", "dur_%i", "-d", "5s"],
            "name_regex": r"^dur_00[0-3]\.flv$",
            "expected_count": 4,
            "notes": "Duration rotation: keyframe-aligned overshoot, full 20 s still recorded.",
        },
        {
            "id": "http-duration-bare-5",
            "input": http,
            "options": fix + ["--name", "dbare_%i", "-d", "5"],
            "name_regex": r"^dbare_00[0-3]\.flv$",
            "expected_count": 4,
            "notes": "Bare duration value: checked whether the default unit is seconds.",
        },
        {
            "id": "http-fix-size-250kb",
            "input": http,
            "options": fix + ["--name", "size_%i", "-m", "250KB"],
            "name_regex": r"^size_00[0-2]\.flv$",
            "expected_count": 3,
            "notes": "Size rotation; actual files can exceed the requested size.",
        },
        {
            "id": "http-raw-no-fix-duration",
            "input": http,
            "options": [
                "--disable-log-file",
                "--no-proxy",
                "-d",
                "5s",
                "--name",
                "raw_%i",
            ],
            "name_regex": r"^raw_000\.flv$",
            "expected_count": 1,
            "notes": "Control: -d is ignored without --fix in raw download mode.",
        },
        {
            "id": "http-default-name-and-log",
            "input": http,
            "options": ["--fix", "--no-proxy"],
            "name_regex": r"^h264_aac_20s\d{8}_\d{6}_p000\.flv$",
            "expected_count": 1,
            "expect_log_file": True,
            "notes": "No --name and no --disable-log-file: default template and log file.",
        },
        {
            "id": "http-name-no-index-duration",
            "input": http,
            "options": fix + ["--name", "fixedname", "-d", "5s"],
            "name_regex": r"^fixedname(?:-00[1-3])?\.flv$",
            "expected_count": 4,
            "notes": "No %i with multiple parts: first fixedname.flv, later -001 style.",
        },
        {
            "id": "http-name-extension-doubled",
            "input": http,
            "options": fix + ["--name", "withext_%i.flv"],
            "name_regex": r"^withext_000\.flv\.flv$",
            "expected_count": 1,
            "notes": "mesio appends the container extension; putting .flv in the template doubles it.",
        },
        {
            "id": "http-name-timestamp-parts",
            "input": http,
            "options": fix
            + ["--name", "loom_%Y%m%d_%H%M%S_part%i", "-d", "5s"],
            "name_regex": r"^loom_\d{8}_\d{6}_part00[0-3]\.flv$",
            "expected_count": 4,
            "notes": "Unified _partNNN naming; date/time tokens should not change per segment.",
        },
        {
            "id": "http-audio-only-flv",
            "input": audio,
            "options": fix + ["--name", "audio_%i"],
            "name_regex": r"^audio_000\.flv$",
            "expected_count": 1,
            "audio_only": True,
            "notes": "Audio-only FLV input; no video stream expected.",
        },
        {
            "id": "repair-local-clean",
            "input": clean,
            "options": fix,
            "name_regex": r"^h264_aac_20s_p000\.flv$",
            "expected_count": 1,
            "notes": "mesio --fix -o <dir> <input.flv> on a clean file.",
        },
        {
            "id": "repair-local-name-ignored",
            "input": clean,
            "options": fix + ["--name", "rep_%i"],
            "name_regex": r"^h264_aac_20s_p000\.flv$",
            "expected_count": 1,
            "notes": "Local-file repair ignores --name and uses <input stem>_pNNN.",
        },
        {
            "id": "repair-local-truncated",
            "input": truncated,
            "options": fix,
            "name_regex": r"^h264_aac_20s_truncated_p000\.flv$",
            "expected_count": 1,
            "check_frame_parity": False,
            "notes": "Truncated FLV tail: repair recovers a shorter valid file.",
        },
        {
            "id": "repair-local-hevc-enhanced-flv",
            "input": ("file", "hevc_aac_4s.flv"),
            "options": fix,
            "name_regex": r"^hevc_aac_4s_p000\.flv$",
            "expected_count": 1,
            "check_frame_parity": False,
            "expected_video": "hevc",
            "expected_audio": "aac",
            "notes": "Enhanced-FLV HEVC input produced by FFmpeg n7.1.1; repair support check.",
        },
        {
            "id": "repair-local-av1-enhanced-flv",
            "input": ("file", "av1_aac_4s.flv"),
            "options": fix,
            "name_regex": r"^av1_aac_4s_p000\.flv$",
            "expected_count": 1,
            "check_frame_parity": False,
            "expected_video": "av1",
            "expected_audio": "aac",
            "notes": "Enhanced-FLV AV1 input produced by FFmpeg n7.1.1; repair support check.",
        },
        {
            "id": "repair-local-default-output-dir",
            "input": clean,
            "options": fix,
            "omit_output_dir": True,
            "name_regex": r"^h264_aac_20s_p000\.flv$",
            "expected_count": 1,
            "notes": "No -o: output goes to ./fix relative to the working directory.",
        },
        {
            "id": "hls-ts-basic",
            "input": hls_ts,
            "options": fix + ["--name", "hls_%i"],
            "name_regex": r"^hls_000\.ts$",
            "expected_count": 1,
            "notes": "HLS TS input auto-detected; output extension is .ts, not FLV.",
        },
        {
            "id": "hls-ts-duration-5s",
            "input": hls_ts,
            "options": fix + ["--name", "hls_d5_%i", "-d", "5s"],
            "name_regex": r"^hls_d5_00[0-4]\.ts$",
            "expected_count": 5,
            "notes": "HLS TS + -d 5s: rotates on 4 s HLS segment boundaries.",
        },
        {
            "id": "hls-ts-duration-9s",
            "input": hls_ts,
            "options": fix + ["--name", "hls_d9_%i", "-d", "9s"],
            "name_regex": r"^hls_d9_00[0-2]\.ts$",
            "expected_count": 3,
            "notes": "HLS TS + -d 9s: groups two 4 s source segments per file.",
        },
        {
            "id": "hls-fmp4-basic",
            "input": hls_fmp4,
            "options": fix + ["--name", "hls_%i", "--protocol", "hls"],
            "name_regex": r"^hls_000\.m4s$",
            "expected_count": 1,
            "notes": "HLS fMP4 with forced --protocol hls; output extension is .m4s.",
        },
        {
            "id": "hls-fmp4-duration-5s",
            "input": hls_fmp4,
            "options": fix + ["--name", "hls_fm5_%i", "-d", "5s"],
            "name_regex": r"^hls_fm5_00[0-4]\.m4s$",
            "expected_count": 5,
            "notes": "HLS fMP4 + -d 5s: one init+segment file per source segment.",
        },
    ]


def main() -> int:
    here = Path(__file__).resolve().parent
    root = here.parent
    workspace = root.parents[2]
    mesio = str(workspace / ".dev-toolchains" / "mesio" / "mesio.exe")
    ffmpeg = str(workspace / ".dev-toolchains" / "ffmpeg-bundled" / "ffmpeg.exe")
    ffprobe = str(workspace / ".dev-toolchains" / "ffmpeg-bundled" / "ffprobe.exe")
    fixtures = root / "fixtures"
    output_root = root / "output" / "mesio"
    evidence = root / "evidence"
    logs = root / "logs"
    if output_root.exists():
        shutil.rmtree(output_root)
    output_root.mkdir(parents=True)
    evidence.mkdir(exist_ok=True)
    request_log = logs / "http-mesio-requests.jsonl"
    port_file = logs / "mesio-server.port"
    port_file.unlink(missing_ok=True)
    server_stdout = (logs / "mesio-server.stdout.log").open("w", encoding="utf-8")
    server_stderr = (logs / "mesio-server.stderr.log").open("w", encoding="utf-8")
    server = subprocess.Popen(
        [
            sys.executable,
            str(here / "http_fixture_server.py"),
            "--root",
            str(fixtures),
            "--port",
            "0",
            "--port-file",
            str(port_file),
            "--log",
            str(request_log),
            "--auth-token",
            "phase0-secret",
        ],
        stdin=subprocess.DEVNULL,
        stdout=server_stdout,
        stderr=server_stderr,
    )
    port = None
    try:
        deadline = time.time() + 8
        while time.time() < deadline:
            if port_file.exists():
                text = port_file.read_text(encoding="ascii").strip()
                if text:
                    port = int(text)
                    break
            if server.poll() is not None:
                raise RuntimeError("fixture HTTP server exited during startup")
            time.sleep(0.05)
        if port is None:
            raise RuntimeError("fixture HTTP server did not publish a port")
        base_url = f"http://127.0.0.1:{port}"
        print(f"HTTP fixture server: {base_url}/")

        source_counts = {
            "video": frame_count(ffprobe, fixtures / "h264_aac_20s.flv", "v:0"),
            "audio": frame_count(ffprobe, fixtures / "h264_aac_20s.flv", "a:0"),
        }
        summary = {
            "mesio": mesio,
            "started_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "source_frame_counts": source_counts,
            "cases": [],
            "validation_failures": [],
        }
        failures = summary["validation_failures"]
        started = time.perf_counter()
        for case in build_cases():
            case_dir = output_root / case["id"]
            workdir = case_dir / "work"
            outdir = case_dir / "out"
            workdir.mkdir(parents=True)
            use_output_dir = not case.get("omit_output_dir", False)
            if use_output_dir:
                outdir.mkdir(parents=True)
            scan_dir = outdir if use_output_dir else workdir
            kind, relative = case["input"]
            input_value = (
                f"{base_url}/{relative}"
                if kind == "http"
                else str(fixtures / relative)
            )
            options = list(case["options"])
            command = [mesio] + options
            if use_output_dir:
                if case.get("long_output_dir"):
                    command += [f"--output-dir={outdir}"]
                else:
                    command += ["-o", str(outdir)]
            command += [input_value]
            request_mark = len(read_jsonl(request_log))
            returncode, stdout, stderr, timed_out, elapsed_ms = run_process(
                command, workdir, timeout=case.get("timeout_seconds", 45)
            )
            stdout_log = case_dir / "stdout.log"
            stderr_log = case_dir / "stderr.log"
            stdout_log.write_text(stdout, encoding="utf-8")
            stderr_log.write_text(stderr, encoding="utf-8")
            new_requests = read_jsonl(request_log)[request_mark:]
            media_files = []
            if scan_dir.exists():
                media_files = sorted(
                    p
                    for p in scan_dir.rglob("*")
                    if p.is_file() and p.suffix.lower() in {".flv", ".ts", ".m4s", ".mp4", ".mkv"}
                )
            opened = [
                path_from_log(match, workdir)
                for match in re.findall(r"Opening segment path=(.*?) index=", stdout)
            ]
            closed = [
                path_from_log(match, workdir)
                for match in re.findall(r"Closed segment path=(.*?) index=", stdout)
            ]
            files_created_matches = re.findall(r"files_created=(\d+)", stdout)
            hls_files_matches = re.findall(r"HLS download complete.*?\bfiles=(\d+)", stdout)
            hls_type_match = re.search(
                r"Detected HLS stream type: ([A-Za-z0-9]+)\. Saving with (\.[A-Za-z0-9]+) extension",
                stdout,
            )
            config_match = re.search(r"PipelineConfig \{[^}]*\}", stdout)
            media_summaries = []
            for media in media_files:
                item = probe(ffprobe, media)
                item.update(full_decode(ffmpeg, media))
                item["video_frames"] = frame_count(ffprobe, media, "v:0")
                item["audio_frames"] = frame_count(ffprobe, media, "a:0")
                item["bytes"] = media.stat().st_size
                item["file"] = str(media)
                item["name"] = media.name
                media_summaries.append(item)
            log_files = sorted(p.name for p in workdir.rglob("mesio.log*"))
            output_names = [p.name for p in media_files]
            name_check = True
            if case.get("name_regex"):
                name_set = set(output_names)
                if case["expected_count"] == 1:
                    name_check = bool(output_names) and bool(
                        re.fullmatch(case["name_regex"], output_names[0])
                    )
                else:
                    name_check = all(re.fullmatch(case["name_regex"], n) for n in output_names)
            count_check = len(media_files) == case.get("expected_count", len(media_files))
            opened_resolved = {str(Path(p)) for p in opened}
            actual_resolved = {str(p.resolve()) for p in media_files}
            entry = {
                "id": case["id"],
                "notes": case.get("notes", ""),
                "input": input_value,
                "options": options,
                "output_dir": str(outdir) if use_output_dir else None,
                "workdir": str(workdir),
                "command": command,
                "exit": returncode,
                "timed_out": timed_out,
                "elapsed_ms": elapsed_ms,
                "expect_success": case.get("expect_success", True),
                "stdout_log": str(stdout_log),
                "stderr_log": str(stderr_log),
                "outputs": media_summaries,
                "output_names": output_names,
                "output_count": len(media_files),
                "name_regex_ok": name_check,
                "expected_count": case.get("expected_count"),
                "count_ok": count_check,
                "log_opened_paths": opened,
                "log_closed_paths": closed,
                "log_files_created": (
                    int(files_created_matches[-1]) if files_created_matches else (
                        int(hls_files_matches[-1]) if hls_files_matches else None
                    )
                ),
                "log_paths_match_outputs": (
                    opened_resolved == actual_resolved if opened_resolved else None
                ),
                "hls_detected_type": (
                    {
                        "type": hls_type_match.group(1),
                        "extension": hls_type_match.group(2),
                    }
                    if hls_type_match
                    else None
                ),
                "pipeline_config": config_match.group(0) if config_match else None,
                "workdir_log_files": log_files,
                "requests": new_requests,
                "requests_with_auth": [
                    r
                    for r in new_requests
                    if "x-phase0-auth" in r.get("headers", {})
                ],
                "stderr_tail": stderr[-1000:],
                "stdout_tail": stdout[-1500:],
            }
            media_summaries_valid = all(
                m.get("probe_ok") and m.get("decode_ok") for m in media_summaries
            )
            entry["all_outputs_probe_ok"] = all(
                m.get("probe_ok") for m in media_summaries
            )
            entry["all_outputs_decode_ok"] = all(
                m.get("decode_ok") for m in media_summaries
            )
            entry["sum_video_frames"] = sum(
                m.get("video_frames") or 0 for m in media_summaries
            )
            entry["sum_audio_frames"] = sum(
                m.get("audio_frames") or 0 for m in media_summaries
            )

            expected_success = case.get("expect_success", True)
            if expected_success:
                if timed_out or returncode != 0:
                    failures.append(
                        {"case": case["id"], "reason": "unexpected process failure", "exit": returncode}
                    )
                if not media_files:
                    failures.append({"case": case["id"], "reason": "no output files"})
                if not media_summaries_valid:
                    failures.append(
                        {"case": case["id"], "reason": "probe/decode failed"}
                    )
                if not count_check:
                    failures.append(
                        {
                            "case": case["id"],
                            "reason": "unexpected output count",
                            "actual": output_names,
                        }
                    )
                if not name_check:
                    failures.append(
                        {
                            "case": case["id"],
                            "reason": "output names did not match expectation",
                            "actual": output_names,
                            "regex": case.get("name_regex"),
                        }
                    )
                if case.get("check_frame_parity", True):
                    expected_video = (
                        0
                        if case.get("audio_only")
                        else summary["source_frame_counts"]["video"]
                    )
                    expected_audio = summary["source_frame_counts"]["audio"]
                    if (
                        entry["sum_video_frames"] != expected_video
                        or entry["sum_audio_frames"] != expected_audio
                    ):
                        failures.append(
                            {
                                "case": case["id"],
                                "reason": "frame count mismatch",
                                "video": [entry["sum_video_frames"], expected_video],
                                "audio": [entry["sum_audio_frames"], expected_audio],
                            }
                        )
                if case.get("audio_only"):
                    if any(
                        any(
                            s.get("codec_type") == "video"
                            for s in m.get("streams", [])
                        )
                        for m in media_summaries
                    ):
                        failures.append(
                            {"case": case["id"], "reason": "audio-only case has video"}
                        )
                if case.get("expected_video"):
                    actual_video = {
                        s.get("codec_name")
                        for m in media_summaries
                        for s in m.get("streams", [])
                        if s.get("codec_type") == "video"
                    }
                    actual_audio = {
                        s.get("codec_name")
                        for m in media_summaries
                        for s in m.get("streams", [])
                        if s.get("codec_type") == "audio"
                    }
                    if case["expected_video"] not in actual_video or (
                        case.get("expected_audio")
                        and case["expected_audio"] not in actual_audio
                    ):
                        failures.append(
                            {
                                "case": case["id"],
                                "reason": "expected codec missing from mesio output",
                                "video": sorted(str(v) for v in actual_video),
                                "audio": sorted(str(v) for v in actual_audio),
                            }
                        )
                if case.get("expect_log_file") and not log_files:
                    failures.append(
                        {"case": case["id"], "reason": "default log file not found"}
                    )
                if "--disable-log-file" in options and log_files:
                    failures.append(
                        {
                            "case": case["id"],
                            "reason": "log file appeared despite --disable-log-file",
                            "files": log_files,
                        }
                    )
                if case.get("requires_header"):
                    protected = [
                        r
                        for r in new_requests
                        if "/protected/" in r.get("path", "")
                    ]
                    if not protected or not all(
                        r.get("headers", {}).get("x-phase0-auth") == "phase0-secret"
                        for r in protected
                    ):
                        failures.append(
                            {"case": case["id"], "reason": "required header not observed"}
                        )
                if case["id"] == "http-name-timestamp-parts":
                    prefixes = {
                        name.rsplit("_part", 1)[0] for name in output_names
                    }
                    if len(prefixes) != 1:
                        failures.append(
                            {
                                "case": case["id"],
                                "reason": "date/time tokens changed per segment",
                                "prefixes": sorted(prefixes),
                            }
                        )
            else:
                if timed_out or returncode == 0:
                    failures.append(
                        {
                            "case": case["id"],
                            "reason": "expected failure did not fail",
                            "exit": returncode,
                        }
                    )
                if media_files:
                    failures.append(
                        {
                            "case": case["id"],
                            "reason": "unexpected output on failure",
                            "files": output_names,
                        }
                    )
            summary["cases"].append(entry)
            print(
                f"{case['id']}: exit={returncode} timeout={timed_out} files="
                f"{output_names} frames={entry['sum_video_frames']}/"
                f"{entry['sum_audio_frames']} decode={entry['all_outputs_decode_ok']} "
                f"log={log_files}"
            )
        summary["elapsed_seconds"] = round(time.perf_counter() - started, 3)
        summary_path = evidence / "mesio-summary.json"
        summary_path.write_text(
            json.dumps(summary, indent=2, ensure_ascii=False), encoding="utf-8"
        )
        print(f"Summary: {summary_path}")
        print(f"Failures: {len(failures)}")
        for failure in failures:
            print("  FAIL", failure)
        return 0 if not failures else 1
    finally:
        if server.poll() is None:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait(timeout=5)
        server_stdout.close()
        server_stderr.close()


if __name__ == "__main__":
    sys.exit(main())
