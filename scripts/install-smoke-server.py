#!/usr/bin/env python3
"""Local mock server for scripts/install-smoke.sh.

Serves a local release mirror (install.sh, tarball + .sha256), small model
fixtures, an OpenAI-compatible SSE LLM mock, and the minimal STT/TTS endpoints
needed by the installer preflight and the installed daemon smoke turn.
"""

from __future__ import annotations

import argparse
import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlparse


class State:
    def __init__(self, args: argparse.Namespace) -> None:
        self.args = args
        self.log_path = Path(args.log)
        self.lock = threading.Lock()

    def log(self, line: str) -> None:
        with self.lock:
            with self.log_path.open("a", encoding="utf-8") as handle:
                handle.write(line + "\n")


def make_handler(state: State):
    class Handler(BaseHTTPRequestHandler):
        server_version = "SeneschalInstallSmokeMock/1.0"

        def log_message(self, fmt, *args):  # silence stderr access logs
            return

        def _send(self, status: int, content_type: str, body: bytes) -> None:
            self.send_response(status)
            self.send_header("Content-Type", content_type)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def _send_json(self, value) -> None:
            self._send(200, "application/json", json.dumps(value).encode("utf-8"))

        def _send_file(self, path: Path) -> None:
            if not path.is_file():
                self._send(404, "text/plain", f"not found: {path.name}".encode())
                return
            self._send(200, "application/octet-stream", path.read_bytes())

        def _read_body(self) -> bytes:
            length = int(self.headers.get("Content-Length", "0") or "0")
            return self.rfile.read(length) if length > 0 else b""

        def do_GET(self) -> None:  # noqa: N802
            parsed = urlparse(self.path)
            path = parsed.path
            state.log(f"GET {path}")
            args = state.args

            if path in {
                "/releases/latest/download/install.sh",
                f"/releases/download/{args.tag}/install.sh",
            }:
                self._send_file(Path(args.install_sh))
                return

            if path == f"/releases/download/{args.tag}/seneschal-{args.triple}.tar.gz":
                self._send_file(Path(args.release_dir) / f"seneschal-{args.triple}.tar.gz")
                return

            if path == f"/releases/download/{args.tag}/seneschal-{args.triple}.tar.gz.sha256":
                self._send_file(
                    Path(args.release_dir) / f"seneschal-{args.triple}.tar.gz.sha256"
                )
                return

            if path.startswith("/fixtures/"):
                self._send_file(Path(args.fixtures_dir) / path.removeprefix("/fixtures/"))
                return

            if path in {"/llm/v1/models", "/stt/v1/models"}:
                self._send_json({"object": "list", "data": [{"id": "mock-model"}]})
                return

            if path == "/tts/v1/models":
                self._send_json(
                    {
                        "object": "list",
                        "data": [
                            {
                                "id": "mock-tts",
                                "capability": "speech",
                                "voices": ["vivian"],
                            }
                        ],
                    }
                )
                return

            if path == "/tts/v1/audio/voices":
                self._send_json({"voices": ["vivian"], "uploaded_voices": []})
                return

            self._send(404, "text/plain", f"unknown path: {path}".encode())

        def do_POST(self) -> None:  # noqa: N802
            parsed = urlparse(self.path)
            path = parsed.path
            body = self._read_body()
            state.log(f"POST {path} body={body[:400]!r}")

            if path == "/llm/v1/chat/completions":
                events = [
                    {"choices": [{"delta": {"content": "Respuesta "}, "finish_reason": None}]},
                    {"choices": [{"delta": {"content": "simulada."}, "finish_reason": "stop"}]},
                ]
                chunks = [
                    "data: " + json.dumps(event, ensure_ascii=False) + "\n\n"
                    for event in events
                ]
                chunks.append("data: [DONE]\n\n")
                payload = "".join(chunks).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-cache")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
                return

            if path == "/tts/v1/audio/speech":
                # 0.1 s of 16-bit mono silence at 24 kHz.
                self._send(200, "audio/pcm", b"\x00" * 4800)
                return

            self._send(404, "text/plain", f"unknown path: {path}".encode())

    return Handler


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--port-file", required=True)
    parser.add_argument("--log", required=True)
    parser.add_argument("--release-dir", required=True)
    parser.add_argument("--fixtures-dir", required=True)
    parser.add_argument("--install-sh", required=True)
    parser.add_argument("--triple", required=True)
    parser.add_argument("--tag", required=True)
    args = parser.parse_args()

    state = State(args)
    server = ThreadingHTTPServer(("127.0.0.1", 0), make_handler(state))
    Path(args.port_file).write_text(str(server.server_address[1]), encoding="utf-8")
    try:
        server.serve_forever(poll_interval=0.1)
    finally:
        server.server_close()


if __name__ == "__main__":
    main()
