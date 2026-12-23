"""参考软件服务端真实文件/动作 oracle 用例。"""

import hashlib
import http.client
import json
from pathlib import Path
import sys
import unittest
from urllib.parse import urlsplit
from uuid import uuid4

sys.path.insert(0, str(Path(__file__).resolve().parent))
from connection_reference_documents_fixture import ReferenceDocumentsFixture  # noqa: E402


class ReferenceDocumentsTests(unittest.TestCase):
    def invoke(self, fixture, body, operation_id=None, request_id="fixture-request"):
        operation_id = operation_id or str(uuid4())
        url = urlsplit(fixture.url)
        connection = http.client.HTTPConnection(url.hostname, url.port, timeout=5)
        try:
            connection.request("POST", url.path, json.dumps(body).encode(), {
                "Content-Type": "application/json", "Idempotency-Key": operation_id,
                "X-Exm-Operation-Id": operation_id, "X-Exm-Request-Id": request_id,
            })
            response = connection.getresponse()
            return response.status, json.loads(response.read())
        finally:
            connection.close()

    def test_read_and_account_isolation_use_actual_file(self):
        with ReferenceDocumentsFixture() as fixture:
            status, first = self.invoke(fixture, {"action": "read", "accountRef": "account-a", "documentId": "document-a"})
            self.assertEqual(status, 200)
            self.assertEqual(first["remoteInstanceId"], fixture.remote_instance_id)
            content = fixture.oracle()["state"]["documents"]["account-a"]["document-a"]["content"]
            self.assertEqual(first["result"]["content"], content)
            self.assertEqual(first["result"]["sha256"], hashlib.sha256(content.encode()).hexdigest())
            _, second = self.invoke(fixture, {"action": "read", "accountRef": "account-b", "documentId": "document-a"})
            self.assertNotEqual(first["result"]["content"], second["result"]["content"])
            self.assertEqual(fixture.oracle()["writes"], 0)

    def test_condition_write_and_duplicate_receipt_do_not_double_apply(self):
        with ReferenceDocumentsFixture() as fixture:
            operation_id = str(uuid4())
            body = {"action": "replace", "accountRef": "account-a", "documentId": "document-a",
                    "expectedRevision": 1, "content": "实际写回内容"}
            first = self.invoke(fixture, body, operation_id)
            self.assertEqual(first[0], 201)
            self.assertEqual(self.invoke(fixture, body, operation_id), first)
            actual = fixture.oracle()
            self.assertEqual(actual["writes"], 1)
            self.assertEqual(actual["state"]["documents"]["account-a"]["document-a"], {"revision": 2, "content": "实际写回内容"})
            self.assertEqual(actual["state"]["documents"]["account-b"]["document-a"]["revision"], 1)
            status, conflict = self.invoke(fixture, body)
            self.assertEqual(status, 200)
            self.assertEqual(conflict["result"], {"kind": "conflict", "currentRevision": 2})
            self.assertEqual(self.invoke(fixture, dict(body, content="换参数"), operation_id)[0], 409)
            self.assertEqual(fixture.oracle()["writes"], 1)

    def test_real_write_before_partial_disconnect_remains_one_effect(self):
        with ReferenceDocumentsFixture() as fixture:
            fixture.disconnect_after_replace_once()
            operation_id = str(uuid4())
            body = {"action": "replace", "accountRef": "account-a", "documentId": "document-a",
                    "expectedRevision": 1, "content": "断连前已落盘"}
            with self.assertRaises(http.client.IncompleteRead):
                self.invoke(fixture, body, operation_id)
            actual = fixture.oracle()
            self.assertEqual(actual["writes"], 1)
            self.assertEqual(actual["state"]["documents"]["account-a"]["document-a"]["content"], "断连前已落盘")
            # 仅证明对端持久回执的幂等语义；宿主操作服务仍禁止自动重发未知动作。
            self.assertEqual(self.invoke(fixture, body, operation_id)[0], 201)
            self.assertEqual(fixture.oracle()["writes"], 1)

    def test_task_input_cannot_control_path_oracle_faults_or_unknown_account(self):
        with ReferenceDocumentsFixture() as fixture:
            base = {"action": "read", "accountRef": "account-a", "documentId": "document-a"}
            for invalid in [dict(base, oracle={"writes": 0}), dict(base, path="../../outside"),
                            dict(base, disconnectAfterReplace=True), dict(base, documentId="../document-a")]:
                self.assertEqual(self.invoke(fixture, invalid)[0], 400)
            self.assertEqual(self.invoke(fixture, dict(base, accountRef="unapproved-account"))[0], 403)
            self.assertEqual(fixture.oracle()["writes"], 0)
            self.assertEqual(fixture.oracle()["reads"], 0)


if __name__ == "__main__":
    unittest.main()
