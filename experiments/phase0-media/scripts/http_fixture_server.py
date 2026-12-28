#!/usr/bin/env python3
"""Loopback-only static fixture server for the Phase-0 media spike.

The server exists so FFmpeg/mesio tests do not depend on a public network.
It writes its actual listening port to a file (useful with --port 0), logs
every request as one JSON line, and can require a test header on /protected/.
"""

from __future__ import annotations

import argparse
import http.server
import json
import os
import pathlib
import sys
import threading
import time
import urllib.parse


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser()
    parser.add_argument("--root", required=True, help="directory to serve")
    parser.add_argument("--port", type=int, default=0)
    parser.add_argument("--port-file", required=True)
    parser.add_argument("--log", required=True, help="JSONL request log")
    parser.add_argument("--auth-token", default="phase0-secret")
    parser.add_argument(
        "--auth-header", default="X-Phase0-Auth", help="header required on /protected/"
    )
    return parser.parse_args()


ARGS = parse_args()
ROOT = pathlib.Path(ARGS.root).resolve()
LOG_PATH = pathlib.Path(ARGS.log).resolve()
LOG_LOCK = threading.Lock()
LOG_PATH.parent.mkdir(parents=True, exist_ok=True)
LOG_PATH.write_text("", encoding="utf-8")


class Handler(http.server.SimpleHTTPRequestHandler):
    server_version = "Phase0Fixture/1.0"
    protocol_version = "HTTP/1.0"

    def __init__(self, *args, **kwargs):
        super().__init__(*args, directory=str(ROOT), **kwargs)

    def _record(self) -> None:
        entry = {
            "time": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
            "method": self.command,
            "path": self.path,
            "client": self.client_address[0],
            "headers": {k.lower(): v for k, v in self.headers.items()},
        }
        with LOG_LOCK, LOG_PATH.open("a", encoding="utf-8") as fh:
            fh.write(json.dumps(entry, ensure_ascii=False) + "\n")
            fh.flush()

    def _protected(self) -> bool:
        parsed = urllib.parse.urlsplit(self.path)
        return parsed.path.startswith("/protected/")

    def _ensure_authorized(self) -> bool:
        if self._protected():
            supplied = self.headers.get(ARGS.auth_header)
            if supplied != ARGS.auth_token:
                self.send_error(403, "missing or wrong test header")
                return False
        return True

    def _rewrite_protected_path(self) -> None:
        if self._protected():
            parsed = urllib.parse.urlsplit(self.path)
            self.path = "/" + parsed.path[len("/protected/") :]
            if parsed.query:
                self.path += "?" + parsed.query

    def do_GET(self) -> None:  # noqa: N802
        self._record()
        if not self._ensure_authorized():
            return
        self._rewrite_protected_path()
        super().do_GET()

    def do_HEAD(self) -> None:  # noqa: N802
        self._record()
        if not self._ensure_authorized():
            return
        self._rewrite_protected_path()
        super().do_HEAD()

    def log_message(self, fmt: str, *args) -> None:
        # Keep stderr quiet; request details are in the JSONL log.
        pass


def main() -> int:
    server = http.server.ThreadingHTTPServer(("127.0.0.1", ARGS.port), Handler)
    port_file = pathlib.Path(ARGS.port_file).resolve()
    port_file.parent.mkdir(parents=True, exist_ok=True)
    port_file.write_text(str(server.server_address[1]), encoding="ascii")
    print(f"serving {ROOT} on http://127.0.0.1:{server.server_address[1]}/", flush=True)
    try:
        server.serve_forever(poll_interval=0.1)
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
