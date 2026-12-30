#!/usr/bin/env python3
"""Run the task-owned HTTP fixture and publish a read-only acceptance snapshot."""

from __future__ import annotations

import dataclasses
import hashlib
import json
import os
import signal
import threading
import time
from pathlib import Path

from browser_fixture import FixtureServer


server = FixtureServer()
stopping = threading.Event()
snapshot = Path("/tmp/browser-oracle.json")


def publish() -> None:
    with server.lock:
        oracle = dataclasses.asdict(server.oracle)
    submissions = []
    for item in oracle.pop("submissions"):
        payload = item["payload"]
        submissions.append(
            {
                "receipt": item["receipt"],
                "name": item["name"],
                "choice": item["choice"],
                "filename": item["filename"],
                "bytes": len(payload),
                "sha256": hashlib.sha256(payload).hexdigest(),
                "hex": payload.hex(),
            }
        )
    data = json.dumps({**oracle, "submissions": submissions}, sort_keys=True)
    temporary = snapshot.with_suffix(".json.tmp")
    temporary.write_text(data, encoding="utf-8")
    os.replace(temporary, snapshot)


def stop(_signum: int, _frame: object) -> None:
    stopping.set()
    threading.Thread(target=server.shutdown, daemon=True).start()


signal.signal(signal.SIGTERM, stop)
signal.signal(signal.SIGINT, stop)
threading.Thread(target=server.serve_forever, daemon=True).start()
Path("/tmp/fixture-url").write_text(
    f"http://127.0.0.1:{server.server_port}", encoding="ascii"
)
while not stopping.wait(0.1):
    publish()
publish()
server.server_close()
