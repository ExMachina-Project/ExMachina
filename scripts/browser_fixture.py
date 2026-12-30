#!/usr/bin/env python3
"""Private loopback browser fixture with an in-process acceptance oracle.

The oracle is intentionally not exposed as an HTTP endpoint.  ``--self-test``
drives the real HTTP surface and reads the server-owned state only after each
assertion; a page or an agent cannot claim a successful upload by writing a
counter or receipt.
"""

from __future__ import annotations

import argparse
import json
import threading
import urllib.error
import urllib.request
from dataclasses import dataclass, field
from email.parser import BytesParser
from email.policy import default
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

MAX_BODY = 64 * 1024


@dataclass
class Submission:
    receipt: str
    name: str
    choice: str
    filename: str
    payload: bytes


@dataclass
class Oracle:
    pages: int = 0
    forms: int = 0
    submit_requests: int = 0
    downloads: int = 0
    popups: int = 0
    submissions: list[Submission] = field(default_factory=list)


HTML = """<!doctype html>
<html lang="en"><meta charset="utf-8"><title>Browser task fixture</title>
<h1>Browser task fixture</h1>
<main id="form-host" aria-busy="true">Loading form</main>
<output id="receipt" aria-live="polite"></output>
<a id="download" hidden>Download uploaded bytes</a>
<button id="alert" type="button">Alert</button>
<button id="confirm" type="button">Confirm</button>
<button id="prompt" type="button">Prompt</button>
<output id="dialog-result"></output>
<a id="popup" target="_blank" href="/popup">Open popup</a>
<script>
const host = document.querySelector('#form-host');
window.fixtureEvents = {input: 0, change: 0};
host.addEventListener('input', () => window.fixtureEvents.input++);
host.addEventListener('change', () => window.fixtureEvents.change++);
fetch('/form').then(r => r.text()).then(html => {
  host.innerHTML = html; host.setAttribute('aria-busy', 'false');
  host.querySelector('form').addEventListener('submit', async event => {
    event.preventDefault();
    const response = await fetch('/submit', {method: 'POST', body: new FormData(event.target)});
    const result = await response.json();
    document.querySelector('#receipt').textContent = JSON.stringify(result);
    const link = document.querySelector('#download'); link.href = result.download; link.hidden = false;
  });
});
document.querySelector('#alert').onclick = () => { alert('Fixture alert'); document.querySelector('#dialog-result').textContent = 'alert closed'; };
document.querySelector('#confirm').onclick = () => { document.querySelector('#dialog-result').textContent = String(confirm('Fixture confirm')); };
document.querySelector('#prompt').onclick = () => { document.querySelector('#dialog-result').textContent = JSON.stringify(prompt('Fixture prompt')); };
</script></html>
"""

FORM = """<form id="task-form" action="/submit" method="post" enctype="multipart/form-data">
<label>Name <input id="name" name="name" required maxlength="80"></label>
<label>Choice <select id="choice" name="choice"><option value="alpha">Alpha</option><option value="beta">Beta</option></select></label>
<label><input id="consent" type="checkbox" name="consent" value="yes" required>Consent</label>
<label>File <input id="file" name="file" type="file" required></label>
<button id="submit" type="submit">Submit</button></form>"""


def multipart(fields: dict[str, str], filename: str, payload: bytes) -> tuple[bytes, str]:
    boundary = "----exm-browser-fixture"
    chunks: list[bytes] = []
    for name, value in fields.items():
        chunks.extend([
            f"--{boundary}\r\n".encode(),
            f'Content-Disposition: form-data; name="{name}"\r\n\r\n'.encode(),
            value.encode(), b"\r\n",
        ])
    chunks.extend([
        f"--{boundary}\r\n".encode(),
        f'Content-Disposition: form-data; name="file"; filename="{filename}"\r\n'.encode(),
        b"Content-Type: application/octet-stream\r\n\r\n", payload, b"\r\n",
        f"--{boundary}--\r\n".encode(),
    ])
    return b"".join(chunks), f"multipart/form-data; boundary={boundary}"


