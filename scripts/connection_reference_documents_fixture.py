"""统一连接的隔离 loopback 文档替身；仅显式 start/--serve 才监听，不接生产账户。

状态、幂等回执与独立 oracle 位于仓库外。任务正文不能选择路径、端口、故障或计数器。
此服务没有鉴权/生产部署保证；只能用于既有受控传输、审批和权限链的隔离验收。
"""

from __future__ import annotations

import argparse
import copy
import hashlib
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


MAX_BODY_BYTES = 400 * 1024
MAX_DOCUMENT_BYTES = 64 * 1024
MAX_RECEIPTS = 512
MAX_REVISION = (1 << 64) - 1
INVOKE_PATH = "/v1/documents/invoke"
_REFERENCE = re.compile(r"[A-Za-z0-9_.:-]{1,128}\Z")


def _encode(value: Any) -> bytes:
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), sort_keys=True).encode("utf-8")


def _strict_object(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    value: dict[str, Any] = {}
    for key, item in pairs:
        if key in value:
            raise ValueError("重复字段")
        value[key] = item
    return value


def _reject_constant(_value: str) -> Any:
    raise ValueError("JSON常量无效")


class ReferenceDocumentsFixture:
    """管理者持有的 fixture 控制面；HTTP 请求只接触固定账户/文档的 read/replace。"""

    def __init__(self) -> None:
        parent = Path(os.environ.get("EXM_TEST_TMPDIR", "/tmp/opencode")).resolve()
        repository = Path(__file__).resolve().parents[1]
        if parent.is_relative_to(repository):
            raise ValueError("验收状态不能位于宿主仓库内")
        parent.mkdir(parents=True, exist_ok=True)
        self._temporary = tempfile.TemporaryDirectory(prefix="connection-reference-documents-", dir=parent)
        self.root = Path(self._temporary.name)
        self._path = self.root / "remote-state.json"
        self._lock = threading.Lock()
        self._connections_lock = threading.Lock()
        self._connections: set[socket.socket] = set()
        self._closing = False
        self._requests = 0
        self._reads = 0
        self._writes = 0
        self._disconnect_after_replace = False
        self._unavailable = False
        self._server: ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None
        self._state: dict[str, Any] = {
            "schemaVersion": 1,
            "remoteInstanceId": str(uuid4()),
            "documents": {
                "account-a": {"document-a": {"revision": 1, "content": "账户 A 的原始文档"}},
                "account-b": {"document-a": {"revision": 1, "content": "账户 B 的原始文档"}},
            },
            "receipts": {},
        }
        self._persist(self._state)

    @property
    def remote_instance_id(self) -> str:
        return str(self._state["remoteInstanceId"])

    @property
    def url(self) -> str:
        if self._server is None:
            raise RuntimeError("替身尚未显式启动")
        return f"http://127.0.0.1:{self._server.server_port}{INVOKE_PATH}"

    def disconnect_after_replace_once(self) -> None:
        with self._lock:
            self._disconnect_after_replace = True

    def oracle(self) -> dict[str, Any]:
        """重新读实际文件；oracle 不由 HTTP 暴露，也不信任回执中的计数/内容。"""
        with self._lock:
            stored = json.loads(self._path.read_bytes(), object_pairs_hook=_strict_object)
            return {"state": stored, "requests": self._requests, "reads": self._reads, "writes": self._writes}

    def _persist(self, state: dict[str, Any]) -> None:
        temporary = self.root / f".state-{uuid4()}.tmp"
        try:
            with temporary.open("xb") as output:
                output.write(_encode(state))
                output.flush()
                os.fsync(output.fileno())
            os.replace(temporary, self._path)
            directory = os.open(self.root, os.O_RDONLY | os.O_DIRECTORY)
            try:
                os.fsync(directory)
            finally:
                os.close(directory)
        finally:
            temporary.unlink(missing_ok=True)

    def _invoke(self, operation_id: str, request_id: str, body: Any) -> tuple[int, dict[str, Any], bool]:
        if not isinstance(body, dict):
            raise ValueError("只接受结构化对象")
        action = body.get("action")
        expected = {"action", "accountRef", "documentId"}
        if action == "replace":
            expected |= {"expectedRevision", "content"}
        elif action != "read":
            raise ValueError("未知动作")
        if set(body) != expected:
            raise ValueError("缺失或未声明字段")
        account = body["accountRef"]
        document_id = body["documentId"]
        if not isinstance(account, str) or not _REFERENCE.fullmatch(account):
            raise ValueError("账户引用无效")
        if not isinstance(document_id, str) or not _REFERENCE.fullmatch(document_id):
            raise ValueError("文档引用无效")
        if action == "replace":
            revision = body["expectedRevision"]
            content = body["content"]
            if type(revision) is not int or not 0 < revision < MAX_REVISION:
                raise ValueError("条件版本无效")
            if not isinstance(content, str) or len(content.encode("utf-8")) > MAX_DOCUMENT_BYTES:
                raise ValueError("文档正文无效")
        fingerprint = hashlib.sha256(_encode({"requestId": request_id, "body": body})).hexdigest()
        with self._lock:
            if self._unavailable:
                return 503, {"error": "fixture_storage_unconfirmed"}, False
            prior = self._state["receipts"].get(operation_id)
            if prior is not None:
                if prior["fingerprint"] != fingerprint:
                    return 409, {"error": "idempotency_conflict"}, False
                return prior["status"], copy.deepcopy(prior["response"]), False
            if len(self._state["receipts"]) >= MAX_RECEIPTS:
                return 429, {"error": "fixture_receipt_limit"}, False
            documents = self._state["documents"].get(account)
            if documents is None:
                return 403, {"error": "fixture_account_forbidden"}, False
            document = documents.get(document_id)
            next_state = copy.deepcopy(self._state)
            changed = False
            status = 200
            if document is None:
                result = {"kind": "not_found"}
            elif action == "read":
                self._reads += 1
                result = {"kind": "document", "revision": document["revision"], "content": document["content"],
                          "sha256": hashlib.sha256(document["content"].encode("utf-8")).hexdigest()}
            elif document["revision"] != body["expectedRevision"]:
                result = {"kind": "conflict", "currentRevision": document["revision"]}
            else:
                updated = {"revision": document["revision"] + 1, "content": body["content"]}
                next_state["documents"][account][document_id] = updated
                result = {"kind": "replaced", "revision": updated["revision"],
                          "sha256": hashlib.sha256(updated["content"].encode("utf-8")).hexdigest()}
                status = 201
                changed = True
            response = {"version": {"major": 1, "minor": 0}, "operationId": operation_id, "requestId": request_id,
                        "remoteInstanceId": self.remote_instance_id, "accountRef": account, "documentId": document_id,
                        "activityComplete": True, "result": result}
            next_state["receipts"][operation_id] = {"fingerprint": fingerprint, "status": status, "response": response}
            try:
                self._persist(next_state)
            except OSError:
                self._unavailable = True  # 包含 replace 已发生但目录同步失败；绝不沿旧内存继续写。
                raise
            self._state = next_state
            self._writes += int(changed)
            disconnect = changed and self._disconnect_after_replace
            if disconnect:
                self._disconnect_after_replace = False
            return status, copy.deepcopy(response), disconnect

    def start(self) -> "ReferenceDocumentsFixture":
        if self._server is not None or self._closing:
            raise RuntimeError("不能重复启动替身")
        fixture = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            timeout = 5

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
                pass  # 不将正文、鉴权头或服务端异常回显到普通日志。

            def _respond(self, status: int, value: dict[str, Any], disconnect: bool = False) -> None:
                data = _encode(value)
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.close_connection = True
                try:
                    self.wfile.write(data[:2] if disconnect else data)
                    self.wfile.flush()
                    if disconnect:
                        self.connection.shutdown(socket.SHUT_RDWR)
                except (BrokenPipeError, ConnectionResetError):
                    pass

            def do_POST(self) -> None:
                with fixture._lock:
                    fixture._requests += 1
                deadline = time.monotonic() + 5
                self.connection.settimeout(5)
                if self.path != INVOKE_PATH:
                    self._respond(404, {"error": "fixture_route_not_found"})
                    return
                try:
                    if self.headers.get_all("Authorization") or self.headers.get_all("Transfer-Encoding"):
                        raise ValueError("替身不接收凭据或无界流")
                    for header in ("Content-Type", "Content-Length", "Idempotency-Key", "X-Exm-Operation-Id", "X-Exm-Request-Id"):
                        if len(self.headers.get_all(header, [])) != 1:
                            raise ValueError("缺失或重复头")
                    if self.headers["Content-Type"] != "application/json":
                        raise ValueError("类型无效")
                    size = self.headers["Content-Length"]
                    if not size.isascii() or not size.isdigit() or not 0 < int(size) <= MAX_BODY_BYTES:
                        raise ValueError("正文大小无效")
                    operation_id = self.headers["X-Exm-Operation-Id"]
                    request_id = self.headers["X-Exm-Request-Id"]
                    if str(UUID(operation_id)) != operation_id or UUID(operation_id).int == 0:
                        raise ValueError("操作引用无效")
                    if self.headers["Idempotency-Key"] != operation_id or not _REFERENCE.fullmatch(request_id):
                        raise ValueError("请求关联无效")
                    data = bytearray()
                    while len(data) < int(size):
                        remaining = deadline - time.monotonic()
                        if remaining <= 0:
                            raise TimeoutError("请求已截止")
                        self.connection.settimeout(remaining)
                        chunk = self.rfile.read1(min(16 * 1024, int(size) - len(data)))
                        if not chunk:
                            break
                        data.extend(chunk)
                    if len(data) != int(size):
                        raise ValueError("正文不完整")
                    body = json.loads(data, object_pairs_hook=_strict_object, parse_constant=_reject_constant)
                    status, response, disconnect = fixture._invoke(operation_id, request_id, body)
                    self._respond(status, response, disconnect)
                except (ValueError, UnicodeError, TimeoutError, RecursionError):
                    self._respond(400, {"error": "fixture_invalid_request"})
                except OSError:
                    self._respond(503, {"error": "fixture_storage_unconfirmed"})

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        # server_close 必须 join 请求线程后才允许清理状态，不以 daemon/主线程退出冒充回收。
        self._server.daemon_threads = False
        self._server.block_on_close = True
        self._thread = threading.Thread(target=self._server.serve_forever, name="reference-documents", daemon=True)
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
                raise RuntimeError("参考服务线程未回收")
            self._thread = None
        self._closing = True
        self._temporary.cleanup()

    def __enter__(self) -> "ReferenceDocumentsFixture":
        return self.start()

    def __exit__(self, *_args: Any) -> None:
        self.close()


def main() -> None:
    parser = argparse.ArgumentParser(description="仅启动隔离 loopback 文档验收替身，不加载生产配置")
    parser.add_argument("--serve", action="store_true", required=True)
    parser.parse_args()
    with ReferenceDocumentsFixture() as fixture:
        print(json.dumps({"url": fixture.url, "remoteInstanceId": fixture.remote_instance_id,
                          "stateDirectory": str(fixture.root)}, ensure_ascii=False), flush=True)
        try:
            threading.Event().wait()
        except KeyboardInterrupt:
            pass


if __name__ == "__main__":
    main()
