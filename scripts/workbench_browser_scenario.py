#!/usr/bin/env python3
"""Exercise the real gateway/Core browser tool and assert container-side evidence."""

from __future__ import annotations

import hashlib
import json
import os
import re
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any


BASE = "http://127.0.0.1:4173"
AUTH = "acceptance-key"
WORKSPACE = "/workspace/acceptance"
INPUT = b"workbench-browser-acceptance\x00payload\xff"
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"


def http(method: str, path: str, body: Any = None) -> Any:
    data = None if body is None else json.dumps(body).encode()
    request = urllib.request.Request(BASE + path, data=data, method=method)
    request.add_header("x-auth-key", AUTH)
    request.add_header("x-exm-workspace", WORKSPACE)
    if data is not None:
        request.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(request, timeout=10) as response:
            raw = response.read()
    except urllib.error.HTTPError as error:
        raise AssertionError(f"{method} {path} returned {error.code}: {error.read()[:1000]!r}") from error
    return json.loads(raw) if raw else None


def wait_for_session(session_id: str, timeout: float = 180) -> dict[str, Any]:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = http("GET", f"/api/sessions/{session_id}")
        if not value.get("running"):
            return value
        time.sleep(0.2)
    raise AssertionError(f"session {session_id} did not finish within {timeout}s")


def start_scenario(name: str, marker: str) -> tuple[str, dict[str, Any]]:
    session = http(
        "POST",
        "/api/sessions",
        {"title": name, "workspace": WORKSPACE, "target": "single:machina"},
    )
    session_id = session["id"]
    accepted = http(
        "POST",
        f"/api/sessions/{session_id}/chat",
        {"text": marker, "agent": "machina"},
    )
    assert accepted.get("accepted") is True, accepted
    return session_id, wait_for_session(session_id)


def read_json(path: str) -> Any:
    return json.loads(Path(path).read_text(encoding="utf-8"))


def assert_browser_processes_gone() -> None:
    matches: list[str] = []
    for proc in Path("/proc").iterdir():
        if not proc.name.isdigit():
            continue
        try:
            command = (proc / "cmdline").read_bytes().replace(b"\x00", b" ").decode(errors="replace")
        except OSError:
            continue
        if "/usr/lib/chromium/chromium" in command or "/usr/bin/chromium" in command:
            matches.append(f"{proc.name}:{command[:180]}")
    assert not matches, f"Chromium descendants remain after browser close: {matches}"
    assert not list(Path("/tmp").glob("exm-br-*")), "owned browser temp profiles remain"


def no_profile_directories() -> None:
    profile_root = Path(WORKSPACE) / ".exmachina" / "browser"
    assert not profile_root.exists() or not list(profile_root.iterdir()), (
        f"browser profiles remain: {list(profile_root.iterdir())}"
    )


