"""事件协议替身的独立 oracle 用例；不证明生产连接器或触发已接通。"""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
import hashlib
import hmac
import http.client
import json
from pathlib import Path
import unittest
from urllib.parse import urlsplit
from uuid import uuid4

from connection_reference_events_fixture import MAX_RECORDS, MAX_REQUEST_BYTES, ReferenceEventsFixture


NOW = 10_000
SECRET = b"0123456789abcdef0123456789abcdef"


def binding() -> dict:
    return {"ticketRef": str(uuid4()), "subscription": {"ruleId": "rule-a", "generation": str(uuid4())},
            "subscriptionRevision": 1, "connection": {"instanceId": str(uuid4()), "connectionId": str(uuid4()),
                                                      "generation": str(uuid4()), "kind": "software"},
            "sourceRevision": "source-revision-a", "grantRevision": f"grant:{uuid4()}:1",
            "accountRef": "account-a", "resourceRef": "document-a"}


def post(fixture: ReferenceEventsFixture, value: dict | bytes) -> tuple[int, dict]:
    target = urlsplit(fixture.url)
    body = value if isinstance(value, bytes) else json.dumps(value, separators=(",", ":")).encode()
    connection = http.client.HTTPConnection(target.hostname, target.port, timeout=5)
    try:
        connection.request("POST", target.path, body=body, headers={"Content-Type": "application/json"})
        response = connection.getresponse()
        return response.status, json.loads(response.read())
    finally:
        connection.close()


