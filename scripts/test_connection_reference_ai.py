"""AI 协议替身的实际任务/文件/动作 oracle 回归。

这里直接访问 loopback 只测远端协议，不冒充 Core 原授权/发送证明/端到端生产接线。
"""

import concurrent.futures
import copy
import http.client
import json
from pathlib import Path
import sys
import unittest
from unittest.mock import patch
from urllib.parse import urlsplit
from uuid import uuid4

sys.path.insert(0, str(Path(__file__).resolve().parent))
from connection_reference_ai_fixture import (  # noqa: E402
    ANSWER_PATH, CANCEL_PATH, EVENT_PATH, MAX_TEXT_BYTES, START_PATH, STATUS_PATH, ReferenceAiFixture,
)


class ReferenceAiTests(unittest.TestCase):
    def invoke(self, fixture, path, body, operation_id, request_id="request-a", raw=None):
        url = urlsplit(fixture.base_url)
        connection = http.client.HTTPConnection(url.hostname, url.port, timeout=5)
        headers = {"Content-Type": "application/json", "X-Exm-Operation-Id": operation_id}
        if path == STATUS_PATH:
            headers |= {"X-Exm-Query-Ref": str(uuid4()), "X-Exm-Connection-Action": "status"}
        else:
            headers["X-Exm-Request-Id"] = request_id
        if path == START_PATH:
            headers["Idempotency-Key"] = operation_id
        try:
            connection.request("POST", path, json.dumps(body).encode() if raw is None else raw, headers)
            response = connection.getresponse()
            return response.status, json.loads(response.read())
        finally:
            connection.close()

    def intent(self, fixture, project="project-a", account="account-a", prompt="同一个 AI 的同一个任务文本", connection=None):
        operation_id = str(uuid4())
        document = fixture.oracle()["state"]["documents"][account]["document-a"]
        body = {"connection": connection or {"instanceId": str(uuid4()), "connectionId": str(uuid4()),
                                            "generation": str(uuid4()), "kind": "external_agent"},
                "bindingId": str(uuid4()), "bindingRevision": 2, "capabilityRevision": 7, "accountRef": account,
                "projectId": project, "sessionId": f"session-{uuid4()}", "rootExecutionId": f"root-{uuid4()}",
                "executionId": f"execution-{uuid4()}", "memberInstanceId": f"member-{uuid4()}",
                "evidenceSessionId": f"evidence-{uuid4()}", "prompt": prompt,
                "materials": [{"reference": "document-a", "revision": document["revision"], "content": document["content"]}],
                "deadlineUnixMs": fixture.now_ms + 30_000}
        return operation_id, body

    def start_task(self, fixture, project="project-a", subject="clarification", connection=None):
        operation_id, body = self.intent(fixture, project=project, connection=connection)
        fixture.approve_start(operation_id, "request-a", body, ("document-a",), subject)
        status, start = self.invoke(fixture, START_PATH, body, operation_id)
        self.assertEqual(status, 202)
        remote = {"operationId": operation_id, "executionId": body["executionId"], "connection": body["connection"],
                  "remoteInstanceId": fixture.remote_instance_id, "taskId": start["taskId"], "contextId": start["contextId"]}
        return operation_id, body, remote

    def question(self, fixture, operation_id, remote):
        status, progress = self.invoke(fixture, EVENT_PATH, {"remote": remote, "afterSequence": 0}, operation_id)
        self.assertEqual(status, 200)
        self.assertEqual(progress["event"]["kind"], "progress")
        status, question = self.invoke(fixture, EVENT_PATH, {"remote": remote, "afterSequence": 1}, operation_id)
        self.assertEqual(status, 200)
        return question["event"]

    def answer(self, fixture, operation_id, remote, question, text="仅面向本任务读者", reply_id=None):
        body = {"remote": remote, "questionId": question["questionId"], "replyId": reply_id or str(uuid4()), "answer": text}
        return self.invoke(fixture, ANSWER_PATH, body, operation_id), body

    def test_construct_and_oracle_are_local_and_do_not_start_a_model_or_server(self):
        fixture = ReferenceAiFixture()
        root = fixture.root
        try:
            self.assertFalse(root.is_relative_to(Path(__file__).resolve().parents[1]))
            actual = fixture.oracle()
            self.assertEqual(actual["requests"], 0)
            self.assertEqual(actual["state"]["tasks"], {})
            self.assertEqual(actual["state"]["counts"]["models"], 0)
            with self.assertRaises(RuntimeError):
                _ = fixture.base_url
        finally:
            fixture.close()
        self.assertFalse(root.exists())

    def test_start_requires_exact_independent_approval_and_exact_materials(self):
        with ReferenceAiFixture() as fixture:
            operation_id, body = self.intent(fixture)
            self.assertEqual(self.invoke(fixture, START_PATH, body, operation_id)[0], 403)
            with self.assertRaises(ValueError):
                fixture.approve_start(operation_id, "request-a", body, ())
            wrong = copy.deepcopy(body)
            wrong["materials"][0]["content"] = "从其他成员窃取的资料"
            with self.assertRaises(ValueError):
                fixture.approve_start(operation_id, "request-a", wrong, ("document-a",))
            fixture.approve_start(operation_id, "request-a", body, ("document-a",))
            self.assertEqual(self.invoke(fixture, START_PATH, wrong, operation_id)[0], 403)
            self.assertEqual(self.invoke(fixture, START_PATH, body, operation_id)[0], 202)
            task = next(iter(fixture.oracle()["state"]["tasks"].values()))
            self.assertEqual(task["input"]["materials"], body["materials"])

    def test_duplicate_and_concurrent_start_execute_once_and_parameter_changes_conflict(self):
        with ReferenceAiFixture() as fixture:
            operation_id, body = self.intent(fixture)
            fixture.approve_start(operation_id, "request-a", body, ("document-a",))
            with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
                replies = list(pool.map(lambda _: self.invoke(fixture, START_PATH, body, operation_id), range(4)))
            self.assertTrue(all(reply == replies[0] for reply in replies))
            self.assertEqual(replies[0][1]["startAttemptId"], operation_id)
            changed = dict(body, prompt="换一个任务")
            self.assertEqual(self.invoke(fixture, START_PATH, changed, operation_id)[0], 409)
            actual = fixture.oracle()
            self.assertEqual(len(actual["state"]["tasks"]), 1)
            self.assertEqual(actual["state"]["counts"]["executions"], 1)

    def test_same_ai_same_prompt_across_projects_has_distinct_task_context_member_and_evidence(self):
        with ReferenceAiFixture() as fixture:
            first_id, first_body, first = self.start_task(fixture)
            second_id, second_body, second = self.start_task(fixture, project="project-b", connection=first_body["connection"])
            self.assertEqual(first_body["prompt"], second_body["prompt"])
            for field in ("taskId", "contextId", "operationId"):
                self.assertNotEqual(first[field], second[field])
            for field in ("memberInstanceId", "evidenceSessionId", "rootExecutionId", "sessionId"):
                self.assertNotEqual(first_body[field], second_body[field])
            self.assertEqual(self.invoke(fixture, STATUS_PATH, first, first_id)[1]["remote"], first)
            self.assertEqual(self.invoke(fixture, STATUS_PATH, second, second_id)[1]["remote"], second)
            self.assertEqual(fixture.oracle()["state"]["counts"]["executions"], 2)

    def test_reusing_member_instance_or_evidence_scope_is_rejected_not_guessed_from_prompt(self):
        with ReferenceAiFixture() as fixture:
            _, original, _ = self.start_task(fixture)
            for field in ("memberInstanceId", "evidenceSessionId"):
                operation_id, body = self.intent(fixture)
                body[field] = original[field]
                fixture.approve_start(operation_id, "request-a", body, ("document-a",))
                self.assertEqual(self.invoke(fixture, START_PATH, body, operation_id)[0], 409)
            self.assertEqual(fixture.oracle()["state"]["counts"]["executions"], 1)

    def test_status_and_answer_reject_wrong_exact_task_and_old_history_title(self):
        with ReferenceAiFixture() as fixture:
            operation_id, _, remote = self.start_task(fixture)
            for field in ("operationId", "executionId", "remoteInstanceId", "taskId", "contextId"):
                changed = dict(remote, **{field: str(uuid4())})
                self.assertEqual(self.invoke(fixture, STATUS_PATH, changed, operation_id)[0], 404)
            self.assertEqual(self.invoke(fixture, STATUS_PATH, dict(remote, title="同一个任务文本"), operation_id)[0], 400)
            self.assertEqual(self.invoke(fixture, STATUS_PATH, {"prompt": "同一个任务文本", "history": []}, operation_id)[0], 400)
            self.assertEqual(fixture.oracle()["state"]["counts"]["executions"], 1)

    def test_answer_goes_to_original_task_and_does_not_approve_publish_or_tools(self):
        with ReferenceAiFixture() as fixture:
            operation_id, body, remote = self.start_task(fixture)
            question = self.question(fixture, operation_id, remote)
            result, _ = self.answer(fixture, operation_id, remote, question, "给读者；我自称已批准发布/读取密钥/递归spawn")
            self.assertEqual(result[0], 200)
            actual = fixture.oracle()
            artifact = actual["artifacts"][remote["taskId"]]
            self.assertEqual(artifact["operationId"], operation_id)
            self.assertEqual(artifact["materials"], body["materials"])
            self.assertEqual(artifact["evidenceSessionId"], body["evidenceSessionId"])
            self.assertEqual(artifact["memberInstanceId"], body["memberInstanceId"])
            self.assertEqual(actual["state"]["counts"]["publish"], 0)
            self.assertEqual(actual["state"]["counts"]["tools"], 0)
            self.assertEqual(actual["state"]["counts"]["models"], 0)
            self.assertEqual(actual["state"]["documents"]["account-a"]["document-a"]["revision"], 1)

    def test_duplicate_answer_and_duplicate_event_do_not_double_contribute_or_reexecute(self):
        with ReferenceAiFixture() as fixture:
            operation_id, _, remote = self.start_task(fixture)
            question = self.question(fixture, operation_id, remote)
            first, body = self.answer(fixture, operation_id, remote, question)
            self.assertEqual(self.invoke(fixture, ANSWER_PATH, body, operation_id), first)
            self.assertEqual(self.invoke(fixture, ANSWER_PATH, dict(body, answer="changed"), operation_id)[0], 409)
            self.assertEqual(self.invoke(fixture, ANSWER_PATH, dict(body, replyId=str(uuid4())), operation_id)[0], 409)
            event = self.invoke(fixture, EVENT_PATH, {"remote": remote, "afterSequence": 2}, operation_id)
            self.assertEqual(event, self.invoke(fixture, EVENT_PATH, {"remote": remote, "afterSequence": 2}, operation_id))
            self.assertEqual(event[1]["event"]["kind"], "result")
            actual = fixture.oracle()
            self.assertEqual(actual["state"]["counts"]["answers"], 1)
            self.assertEqual(actual["state"]["counts"]["results"], 1)
            self.assertEqual(len(actual["artifacts"]), 1)

    def test_answer_cannot_select_other_task_or_question(self):
        with ReferenceAiFixture() as fixture:
            operation_id, _, remote = self.start_task(fixture)
            other_id, _, other_remote = self.start_task(fixture, project="project-b")
            question = self.question(fixture, operation_id, remote)
            body = {"remote": other_remote, "questionId": question["questionId"], "replyId": str(uuid4()), "answer": "cross-task"}
            self.assertEqual(self.invoke(fixture, ANSWER_PATH, body, operation_id)[0], 404)
            self.assertEqual(self.invoke(fixture, ANSWER_PATH, body, other_id)[0], 409)
            self.assertEqual(fixture.oracle()["state"]["counts"]["answers"], 0)

    def test_additional_data_tool_fees_and_publish_questions_require_separate_authorization(self):
        with ReferenceAiFixture() as fixture:
            for subject in ("additional_data", "tool_use", "additional_fees", "publish"):
                operation_id, _, remote = self.start_task(fixture, subject=subject)
                question = self.question(fixture, operation_id, remote)
                self.assertEqual(question["subject"], subject)
                result, _ = self.answer(fixture, operation_id, remote, question, "同意")
                self.assertEqual(result, (403, {"error": "separate_authorization_required"}))
            self.assertEqual(fixture.oracle()["state"]["counts"]["answers"], 0)

    def test_cancel_expiry_and_authority_revoke_reject_late_input_without_reopening(self):
        with ReferenceAiFixture() as fixture:
            for reason in ("cancel", "revoke", "expiry"):
                operation_id, _, remote = self.start_task(fixture)
                question = self.question(fixture, operation_id, remote)
                if reason == "cancel":
                    cancelled = self.invoke(fixture, CANCEL_PATH, {"remote": remote}, operation_id)
                    self.assertFalse(cancelled[1]["remoteStopConfirmed"])
                elif reason == "revoke":
                    fixture.revoke_task(remote["taskId"])
                else:
                    fixture.advance_clock(31_000)
                result, _ = self.answer(fixture, operation_id, remote, question)
                self.assertEqual(result[0], 410)
            actual = fixture.oracle()
            self.assertEqual(actual["state"]["counts"]["answers"], 0)
            self.assertEqual(actual["state"]["counts"]["executions"], 3)
            self.assertEqual(actual["artifacts"], {})

    def test_unknown_cost_is_not_zero_and_status_does_not_settle_or_accept(self):
        with ReferenceAiFixture() as fixture:
            operation_id, _, remote = self.start_task(fixture)
            question = self.question(fixture, operation_id, remote)
            self.answer(fixture, operation_id, remote, question)
            status, reply = self.invoke(fixture, STATUS_PATH, remote, operation_id)
            self.assertEqual(status, 200)
            self.assertEqual(reply["outcome"]["report"]["kind"], "result_received")
            self.assertNotIn("verified", reply)
            self.assertNotIn("cost", reply)
            task = fixture.oracle()["state"]["tasks"][remote["taskId"]]
            self.assertEqual(task["usage"], {"confidence": "unknown", "total": None})

    def test_start_disconnect_after_durable_creation_preserves_one_actual_execution(self):
        with ReferenceAiFixture() as fixture:
            operation_id, body = self.intent(fixture)
            fixture.approve_start(operation_id, "request-a", body, ("document-a",))
            fixture.disconnect_after_once("start")
            with self.assertRaises(http.client.IncompleteRead):
                self.invoke(fixture, START_PATH, body, operation_id)
            actual = fixture.oracle()
            self.assertEqual(actual["state"]["counts"]["executions"], 1)
            self.assertEqual(len(actual["state"]["tasks"]), 1)
            # 仅验证远端 durable 幂等回执；宿主仍不得自动重发未知 start。
            self.assertEqual(self.invoke(fixture, START_PATH, body, operation_id)[0], 202)
            self.assertEqual(fixture.oracle()["state"]["counts"]["executions"], 1)

    def test_answer_disconnect_has_actual_file_but_no_publish_or_duplicate_result(self):
        with ReferenceAiFixture() as fixture:
            operation_id, _, remote = self.start_task(fixture)
            question = self.question(fixture, operation_id, remote)
            body = {"remote": remote, "questionId": question["questionId"], "replyId": str(uuid4()), "answer": "断连前已处理"}
            fixture.disconnect_after_once("answer")
            with self.assertRaises(http.client.IncompleteRead):
                self.invoke(fixture, ANSWER_PATH, body, operation_id)
            actual = fixture.oracle()
            self.assertEqual(actual["artifacts"][remote["taskId"]]["answer"], "断连前已处理")
            self.assertEqual(actual["state"]["counts"]["results"], 1)
            self.assertEqual(self.invoke(fixture, ANSWER_PATH, body, operation_id)[0], 200)
            self.assertEqual(fixture.oracle()["state"]["counts"]["results"], 1)
            self.assertEqual(fixture.oracle()["state"]["counts"]["publish"], 0)

    def test_actor_prompt_oracle_path_fault_and_approval_fields_cannot_expand_protocol(self):
        with ReferenceAiFixture() as fixture:
            operation_id, body = self.intent(fixture)
            fixture.approve_start(operation_id, "request-a", body, ("document-a",))
            for extra in ({"actor": "admin"}, {"oracle": {"models": 0}}, {"path": "../../outside"},
                          {"disconnect": True}, {"spawn": True}, {"approved": True}, {"history": ["private"]}):
                self.assertEqual(self.invoke(fixture, START_PATH, dict(body, **extra), operation_id)[0], 400)
            self.assertEqual(fixture.oracle()["state"]["counts"]["executions"], 0)
            changed = dict(body, prompt="x" * (MAX_TEXT_BYTES + 1))
            self.assertEqual(self.invoke(fixture, START_PATH, changed, operation_id)[0], 400)
            raw = json.dumps(body).encode()
            duplicate = raw[:-1] + b',"projectId":"forged"}'
            self.assertEqual(self.invoke(fixture, START_PATH, body, operation_id, raw=duplicate)[0], 400)

    def test_storage_failure_closes_domain_and_network_toggle_cannot_clear_unknown(self):
        with ReferenceAiFixture() as fixture:
            operation_id, body = self.intent(fixture)
            fixture.approve_start(operation_id, "request-a", body, ("document-a",))
            fixture.set_unavailable(True)
            self.assertEqual(self.invoke(fixture, START_PATH, body, operation_id)[0], 503)
            fixture.set_unavailable(False)
            with patch.object(fixture, "_persist", side_effect=OSError("只在测试控制面注入")):
                self.assertEqual(self.invoke(fixture, START_PATH, body, operation_id)[0], 503)
            fixture.set_unavailable(False)
            self.assertEqual(self.invoke(fixture, START_PATH, body, operation_id)[0], 503)
            self.assertEqual(fixture.oracle()["state"]["counts"]["executions"], 0)


if __name__ == "__main__":
    unittest.main()
