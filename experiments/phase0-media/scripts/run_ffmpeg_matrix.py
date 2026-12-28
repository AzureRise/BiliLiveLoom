#!/usr/bin/env python3
"""Run and validate the Phase-0 FFmpeg remux/pipe/segmentation matrix.

Everything is local: fixtures from ../fixtures are served over loopback for
the HTTP-FLV and HLS cases. Results (commands, exit codes, ffprobe data and
full-decode status) are written to ../evidence/ffmpeg-summary.json.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path


TARGETS = {
    "flv": {"ext": "flv", "format": "flv", "mux_args": ["-f", "flv"]},
    "ts": {"ext": "ts", "format": "mpegts", "mux_args": ["-f", "mpegts"]},
    "mkv": {"ext": "mkv", "format": "matroska", "mux_args": ["-f", "matroska"]},
    "mp4": {
        "ext": "mp4",
        "format": "mp4",
        "mux_args": ["-movflags", "+faststart", "-f", "mp4"],
    },
}


def parse_args() -> argparse.Namespace:
    here = Path(__file__).resolve().parent
    default_root = here.parent
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--ffmpeg",
        default=str(
            default_root.parents[2]
            / ".dev-toolchains"
            / "ffmpeg-bundled"
            / "ffmpeg.exe"
        ),
    )
    parser.add_argument(
        "--ffprobe",
        default=str(
            default_root.parents[2]
            / ".dev-toolchains"
            / "ffmpeg-bundled"
            / "ffprobe.exe"
        ),
    )
    parser.add_argument("--root", default=str(default_root))
    return parser.parse_args()


def run_capture(command: list[str], stdout=None, timeout: int = 120):
    started = time.perf_counter()
    try:
        completed = subprocess.run(
            command,
            stdin=subprocess.DEVNULL,
            stdout=stdout if stdout is not None else subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=timeout,
        )
        elapsed_ms = round((time.perf_counter() - started) * 1000, 2)
        raw_stdout = completed.stdout or b""
        if isinstance(raw_stdout, str):
            stdout_text = raw_stdout
        else:
            stdout_text = raw_stdout.decode("utf-8", errors="replace")
        stderr = completed.stderr.decode("utf-8", errors="replace")
        return completed.returncode, elapsed_ms, stdout_text, stderr
    except subprocess.TimeoutExpired as exc:
        elapsed_ms = round((time.perf_counter() - started) * 1000, 2)
        raw = exc.stderr or b""
        if isinstance(raw, str):
            raw = raw.encode("utf-8", errors="replace")
        message = f"TIMEOUT after {timeout}s\n" + raw.decode(
            "utf-8", errors="replace"
        )
        return -999, elapsed_ms, "", message


def tail(text: str, limit: int = 1200) -> str:
    return text[-limit:].strip()


def probe(ffprobe: str, path: Path) -> dict:
    command = [
        ffprobe,
        "-v",
        "error",
        "-count_frames",
        "-show_entries",
        (
            "format=filename,format_name,duration,size,start_time:"
            "stream=index,codec_type,codec_name,codec_tag_string,width,height,"
            "start_time,duration,nb_read_frames"
        ),
        "-of",
        "json",
        str(path),
    ]
    returncode, elapsed_ms, output, stderr = run_capture(command, timeout=60)
    data = {}
    if returncode == 0:
        try:
            data = json.loads(output or "{}")
        except json.JSONDecodeError:
            data = {}
    format_info = data.get("format", {})
    streams = []
    for stream in data.get("streams", []):
        streams.append(
            {
                key: stream.get(key)
                for key in (
                    "index",
                    "codec_type",
                    "codec_name",
                    "codec_tag_string",
                    "width",
                    "height",
                    "start_time",
                    "duration",
                    "nb_read_frames",
                )
                if key in stream
            }
        )
    return {
        "probe_exit": returncode,
        "probe_ok": returncode == 0,
        "probe_elapsed_ms": elapsed_ms,
        "probe_stderr": tail(stderr, 600) if returncode else "",
        "format_name": format_info.get("format_name"),
        "format_duration": format_info.get("duration"),
        "format_size": format_info.get("size"),
        "format_start_time": format_info.get("start_time"),
        "streams": streams,
    }


def full_decode(ffmpeg: str, path: Path) -> dict:
    command = [
        ffmpeg,
        "-hide_banner",
        "-nostdin",
        "-v",
        "error",
        "-xerror",
        "-i",
        str(path),
        "-map",
        "0",
        "-f",
        "null",
        os.devnull,
    ]
    returncode, elapsed_ms, _stdout, stderr = run_capture(command, timeout=120)
    return {
        "decode_exit": returncode,
        "decode_ok": returncode == 0,
        "decode_elapsed_ms": elapsed_ms,
        "decode_stderr": tail(stderr, 800),
    }


def validate_media(ffmpeg: str, ffprobe: str, path: Path) -> dict:
    info = probe(ffprobe, path)
    info.update(full_decode(ffmpeg, path) if path.exists() else {"decode_ok": False})
    info["file"] = str(path)
    info["bytes"] = path.stat().st_size if path.exists() else 0
    return info


def frame_count(ffprobe: str, path: Path, stream: str) -> int | None:
    command = [
        ffprobe,
        "-v",
        "error",
        "-count_frames",
        "-select_streams",
        stream,
        "-show_entries",
        "stream=nb_read_frames",
        "-of",
        "csv=p=0",
        str(path),
    ]
    returncode, _, output, _stderr = run_capture(command, timeout=60)
    if returncode != 0:
        return None
    try:
        return int(output.strip().splitlines()[0].strip(","))
    except (ValueError, IndexError):
        return None


class Suite:
    def __init__(self, argv: argparse.Namespace):
        self.ffmpeg = str(Path(argv.ffmpeg).resolve())
        self.ffprobe = str(Path(argv.ffprobe).resolve())
        self.root = Path(argv.root).resolve()
        self.fixtures = self.root / "fixtures"
        self.output = self.root / "output"
        self.evidence = self.root / "evidence"
        self.logs = self.root / "logs"
        for directory in (self.output, self.evidence, self.logs):
            directory.mkdir(exist_ok=True)
        self.server = None
        self.server_port = None
        self.base = [
            self.ffmpeg,
            "-hide_banner",
            "-nostdin",
            "-y",
            "-v",
            "warning",
        ]
        self.http_requests_log = self.logs / "http-ffmpeg-requests.jsonl"

    # -- server ---------------------------------------------------------
    def start_server(self) -> None:
        script = self.root / "scripts" / "http_fixture_server.py"
        port_file = self.logs / "ffmpeg-server.port"
        port_file.unlink(missing_ok=True)
        stdout_log = (self.logs / "ffmpeg-server.stdout.log").open("w")
        stderr_log = (self.logs / "ffmpeg-server.stderr.log").open("w")
        self._server_logs = (stdout_log, stderr_log)
        self.server = subprocess.Popen(
            [
                sys.executable,
                str(script),
                "--root",
                str(self.fixtures),
                "--port",
                "0",
                "--port-file",
                str(port_file),
                "--log",
                str(self.http_requests_log),
            ],
            stdin=subprocess.DEVNULL,
            stdout=stdout_log,
            stderr=stderr_log,
        )
        deadline = time.time() + 8
        while time.time() < deadline:
            if port_file.exists():
                text = port_file.read_text(encoding="ascii").strip()
                if text:
                    self.server_port = int(text)
                    break
            if self.server.poll() is not None:
                raise RuntimeError("fixture HTTP server exited during startup")
            time.sleep(0.05)
        if self.server_port is None:
            raise RuntimeError("fixture HTTP server did not publish a port")
        print(f"HTTP fixture server: http://127.0.0.1:{self.server_port}/")

    def stop_server(self) -> None:
        if self.server is not None and self.server.poll() is None:
            self.server.terminate()
            try:
                self.server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.server.kill()
                self.server.wait(timeout=5)
        for handle in getattr(self, "_server_logs", ()):
            handle.close()

    def url(self, relative: str) -> str:
        assert self.server_port is not None
        return f"http://127.0.0.1:{self.server_port}/{relative}"

    # -- execution ------------------------------------------------------
    def execute(
        self,
        group: str,
        case_id: str,
        args: list[str],
        log_subdir: str,
        stdout_path: Path | None = None,
        expected_ok: bool = True,
    ) -> dict:
        command = self.base + args
        stderr_log = self.logs / log_subdir / f"{case_id}.stderr.log"
        stderr_log.parent.mkdir(parents=True, exist_ok=True)
        stdout_handle = None
        if stdout_path is not None:
            stdout_path.parent.mkdir(parents=True, exist_ok=True)
            stdout_handle = stdout_path.open("wb")
        try:
            returncode, elapsed_ms, _stdout, stderr = run_capture(
                command, stdout=stdout_handle
            )
        finally:
            if stdout_handle is not None:
                stdout_handle.close()
        stderr_log.write_text(stderr, encoding="utf-8")
        return {
            "group": group,
            "id": case_id,
            "command": command,
            "exit": returncode,
            "elapsed_ms": elapsed_ms,
            "stderr_log": str(stderr_log),
            "stderr_tail": tail(stderr),
            "expected_ok": expected_ok,
            "outcome_as_expected": (returncode == 0) if expected_ok else True,
        }

    # -- remux matrix ---------------------------------------------------
    def run_remux_matrix(self) -> list[dict]:
        remux_root = self.output / "remux"
        if remux_root.exists():
            shutil.rmtree(remux_root)
        sources = [
            ("local-flv", str(self.fixtures / "h264_aac_20s.flv"), "h264/aac"),
            ("http-flv", self.url("h264_aac_20s.flv"), "h264/aac"),
            ("hls-ts", self.url("hls_ts/index.m3u8"), "h264/aac"),
            ("hls-fmp4", self.url("hls_fmp4/index.m3u8"), "h264/aac"),
            ("hevc-local", str(self.fixtures / "hevc_aac_4s.mp4"), "hevc/aac"),
            ("av1-local", str(self.fixtures / "av1_aac_4s.mp4"), "av1/aac"),
        ]
        cases = []
        for source_id, source, codecs in sources:
            for target_name, target in TARGETS.items():
                case_id = f"{source_id}--{target_name}"
                destination = remux_root / source_id / f"out.{target['ext']}"
                destination.parent.mkdir(parents=True, exist_ok=True)
                args = (
                    ["-i", source, "-map", "0:v:0", "-map", "0:a:0?", "-c", "copy"]
                    + target["mux_args"]
                    + [str(destination)]
                )
                timed = self.execute("remux", case_id, args, "ffmpeg/remux")
                timed.update(
                    {
                        "source": source_id,
                        "source_codecs": codecs,
                        "target": target_name,
                        "output": str(destination),
                    }
                )
                if destination.exists():
                    timed["validation"] = validate_media(
                        self.ffmpeg, self.ffprobe, destination
                    )
                else:
                    timed["validation"] = {"probe_ok": False, "decode_ok": False}
                expected_video, expected_audio = codecs.split("/")
                actual_videos = [
                    s.get("codec_name")
                    for s in timed["validation"].get("streams", [])
                    if s.get("codec_type") == "video"
                ]
                actual_audios = [
                    s.get("codec_name")
                    for s in timed["validation"].get("streams", [])
                    if s.get("codec_type") == "audio"
                ]
                codec_check = {
                    "expected_video": expected_video,
                    "expected_audio": expected_audio,
                    "actual_video_codecs": actual_videos,
                    "actual_audio_codecs": actual_audios,
                    "ok": expected_video in actual_videos
                    and expected_audio in actual_audios,
                }
                timed["codec_check"] = codec_check
                # FFmpeg 7.1.1's mpegts muxer only offers AV1 as a private
                # data stream; ffprobe then sees bin_data rather than AV1.
                # This is a known container incompatibility, not a regression.
                timed["expected_codec_incompatibility"] = (
                    expected_video == "av1" and target_name == "ts"
                )
                cases.append(timed)
        return cases

    # -- pipe behaviour -------------------------------------------------
    def run_pipe_cases(self) -> list[dict]:
        pipe_root = self.output / "pipe"
        if pipe_root.exists():
            shutil.rmtree(pipe_root)
        source = str(self.fixtures / "h264_aac_20s.flv")
        common = ["-i", source, "-map", "0:v:0", "-map", "0:a:0?", "-c", "copy"]
        definitions = [
            ("flv-plain", common + ["-f", "flv", "pipe:1"], "flv", True),
            (
                "flv-no-duration-filesize",
                common + ["-flvflags", "no_duration_filesize", "-f", "flv", "pipe:1"],
                "flv",
                True,
            ),
            ("ts-pipe", common + ["-f", "mpegts", "pipe:1"], "ts", True),
            ("mkv-plain-pipe", common + ["-f", "matroska", "pipe:1"], "mkv", True),
            (
                "mkv-live-pipe",
                common + ["-live", "1", "-f", "matroska", "pipe:1"],
                "mkv",
                True,
            ),
            ("mp4-plain-pipe", common + ["-f", "mp4", "pipe:1"], "mp4", False),
            (
                "mp4-frag-keyframe-only-pipe",
                common + ["-movflags", "+frag_keyframe", "-f", "mp4", "pipe:1"],
                "mp4",
                True,
            ),
            (
                "mp4-empty-moov-only-pipe",
                common + ["-movflags", "+empty_moov", "-f", "mp4", "pipe:1"],
                "mp4",
                True,
            ),
            (
                "mp4-frag-keyframe-empty-moov-pipe",
                common
                + ["-movflags", "+frag_keyframe+empty_moov", "-f", "mp4", "pipe:1"],
                "mp4",
                True,
            ),
            (
                "mp4-frag-keyframe-empty-moov-default-base-moof-pipe",
                common
                + [
                    "-movflags",
                    "+frag_keyframe+empty_moov+default_base_moof",
                    "-f",
                    "mp4",
                    "pipe:1",
                ],
                "mp4",
                True,
            ),
            (
                "hevc-enhanced-flv-pipe",
                [
                    "-i",
                    str(self.fixtures / "hevc_aac_4s.mp4"),
                    "-map",
                    "0:v:0",
                    "-map",
                    "0:a:0?",
                    "-c",
                    "copy",
                    "-f",
                    "flv",
                    "pipe:1",
                ],
                "flv",
                True,
            ),
            (
                "av1-enhanced-flv-pipe",
                [
                    "-i",
                    str(self.fixtures / "av1_aac_4s.mp4"),
                    "-map",
                    "0:v:0",
                    "-map",
                    "0:a:0?",
                    "-c",
                    "copy",
                    "-f",
                    "flv",
                    "pipe:1",
                ],
                "flv",
                True,
            ),
        ]
        cases = []
        for case_id, args, extension, expected_ok in definitions:
            destination = pipe_root / f"{case_id}.{extension}"
            timed = self.execute(
                "pipe",
                case_id,
                args,
                "ffmpeg/pipe",
                stdout_path=destination,
                expected_ok=expected_ok,
            )
            timed.update({"output": str(destination), "expected_ok": expected_ok})
            if destination.exists() and destination.stat().st_size:
                timed["validation"] = validate_media(
                    self.ffmpeg, self.ffprobe, destination
                )
            else:
                timed["validation"] = {"probe_ok": False, "decode_ok": False}
            cases.append(timed)
        return cases

    # -- time segmentation ---------------------------------------------
    def run_time_segmentation(self) -> list[dict]:
        seg_root = self.output / "segmentation" / "time"
        if seg_root.exists():
            shutil.rmtree(seg_root)
        source = self.fixtures / "h264_aac_20s.flv"
        source_counts = {
            "video": frame_count(self.ffprobe, source, "v:0"),
            "audio": frame_count(self.ffprobe, source, "a:0"),
        }
        cases = []
        for target_name, target in TARGETS.items():
            directory = seg_root / target_name
            directory.mkdir(parents=True, exist_ok=True)
            list_file = directory / "segments.csv"
            pattern = directory / f"{target_name}_part%03d.{target['ext']}"
            args = [
                "-i",
                str(source),
                "-map",
                "0:v:0",
                "-map",
                "0:a:0?",
                "-c",
                "copy",
                "-f",
                "segment",
                "-segment_time",
                "6",
                "-reset_timestamps",
                "1",
                "-segment_format",
                target["format"],
                "-segment_list",
                str(list_file),
                "-segment_list_type",
                "csv",
                str(pattern),
            ]
            timed = self.execute(
                "segment_time", target_name, args, "ffmpeg/segment-time"
            )
            files = sorted(
                directory.glob(f"{target_name}_part*.{target['ext']}")
            )
            validations = []
            for path in files:
                item = validate_media(self.ffmpeg, self.ffprobe, path)
                item["video_frames"] = frame_count(self.ffprobe, path, "v:0")
                item["audio_frames"] = frame_count(self.ffprobe, path, "a:0")
                validations.append(item)
            list_entries = (
                list_file.read_text(encoding="utf-8").strip().splitlines()
                if list_file.exists()
                else []
            )
            timed.update(
                {
                    "target": target_name,
                    "pattern": str(pattern),
                    "segment_list": str(list_file),
                    "segment_list_entries": len(list_entries),
                    "files": [str(p) for p in files],
                    "file_count": len(files),
                    "parts": validations,
                    "all_probe_ok": all(v["probe_ok"] for v in validations),
                    "all_decode_ok": all(v["decode_ok"] for v in validations),
                    "sum_video_frames": sum(
                        v["video_frames"] or 0 for v in validations
                    ),
                    "sum_audio_frames": sum(
                        v["audio_frames"] or 0 for v in validations
                    ),
                    "source_video_frames": source_counts["video"],
                    "source_audio_frames": source_counts["audio"],
                }
            )
            cases.append(timed)
        return cases

    # -- -fs behaviour --------------------------------------------------
    def run_fs_cases(self) -> list[dict]:
        fs_root = self.output / "fs"
        if fs_root.exists():
            shutil.rmtree(fs_root)
        source = self.fixtures / "h264_aac_20s.flv"
        cases = []
        definitions = [
            ("fs-flv-alone", "flv", None, ["-fs", "300000", "-f", "flv"]),
            ("fs-ts-alone", "ts", None, ["-fs", "300000", "-f", "mpegts"]),
            ("fs-flv-limit-100000", "flv", None, ["-fs", "100000", "-f", "flv"]),
            ("fs-flv-limit-500000", "flv", None, ["-fs", "500000", "-f", "flv"]),
            ("fs-flv-limit-700000", "flv", None, ["-fs", "700000", "-f", "flv"]),
            ("fs-flv-segment-time-100", "flv", 100, ["-fs", "300000"]),
            ("fs-flv-segment-time-4", "flv", 4, ["-fs", "300000"]),
        ]
        for case_id, target_name, segment_time, extra in definitions:
            directory = fs_root / case_id
            directory.mkdir(parents=True, exist_ok=True)
            target = TARGETS[target_name]
            if segment_time is None:
                output_path = directory / f"out.{target['ext']}"
                args = [
                    "-i",
                    str(source),
                    "-map",
                    "0:v:0",
                    "-map",
                    "0:a:0?",
                    "-c",
                    "copy",
                ] + extra + [str(output_path)]
                pattern = None
                files = [output_path]
            else:
                output_path = None
                pattern = directory / f"seg_%03d.{target['ext']}"
                args = (
                    [
                        "-i",
                        str(source),
                        "-map",
                        "0:v:0",
                        "-map",
                        "0:a:0?",
                        "-c",
                        "copy",
                    ]
                    + extra
                    + [
                        "-f",
                        "segment",
                        "-segment_time",
                        str(segment_time),
                        "-reset_timestamps",
                        "1",
                        "-segment_format",
                        target["format"],
                        str(pattern),
                    ]
                )
                files = []
            timed = self.execute("fs", case_id, args, "ffmpeg/fs")
            if pattern is not None:
                files = sorted(directory.glob(f"seg_*.{target['ext']}"))
            validations = []
            for path in files:
                if not path.exists():
                    continue
                item = validate_media(self.ffmpeg, self.ffprobe, path)
                item["video_frames"] = frame_count(self.ffprobe, path, "v:0")
                item["audio_frames"] = frame_count(self.ffprobe, path, "a:0")
                validations.append(item)
            timed.update(
                {
                    "target": target_name,
                    "segment_time": segment_time,
                    "pattern": str(pattern) if pattern else None,
                    "files": [str(p) for p in files if p.exists()],
                    "file_count": len(validations),
                    "parts": validations,
                    "all_decode_ok": all(v["decode_ok"] for v in validations),
                    "total_duration_from_metadata": sum(
                        float(v["format_duration"] or 0) for v in validations
                    ),
                }
            )
            cases.append(timed)
        return cases

    def run(self) -> dict:
        started = time.perf_counter()
        summary = {
            "ffmpeg": self.ffmpeg,
            "ffprobe": self.ffprobe,
            "started_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "groups": {},
        }
        self.start_server()
        try:
            summary["groups"]["remux"] = self.run_remux_matrix()
            summary["groups"]["pipe"] = self.run_pipe_cases()
            summary["groups"]["segment_time"] = self.run_time_segmentation()
            summary["groups"]["fs"] = self.run_fs_cases()
        finally:
            self.stop_server()
        summary["elapsed_seconds"] = round(time.perf_counter() - started, 3)

        failures = []
        known_incompatibilities = []
        for group, cases in summary["groups"].items():
            for case in cases:
                expected_ok = case.get("expected_ok", True)
                if expected_ok and case["exit"] != 0:
                    failures.append(
                        {"group": group, "id": case["id"], "reason": "unexpected exit"}
                    )
                validation = case.get("validation")
                parts = case.get("parts")
                if validation is not None and case["exit"] == 0:
                    if not validation.get("probe_ok") or not validation.get("decode_ok"):
                        failures.append(
                            {
                                "group": group,
                                "id": case["id"],
                                "reason": "probe/decode failed",
                            }
                        )
                if parts is not None:
                    bad = [
                        p["file"]
                        for p in parts
                        if not p.get("probe_ok") or not p.get("decode_ok")
                    ]
                    if bad:
                        failures.append(
                            {
                                "group": group,
                                "id": case["id"],
                                "reason": "part probe/decode failed",
                                "files": bad,
                            }
                        )
                if group == "remux":
                    codec_check = case.get("codec_check", {})
                    if not codec_check.get("ok", False):
                        record = {
                            "group": group,
                            "id": case["id"],
                            "reason": "stream codec not preserved / not recognized",
                            "check": codec_check,
                        }
                        if case.get("expected_codec_incompatibility"):
                            known_incompatibilities.append(record)
                        else:
                            failures.append(record)
        summary["validation_failures"] = failures
        summary["known_incompatibilities"] = known_incompatibilities
        summary_path = self.evidence / "ffmpeg-summary.json"
        summary_path.write_text(
            json.dumps(summary, indent=2, ensure_ascii=False), encoding="utf-8"
        )
        print(f"Summary: {summary_path}")

        remux = summary["groups"]["remux"]
        ok_remux = sum(1 for c in remux if c["exit"] == 0)
        print(
            f"Remux: {ok_remux}/{len(remux)} exit 0; "
            f"decode failures: {sum(1 for c in remux if not c['validation'].get('decode_ok'))}"
        )
        for case in summary["groups"]["pipe"]:
            print(
                f"Pipe {case['id']}: exit={case['exit']} "
                f"probe={case['validation'].get('probe_ok')} "
                f"decode={case['validation'].get('decode_ok')} "
                f"expected_ok={case['expected_ok']} "
                f"bytes={case['validation'].get('bytes')}"
            )
        for case in summary["groups"]["segment_time"]:
            print(
                f"Time segment {case['target']}: files={case['file_count']} "
                f"list_entries={case['segment_list_entries']} "
                f"decode_ok={case['all_decode_ok']} "
                f"video_frames={case['sum_video_frames']}/{case['source_video_frames']} "
                f"audio_frames={case['sum_audio_frames']}/{case['source_audio_frames']} "
                f"durations={[p['format_duration'] for p in case['parts']]}"
            )
        for case in summary["groups"]["fs"]:
            print(
                f"FS {case['id']}: exit={case['exit']} files={case['file_count']} "
                f"bytes={[p['bytes'] for p in case['parts']]} "
                f"durations={[p['format_duration'] for p in case['parts']]}"
            )
        print(f"Failures recorded: {len(failures)}")
        for item in known_incompatibilities:
            print(
                "Known incompatibility: "
                f"{item['id']} -> {item['reason']} {item['check']}"
            )
        return summary


def main() -> int:
    args = parse_args()
    suite = Suite(args)
    summary = suite.run()
    outcome_ok = all(
        case.get("outcome_as_expected", True)
        for cases in summary["groups"].values()
        for case in cases
    )
    return 0 if not summary["validation_failures"] and outcome_ok else 1


if __name__ == "__main__":
    sys.exit(main())