def main() -> dict[str, Any]:
    assert http("GET", "/api/version")["gitHash"] == "acceptance"
    config = http("GET", "/api/config")
    assert config["browser"]["executable"] == "/usr/bin/chromium", config["browser"]
    assert config["sandbox"]["allowNetwork"] is True, config["sandbox"]
    assert Path(WORKSPACE, "input.bin").read_bytes() == INPUT
    session_ids: dict[str, str] = {}
    for name, marker in (
        ("main", "WORKBENCH_ACCEPTANCE_MAIN: observe form upload submit receipt download screenshot"),
        ("isolation-a", "WORKBENCH_ACCEPTANCE_ISOLATION_A: set this browser cookie and close"),
    ):
        session_id, session = start_scenario(name, marker)
        session_ids[name] = session_id
        assert session.get("running") is False
        assert_browser_processes_gone()
        no_profile_directories()
    session_id, session = start_scenario(
        "isolation-b", "WORKBENCH_ACCEPTANCE_ISOLATION_B: read cookie from a separate browser session"
    )
    session_ids["isolation-b"] = session_id
    assert session.get("running") is False
    assert_browser_processes_gone()
    no_profile_directories()
    session_id, session = start_scenario(
        "failure", "WORKBENCH_ACCEPTANCE_FAILURE: deny file URL outside workspace and close cleanly"
    )
    session_ids["failure"] = session_id
    assert session.get("running") is False
    assert_browser_processes_gone()
    no_profile_directories()

    model_state = read_json("/tmp/model-state.json")
    model_records = model_state["records"]
    main_records = [record for record in model_records if record["workflow"] == "main"]
    expected_actions = [
        "open", "wait", "observe", "locate", "fill", "locate", "select", "locate",
        "check", "locate", "upload", "locate", "click", "wait", "text", "observe",
        "locate", "download", "click", "download", "screenshot", "close", "final",
    ]
    assert [record["action"] for record in main_records] == expected_actions, main_records
    assert all("browser" in record["toolNames"] for record in main_records[:-1]), main_records
    final_images = main_records[-1]["images"]
    assert any(image["mime"] == "png" and image["png"] and image["bytes"] > 100 for image in final_images), (
        f"screenshot was not handed to the vision model: {final_images}"
    )

    main_tool_results = main_records[-1]["toolResults"]
    assert len(main_tool_results) == len(expected_actions) - 1, len(main_tool_results)
    assert all("【警告】工具 browser 执行失败" not in result for result in main_tool_results), main_tool_results
    assert any("receipt-1" in result for result in main_tool_results), main_tool_results
    assert any("fixture-result.bin" in result and "sha256" in result.lower() for result in main_tool_results), main_tool_results

    isolation_a = [r for r in model_records if r["workflow"] == "isolation_a"]
    isolation_b = [r for r in model_records if r["workflow"] == "isolation_b"]
    assert [r["action"] for r in isolation_a] == ["open", "eval", "close", "final"], isolation_a
    assert [r["action"] for r in isolation_b] == ["open", "eval", "close", "final"], isolation_b
    assert "workbench_owner=first-session" in isolation_a[2]["toolResults"][1], isolation_a[2]
    assert "workbench_owner=first-session" not in isolation_b[2]["toolResults"][1], isolation_b[2]

    failure_records = [r for r in model_records if r["workflow"] == "failure"]
    assert [r["action"] for r in failure_records] == ["open", "open", "close", "final"], failure_records
    failure_result = failure_records[2]["toolResults"][1]
    assert "【警告】工具 browser 执行失败" in failure_result, failure_result
    assert any(token in failure_result.lower() for token in ("file", "workspace", "工作区", "拒绝", "禁止")), failure_result

    oracle = read_json("/tmp/browser-oracle.json")
    assert oracle["pages"] == 4 and oracle["forms"] == 4, oracle
    assert oracle["submit_requests"] == 1 and oracle["downloads"] == 1, oracle
    assert len(oracle["submissions"]) == 1, oracle
    submission = oracle["submissions"][0]
    assert submission["receipt"] == "receipt-1"
    assert submission["name"] == "Workbench Browser Acceptance"
    assert submission["choice"] == "beta" and submission["filename"] == "input.bin"
    assert bytes.fromhex(submission["hex"]) == INPUT
    expected_hash = hashlib.sha256(INPUT).hexdigest()
    assert submission["sha256"] == expected_hash

    download = Path(WORKSPACE) / "downloads" / "fixture-result.bin"
    assert download.read_bytes() == INPUT
    assert hashlib.sha256(download.read_bytes()).hexdigest() == expected_hash
    screenshots = list((Path(WORKSPACE) / ".exmachina" / "screenshots").glob("*.png"))
    assert len(screenshots) == 1, screenshots
    screenshot_bytes = screenshots[0].read_bytes()
    assert screenshot_bytes.startswith(PNG_SIGNATURE) and len(screenshot_bytes) > 100

    assert_browser_processes_gone()
    no_profile_directories()
    return {
        "status": "passed",
        "sessions": sorted(session_ids),
        "browserToolCalls": len(main_tool_results) + 9,
        "fixture": {
            "pages": oracle["pages"],
            "forms": oracle["forms"],
            "submissions": oracle["submit_requests"],
            "downloads": oracle["downloads"],
            "payloadBytes": len(INPUT),
            "sha256": expected_hash,
        },
        "screenshot": {"path": str(screenshots[0]), "bytes": len(screenshot_bytes)},
        "modelImageHandoff": final_images,
        "failureResult": failure_result,
        "cleanup": {"chromiumProcesses": 0, "profiles": 0, "tempProfiles": 0},
    }


if __name__ == "__main__":
    result = main()
    Path("/tmp/workbench-acceptance-result.json").write_text(
        json.dumps(result, ensure_ascii=False, indent=2), encoding="utf-8"
    )
    print(json.dumps(result, ensure_ascii=False, indent=2))
