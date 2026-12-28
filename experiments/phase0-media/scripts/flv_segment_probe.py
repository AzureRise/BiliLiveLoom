#!/usr/bin/env python3
"""Minimal proof of host-side FLV segmentation at video keyframes.

FFmpeg writes a streamable FLV to a stdout pipe.  This process parses the FLV
tag stream, writes keyframe-aligned parts, and (for non-FLV targets) remuxes
each *closed* part with FFmpeg.  It is deliberately a probe, not production
code: it supports sequential, legacy AVC/AAC FLV streams and assumes the first
media tag is a keyframe.

Design notes:
* Before a keyframe is admitted to a part, rotation is considered if the
  existing part has reached the time target or is already at/over the size
  target.  Size rotation therefore overshoots by at most one GOP; time
  rotation happens on the first keyframe at/after the target.
* Each FLV part gets freshly generated onMetaData with correct filesize and a
  duration derived from its last tag.  The metadata tag is a fixed-size area
  patched when the part closes, so no post-close full-file rewrite is needed.
* Non-FLV targets are remuxed immediately after each part closes.  Remuxing is
  synchronous in this probe; a production host should put it on a bounded
  worker queue so slow storage cannot backpressure ingestion.
"""

from __future__ import annotations

import argparse
import json
import os
import struct
import subprocess
import sys
import time
from pathlib import Path


TAG_HEADER = 11
FINAL_TAG_SIZE = 4
METADATA_OFFSET = 9 + 4 + TAG_HEADER  # FLV header + PreviousTagSize0 + tag header
METADATA_KEY = b"onMetaData"


class FlvError(RuntimeError):
    pass


def read_exact(stream, size: int) -> bytes:
    chunks = []
    remaining = size
    while remaining:
        chunk = stream.read(remaining)
        if not chunk:
            raise EOFError(f"unexpected EOF with {remaining} byte(s) still expected")
        chunks.append(chunk)
        remaining -= len(chunk)
    return b"".join(chunks)


def read_tag(stream):
    """Return (tag_type, timestamp, payload) or None at a clean stream end."""
    first = stream.read(1)
    if not first:
        return None
    rest = read_exact(stream, TAG_HEADER - 1)
    header = first + rest
    tag_type = header[0] & 0x1F
    data_size = int.from_bytes(header[1:4], "big")
    timestamp = (
        int.from_bytes(header[4:7], "big") | (header[7] << 24)
    )
    if any(header[8:11]):
        raise FlvError("non-zero FLV stream id is not supported")
    payload = read_exact(stream, data_size)
    previous_size = int.from_bytes(read_exact(stream, FINAL_TAG_SIZE), "big")
    if previous_size != TAG_HEADER + data_size:
        raise FlvError(
            f"bad PreviousTagSize {previous_size}, expected {TAG_HEADER + data_size}"
        )
    return tag_type, timestamp, payload


def tag_bytes(tag_type: int, timestamp: int, payload: bytes) -> bytes:
    if timestamp < 0 or timestamp > 0xFFFFFFFF:
        raise FlvError(f"timestamp out of FLV range: {timestamp}")
    header = bytes([tag_type & 0x1F])
    header += len(payload).to_bytes(3, "big")
    header += (timestamp & 0xFFFFFF).to_bytes(3, "big")
    header += bytes([(timestamp >> 24) & 0xFF, 0, 0, 0])
    return header + payload + (TAG_HEADER + len(payload)).to_bytes(4, "big")


def amf_string(value: str) -> bytes:
    raw = value.encode("utf-8")
    return b"\x02" + len(raw).to_bytes(2, "big") + raw


def amf_value(value) -> bytes:
    if isinstance(value, bool):
        return b"\x01" + (b"\x01" if value else b"\x00")
    if isinstance(value, (int, float)):
        return b"\x00" + struct.pack(">d", float(value))
    if isinstance(value, str):
        return amf_string(value)
    raise TypeError(f"unsupported AMF value type: {type(value)!r}")


