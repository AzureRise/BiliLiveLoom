#!/usr/bin/env python3
"""Print basic FLV header/tag layout; useful for spotting Enhanced-FLV tags."""

from __future__ import annotations

import json
import sys
from pathlib import Path


def main() -> int:
    for argument in sys.argv[1:]:
        path = Path(argument)
        data = path.read_bytes()
        header = data[:9]
        if header[:3] != b"FLV" or header[3] != 1:
            print(json.dumps({"file": str(path), "error": "not FLV v1"}))
            continue
        data_offset = int.from_bytes(header[5:9], "big")
        offset = data_offset + 4  # skip PreviousTagSize0
        tags = []
        first_video = None
        while offset + 11 <= len(data) and len(tags) < 12:
            tag_type = data[offset]
            size = int.from_bytes(data[offset + 1 : offset + 4], "big")
            timestamp = int.from_bytes(data[offset + 4 : offset + 7], "big") | (
                data[offset + 7] << 24
            )
            payload = data[offset + 11 : offset + 11 + size]
            entry = {
                "offset": offset,
                "type": tag_type,
                "size": size,
                "timestamp": timestamp,
            }
            if tag_type == 9 and first_video is None:
                first_video = payload[:16].hex()
                entry["payload_head_hex"] = first_video
                entry["enhanced_rtmp_bit"] = bool(payload and payload[0] & 0x80)
                entry["fourcc"] = (
                    payload[1:5].decode("ascii", errors="replace")
                    if entry["enhanced_rtmp_bit"] and len(payload) >= 5
                    else None
                )
            tags.append(entry)
            offset += 11 + size + 4
        result = {
            "file": str(path),
            "bytes": len(data),
            "flags": header[4],
            "data_offset": data_offset,
            "tags_head": tags,
        }
        print(json.dumps(result, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
