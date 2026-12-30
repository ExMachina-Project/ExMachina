#!/usr/bin/env python3
"""Unit checks for the disposable browser acceptance runner's safety envelope."""

from __future__ import annotations

import io
import contextlib
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest
from unittest.mock import patch

import workbench_browser_acceptance as acceptance


class WorkbenchBrowserAcceptanceTests(unittest.TestCase):
    def test_archive_contains_only_isolated_fixture_and_browser_agent(self) -> None:
        payload = acceptance.build_archive()
        with tarfile.open(fileobj=io.BytesIO(payload), mode="r:gz") as archive:
            names = set(archive.getnames())
            self.assertEqual(
                names,
                {
                    "app/entities/agents/machina/agent.json",
                    "app/entities/agents/machina/PROMPT.md",
                    "workspace/.exmachina/config.json",
                    "workspace/acceptance/input.bin",
                    "tmp/browser_fixture.py",
                    "tmp/workbench_browser_fixture_runner.py",
                    "tmp/workbench_browser_model.py",
                    "tmp/workbench_browser_scenario.py",
                },
            )
            definition = json.load(
                archive.extractfile("app/entities/agents/machina/agent.json")
            )
            config = json.load(archive.extractfile("workspace/.exmachina/config.json"))
            self.assertIn("browser", definition["tools"])
            self.assertEqual(definition["maxSteps"], 40)
            self.assertEqual(definition["tools"], ["browser"])
            self.assertEqual(definition["identifier"], "machina")
            self.assertEqual(config["browser"]["sandbox"], "unsafe-no-sandbox")
            self.assertTrue(config["llmProfiles"][0]["models"][0]["vision"])
            self.assertEqual(config["sandbox"]["mode"], "workspace")
            self.assertTrue(config["sandbox"]["allowNetwork"])
            self.assertFalse(config["sandbox"]["useBwrap"])
            self.assertEqual(
                archive.extractfile("workspace/acceptance/input.bin").read(),
                b"workbench-browser-acceptance\x00payload\xff",
            )

    def test_container_has_no_host_mount_or_external_network(self) -> None:
        argv = acceptance.create_command("workbench:test", "fixture", 911, 911)
        self.assertIn("--network=none", argv)
        self.assertIn("--read-only", argv)
        self.assertIn("--cap-drop=ALL", argv)
        self.assertIn("--security-opt=no-new-privileges", argv)
        self.assertIn("--pids-limit=128", argv)
        self.assertIn("--memory=2g", argv)
        self.assertTrue(any(arg.startswith("--tmpfs=/workspace:") for arg in argv))
        self.assertFalse(any(arg in {"-v", "--volume"} for arg in argv))
        self.assertFalse(any("docker.sock" in arg for arg in argv))
        self.assertFalse(any(arg.startswith("--mount") for arg in argv))

    def test_low_resources_reject_before_any_docker_command(self) -> None:
        with (
            patch.object(acceptance, "preflight", side_effect=acceptance.PreflightError("资源不足")),
            patch.object(acceptance, "verify_image") as verify_image,
            patch.object(acceptance, "run") as run,
            patch.object(sys, "argv", ["workbench_browser_acceptance.py"]),
        ):
            with self.assertRaisesRegex(acceptance.PreflightError, "资源不足"):
                acceptance.main()
            verify_image.assert_not_called()
            run.assert_not_called()

    def test_cleanup_failure_cannot_turn_into_passed_acceptance(self) -> None:
        downloaded = b"local fixture bytes"
        scenario = json.dumps({
            "status": "passed", "fixture": {"sha256": hashlib.sha256(downloaded).hexdigest()}
        }).encode()

        def fake_run(argv, **_kwargs):
            stdout = b""
            if argv[-1] == "/tmp/workbench_browser_scenario.py":
                stdout = scenario
            elif argv[-1].endswith("fixture-result.bin"):
                stdout = downloaded
            elif argv[-1].endswith("workbench-acceptancepng.png"):
                stdout = b"\x89PNG\r\n\x1a\nlocal fixture"
            status = 1 if argv[:3] == ["docker", "rm", "--force"] else 0
            return subprocess.CompletedProcess(argv, status, stdout, b"")

        with tempfile.TemporaryDirectory(prefix="workbench-cleanup-test-", dir="/tmp/opencode") as directory:
            output = io.StringIO()
            with (
                patch.object(acceptance, "TEMP_PARENT", Path(directory)),
                patch.object(acceptance, "preflight"),
                patch.object(acceptance, "verify_image"),
                patch.object(acceptance, "checked", return_value=b"0123456789abcdef"),
                patch.object(acceptance, "run", side_effect=fake_run),
                patch.object(sys, "argv", ["workbench_browser_acceptance.py"]),
                contextlib.redirect_stdout(output),
            ):
                self.assertEqual(acceptance.main(), 1)
            result = json.loads(output.getvalue())
            self.assertEqual(result["status"], "failed")
            self.assertFalse(result["containerRemoved"])
            evidence = Path(result["evidenceDir"])
            self.assertTrue(evidence.is_relative_to(Path(directory)))
            self.assertEqual(json.loads((evidence / "result.json").read_text())["status"], "failed")


if __name__ == "__main__":
    unittest.main()