def build_metadata(duration: float, filesize: int, flags: int, reserve: int) -> bytes:
    """Build onMetaData of exactly `reserve` bytes (using an inert padding key)."""
    has_video = bool(flags & 0x01)
    has_audio = bool(flags & 0x04)
    fixed = [
        ("duration", float(duration)),
        ("filesize", int(filesize)),
        ("hasVideo", has_video),
        ("hasAudio", has_audio),
    ]
    if has_video:
        fixed.append(("videocodecid", 7))
    if has_audio:
        fixed.append(("audiocodecid", 10))

    def encode(padding_len: int) -> bytes:
        props = fixed + [("padding", "x" * padding_len)]
        out = amf_string(METADATA_KEY.decode("ascii"))
        out += b"\x08" + len(props).to_bytes(4, "big")
        for name, value in props:
            raw_name = name.encode("utf-8")
            out += len(raw_name).to_bytes(2, "big") + raw_name + amf_value(value)
        out += b"\x00\x00\x09"
        return out

    baseline = encode(0)
    padding_len = reserve - len(baseline)
    if padding_len < 0:
        raise FlvError(
            f"metadata reserve {reserve} too small (need at least {len(baseline)})"
        )
    payload = encode(padding_len)
    if len(payload) != reserve:
        raise AssertionError("metadata reserve calculation is inconsistent")
    return payload


def classify_video(payload: bytes):
    """Return ('config'|'keyframe'|'inter'|'eos', has_idr)."""
    if len(payload) < 2:
        raise FlvError("short FLV video tag")
    if payload[0] & 0x80:
        raise FlvError("Enhanced-FLV video tags are not supported by this probe")
    frame_type = payload[0] >> 4
    codec_id = payload[0] & 0x0F
    if codec_id != 7:
        raise FlvError(f"unsupported FLV video codec id {codec_id} (legacy AVC only)")
    packet_type = payload[1]
    if packet_type == 0:
        return "config", False
    if packet_type == 2:
        return "eos", False
    if packet_type != 1 or len(payload) < 5:
        raise FlvError(f"unsupported AVC packet type {packet_type}")
    offset = 5  # AVCPacketType + CompositionTime
    has_idr = False
    while offset + 4 <= len(payload):
        nalu_len = int.from_bytes(payload[offset : offset + 4], "big")
        offset += 4
        if nalu_len <= 0 or offset + nalu_len > len(payload):
            raise FlvError("malformed AVC NALU length in FLV tag")
        nalu_type = payload[offset] & 0x1F
        if nalu_type == 5:
            has_idr = True
        offset += nalu_len
    if offset != len(payload):
        raise FlvError("trailing bytes after AVC NALU list")
    if frame_type == 1 and has_idr:
        return "keyframe", True
    return "inter", False


def classify_audio(payload: bytes):
    if not payload:
        raise FlvError("empty FLV audio tag")
    sound_format = payload[0] >> 4
    if sound_format != 10:
        raise FlvError(f"unsupported FLV audio format id {sound_format} (AAC only)")
    if len(payload) < 2:
        raise FlvError("short AAC FLV tag")
    if payload[1] == 0:
        return "config"
    if payload[1] == 1:
        return "frame"
    raise FlvError(f"unsupported AAC packet type {payload[1]}")


