"""逐条核对指南命令的真实进程输出、失败边界和临时状态回收。"""

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import connection_reference_examples as examples


class ConnectionExampleTests(unittest.TestCase):
    def run_example(self, *args):
        repository = Path(__file__).resolve().parents[1]
        parent = Path(os.environ.get("EXM_TEST_TMPDIR", "/tmp/opencode")).resolve()
        self.assertFalse(parent.is_relative_to(repository))
        parent.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix="connection-guide-", dir=parent) as folder:
            result = subprocess.run([sys.executable, "-B", "scripts/connection_reference_examples.py", *args],
                                    cwd=repository, env={**os.environ, "EXM_TEST_TMPDIR": folder},
                                    capture_output=True, text=True, timeout=20)
            self.assertEqual(list(Path(folder).iterdir()), [])
            return result

    def test_guide_commands_report_only_checked_counts(self):
        expected = {
            "documents": {"reads": 2, "writes": 1, "revision": 2},
            "events": {"emitted": 1, "sequence": 1},
            "ai": {"starts": 1, "executions": 1, "answers": 1, "results": 1, "cancels": 0,
                   "models": 0, "publish": 0, "tools": 0},
        }
        for name, counters in expected.items():
            with self.subTest(name=name):
                result = self.run_example(name)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stderr, "")
                self.assertEqual(json.loads(result.stdout), {"loopback": name, **counters})

    def test_no_arbitrary_endpoint_or_custom_route(self):
        rejected = self.run_example("documents", "--url", "fixture.invalid")
        self.assertNotEqual(rejected.returncode, 0)
        self.assertEqual(rejected.stdout, "")
        with patch.object(examples.http.client, "HTTPConnection") as client:
            for host, path in [("fixture.invalid", examples.INVOKE_PATH), ("127.0.0.1", "/other")]:
                with self.assertRaises(ValueError):
                    examples.post(f"http://{host}:1234{path}", path, {}, 200)
            client.assert_not_called()

    def test_rejects_ambiguous_receipts(self):
        for raw in (b'{"result":{"revision":1,"revision":2}}', b'{"total":NaN}', b'[]'):
            with self.assertRaises(ValueError):
                examples.parse(raw)

    def test_real_file_and_signature_mismatch_fail_the_example(self):
        original = examples.ReferenceDocumentsFixture.oracle

        def wrong_file(fixture):
            observed = original(fixture)
            if observed["writes"]:
                observed["state"]["documents"]["account-b"]["document-a"]["revision"] += 1
            return observed

        with patch.object(examples.ReferenceDocumentsFixture, "oracle", wrong_file):
            with self.assertRaisesRegex(ValueError, "文件或动作计数不符"):
                examples.documents()

        def corrupt(fixture):
            fixture.corrupt_signature_once()
            return fixture.start()

        with patch.object(examples.ReferenceEventsFixture, "__enter__", corrupt):
            with self.assertRaisesRegex(ValueError, "签名不符"):
                examples.events()

        write = examples.ReferenceAiFixture._write_file

        def omit_artifact(fixture, target, data):
            if target.parent != fixture.root / "artifacts":
                write(fixture, target, data)

        with patch.object(examples.ReferenceAiFixture, "_write_file", omit_artifact):
            with self.assertRaisesRegex(ValueError, "任务产物或计数不符"):
                examples.ai()
