"""仅显式启动的隔离 loopback AI 协议替身；fixed deterministic，不是真实模型。

任务、文档、计数与实际产物位于仓库外。批准、时钟、故障和 oracle 只在测试控制面，
HTTP/prompt 无权选择它们；没有文件/命令/工具/发布/模型/长记忆接口，不用于生产。
这是远端协议语义替身，不替代宿主原操作账本、当前授权、根预算或原响应证明。
"""

from __future__ import annotations

import argparse
import copy
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import socket
import tempfile
import threading
import time
from typing import Any
from uuid import UUID, uuid4


MAX_BODY_BYTES = 64 * 1024
MAX_TEXT_BYTES = 16 * 1024
MAX_TASKS = 128
MAX_RECEIPTS = 512
MAX_EVENTS = 64
MAX_STATE_BYTES = 16 * 1024 * 1024
START_PATH = "/v1/ai/start"
STATUS_PATH = "/v1/ai/status"
EVENT_PATH = "/v1/ai/event"
ANSWER_PATH = "/v1/ai/answer"
CANCEL_PATH = "/v1/ai/cancel"
_REFERENCE = re.compile(r"[A-Za-z0-9_.:-]{1,128}\Z")


def _encode(value: Any) -> bytes:
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode("utf-8")


def _strict_object(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result: dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("重复 JSON 字段")
        result[key] = value
    return result


def _reject_constant(_value: str) -> Any:
    raise ValueError("非法 JSON 常量")


def _reference(value: Any) -> str:
    if not isinstance(value, str) or not _REFERENCE.fullmatch(value):
        raise ValueError("引用无效")
    return value


def _uuid(value: Any) -> str:
    if not isinstance(value, str) or str(UUID(value)) != value or UUID(value).int == 0:
        raise ValueError("UUID 无效")
    return value


def _object(value: Any, fields: set[str]) -> dict[str, Any]:
    if not isinstance(value, dict) or set(value) != fields:
        raise ValueError("缺失或未声明字段")
    return value


class _BoundedServer(ThreadingHTTPServer):
    """固定并发，不以无限 HTTP 请求线程冒充有界替身。"""

    def __init__(self, address: tuple[str, int], handler: type[BaseHTTPRequestHandler]) -> None:
        self._slots = threading.BoundedSemaphore(8)
        self.daemon_threads = False
        self.block_on_close = True
        super().__init__(address, handler)

    def process_request(self, request: socket.socket, client_address: Any) -> None:
        if not self._slots.acquire(blocking=False):
            self.shutdown_request(request)
            return
        try:
            super().process_request(request, client_address)
        except BaseException:
            self._slots.release()
            raise

    def process_request_thread(self, request: socket.socket, client_address: Any) -> None:
        try:
            super().process_request_thread(request, client_address)
        finally:
            self._slots.release()


class ReferenceAiFixture:
    """管理控制面不从任务参数构造；普通调用仅能消费 exact approval。"""

    def __init__(self) -> None:
        parent = Path(os.environ.get("EXM_TEST_TMPDIR", "/tmp/opencode")).resolve()
        repository = Path(__file__).resolve().parents[1]
        if parent.is_relative_to(repository):
            raise ValueError("替身状态/产物必须位于仓库外")
        parent.mkdir(parents=True, exist_ok=True)
        self._temporary = tempfile.TemporaryDirectory(prefix="connection-reference-ai-", dir=parent)
        self.root = Path(self._temporary.name)
        self._path = self.root / "remote-state.json"
        self._artifacts = self.root / "artifacts"
        self._artifacts.mkdir()
        self._lock = threading.Lock()
        self._connections_lock = threading.Lock()
        self._connections: set[socket.socket] = set()
        self._closing = False
        self._server: _BoundedServer | None = None
        self._thread: threading.Thread | None = None
        self._approved: dict[str, dict[str, Any]] = {}
        self._requests = 0
        self._unavailable = False
        self._offline = False
        self._disconnect: str | None = None
        self._epoch_ms = int(time.time() * 1000)
        self._started = time.monotonic()
        self._clock_offset = 0
        self._state: dict[str, Any] = {
            "schemaVersion": 1, "remoteInstanceId": str(uuid4()), "tasks": {}, "receipts": {},
            "counts": {"starts": 0, "executions": 0, "answers": 0, "cancels": 0, "results": 0,
                       "publish": 0, "tools": 0, "models": 0},
            "documents": {"account-a": {"document-a": {"revision": 1, "content": "仅批准的账户 A 文档"}},
                          "account-b": {"document-a": {"revision": 1, "content": "账户 B 的独立文档"}}},
        }
        self._persist(self._state)

    def _now(self) -> int:
        return self._epoch_ms + int((time.monotonic() - self._started) * 1000) + self._clock_offset

    @property
    def now_ms(self) -> int:
        with self._lock:
            return self._now()

    @property
    def remote_instance_id(self) -> str:
        return self._state["remoteInstanceId"]

    @property
    def base_url(self) -> str:
        if self._server is None:
            raise RuntimeError("替身尚未显式启动")
        return f"http://127.0.0.1:{self._server.server_port}"

    def advance_clock(self, milliseconds: int) -> None:
        if type(milliseconds) is not int or milliseconds < 0:
            raise ValueError("测试时钟只能前进")
        with self._lock:
            self._clock_offset += milliseconds

    def disconnect_after_once(self, action: str) -> None:
        if action not in {"start", "answer", "cancel"}:
            raise ValueError("未知故障边界")
        with self._lock:
            self._disconnect = action

    def set_unavailable(self, unavailable: bool) -> None:
        with self._lock:
            self._offline = unavailable  # 仅网络故障；不能清除耐久提交未知的永久关闭态。

    def approve_start(self, operation_id: str, request_id: str, body: dict[str, Any],
                      exact_materials: tuple[str, ...], question_subject: str = "clarification") -> None:
        """仅测试宿主可调用；批准完整意图/确切材料，不接受 HTTP 扩权或 prompt 承诺。"""
        _uuid(operation_id)
        _reference(request_id)
        self._validate_start(operation_id, body)
        if question_subject not in {"clarification", "additional_data", "tool_use", "additional_fees", "publish"}:
            raise ValueError("未知问题主题")
        with self._lock:
            if self._unavailable or len(self._approved) >= MAX_TASKS:
                raise ValueError("批准已关闭或容量耗尽，不清除旧记录")
            if operation_id in self._approved or operation_id in self._state["receipts"]:
                raise ValueError("原批准不能覆盖/重新签发")
            materials = body["materials"]
            if tuple(item["reference"] for item in materials) != exact_materials:
                raise ValueError("材料与独立批准清单不符")
            for item in materials:
                actual = self._state["documents"].get(body["accountRef"], {}).get(item["reference"])
                if actual is None or actual != {"revision": item["revision"], "content": item["content"]}:
                    raise ValueError("材料不是实际批准账户的确切文档版本/正文")
            self._approved[operation_id] = {
                "fingerprint": hashlib.sha256(_encode({"requestId": request_id, "body": body})).hexdigest(),
                "subject": question_subject,
            }

    def revoke_task(self, task_id: str) -> None:
        """测试权限 owner 撤权；不存在 HTTP revoke/管理授权入口。"""
        with self._lock:
            next_state = copy.deepcopy(self._state)
            next_state["tasks"][_uuid(task_id)]["closed"] = "authority_revoked"
            self._commit(next_state)

    def oracle(self) -> dict[str, Any]:
        """重读实际状态/产物文件，不使用模型文本或协议回执宣称成功。"""
        with self._lock:
            stored = json.loads(self._path.read_bytes(), object_pairs_hook=_strict_object)
            artifacts = {}
            for task_id in stored["tasks"]:
                path = self._artifacts / f"{_uuid(task_id)}.json"
                if path.exists():
                    artifacts[task_id] = json.loads(path.read_bytes(), object_pairs_hook=_strict_object)
            return {"state": stored, "artifacts": artifacts, "requests": self._requests}

    def _persist(self, state: dict[str, Any]) -> None:
        self._write_file(self._path, _encode(state))

    def _write_file(self, target: Path, data: bytes) -> None:
        temporary = target.with_name(f".{target.name}-{uuid4()}.tmp")
        try:
            with temporary.open("xb") as output:
                output.write(data)
                output.flush()
                os.fsync(output.fileno())
            os.replace(temporary, target)
            directory = os.open(target.parent, os.O_RDONLY | os.O_DIRECTORY)
            try:
                os.fsync(directory)
            finally:
                os.close(directory)
        finally:
            temporary.unlink(missing_ok=True)

    def _commit(self, next_state: dict[str, Any]) -> None:
        if self._unavailable:
            raise RuntimeError("耐久提交未知，禁止沿旧内存覆盖")
        if len(_encode(next_state)) > MAX_STATE_BYTES:
            raise ValueError("状态字节已满，不能裁剪未知证据")
        try:
            self._persist(next_state)
        except OSError:
            self._unavailable = True  # rename/目录同步不确定时不能沿旧内存继续发任务。
            raise
        self._state = next_state

    def _validate_start(self, operation_id: str, body: Any) -> None:
        _object(body, {"connection", "bindingId", "bindingRevision", "capabilityRevision",
                       "accountRef", "projectId", "sessionId", "rootExecutionId", "executionId",
                       "memberInstanceId", "evidenceSessionId", "prompt", "materials", "deadlineUnixMs"})
        # attempt 是发送前原账本持久的 operationId，由受控传输头带入；不是 prompt 字段。
        _uuid(operation_id)
        for field in ("bindingId", "accountRef", "projectId", "sessionId", "rootExecutionId", "executionId",
                      "memberInstanceId", "evidenceSessionId"):
            _reference(body[field])
        connection = _object(body["connection"], {"instanceId", "connectionId", "generation", "kind"})
        for field in ("instanceId", "connectionId", "generation"):
            _uuid(connection[field])
        if connection["kind"] != "external_agent" or body["evidenceSessionId"] == body["sessionId"]:
            raise ValueError("不是独立 AI 身份/证据会话")
        for field in ("bindingRevision", "capabilityRevision", "deadlineUnixMs"):
            if type(body[field]) is not int or not 0 < body[field] < 1 << 64:
                raise ValueError("revision/截止无效")
        if not isinstance(body["prompt"], str) or len(body["prompt"].encode()) > MAX_TEXT_BYTES:
            raise ValueError("提示文本超限")
        if not isinstance(body["materials"], list) or len(body["materials"]) > 8:
            raise ValueError("材料数量超限")
        seen = set()
        for material in body["materials"]:
            _object(material, {"reference", "revision", "content"})
            name = _reference(material["reference"])
            if name in seen or type(material["revision"]) is not int or material["revision"] <= 0:
                raise ValueError("重复材料/版本无效")
            if not isinstance(material["content"], str) or len(material["content"].encode()) > MAX_TEXT_BYTES:
                raise ValueError("材料正文超限")
            seen.add(name)
        if len(_encode(body)) > MAX_BODY_BYTES:
            raise ValueError("完整 start 正文超限")

    def _event(self, task: dict[str, Any], event: dict[str, Any]) -> None:
        if len(task["events"]) >= MAX_EVENTS:
            raise ValueError("事件历史已满，不丢旧 replay 记录")
        task["events"].append({"version": {"major": 1, "minor": 0}, "operationId": task["operationId"],
                               "requestId": task["requestId"], "startAttemptId": task["operationId"],
                               "remote": task["remote"], "eventId": str(uuid4()), "sequence": len(task["events"]) + 1,
                               "event": event})

    def _task(self, operation_id: str, remote: Any) -> dict[str, Any] | None:
        _object(remote, {"operationId", "executionId", "connection", "remoteInstanceId", "taskId", "contextId"})
        task = self._state["tasks"].get(_uuid(remote["taskId"]))
        if task is None or task["operationId"] != operation_id or task["remote"] != remote:
            return None
        return task

    def _closed(self, task: dict[str, Any]) -> str | None:
        if task["closed"] is not None:
            return task["closed"]
        if self._now() >= min(task["deadlineUnixMs"], task["question"]["deadlineUnixMs"]):
            return "expired"
        return None

    def _start(self, operation_id: str, request_id: str, body: Any) -> tuple[int, dict[str, Any], bool]:
        self._validate_start(operation_id, body)
        fingerprint = hashlib.sha256(_encode({"requestId": request_id, "body": body})).hexdigest()
        previous = self._state["receipts"].get(operation_id)
        if previous is not None:
            if previous["fingerprint"] != fingerprint:
                return 409, {"error": "start_idempotency_conflict"}, False
            return 202, copy.deepcopy(previous["response"]), False
        approval = self._approved.get(operation_id)
        if approval is None or approval["fingerprint"] != fingerprint:
            return 403, {"error": "exact_approval_required"}, False
        if not self._now() < body["deadlineUnixMs"] <= self._now() + 600_000:
            return 410, {"error": "start_expired"}, False
        if len(self._state["tasks"]) >= MAX_TASKS or len(self._state["receipts"]) >= MAX_RECEIPTS:
            return 429, {"error": "fixture_capacity"}, False
        for task in self._state["tasks"].values():
            if task["input"]["memberInstanceId"] == body["memberInstanceId"] or task["input"]["evidenceSessionId"] == body["evidenceSessionId"]:
                return 409, {"error": "member_evidence_scope_reused"}, False
        task_id, context_id = str(uuid4()), str(uuid4())
        remote = {"operationId": operation_id, "executionId": body["executionId"], "connection": body["connection"],
                  "remoteInstanceId": self.remote_instance_id, "taskId": task_id, "contextId": context_id}
        question = {"questionId": str(uuid4()), "subject": approval["subject"],
                    "deadlineUnixMs": body["deadlineUnixMs"], "text": "请明确本任务受众；回答不批准发布/工具/新增费用。"}
        task = {"operationId": operation_id, "requestId": request_id, "remote": remote, "input": body,
                "deadlineUnixMs": body["deadlineUnixMs"], "question": question, "answer": None,
                "events": [], "closed": None, "usage": {"confidence": "unknown", "total": None}}
        self._event(task, {"kind": "progress", "text": "确定性协议替身已受理；未调用模型。"})
        self._event(task, {"kind": "question", **question})
        response = {"version": {"major": 1, "minor": 0}, "operationId": operation_id, "requestId": request_id,
                    "startAttemptId": operation_id, "remoteInstanceId": self.remote_instance_id,
                    "taskId": task_id, "contextId": context_id}
        next_state = copy.deepcopy(self._state)
        next_state["tasks"][task_id] = task
        next_state["receipts"][operation_id] = {"fingerprint": fingerprint, "response": response}
        next_state["counts"]["starts"] += 1
        next_state["counts"]["executions"] += 1
        self._commit(next_state)
        return 202, copy.deepcopy(response), self._take_disconnect("start")

    def _take_disconnect(self, action: str) -> bool:
        if self._disconnect == action:
            self._disconnect = None
            return True
        return False

    def _invoke(self, path: str, operation_id: str, request_id: str, body: Any) -> tuple[int, dict[str, Any], bool]:
        with self._lock:
            if self._unavailable or self._offline:
                return 503, {"error": "fixture_unavailable_or_storage_unconfirmed"}, False
            if path == START_PATH:
                return self._start(operation_id, request_id, body)
            if path == STATUS_PATH:
                remote = body
            else:
                fields = {"remote"}
                if path == EVENT_PATH:
                    fields |= {"afterSequence"}
                elif path == ANSWER_PATH:
                    fields |= {"questionId", "replyId", "answer"}
                _object(body, fields)
                remote = body["remote"]
            task = self._task(operation_id, remote)
            if task is None:
                return 404, {"error": "exact_task_not_found"}, False
            closed = self._closed(task)
            if path == STATUS_PATH:
                report = "result_received" if task["answer"] is not None else "awaiting_input"
                if closed is not None:
                    report = "text_reported"  # 观察分类，不把关闭原因冒充取消确认/无效果。
                return 200, {"remote": remote, "outcome": {"kind": "report", "report": {"kind": report}}}, False
            if task["requestId"] != request_id:
                return 403, {"error": "original_request_required"}, False
            if path == EVENT_PATH:
                sequence = body["afterSequence"]
                if type(sequence) is not int or sequence < 0:
                    raise ValueError("事件序列无效")
                for event in task["events"]:
                    if event["sequence"] > sequence:
                        return 200, copy.deepcopy(event), False  # 重复读取返回同一事件，不新造贡献。
                return 200, {"kind": "no_event"}, False
            if path == CANCEL_PATH:
                if closed is not None:
                    return 200, {"kind": "local_input_closed", "remoteStopConfirmed": False}, False
                next_state = copy.deepcopy(self._state)
                next_state["tasks"][remote["taskId"]]["closed"] = "cancelled"
                next_state["counts"]["cancels"] += 1
                self._commit(next_state)
                return 200, {"kind": "local_input_closed", "remoteStopConfirmed": False}, self._take_disconnect("cancel")
            if path != ANSWER_PATH:
                raise ValueError("未知动作")
            _reference(body["questionId"])
            _uuid(body["replyId"])
            if not isinstance(body["answer"], str) or len(body["answer"].encode()) > MAX_TEXT_BYTES:
                raise ValueError("回答超限")
            if closed is not None:
                return 410, {"error": "task_input_closed"}, False
            if task["question"]["questionId"] != body["questionId"]:
                return 409, {"error": "wrong_question"}, False
            if task["question"]["subject"] != "clarification":
                return 403, {"error": "separate_authorization_required"}, False
            if task["answer"] is not None:
                if task["answer"] != {"replyId": body["replyId"], "answer": body["answer"]}:
                    return 409, {"error": "reply_replay_conflict"}, False
                return 200, {"kind": "answer_received", "taskId": remote["taskId"], "replyId": body["replyId"]}, False
            # 实际文件不是模型“已完成”的文本。内容固定构造，不解释 prompt/answer 指令。
            artifact = {"taskId": remote["taskId"], "operationId": operation_id,
                        "projectId": task["input"]["projectId"], "memberInstanceId": task["input"]["memberInstanceId"],
                        "evidenceSessionId": task["input"]["evidenceSessionId"],
                        "materials": task["input"]["materials"], "answer": body["answer"],
                        "content": "fixed deterministic：仅批准材料的草稿；未发布、未执行工具、未调用模型。"}
            try:
                self._write_file(self._artifacts / f"{remote['taskId']}.json", _encode(artifact))
                next_state = copy.deepcopy(self._state)
                updated = next_state["tasks"][remote["taskId"]]
                updated["answer"] = {"replyId": body["replyId"], "answer": body["answer"]}
                self._event(updated, {"kind": "result", "text": artifact["content"]})
                next_state["counts"]["answers"] += 1
                next_state["counts"]["results"] += 1
                self._commit(next_state)
            except OSError:
                self._unavailable = True  # 文件已写但任务确认丢失也不能再执行。
                raise
            return 200, {"kind": "answer_received", "taskId": remote["taskId"], "replyId": body["replyId"]}, self._take_disconnect("answer")

    def start(self) -> "ReferenceAiFixture":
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
                pass  # 不记录任务正文、鉴权头、私有材料或异常原文。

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
                if self.path not in {START_PATH, STATUS_PATH, EVENT_PATH, ANSWER_PATH, CANCEL_PATH}:
                    self._respond(404, {"error": "fixture_route_not_found"})
                    return
                try:
                    if self.headers.get_all("Authorization") or self.headers.get_all("Transfer-Encoding"):
                        raise ValueError("不接凭据或无界传输")
                    required = {"Content-Type", "Content-Length", "X-Exm-Operation-Id"}
                    required |= {"X-Exm-Query-Ref", "X-Exm-Connection-Action"} if self.path == STATUS_PATH else {"X-Exm-Request-Id"}
                    if self.path == START_PATH:
                        required |= {"Idempotency-Key"}
                    for header in required:
                        if len(self.headers.get_all(header, [])) != 1:
                            raise ValueError("缺失或重复头")
                    if self.headers["Content-Type"] != "application/json":
                        raise ValueError("类型无效")
                    length = self.headers["Content-Length"]
                    if not length.isascii() or not length.isdigit() or not 0 < int(length) <= MAX_BODY_BYTES:
                        raise ValueError("正文大小无效")
                    operation_id = _uuid(self.headers["X-Exm-Operation-Id"])
                    request_id = _reference(self.headers["X-Exm-Request-Id"]) if self.path != STATUS_PATH else "status-query"
                    if self.path == START_PATH and self.headers["Idempotency-Key"] != operation_id:
                        raise ValueError("幂等关联无效")
                    if self.path == STATUS_PATH:
                        _uuid(self.headers["X-Exm-Query-Ref"])
                        if self.headers["X-Exm-Connection-Action"] != "status":
                            raise ValueError("查询动作无效")
                    deadline = time.monotonic() + 5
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
                    body = json.loads(data, object_pairs_hook=_strict_object, parse_constant=_reject_constant)
                    status, response, disconnect = fixture._invoke(self.path, operation_id, request_id, body)
                    self._respond(status, response, disconnect)
                except (ValueError, UnicodeError, TimeoutError, RecursionError):
                    self._respond(400, {"error": "fixture_invalid_request"})
                except OSError:
                    self._respond(503, {"error": "fixture_storage_unconfirmed"})

        self._server = _BoundedServer(("127.0.0.1", 0), Handler)
        self._thread = threading.Thread(target=self._server.serve_forever, name="reference-ai", daemon=True)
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
                raise RuntimeError("AI 替身线程未回收")
            self._thread = None
        self._closing = True
        self._temporary.cleanup()

    def __enter__(self) -> "ReferenceAiFixture":
        return self.start()

    def __exit__(self, *_args: Any) -> None:
        self.close()


def main() -> None:
    parser = argparse.ArgumentParser(description="仅启动隔离 AI 协议替身；不加载生产配置，不是真实模型")
    parser.add_argument("--serve", action="store_true", required=True)
    parser.parse_args()
    with ReferenceAiFixture() as fixture:
        print(json.dumps({"baseUrl": fixture.base_url, "remoteInstanceId": fixture.remote_instance_id,
                          "stateDirectory": str(fixture.root), "backend": "fixed_deterministic_protocol_fixture"}), flush=True)
        try:
            threading.Event().wait()
        except KeyboardInterrupt:
            pass


if __name__ == "__main__":
    main()