class PartWriter:
    def __init__(
        self,
        path: Path,
        index: int,
        start_ts: int,
        flags: int,
        video_config,
        audio_config,
        metadata_reserve: int,
    ):
        self.path = path
        self.index = index
        self.start_ts = start_ts
        self.flags = flags
        self.metadata_reserve = metadata_reserve
        self.bytes_written = 0
        self.tags_written = 0
        self.media_tags = 0
        self.last_ts = 0
        self.clamped_tags = 0
        self.fh = path.open("w+b")
        header = b"FLV\x01" + bytes([flags]) + struct.pack(">I", 9) + (0).to_bytes(4, "big")
        self._raw(header)
        meta = build_metadata(0.0, 0, flags, metadata_reserve)
        self._raw(tag_bytes(18, 0, meta))
        for config in (video_config, audio_config):
            if config is not None:
                self._raw(tag_bytes(config[0], 0, config[2]))
                self.tags_written += 1

    def _raw(self, data: bytes) -> None:
        self.fh.write(data)
        self.bytes_written += len(data)

    def write_tag(self, tag_type: int, timestamp: int, payload: bytes) -> None:
        relative = timestamp - self.start_ts
        if relative < 0:
            relative = 0
            self.clamped_tags += 1
        self._raw(tag_bytes(tag_type, relative, payload))
        self.tags_written += 1
        self.last_ts = max(self.last_ts, relative)

    def close(self) -> float:
        self.fh.flush()
        duration = self.last_ts / 1000.0
        meta = build_metadata(duration, self.bytes_written, self.flags, self.metadata_reserve)
        self.fh.seek(METADATA_OFFSET)
        self.fh.write(meta)
        self.fh.flush()
        actual_size = os.fstat(self.fh.fileno()).st_size
        self.fh.close()
        if actual_size != self.bytes_written:
            raise FlvError(
                f"{self.path.name}: byte counter {self.bytes_written} != file size {actual_size}"
            )
        return duration


