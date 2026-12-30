#!/usr/bin/env python3
"""Minimal loopback-only CDP stand-in for Rust browser lifecycle tests."""

from __future__ import annotations

import base64
import hashlib
import json
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


def receive_exact(stream, size: int) -> bytes:
    chunks = bytearray()
    while len(chunks) < size:
        block = stream.recv(size - len(chunks))
        if not block:
            raise EOFError("websocket client disconnected")
        chunks.extend(block)
    return bytes(chunks)


def send_frame(stream, payload: bytes, opcode: int = 1) -> None:
    if len(payload) < 126:
        header = bytes([0x80 | opcode, len(payload)])
    elif len(payload) <= 0xFFFF:
        header = bytes([0x80 | opcode, 126]) + len(payload).to_bytes(2, "big")
    else:
        header = bytes([0x80 | opcode, 127]) + len(payload).to_bytes(8, "big")
    stream.sendall(header + payload)


def send_json(stream, payload: dict[str, object]) -> None:
    send_frame(stream, json.dumps(payload, separators=(",", ":")).encode())


class Server(ThreadingHTTPServer):
    daemon_threads = True


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self) -> None:
        if self.path == "/json/version":
            body = json.dumps(
                {
                    "webSocketDebuggerUrl": f"ws://127.0.0.1:{self.server.server_port}/devtools/browser/fake"
                }
            ).encode()
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(body)
            return

        if not self.path.startswith("/devtools/browser/"):
            self.send_error(404)
            return
        key = self.headers.get("Sec-WebSocket-Key")
        if not key:
            self.send_error(400)
            return
        accept = base64.b64encode(
            hashlib.sha1(
                (key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()
            ).digest()
        ).decode()
        self.send_response_only(101, "Switching Protocols")
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", accept)
        self.end_headers()
        self.wfile.flush()
        stream = self.connection
        batch: list[dict[str, object]] = []
        download_cancels: list[str] = []
        download_behavior = "deny"
        try:
            while True:
                first, second = receive_exact(stream, 2)
                opcode = first & 0x0F
                length = second & 0x7F
                if length == 126:
                    length = int.from_bytes(receive_exact(stream, 2), "big")
                elif length == 127:
                    length = int.from_bytes(receive_exact(stream, 8), "big")
                mask = receive_exact(stream, 4) if second & 0x80 else b""
                payload = receive_exact(stream, length)
                if mask:
                    payload = bytes(byte ^ mask[index % 4] for index, byte in enumerate(payload))
                if opcode == 8:
                    return
                request = json.loads(payload)
                method = request.get("method")
                if method == "Fixture.disconnect":
                    return
                if method == "Fixture.sideEffect.disconnect":
                    send_json(stream, {"method": "Fixture.sideEffect", "params": {
                        "kind": request.get("params", {}).get("kind", "submit"),
                        "count": 1,
                    }})
                    self.close_connection = True
                    return
                if method in ("Fixture.batch.first", "Fixture.batch.second"):
                    batch.append(request)
                    if len(batch) < 2:
                        continue
                    send_json(
                        stream,
                        {
                            "method": "Fixture.interleaved",
                            "params": {"position": "before-responses"},
                        },
                    )
                    # Deliberately return the second request first. Response
                    # correlation must not depend on command send order.
                    for item in reversed(batch):
                        send_json(
                            stream,
                            {
                                "id": item["id"],
                                "result": {"method": item["method"]},
                            },
                        )
                    batch.clear()
                    continue
                if method == "Fixture.events":
                    count = int(request.get("params", {}).get("count", 0))
                    for index in range(count):
                        send_json(
                            stream,
                            {"method": "Fixture.flood", "params": {"index": index}},
                        )
                    send_json(stream, {"id": request["id"], "result": {"sent": count}})
                    continue
                if method == "Fixture.downloadEvents":
                    for event in request.get("params", {}).get("events", []):
                        send_json(stream, event)
                    send_json(stream, {"id": request["id"], "result": {}})
                    continue
                if method == "Browser.setDownloadBehavior":
                    download_behavior = request.get("params", {}).get("behavior", "deny")
                if method == "Browser.cancelDownload":
                    guid = request.get("params", {}).get("guid", "")
                    download_cancels.append(guid)
                    send_json(stream, {"method": "Browser.downloadProgress", "params": {
                        "guid": guid, "receivedBytes": 0, "totalBytes": 0, "state": "canceled",
                    }})
                if method == "Fixture.downloadControls":
                    send_json(stream, {"id": request["id"], "result": {
                        "cancels": download_cancels, "behavior": download_behavior,
                    }})
                    continue
                if method == "Fixture.hang":
                    continue
                if method in ("Fixture.wait.first", "Fixture.wait.second"):
                    batch.append(request)
                    if len(batch) == 2:
                        # We have upgraded this HTTP handler to WebSocket; stop
                        # the BaseHTTPRequestHandler keep-alive loop as well.
                        self.close_connection = True
                        return
                    continue
                result: dict[str, object] = {}
                if method == "Target.createTarget":
                    result = {"targetId": "fixture-target"}
                elif method == "Target.attachToTarget":
                    result = {"sessionId": "fixture-session"}
                send_json(stream, {"id": request["id"], "result": result})
        except (EOFError, ConnectionError, OSError):
            return

    def log_message(self, *_args: object) -> None:
        return


def main() -> None:
    Server(("127.0.0.1", int(sys.argv[1])), Handler).serve_forever()


if __name__ == "__main__":
    main()
