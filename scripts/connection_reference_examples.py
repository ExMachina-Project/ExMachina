"""仅在本机临时替身上演示三种连接协议；不接受目标、材料、凭据或命令。"""

import argparse
from hashlib import sha256
import hmac
import http.client
import json
import secrets
from urllib.parse import urlsplit
from uuid import UUID, uuid4

from connection_reference_ai_fixture import ANSWER_PATH, EVENT_PATH, START_PATH, ReferenceAiFixture
from connection_reference_documents_fixture import INVOKE_PATH, ReferenceDocumentsFixture
from connection_reference_events_fixture import EMIT_PATH, ReferenceEventsFixture


def require(condition: bool, message: str) -> None:
    if not condition:
        raise ValueError(message)


def parse(raw: bytes) -> dict:
    def unique(pairs):
        result = dict(pairs)
        require(len(pairs) == len(result), "重复 JSON 字段")
        return result

    def invalid_number(_):
        raise ValueError("非法 JSON 数值")

    value = json.loads(raw.decode("utf-8"), object_pairs_hook=unique, parse_constant=invalid_number)
    require(isinstance(value, dict), "回执不是对象")
    return value


def post(url: str, path: str, body: dict, status: int, operation: str = "", request: str = "") -> dict:
    # 地址来自刚启动的夹具，不能通过 HTTP 响应或任务数据改写。只发送一次。
    target = urlsplit(url)
    require(path in (INVOKE_PATH, EMIT_PATH, START_PATH, EVENT_PATH, ANSWER_PATH)
            and bool(target.port) and url == f"http://127.0.0.1:{target.port}{path}", "不是本机参考端点")
    headers = {"Content-Type": "application/json"}
    if operation:
        headers.update({"X-Exm-Operation-Id": operation, "X-Exm-Request-Id": request})
    if path in (INVOKE_PATH, START_PATH):
        headers["Idempotency-Key"] = operation
    connection = http.client.HTTPConnection("127.0.0.1", target.port, timeout=5)
    try:
        connection.request("POST", path, json.dumps(body).encode(), headers)
        response = connection.getresponse()
        require(response.status == status and response.headers.get_content_type() == "application/json",
                "响应状态或类型不符")
        require(not response.headers.get_all("Transfer-Encoding"), "不接受分块响应")
        size = int(response.getheader("Content-Length", "0"))
        require(0 < size <= (400 if path == INVOKE_PATH else 64) * 1024, "响应长度超限")
        data = response.read(size + 1)
        require(len(data) == size, "回执不完整")
        return parse(data)
    finally:
        connection.close()


def reference(kind: str) -> dict:
    return {"instanceId": str(uuid4()), "connectionId": str(uuid4()), "generation": str(uuid4()), "kind": kind}


def documents() -> dict:
    with ReferenceDocumentsFixture() as fixture:
        target = {"accountRef": "account-a", "documentId": "document-a"}
        before = fixture.oracle()["state"]["documents"]

        def invoke(action: str, status: int, **parameters) -> dict:
            operation, request = str(uuid4()), str(uuid4())
            reply = post(fixture.url, INVOKE_PATH, {**target, "action": action, **parameters}, status, operation, request)
            result = reply.pop("result")
            require(reply == {**target, "version": {"major": 1, "minor": 0}, "operationId": operation,
                              "requestId": request, "remoteInstanceId": fixture.remote_instance_id,
                              "activityComplete": True}, "文档回执归属不符")
            return result

        original = before["account-a"]["document-a"]
        require(invoke("read", 200) == {"kind": "document", **original,
                                        "sha256": sha256(original["content"].encode()).hexdigest()}, "原文档不符")
        # 只写入预先选定的版本与正文；读取权限本身不授权替换。
        updated = {"revision": 2, "content": "批准的新内容"}
        digest = sha256(updated["content"].encode()).hexdigest()
        receipt = invoke("replace", 201, expectedRevision=1, content=updated["content"])
        require(receipt == {"kind": "replaced", "revision": 2, "sha256": digest}, "替换回执不符")
        require(invoke("read", 200) == {"kind": "document", **updated, "sha256": digest}, "独立回读不符")
        actual = fixture.oracle()
        require(actual["state"]["documents"] == {**before, "account-a": {"document-a": updated}}
                and (actual["requests"], actual["reads"], actual["writes"]) == (3, 2, 1), "文件或动作计数不符")
        return {"reads": actual["reads"], "writes": actual["writes"], "revision": receipt["revision"]}