def remux_part(ffmpeg: str, source: Path, destination: Path, target: str) -> dict:
    args = [
        ffmpeg,
        "-hide_banner",
        "-nostdin",
        "-y",
        "-v",
        "error",
        "-i",
        str(source),
        "-map",
        "0:v:0",
        "-map",
        "0:a:0?",
        "-c",
        "copy",
    ]
    if target == "ts":
        args += ["-f", "mpegts"]
    elif target == "mkv":
        args += ["-f", "matroska"]
    elif target == "mp4":
        args += ["-movflags", "+faststart", "-f", "mp4"]
    else:
        raise FlvError(f"no remux recipe for target {target}")
    args.append(str(destination))
    started = time.perf_counter()
    completed = subprocess.run(args, capture_output=True, text=True)
    elapsed = time.perf_counter() - started
    if completed.returncode != 0:
        raise FlvError(
            f"remux failed ({completed.returncode}) for {source.name} -> {destination.name}: "
            + completed.stderr.strip()
        )
    return {
        "command": args,
        "elapsed_ms": round(elapsed * 1000, 2),
        "stderr": completed.stderr.strip(),
        "size": destination.stat().st_size,
    }


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ffmpeg", required=True)
    parser.add_argument("--input", required=True, help="local path or URL for FFmpeg -i")
    parser.add_argument("--output-dir", required=True)
    parser.add_argument("--base", default="segment")
    parser.add_argument("--target", choices=["flv", "ts", "mkv", "mp4"], default="flv")
    parser.add_argument("--time", type=float, default=0.0, help="rotation target in seconds")
    parser.add_argument("--size", type=int, default=0, help="rotation target in bytes")
    parser.add_argument(
        "--metadata-reserve",
        type=int,
        default=512,
        help="fixed onMetaData tag payload size in each FLV part",
    )
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    ffmpeg = str(Path(args.ffmpeg).resolve())
    output_dir = Path(args.output_dir).resolve()
    output_dir.mkdir(parents=True, exist_ok=True)
    intermediate_dir = output_dir / "_intermediate"
    if args.target != "flv":
        intermediate_dir.mkdir(exist_ok=True)
    time_ms = args.time * 1000.0
    started = time.perf_counter()

    ffmpeg_cmd = [
        ffmpeg,
        "-hide_banner",
        "-nostdin",
        "-v",
        "warning",
        "-i",
        args.input,
        "-map",
        "0:v:0",
        "-map",
        "0:a:0?",
        "-c",
        "copy",
        "-f",
        "flv",
        "-flvflags",
        "no_duration_filesize",
        "pipe:1",
    ]
    ffmpeg_log_path = output_dir / "ffmpeg.flv-pipe.log"
    ffmpeg_log = ffmpeg_log_path.open("w", encoding="utf-8")
    proc = subprocess.Popen(
        ffmpeg_cmd,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=ffmpeg_log,
    )
    assert proc.stdout is not None

    summary = {
        "input": args.input,
        "target": args.target,
        "time_target_seconds": args.time,
        "size_target_bytes": args.size,
        "ffmpeg_pipe_command": ffmpeg_cmd,
        "output_dir": str(output_dir),
        "parts": [],
        "remuxes": [],
        "status": "starting",
    }
    parts = []
    current: PartWriter | None = None
    video_config = None
    audio_config = None
    flags = 0
    ignored_script_tags = 0
    total_keyframes = 0
    part_index = 0
    close_reason = None

    def final_path(index: int) -> Path:
        extension = args.target
        return output_dir / f"{args.base}_part{index:03d}.{extension}"

    def close_current(reason: str) -> None:
        nonlocal current, close_reason, part_index
        if current is None:
            return
        duration = current.close()
        info = {
            "index": current.index,
            "file": str(current.path),
            "bytes": current.bytes_written,
            "start_timestamp_ms": current.start_ts,
            "last_relative_timestamp_ms": current.last_ts,
            "duration_from_last_tag_seconds": round(duration, 3),
            "tags": current.tags_written,
            "media_tags": current.media_tags,
            "clamped_tags": current.clamped_tags,
            "close_reason": reason,
        }
        if args.target != "flv":
            destination = final_path(current.index)
            remux = remux_part(ffmpeg, current.path, destination, args.target)
            info["remuxed_file"] = str(destination)
            info["remuxed_bytes"] = destination.stat().st_size
            info["remux_elapsed_ms"] = remux["elapsed_ms"]
            summary["remuxes"].append({"part": current.index, **remux})
        parts.append(info)
        close_reason = reason
        current = None
        part_index += 1

    def open_part(timestamp: int) -> None:
        nonlocal current
        index = part_index
        path = (
            final_path(index)
            if args.target == "flv"
            else intermediate_dir / f"{args.base}_part{index:03d}.flv"
        )
        current = PartWriter(
            path=path,
            index=index,
            start_ts=timestamp,
            flags=flags,
            video_config=video_config,
            audio_config=audio_config,
            metadata_reserve=args.metadata_reserve,
        )

    def rotation_reason(timestamp: int) -> str:
        if current is None:
            return ""
        reasons = []
        if time_ms > 0 and (timestamp - current.start_ts) >= time_ms:
            reasons.append("time")
        if args.size > 0 and current.bytes_written >= args.size:
            reasons.append("size")
        return "+".join(reasons)

    try:
        source_header = read_exact(proc.stdout, 9)
        if source_header[:3] != b"FLV" or source_header[3] != 1:
            raise FlvError("FFmpeg pipe is not a version-1 FLV stream")
        flags = source_header[4]
        data_offset = int.from_bytes(source_header[5:9], "big")
        if data_offset < 9:
            raise FlvError(f"invalid FLV data offset {data_offset}")
        skip = read_exact(proc.stdout, data_offset - 9)
        if any(skip):
            raise FlvError("non-zero extension bytes after FLV header are unsupported")
        if int.from_bytes(read_exact(proc.stdout, 4), "big") != 0:
            raise FlvError("unexpected first PreviousTagSize in FLV pipe")

        # Consume metadata/config tags until the first video keyframe. FFmpeg
        # commonly emits one or more audio frames before the first video
        # keyframe; buffer them so the first part can start at the earliest
        # audio timestamp instead of dropping a few milliseconds of sound.
        early_audio = []
        while True:
            item = read_tag(proc.stdout)
            if item is None:
                raise FlvError("FLV pipe ended before the first video keyframe")
            tag_type, timestamp, payload = item
            if tag_type == 18:
                ignored_script_tags += 1
                continue
            if tag_type == 9:
                kind, _ = classify_video(payload)
                if kind == "config":
                    video_config = (9, 0, payload)
                    continue
                if kind == "keyframe":
                    first_tag = (tag_type, timestamp, payload)
                    break
                raise FlvError(f"unexpected {kind} video tag before first keyframe")
            if tag_type == 8:
                if classify_audio(payload) == "config":
                    audio_config = (8, 0, payload)
                    continue
                early_audio.append((timestamp, payload))
                continue
            raise FlvError(f"unsupported FLV tag type {tag_type} before first keyframe")

        first_part_ts = min([first_tag[1]] + [item[0] for item in early_audio])
        open_part(first_part_ts)
        assert current is not None
        for early_ts, early_payload in early_audio:
            current.write_tag(8, early_ts, early_payload)
            current.media_tags += 1
        current.write_tag(first_tag[0], first_tag[1], first_tag[2])
        current.media_tags += 1
        total_keyframes += 1

        while True:
            item = read_tag(proc.stdout)
            if item is None:
                break
            tag_type, timestamp, payload = item
            if tag_type == 18:
                ignored_script_tags += 1
                continue
            if tag_type == 9:
                kind, _ = classify_video(payload)
                if kind == "config":
                    video_config = (9, 0, payload)
                elif kind == "keyframe":
                    total_keyframes += 1
                    reason = rotation_reason(timestamp)
                    if reason:
                        assert current is not None
                        close_current(reason)
                        open_part(timestamp)
                # A mid-stream config update belongs to the current part and
                # becomes the prefix for later parts.
            elif tag_type == 8:
                if classify_audio(payload) == "config":
                    audio_config = (8, 0, payload)
            else:
                raise FlvError(f"unsupported FLV tag type {tag_type}")

            assert current is not None
            current.write_tag(tag_type, timestamp, payload)
            if tag_type != 18 and not (
                (tag_type == 9 and classify_video(payload)[0] == "config")
                or (tag_type == 8 and classify_audio(payload) == "config")
            ):
                current.media_tags += 1

        close_current("eof")
        proc.stdout.close()
        pipe_rc = proc.wait()
        ffmpeg_log.close()
        if pipe_rc != 0:
            tail = ffmpeg_log_path.read_text(encoding="utf-8", errors="replace")[-2000:]
            raise FlvError(f"FFmpeg FLV pipe exited {pipe_rc}: {tail}")
        summary["ffmpeg_pipe_exit"] = pipe_rc
        summary["parts"] = parts
        summary["part_count"] = len(parts)
        summary["total_keyframes"] = total_keyframes
        summary["ignored_source_script_tags"] = ignored_script_tags
        summary["elapsed_seconds"] = round(time.perf_counter() - started, 3)
        summary["status"] = "ok"
    except BaseException as exc:
        summary["status"] = "error"
        summary["error"] = str(exc)
        if current is not None:
            try:
                current.fh.close()
            except Exception:
                pass
        if proc.poll() is None:
            proc.kill()
        try:
            proc.wait(timeout=5)
        except Exception:
            pass
        if not ffmpeg_log.closed:
            ffmpeg_log.close()
        (output_dir / "summary.json").write_text(
            json.dumps(summary, indent=2, ensure_ascii=False), encoding="utf-8"
        )
        print(json.dumps(summary, indent=2, ensure_ascii=False), file=sys.stderr)
        return 1

    summary_path = output_dir / "summary.json"
    summary_path.write_text(
        json.dumps(summary, indent=2, ensure_ascii=False), encoding="utf-8"
    )
    print(json.dumps(summary, indent=2, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    sys.exit(main())