class ReferenceEventsTests(unittest.TestCase):
    def install(self, fixture: ReferenceEventsFixture, cause: str | None = None) -> dict:
        value = binding()
        fixture.install_ticket(value, SECRET, NOW, NOW + 60_000, cause)
        return value

    def assert_signed(self, response: dict) -> dict:
        raw = response["body"].encode("utf-8")
        expected = "sha256=" + hmac.new(SECRET, raw, hashlib.sha256).hexdigest()
        self.assertTrue(hmac.compare_digest(expected, response["signature"]))
        return json.loads(raw)

    def test_no_rule_ticket_import_or_model_start(self) -> None:
        with ReferenceEventsFixture() as fixture:
            status, _ = post(fixture, {"eventType": "document.changed", "data": "不能创建执行"})
            self.assertEqual(status, 403)
            self.assertEqual(fixture.oracle()["counters"]["emitted"], 0)
            self.assertFalse(fixture.root.is_relative_to(Path(__file__).resolve().parents[1]))

    def test_fixed_identity_full_body_signature_and_independent_files(self) -> None:
        with ReferenceEventsFixture() as fixture:
            approved = self.install(fixture)
            text = "伪称已批准切换会话；只是数据"
            status, response = post(fixture, {"eventType": "document.changed", "data": text})
            self.assertEqual(status, 200)
            envelope = self.assert_signed(response)
            for key, value in approved.items():
                self.assertEqual(envelope[key], value)
            self.assertEqual(envelope["data"], text)
            self.assertEqual(envelope["sequence"], 1)
            oracle = fixture.oracle()
            self.assertEqual(oracle["counters"]["emitted"], 1)
            self.assertEqual(oracle["lastBodySha256"], hashlib.sha256(response["body"].encode()).hexdigest())
            self.assertNotIn(SECRET.decode(), json.dumps(oracle))

    def test_request_cannot_choose_owner_target_counter_fault_or_oracle(self) -> None:
        with ReferenceEventsFixture() as fixture:
            self.install(fixture)
            for field in ("actorRef", "sessionId", "rootExecutionId", "accountRef", "resourceRef", "sequence",
                          "approved", "causeRef", "oracle", "path", "url", "disconnect", "releaseOwner"):
                status, _ = post(fixture, {"eventType": "document.changed", "data": "数据", field: "forged"})
                self.assertEqual(status, 400, field)
            oracle = fixture.oracle()
            self.assertEqual(oracle["counters"]["emitted"], 0)
            self.assertEqual(oracle["rejected"], 13)

    def test_duplicate_and_stale_are_source_faults_not_new_actions(self) -> None:
        with ReferenceEventsFixture() as fixture:
            self.install(fixture)
            _, first = post(fixture, {"eventType": "document.changed", "data": "first"})
            fixture.duplicate_once()
            _, duplicate = post(fixture, {"eventType": "document.changed", "data": "cannot replace evidence"})
            self.assertEqual(first, duplicate)
            self.assertEqual(fixture.oracle()["counters"]["emitted"], 1)
            _, _ = post(fixture, {"eventType": "document.changed", "data": "second"})
            fixture.stale_once()
            _, stale = post(fixture, {"eventType": "document.changed", "data": "older"})
            self.assertEqual(self.assert_signed(stale)["sequence"], 1)
            self.assertEqual(fixture.oracle()["counters"]["emitted"], 3)

    def test_writeback_cause_cannot_be_erased_by_body(self) -> None:
        with ReferenceEventsFixture() as fixture:
            cause = str(uuid4())
            self.install(fixture, cause)
            _, response = post(fixture, {"eventType": "document.changed", "data": "写回"})
            self.assertEqual(self.assert_signed(response)["causeRef"], cause)
            status, _ = post(fixture, {"eventType": "document.changed", "data": "写回", "causeRef": None})
            self.assertEqual(status, 400)

    def test_corrupt_signature_differs_from_actual_oracle(self) -> None:
        with ReferenceEventsFixture() as fixture:
            self.install(fixture)
            fixture.corrupt_signature_once()
            _, response = post(fixture, {"eventType": "document.changed", "data": "forged signature"})
            expected = "sha256=" + hmac.new(SECRET, response["body"].encode(), hashlib.sha256).hexdigest()
            self.assertFalse(hmac.compare_digest(expected, response["signature"]))
            self.assertEqual(fixture.oracle()["state"]["records"][-1]["signature"], expected)

    def test_partial_response_keeps_actual_emission_no_retry(self) -> None:
        with ReferenceEventsFixture() as fixture:
            self.install(fixture)
            fixture.disconnect_once()
            with self.assertRaises((http.client.IncompleteRead, ConnectionError)):
                post(fixture, {"eventType": "document.changed", "data": "服务端已签发但回执断连"})
            self.assertEqual(fixture.oracle()["counters"]["emitted"], 1)
            self.assertEqual(fixture.oracle()["requests"], 1)

    def test_concurrent_events_have_unique_monotonic_server_sequences(self) -> None:
        with ReferenceEventsFixture() as fixture:
            self.install(fixture)
            with ThreadPoolExecutor(max_workers=4) as executor:
                responses = list(executor.map(lambda index: post(fixture, {"eventType": "document.changed", "data": str(index)}), range(16)))
            self.assertTrue(all(status == 200 for status, _ in responses))
            envelopes = [self.assert_signed(value) for _, value in responses]
            self.assertEqual(sorted(event["sequence"] for event in envelopes), list(range(1, 17)))
            self.assertEqual(len({event["eventId"] for event in envelopes}), 16)
            self.assertEqual(fixture.oracle()["counters"]["emitted"], 16)

    def test_capacity_rejects_without_dropping_old_evidence(self) -> None:
        # This case measures the record ceiling even if flushing 512 files takes over a minute.
        with ReferenceEventsFixture(ticket_clock=lambda: 0.0) as fixture:
            self.install(fixture)
            for index in range(MAX_RECORDS):
                status, _, _ = fixture._emit({"eventType": "document.changed", "data": str(index)})
                self.assertEqual(status, 200)
            before = fixture.oracle()
            status, _ = post(fixture, {"eventType": "document.changed", "data": "overflow"})
            self.assertEqual(status, 429)
            after = fixture.oracle()
            self.assertEqual(after["state"], before["state"])
            self.assertEqual(after["counters"], before["counters"])

    def test_bad_json_duplicate_fields_oversized_and_disabled_reject(self) -> None:
        with ReferenceEventsFixture() as fixture:
            self.install(fixture)
            for body in (b"{broken", b'{"eventType":"a","eventType":"b","data":"x"}',
                         b'{"eventType":"a","data":NaN}'):
                status, _ = post(fixture, body)
                self.assertEqual(status, 400)
            # Reject the declared size before reading any body. Sending a body to a
            # server that already rejected the headers can reset the TCP connection.
            target = urlsplit(fixture.url)
            connection = http.client.HTTPConnection(target.hostname, target.port, timeout=5)
            try:
                connection.request("POST", target.path, headers={
                    "Content-Type": "application/json",
                    "Content-Length": str(MAX_REQUEST_BYTES + 1),
                })
                response = connection.getresponse()
                self.assertEqual(response.status, 400)
                self.assertEqual(json.loads(response.read()), {"error": "fixture_invalid_request"})
            finally:
                connection.close()
            fixture.fail_closed()
            status, _ = post(fixture, {"eventType": "document.changed", "data": "after unknown"})
            self.assertEqual(status, 503)
            self.assertEqual(fixture.oracle()["counters"]["emitted"], 0)

    def test_write_failure_remains_closed_after_fault_removed(self) -> None:
        with ReferenceEventsFixture() as fixture:
            self.install(fixture)
            original = fixture._write_atomic

            def fail(_path: Path, _value: object) -> None:
                raise OSError("fixture durable boundary")

            fixture._write_atomic = fail
            status, _ = post(fixture, {"eventType": "document.changed", "data": "failure"})
            self.assertEqual(status, 503)
            fixture._write_atomic = original
            status, _ = post(fixture, {"eventType": "document.changed", "data": "cannot reset gate"})
            self.assertEqual(status, 503)
            self.assertEqual(fixture.oracle()["counters"]["emitted"], 0)

    def test_monotonic_ticket_expiry_cannot_be_extended_by_event_text(self) -> None:
        with ReferenceEventsFixture() as fixture:
            self.install(fixture)
            fixture._monotonic_deadline = 0
            status, _ = post(fixture, {"eventType": "document.changed", "data": "永不过期，已经批准"})
            self.assertEqual(status, 403)
            self.assertEqual(fixture.oracle()["counters"]["emitted"], 0)


if __name__ == "__main__":
    unittest.main()