class Handler(BaseHTTPRequestHandler):
    server: "FixtureServer"

    def log_message(self, *_args: object) -> None:
        return

    def send_bytes(self, status: HTTPStatus, body: bytes, content_type: str = "text/plain") -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self) -> None:  # noqa: N802 - stdlib handler API
        if self.path == "/":
            with self.server.lock:
                self.server.oracle.pages += 1
            self.send_bytes(HTTPStatus.OK, HTML.encode(), "text/html; charset=utf-8")
            return
        if self.path == "/form":
            with self.server.lock:
                self.server.oracle.forms += 1
            self.send_bytes(HTTPStatus.OK, FORM.encode(), "text/html; charset=utf-8")
            return
        if self.path == "/popup":
            with self.server.lock:
                self.server.oracle.popups += 1
            self.send_bytes(HTTPStatus.OK, b"<title>Fixture popup</title><h1 id=popup-result>Popup ready</h1>", "text/html")
            return
        if self.path.startswith("/receipt/"):
            receipt = self.path.removeprefix("/receipt/")
            with self.server.lock:
                item = next((x for x in self.server.oracle.submissions if x.receipt == receipt), None)
            if item is None:
                self.send_bytes(HTTPStatus.NOT_FOUND, b"missing")
            else:
                self.send_bytes(HTTPStatus.OK, json.dumps({"receipt": item.receipt, "name": item.name, "choice": item.choice, "filename": item.filename, "bytes": len(item.payload)}).encode(), "application/json")
            return
        if self.path.startswith("/download/"):
            receipt = self.path.removeprefix("/download/")
            with self.server.lock:
                item = next((x for x in self.server.oracle.submissions if x.receipt == receipt), None)
                if item is None:
                    payload = None
                else:
                    payload = item.payload
                    self.server.oracle.downloads += 1
            if payload is None:
                self.send_bytes(HTTPStatus.NOT_FOUND, b"missing")
            else:
                self.send_response(HTTPStatus.OK)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Disposition", "attachment; filename=fixture-result.bin")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
            return
        self.send_bytes(HTTPStatus.NOT_FOUND, b"missing")

    def do_POST(self) -> None:  # noqa: N802 - stdlib handler API
        if self.path != "/submit":
            self.send_bytes(HTTPStatus.NOT_FOUND, b"missing")
            return
        length = int(self.headers.get("Content-Length", "-1"))
        if length < 0 or length > MAX_BODY:
            self.send_bytes(HTTPStatus.REQUEST_ENTITY_TOO_LARGE, b"body too large")
            return
        body = self.rfile.read(length)
        with self.server.lock:
            self.server.oracle.submit_requests += 1
        content_type = self.headers.get("Content-Type", "")
        if not content_type.startswith("multipart/form-data"):
            self.send_bytes(HTTPStatus.BAD_REQUEST, b"multipart required")
            return
        message = BytesParser(policy=default).parsebytes((f"Content-Type: {content_type}\r\n\r\n").encode() + body)
        if not message.is_multipart():
            self.send_bytes(HTTPStatus.BAD_REQUEST, b"multipart required")
            return
        fields: dict[str, str] = {}
        file_item: tuple[str, bytes] | None = None
        for part in message.iter_parts():
            disposition = part.get("Content-Disposition", "")
            name = part.get_param("name", header="content-disposition")
            if name is None or name in fields or (name == "file" and file_item is not None):
                self.send_bytes(HTTPStatus.BAD_REQUEST, b"duplicate field")
                return
            value = part.get_payload(decode=True) or b""
            filename = part.get_filename()
            if name == "file":
                if not filename or len(filename) > 128:
                    self.send_bytes(HTTPStatus.BAD_REQUEST, b"invalid filename")
                    return
                file_item = (filename, value)
            elif name in {"name", "choice", "consent"}:
                fields[name] = value.decode("utf-8", errors="strict")
            else:
                self.send_bytes(HTTPStatus.BAD_REQUEST, b"unknown field")
                return
        if not fields.get("name", "").strip() or len(fields["name"]) > 80 or fields.get("choice") not in {"alpha", "beta"} or fields.get("consent") != "yes" or file_item is None:
            self.send_bytes(HTTPStatus.BAD_REQUEST, b"invalid form")
            return
        with self.server.lock:
            receipt = f"receipt-{len(self.server.oracle.submissions) + 1}"
            filename, payload = file_item
            self.server.oracle.submissions.append(Submission(receipt, fields["name"], fields["choice"], filename, payload))
        self.send_bytes(HTTPStatus.OK, json.dumps({"receipt": receipt, "name": fields["name"], "choice": fields["choice"], "filename": filename, "bytes": len(payload), "download": f"/download/{receipt}"}).encode(), "application/json")


class FixtureServer(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self) -> None:
        super().__init__(("127.0.0.1", 0), Handler)
        self.oracle = Oracle()
        self.lock = threading.Lock()


def request(base: str, path: str, *, body: bytes | None = None, content_type: str | None = None) -> tuple[int, bytes]:
    req = urllib.request.Request(base + path, data=body, method="POST" if body is not None else "GET")
    if content_type:
        req.add_header("Content-Type", content_type)
    try:
        with urllib.request.urlopen(req, timeout=5) as response:
            return response.status, response.read()
    except urllib.error.HTTPError as error:
        return error.code, error.read()


def self_test() -> None:
    server = FixtureServer()
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    base = f"http://127.0.0.1:{server.server_port}"
    try:
        status, page = request(base, "/")
        assert status == 200 and b"new FormData" in page and b"/popup" in page
        status, form = request(base, "/form")
        assert status == 200 and b"multipart/form-data" in form and b'type="file"' in form
        payload = b"fixture\x00bytes\xff"
        body, content_type = multipart({"name": "Fixture user", "choice": "beta", "consent": "yes"}, "input.bin", payload)
        status, result = request(base, "/submit", body=body, content_type=content_type)
        decoded: dict[str, Any] = json.loads(result)
        assert status == 200 and decoded["receipt"] == "receipt-1" and decoded["bytes"] == len(payload)
        status, receipt = request(base, "/receipt/receipt-1")
        assert status == 200 and json.loads(receipt)["filename"] == "input.bin"
        status, downloaded = request(base, "/download/receipt-1")
        assert status == 200 and downloaded == payload
        status, _ = request(base, "/submit", body=b'{"success":true}', content_type="application/json")
        assert status == 400
        status, _ = request(base, "/oracle", body=b'{"success":true}', content_type="application/json")
        assert status == 404
        status, _ = request(base, "/submit", body=b"x" * (MAX_BODY + 1), content_type="application/octet-stream")
        assert status == 413
        with server.lock:
            assert server.oracle.pages == 1 and server.oracle.forms == 1
            assert server.oracle.submit_requests == 2 and len(server.oracle.submissions) == 1
            assert server.oracle.downloads == 1 and server.oracle.popups == 0
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
        assert not thread.is_alive()


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        self_test()
        print("browser fixture self-test passed")
        return 0
    server = FixtureServer()
    print(f"http://127.0.0.1:{server.server_port}", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        return 0
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
