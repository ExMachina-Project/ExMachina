"""软件事件 loopback 协议替身；仅显式 start/--serve 监听，不连接真实来源/宿主。

本文件只生成签名数据，绝不运行 Core、模型或自动化任务。签发配置/故障/文件路径
仅在 Python 控制面传入，HTTP 正文不能改计数、oracle 或回调目标。不能证明生产
连接器/权限 owner 已实现。
"""

from __future__ import annotations

import argparse
import copy
import hashlib
import hmac
import json
import os
from pathlib import Path
import re
import socket
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any
from uuid import UUID, uuid4


EMIT_PATH = "/v1/events/emit"
MAX_REQUEST_BYTES = 60 * 1024
MAX_EVENT_BYTES = 64 * 1024
MAX_RECORDS = 256
MAX_STATE_BYTES = 24 * 1024 * 1024
MAX_U64 = (1 << 64) - 1
_REFERENCE = re.compile(r"[A-Za-z0-9_.:-]{1,128}\Z")


def _encode(value: Any) -> bytes:
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"), allow_nan=False).encode("utf-8")


def _strict_object(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result: dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("重复字段")
        result[key] = value
    return result


def _reject_constant(_value: str) -> Any:
    raise ValueError("非法 JSON 常量")


def _uuid(value: Any) -> str:
    if not isinstance(value, str) or str(UUID(value)) != value or UUID(value).int == 0:
        raise ValueError("需要规范 UUID")
    return value


def _reference(value: Any) -> str:
    if not isinstance(value, str) or not _REFERENCE.fullmatch(value):
        raise ValueError("需要有界非秘密引用")
    return value


class ReferenceEventsFixture:
    """源端签名生成器。HTTP 只提交 type/data，身份、序列、因果、时间由控制面固定。"""

    def __init__(self) -> None:
        parent = Path(os.environ.get("EXM_TEST_TMPDIR", "/tmp/opencode")).resolve()
        repository = Path(__file__).resolve().parents[1]
        if parent.is_relative_to(repository):
            raise ValueError("替身状态必须位于仓库外")
        parent.mkdir(parents=True, exist_ok=True)
        self._temporary = tempfile.TemporaryDirectory(prefix="connection-reference-events-", dir=parent)
        self.root = Path(self._temporary.name)
        self._path = self.root / "signed-events.json"
        self._oracle_path = self.root / "independent-oracle.json"
        self._lock = threading.Lock()
        self._connections_lock = threading.Lock()
        self._connections: set[socket.socket] = set()
        self._server: ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None
        self._closing = False
        self._unavailable = False
        self._requests = 0
        self._rejected = 0
        self._binding: dict[str, Any] | None = None
        self._secret: bytes | None = None
        self._cause_ref: str | None = None
        self._issued_at_ms = 0
        self._expires_at_ms = 0
        self._monotonic_deadline = 0.0
        self._sequence = 0
        self._duplicate_next = False
        self._stale_next = False
        self._corrupt_next = False
        self._disconnect_next = False
        self._state: dict[str, Any] = {"schemaVersion": 1, "records": []}
        self._write_atomic(self._path, self._state)
        self._write_atomic(self._oracle_path, {"schemaVersion": 1, "emitted": 0, "lastSequence": 0})

    @property
    def url(self) -> str:
        if self._server is None:
            raise RuntimeError("替身未显式启动")
        return f"http://127.0.0.1:{self._server.server_port}{EMIT_PATH}"

    def install_ticket(self, binding: dict[str, Any], secret: bytes, issued_at_ms: int, expires_at_ms: int,
                       cause_ref: str | None = None) -> None:
        """仅受信测试控制面；不是 HTTP/管理登录授权，不签发宿主规则。secret 为原始32字节。"""
        expected = {"ticketRef", "subscription", "subscriptionRevision", "connection", "sourceRevision",
                    "grantRevision", "accountRef", "resourceRef"}
        if set(binding) != expected or type(secret) is not bytes or len(secret) != 32:
            raise ValueError("票据配置不完整")
        _uuid(binding["ticketRef"])
        subscription = binding["subscription"]
        connection = binding["connection"]
        if not isinstance(subscription, dict) or set(subscription) != {"ruleId", "generation"}:
            raise ValueError("订阅身份无效")
        _reference(subscription["ruleId"])
        _uuid(subscription["generation"])
        if not isinstance(connection, dict) or set(connection) != {"instanceId", "connectionId", "generation", "kind"}:
            raise ValueError("连接身份无效")
        for field in ("instanceId", "connectionId", "generation"):
            _uuid(connection[field])
        if connection["kind"] != "software" or type(binding["subscriptionRevision"]) is not int or binding["subscriptionRevision"] != 1:
            raise ValueError("只接软件活动规则第一版")
        for field in ("sourceRevision", "grantRevision", "accountRef", "resourceRef"):
            _reference(binding[field])
        if type(issued_at_ms) is not int or type(expires_at_ms) is not int or not 0 < issued_at_ms < expires_at_ms <= MAX_U64:
            raise ValueError("票据期限无效")
        if expires_at_ms - issued_at_ms > 60_000:
            raise ValueError("票据期限超限")
        if cause_ref is not None:
            _uuid(cause_ref)
        with self._lock:
            self._binding = copy.deepcopy(binding)
            self._secret = secret
            self._issued_at_ms = issued_at_ms
            self._expires_at_ms = expires_at_ms
            self._monotonic_deadline = time.monotonic() + (expires_at_ms - issued_at_ms) / 1000
            self._cause_ref = cause_ref
            # 续票不重置同一替身的事件水位；HTTP 不能指定此序列。

    def duplicate_once(self) -> None:
        with self._lock:
            self._duplicate_next = True

    def stale_once(self) -> None:
        with self._lock:
            self._stale_next = True

    def corrupt_signature_once(self) -> None:
        with self._lock:
            self._corrupt_next = True

    def disconnect_once(self) -> None:
        with self._lock:
            self._disconnect_next = True

    def fail_closed(self) -> None:
        with self._lock:
            self._unavailable = True

    def oracle(self) -> dict[str, Any]:
        """重新读两个实际文件供独立 oracle 验证；从未通过 HTTP 暴露计数/文件/secret。"""
        with self._lock:
            state = json.loads(self._path.read_bytes(), object_pairs_hook=_strict_object)
            counters = json.loads(self._oracle_path.read_bytes(), object_pairs_hook=_strict_object)
            records = state["records"]
            return {"state": state, "counters": counters, "requests": self._requests, "rejected": self._rejected,
                    "lastBodySha256": records[-1]["sha256"] if records else None}

    def _write_atomic(self, path: Path, value: Any) -> None:
        data = _encode(value)
        if len(data) > MAX_STATE_BYTES:
            raise ValueError("替身持久状态超过字节上限")
        temporary = self.root / f".events-{uuid4()}.tmp"
        try:
            with temporary.open("xb") as output:
                output.write(data)
                output.flush()
                os.fsync(output.fileno())
            os.replace(temporary, path)
            directory = os.open(self.root, os.O_RDONLY | os.O_DIRECTORY)
            try:
                os.fsync(directory)
            finally:
                os.close(directory)
        finally:
            temporary.unlink(missing_ok=True)

    def _emit(self, request: Any) -> tuple[int, dict[str, Any], bool]:
        if not isinstance(request, dict) or set(request) != {"eventType", "data"}:
            raise ValueError("HTTP 只接受 eventType/data")
        event_type = _reference(request["eventType"])
        data = request["data"]
        if not isinstance(data, str) or any(ord(char) < 32 and char not in "\n\r\t" for char in data):
            raise ValueError("事件正文必须为纯文本")
        if len(data.encode("utf-8")) > 48 * 1024:
            raise ValueError("事件数据超过上限")
        with self._lock:
            if self._unavailable:
                return 503, {"error": "fixture_storage_unknown"}, False
            if self._binding is None or self._secret is None:
                return 403, {"error": "fixture_no_explicit_ticket"}, False
            if time.monotonic() >= self._monotonic_deadline:
                return 403, {"error": "fixture_ticket_expired"}, False
            if len(self._state["records"]) >= MAX_RECORDS or self._sequence == MAX_U64:
                return 429, {"error": "fixture_capacity"}, False
            if self._duplicate_next and self._state["records"]:
                self._duplicate_next = False
                record = self._state["records"][-1]
                return 200, {"body": record["body"], "signature": record["signature"]}, False
            self._sequence += 1
            sequence = self._sequence
            if self._stale_next:
                self._stale_next = False
                sequence = max(1, sequence - 2)
            body = {"schemaVersion": 1, **copy.deepcopy(self._binding), "eventId": str(uuid4()), "sequence": sequence,
                    "occurredAtMs": self._issued_at_ms, "eventType": event_type, "causeRef": self._cause_ref, "data": data}
            encoded = _encode(body)
            if len(encoded) > MAX_EVENT_BYTES:
                raise ValueError("事件 envelope 超限")
            signature = "sha256=" + hmac.new(self._secret, encoded, hashlib.sha256).hexdigest()
            wire_signature = "sha256=" + "0" * 64 if self._corrupt_next else signature
            self._corrupt_next = False
            record = {"body": encoded.decode("utf-8"), "signature": signature,
                      "sha256": hashlib.sha256(encoded).hexdigest(), "sequence": sequence}
            next_state = copy.deepcopy(self._state)
            next_state["records"].append(record)
            try:
                self._write_atomic(self._path, next_state)
                self._write_atomic(self._oracle_path, {"schemaVersion": 1, "emitted": len(next_state["records"]),
                                                       "lastSequence": self._sequence})
            except (OSError, ValueError):
                self._unavailable = True  # 两文件不是事务；部分提交必须停止，不复写旧计数。
                raise
            self._state = next_state
            disconnect = self._disconnect_next
            self._disconnect_next = False
            return 200, {"body": encoded.decode("utf-8"), "signature": wire_signature}, disconnect

    def start(self) -> "ReferenceEventsFixture":
        if self._server is not None or self._closing:
            raise RuntimeError("不能重复启动替身")
        fixture = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            timeout = 3

            def setup(self) -> None:
                super().setup()
                with fixture._connections_lock:
                    fixture._connections.add(self.connection)
                    if fixture._closing:
                        self.connection.shutdown(socket.SHUT_RDWR)

            def finish(self) -> None:
                try:
                    super().finish()
                finally:
                    with fixture._connections_lock:
                        fixture._connections.discard(self.connection)

            def log_message(self, *_args: Any) -> None:
                pass

            def _respond(self, status: int, value: dict[str, Any], disconnect: bool = False) -> None:
                encoded = _encode(value)
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(encoded)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.close_connection = True
                try:
                    self.wfile.write(encoded[:2] if disconnect else encoded)
                    self.wfile.flush()
                    if disconnect:
                        self.connection.shutdown(socket.SHUT_RDWR)
                except (BrokenPipeError, ConnectionResetError):
                    pass

            def do_POST(self) -> None:
                with fixture._lock:
                    fixture._requests = min(MAX_U64, fixture._requests + 1)
                if self.path != EMIT_PATH:
                    self._respond(404, {"error": "fixture_unknown_route"})
                    return
                try:
                    if self.headers.get_all("Transfer-Encoding") or self.headers.get_all("Authorization"):
                        raise ValueError("拒绝无界流和通用凭据")
                    if any(len(self.headers.get_all(name, [])) != 1 for name in ("Content-Length", "Content-Type")):
                        raise ValueError("缺失或重复头")
                    length = self.headers["Content-Length"]
                    if not length.isascii() or not length.isdigit() or not 0 < int(length) <= MAX_REQUEST_BYTES:
                        raise ValueError("正文大小无效")
                    if self.headers["Content-Type"] != "application/json":
                        raise ValueError("正文类型无效")
                    deadline = time.monotonic() + 3
                    data = bytearray()
                    while len(data) < int(length):
                        remaining = deadline - time.monotonic()
                        if remaining <= 0:
                            raise TimeoutError("请求截止")
                        self.connection.settimeout(remaining)
                        chunk = self.rfile.read1(min(16 * 1024, int(length) - len(data)))
                        if not chunk:
                            raise ValueError("正文不完整")
                        data.extend(chunk)
                    request = json.loads(data, object_pairs_hook=_strict_object, parse_constant=_reject_constant)
                    status, response, disconnect = fixture._emit(request)
                    self._respond(status, response, disconnect)
                except (ValueError, UnicodeError, TimeoutError, RecursionError):
                    with fixture._lock:
                        fixture._rejected = min(MAX_U64, fixture._rejected + 1)
                    self._respond(400, {"error": "fixture_invalid_request"})
                except OSError:
                    self._respond(503, {"error": "fixture_storage_unknown"})

        class BoundedServer(ThreadingHTTPServer):
            def __init__(self) -> None:
                self._slots = threading.BoundedSemaphore(8)
                super().__init__(("127.0.0.1", 0), Handler)

            def process_request(self, request: socket.socket, client_address: tuple[str, int]) -> None:
                if not self._slots.acquire(blocking=False):
                    self.shutdown_request(request)
                    return
                try:
                    super().process_request(request, client_address)
                except BaseException:
                    self._slots.release()
                    raise

            def process_request_thread(self, request: socket.socket, client_address: tuple[str, int]) -> None:
                try:
                    super().process_request_thread(request, client_address)
                finally:
                    self._slots.release()

        self._server = BoundedServer()
        self._server.daemon_threads = False
        self._server.block_on_close = True
        self._thread = threading.Thread(target=self._server.serve_forever, name="reference-events", daemon=True)
        self._thread.start()
        return self

    def close(self) -> None:
        if self._server is not None:
            self._server.shutdown()
            with self._connections_lock:
                self._closing = True
                for connection in self._connections:
                    try:
                        connection.shutdown(socket.SHUT_RDWR)
                    except OSError:
                        pass
            self._server.server_close()
            self._server = None
        if self._thread is not None:
            self._thread.join(timeout=5)
            if self._thread.is_alive():
                raise RuntimeError("替身服务线程未回收")
            self._thread = None
        self._closing = True
        self._temporary.cleanup()

    def __enter__(self) -> "ReferenceEventsFixture":
        return self.start()

    def __exit__(self, *_args: Any) -> None:
        self.close()


def main() -> None:
    parser = argparse.ArgumentParser(description="显式启动隔离签名事件生成器；无宿主执行接线")
    parser.add_argument("--serve", action="store_true", required=True)
    parser.parse_args()
    with ReferenceEventsFixture() as fixture:
        print(json.dumps({"url": fixture.url, "stateDirectory": str(fixture.root),
                          "ticketInstalled": False}, ensure_ascii=False), flush=True)
        try:
            threading.Event().wait()
        except KeyboardInterrupt:
            pass


if __name__ == "__main__":
    main()
