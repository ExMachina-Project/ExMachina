#!/usr/bin/env python3
"""Deterministic OpenAI-compatible streaming provider for container acceptance."""

from __future__ import annotations

import base64
import json
import re
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any


lock = threading.Lock()
records: list[dict[str, Any]] = []
request_id = 0
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
STATE_PATH = Path("/tmp/model-state.json")


def message_text(message: dict[str, Any]) -> str:
    content = message.get("content", "")
    if isinstance(content, str):
        return content
    return json.dumps(content, ensure_ascii=False)


def workflow_for(messages: list[dict[str, Any]]) -> str:
    joined = "\n".join(
        message_text(message)
        for message in messages
        if message.get("role") == "user"
    )
    for name in ("main", "isolation_a", "isolation_b", "failure"):
        if f"WORKBENCH_ACCEPTANCE_{name.upper()}" in joined:
            return name
    return "unknown"


def history(messages: list[dict[str, Any]]) -> tuple[list[dict[str, Any]], list[str]]:
    calls: list[dict[str, Any]] = []
    results: list[str] = []
    for message in messages:
        if message.get("role") == "assistant":
            calls.extend(message.get("tool_calls", []))
        elif message.get("role") == "tool":
            results.append(message_text(message))
    return calls, results


def element_refs(calls: list[dict[str, Any]], results: list[str]) -> list[str]:
    found: list[str] = []
    for call, result in zip(calls, results):
        function = call.get("function", {})
        try:
            arguments = json.loads(function.get("arguments", "{}"))
        except (TypeError, json.JSONDecodeError):
            continue
        if arguments.get("op") != "locate":
            continue
        match = re.search(r'"ref"\s*:\s*"([^"\\]+)"', result)
        if match:
            found.append(match.group(1))
    return found


def referenced(refs: list[str], index: int) -> str:
    return refs[index] if index < len(refs) else f"invalid-missing-reference-{index}"


def next_action(
    workflow: str, step: int, messages: list[dict[str, Any]], calls: list[dict[str, Any]], results: list[str]
) -> tuple[str, dict[str, Any]] | None:
    base = Path("/tmp/fixture-url").read_text(encoding="ascii").strip()
    refs = element_refs(calls, results)
    if workflow == "main":
        actions: list[tuple[str, dict[str, Any]]] = [
            ("open", {"url": base + "/"}),
            ("wait", {"condition": "selector", "selector": "#name", "timeoutMs": 10000}),
            ("observe", {}),
            ("locate", {"selector": "#name"}),
            ("fill", {"ref": referenced(refs, 0), "value": "Workbench Browser Acceptance"}),
            ("locate", {"selector": "#choice"}),
            ("select", {"ref": referenced(refs, 1), "option": "beta"}),
            ("locate", {"selector": "#consent"}),
            ("check", {"ref": referenced(refs, 2), "checked": True}),
            ("locate", {"selector": "#file"}),
            ("upload", {"ref": referenced(refs, 3), "path": "input.bin"}),
            ("locate", {"selector": "#submit"}),
            ("click", {"ref": referenced(refs, 4)}),
            ("wait", {"condition": "selector", "selector": "#receipt", "timeoutMs": 10000}),
            ("text", {}),
            ("observe", {}),
            ("locate", {"selector": "#download"}),
            ("download", {"action": "prepare"}),
            ("click", {"ref": referenced(refs, 5)}),
            ("download", {"action": "wait", "timeoutMs": 10000}),
            ("screenshot", {"name": "workbench-acceptance.png"}),
            ("close", {}),
        ]
        return actions[step] if step < len(actions) else None
    if workflow in {"isolation_a", "isolation_b"}:
        cookie_expression = (
            "document.cookie='workbench_owner=first-session; path=/'; document.cookie"
            if workflow == "isolation_a"
            else "document.cookie"
        )
        actions = [
            ("open", {"url": base + "/"}),
            ("eval", {"expression": cookie_expression}),
            ("close", {}),
        ]
        return actions[step] if step < len(actions) else None
    if workflow == "failure":
        actions = [
            ("open", {"url": base + "/"}),
            ("open", {"url": "file:///etc/passwd"}),
            ("close", {}),
        ]
        return actions[step] if step < len(actions) else None
    return None