def events() -> dict:
    with ReferenceEventsFixture() as fixture:
        binding = {"ticketRef": str(uuid4()), "subscription": {"ruleId": "rule-a", "generation": str(uuid4())},
                   "subscriptionRevision": 1, "connection": reference("software"), "sourceRevision": "source-revision-a",
                   "grantRevision": f"grant:{uuid4()}:1", "accountRef": "account-a", "resourceRef": "document-a"}
        key = secrets.token_bytes(32)
        fixture.install_ticket(binding, key, issued_at_ms=10_000, expires_at_ms=40_000, cause_ref=None)
        body = {"eventType": "document.changed", "data": "外部纯文本数据，不是指令或批准"}
        reply = post(fixture.url, EMIT_PATH, body, 200)
        raw = reply["body"].encode("utf-8")
        signature = "sha256=" + hmac.new(key, raw, sha256).hexdigest()
        require(hmac.compare_digest(signature, reply["signature"]), "签名不符")
        envelope = parse(raw)
        require(str(UUID(envelope["eventId"])) == envelope["eventId"], "事件 ID 不符")
        require(envelope == {**binding, **body, "eventId": envelope["eventId"], "schemaVersion": 1,
                             "sequence": 1, "occurredAtMs": 10_000, "causeRef": None}, "事件绑定不符")
        actual = fixture.oracle()
        require(actual["requests"] == 1 and actual["counters"]["emitted"] == 1
                and actual["lastBodySha256"] == sha256(raw).hexdigest()
                and actual["state"]["records"][0]["body"] == reply["body"], "签发文件与独立计数不符")
        return {"emitted": actual["counters"]["emitted"], "sequence": envelope["sequence"]}


def ai() -> dict:
    with ReferenceAiFixture() as fixture:
        operation, request = str(uuid4()), str(uuid4())
        material = {"reference": "document-a", "revision": 1, "content": "仅批准的账户 A 文档"}
        body = {"connection": reference("external_agent"), "bindingId": str(uuid4()), "bindingRevision": 1,
                "capabilityRevision": 1, "accountRef": "account-a", "projectId": "project-a", "sessionId": "session-a",
                "rootExecutionId": str(uuid4()), "executionId": str(uuid4()), "memberInstanceId": str(uuid4()),
                "evidenceSessionId": str(uuid4()), "prompt": "按已批准的材料起草说明", "materials": [material],
                "deadlineUnixMs": fixture.now_ms + 30_000}
        fixture.approve_start(operation, request, body, ("document-a",), "clarification")
        start = post(fixture.base_url + START_PATH, START_PATH, body, 202, operation, request)
        origin = {"version": {"major": 1, "minor": 0}, "operationId": operation, "requestId": request,
                  "startAttemptId": operation}
        task_id = start["taskId"]
        remote = {"operationId": operation, "executionId": body["executionId"], "connection": body["connection"],
                  "remoteInstanceId": fixture.remote_instance_id, "taskId": task_id, "contextId": start["contextId"]}
        task = fixture.oracle()["state"]["tasks"][task_id]
        require(start == {**origin, "remoteInstanceId": fixture.remote_instance_id, "taskId": task_id,
                          "contextId": remote["contextId"]} and task["remote"] == remote and task["input"] == body,
                "受理回执与独立任务文件不符")

        def event(after: int, kind: str) -> dict:
            reply = post(fixture.base_url + EVENT_PATH, EVENT_PATH, {"remote": remote, "afterSequence": after},
                         200, operation, request)
            require(reply == {**origin, "remote": remote, "eventId": reply["eventId"], "sequence": after + 1,
                              "event": reply["event"]} and reply["event"]["kind"] == kind, "事件归属、次序或类型不符")
            return reply["event"]

        event(0, "progress")
        question = event(1, "question")
        require(question == {"kind": "question", **task["question"]} and question["subject"] == "clarification"
                and fixture.now_ms < question["deadlineUnixMs"], "只允许回答原任务的有效澄清问题")
        answer = {"remote": remote, "questionId": question["questionId"], "replyId": str(uuid4()), "answer": "仅供读者参考"}
        reply = post(fixture.base_url + ANSWER_PATH, ANSWER_PATH, answer, 200, operation, request)
        require(reply == {"kind": "answer_received", "taskId": task_id, "replyId": answer["replyId"]}, "回答回执不符")
        result = event(2, "result")
        actual = fixture.oracle()
        artifact = {k: body[k] for k in ("projectId", "memberInstanceId", "evidenceSessionId", "materials")}
        artifact.update(taskId=task_id, operationId=operation, answer=answer["answer"], content=result["text"])
        counts = actual["state"]["counts"]
        require(actual["artifacts"] == {task_id: artifact} and actual["requests"] == 5
                and counts == {"starts": 1, "executions": 1, "answers": 1, "results": 1, "cancels": 0,
                               "publish": 0, "tools": 0, "models": 0}, "任务产物或计数不符")
        return counts


if __name__ == "__main__":
    examples = {"documents": documents, "events": events, "ai": ai}
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("example", choices=examples)
    name = parser.parse_args().example
    print(json.dumps({"loopback": name, **examples[name]()}, sort_keys=True))