def image_evidence(value: Any) -> list[dict[str, Any]]:
    images: list[dict[str, Any]] = []
    if isinstance(value, dict):
        for child in value.values():
            images.extend(image_evidence(child))
    elif isinstance(value, list):
        for child in value:
            images.extend(image_evidence(child))
    elif isinstance(value, str):
        match = re.search(r"data:image/([a-zA-Z0-9.+-]+);base64,([A-Za-z0-9+/=]+)", value)
        if match:
            try:
                raw = base64.b64decode(match.group(2), validate=True)
            except (ValueError, base64.binascii.Error):
                return images
            images.append(
                {
                    "mime": match.group(1).lower(),
                    "bytes": len(raw),
                    "png": raw.startswith(PNG_SIGNATURE),
                }
            )
    return images


def function_name(body: dict[str, Any]) -> str:
    for tool in body.get("tools", []):
        name = tool.get("function", {}).get("name", tool.get("name", ""))
        if name == "browser":
            return name
    return "browser"


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args: object) -> None:
        return

    def send_json(self, status: int, value: Any) -> None:
        raw = json.dumps(value, ensure_ascii=False).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self) -> None:  # noqa: N802
        if self.path == "/v1/models":
            self.send_json(200, {"data": [{"id": "fixture", "object": "model"}]})
            return
        if self.path == "/__acceptance_state":
            with lock:
                current = list(records)
            self.send_json(200, {"records": current})
            return
        self.send_json(404, {"error": "not found"})

    def do_POST(self) -> None:  # noqa: N802
        global request_id
        if not self.path.endswith("/chat/completions"):
            self.send_json(404, {"error": "not found"})
            return
        length = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(length))
        messages = body.get("messages", [])
        calls, results = history(messages)
        workflow = workflow_for(messages)
        step = len(calls)
        action = next_action(workflow, step, messages, calls, results)
        images = image_evidence(messages)
        with lock:
            current_id = request_id
            request_id += 1
            record = {
                "id": current_id,
                "workflow": workflow,
                "step": step,
                "action": action[0] if action else "final",
                "toolNames": [
                    tool.get("function", {}).get("name", tool.get("name", ""))
                    for tool in body.get("tools", [])
                ],
                "toolResults": results,
                "images": images,
            }
            records.append(record)
            temporary = STATE_PATH.with_suffix(".json.tmp")
            temporary.write_text(
                json.dumps({"records": records}, ensure_ascii=False), encoding="utf-8"
            )
            temporary.replace(STATE_PATH)
        created = int(time.time())
        completion_id = f"chatcmpl-workbench-{current_id}"
        if action:
            tool_name, arguments = action
            delta = {
                "tool_calls": [
                    {
                        "index": 0,
                        "id": f"workbench-call-{current_id}",
                        "type": "function",
                        "function": {
                            "name": function_name(body),
                            "arguments": json.dumps(
                                {"op": tool_name, **arguments}, separators=(",", ":")
                            ),
                        },
                    }
                ]
            }
            finish_reason = "tool_calls"
        else:
            delta = {"content": f"Acceptance scenario {workflow} finished."}
            finish_reason = "stop"
        chunks = [
            {
                "id": completion_id,
                "object": "chat.completion.chunk",
                "created": created,
                "model": "fixture",
                "choices": [{"index": 0, "delta": delta, "finish_reason": None}],
            },
            {
                "id": completion_id,
                "object": "chat.completion.chunk",
                "created": created,
                "model": "fixture",
                "choices": [{"index": 0, "delta": {}, "finish_reason": finish_reason}],
            },
        ]
        content = "".join(
            "data: " + json.dumps(chunk, separators=(",", ":")) + "\n\n"
            for chunk in chunks
        ) + "data: [DONE]\n\n"
        raw = content.encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


STATE_PATH.write_text('{"records":[]}', encoding="utf-8")
ThreadingHTTPServer(("127.0.0.1", 18080), Handler).serve_forever()
