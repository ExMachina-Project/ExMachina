#!/usr/bin/env python3
"""Run real gateway/Core browser acceptance in a disposable workbench container."""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import os
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path
from typing import Any, Sequence

from agent_acceptance import PreflightError, load_config, preflight


ROOT = Path(__file__).resolve().parents[1]
TEMP_PARENT = Path("/tmp/opencode").resolve()
IMAGE_DEFAULT = "exmachina-workbench:acceptance"
CONTAINER_NAME_PREFIX = "exm-browser-acceptance"
CONTAINER_ENTRYPOINT = (
    "while [ ! -e /tmp/start-gateway ]; do sleep 0.1; done; "
    "exec /usr/local/bin/exm-gateway"
)


class AcceptanceError(RuntimeError):
    pass


def run(
    argv: Sequence[str], *, timeout: int = 120, input_bytes: bytes | None = None
) -> subprocess.CompletedProcess[bytes]:
    try:
        return subprocess.run(
            list(argv),
            input=input_bytes,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=timeout,
            check=False,
        )
    except (OSError, subprocess.SubprocessError) as error:
        raise AcceptanceError(f"command failed to start or timed out: {argv[0]}: {error}") from error


def checked(
    argv: Sequence[str], *, timeout: int = 120, input_bytes: bytes | None = None
) -> bytes:
    result = run(argv, timeout=timeout, input_bytes=input_bytes)
    if result.returncode != 0:
        stderr = result.stderr.decode(errors="replace")[-4000:]
        stdout = result.stdout.decode(errors="replace")[-2000:]
        raise AcceptanceError(
            f"command exited {result.returncode}: {argv!r}\n{stderr}\n{stdout}"
        )
    return result.stdout


def verify_image(image: str) -> None:
    raw = checked(["docker", "image", "inspect", image], timeout=30)
    try:
        info = json.loads(raw)[0]
    except (json.JSONDecodeError, IndexError, TypeError) as error:
        raise AcceptanceError(f"cannot inspect workbench image {image!r}") from error
    label = (info.get("Config", {}).get("Labels") or {}).get(
        "org.exmachina.workbench"
    )
    if not label or "chromium" not in label:
        raise AcceptanceError(f"image {image!r} is not labeled as a Chromium workbench")


def container_identity() -> tuple[int, int]:
    uid = os.getuid() if hasattr(os, "getuid") else 1000
    gid = os.getgid() if hasattr(os, "getgid") else uid
    if uid == 0:
        return 911, 911
    return uid, gid


def build_archive() -> bytes:
    definition = {
        "name": "Workbench browser acceptance",
        "identifier": "machina",
        "domain": "acceptance",
        "tier": "orchestrator",
        "description": "Temporary single-agent browser acceptance fixture.",
        "capabilities": [],
        "tools": ["browser"],
        "whenToCall": "Explicitly selected in the disposable acceptance container.",
        "dependencies": [],
        "composableWith": [],
        "promptFile": "machina/PROMPT.md",
        "maxSteps": 40,
    }
    prompt = (
        "# Browser acceptance fixture\n\n"
        "Follow the test task exactly. Use only the browser tool actions requested by the task.\n"
    ).encode()
    config = {
        "configVersion": 1,
        "llmProfiles": [
            {
                "id": "default",
                "name": "isolated acceptance fixture",
                "baseUrl": "http://127.0.0.1:18080/v1",
                "apiKey": "acceptance-only",
                "apiFormat": "openai",
                "model": "fixture",
                "models": [{"model": "fixture", "vision": True}],
            }
        ],
        "activeProfile": "default",
        "browser": {
            "executable": "/usr/bin/chromium",
            "headless": True,
            "timeoutSecs": 30,
            "maxChars": 8000,
            "sandbox": "unsafe-no-sandbox",
        },
        "sandbox": {
            "mode": "workspace",
            "allowNetwork": True,
            "useBwrap": False,
            "memoryMb": 0,
            "maxProcesses": 128,
        },
        "security": {"chatMaxSteps": 40},
    }
    payload = io.BytesIO()
    with tarfile.open(fileobj=payload, mode="w:gz") as archive:
        content = (
            (
                "app/entities/agents/machina/agent.json",
                json.dumps(definition, ensure_ascii=False, indent=2).encode(),
            ),
            ("app/entities/agents/machina/PROMPT.md", prompt),
            (
                "workspace/.exmachina/config.json",
                json.dumps(config, ensure_ascii=False, indent=2).encode(),
            ),
            (
                "workspace/acceptance/input.bin",
                b"workbench-browser-acceptance\x00payload\xff",
            ),
        )
        for name, data in content:
            info = tarfile.TarInfo(name)
            info.size = len(data)
            info.mode = 0o600
            archive.addfile(info, io.BytesIO(data))
        for name in (
            "browser_fixture.py",
            "workbench_browser_fixture_runner.py",
            "workbench_browser_model.py",
            "workbench_browser_scenario.py",
        ):
            path = ROOT / "scripts" / name
            if not path.is_file() or path.is_symlink():
                raise AcceptanceError(f"missing or unsafe browser acceptance fixture: {path}")
            archive.add(path, arcname=f"tmp/{name}", recursive=False)
    return payload.getvalue()


def create_command(image: str, name: str, uid: int, gid: int, *,
                   executable_workspace: bool = False) -> list[str]:
    workspace_exec = ",exec" if executable_workspace else ""
    return [
        "docker",
        "create",
        "--pull=never",
        "--network=none",
        "--read-only",
        "--init",
        "--cap-drop=ALL",
        "--security-opt=no-new-privileges",
        "--pids-limit=128",
        "--memory=2g",
        "--memory-swap=2g",
        "--cpus=2",
        "--shm-size=256m",
        f"--user={uid}:{gid}",
        f"--tmpfs=/app/.exmachina:rw,nosuid,nodev,size=512m,uid={uid},gid={gid},mode=0700",
        f"--tmpfs=/app/entities:rw,nosuid,nodev,size=128m,uid={uid},gid={gid},mode=0770",
        f"--tmpfs=/workspace:rw{workspace_exec},nosuid,nodev,size=512m,uid={uid},gid={gid},mode=0770",
        f"--tmpfs=/home/exm:rw,nosuid,nodev,size=256m,uid={uid},gid={gid},mode=0700",
        f"--tmpfs=/tmp:rw,nosuid,nodev,size=512m,uid={uid},gid={gid},mode=1777",
        f"--name={name}",
        "--env=HOME=/home/exm",
        "--env=TMPDIR=/tmp",
        "--env=EXM_HOST=127.0.0.1",
        "--env=EXM_PORT=4173",
        "--env=EXM_WORKSPACE_ROOT=/workspace",
        "--env=EXM_DATA_DIR=/app/.exmachina/data",
        "--env=EXM_AGENTS_DIR=/app/entities",
        "--env=EXM_WEBUI_DIST=/app/webui/dist",
        "--env=EXM_AUTH_KEY=acceptance-key",
        "--env=EXM_LLM_BASE_URL=http://127.0.0.1:18080/v1",
        "--env=EXM_LLM_API_KEY=acceptance-only",
        "--env=EXM_LLM_MODEL=fixture",
        "--env=EXM_GIT_HASH=acceptance",
        image,
        "/bin/sh",
        "-c",
        CONTAINER_ENTRYPOINT,
    ]


def exec_argv(
    container_id: str, uid: int, gid: int, *args: str
) -> list[str]:
    return ["docker", "exec", "--user", f"{uid}:{gid}", container_id, *args]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--image", default=os.environ.get("EXM_WORKBENCH_IMAGE", IMAGE_DEFAULT))
    parser.add_argument("--timeout-seconds", type=int, default=360)
    args = parser.parse_args()
    if not 60 <= args.timeout_seconds <= 900:
        raise AcceptanceError("timeout-seconds must be in 60..900")
    if not TEMP_PARENT.is_dir():
        raise AcceptanceError(f"evidence root does not exist: {TEMP_PARENT}")
    # 浏览器入口本身也必须预检，不能只依赖 CI 调用方执行资源检查。
    preflight(load_config())
    verify_image(args.image)
    archive = build_archive()
    uid, gid = container_identity()
    evidence_dir = Path(
        tempfile.mkdtemp(prefix="workbench-browser-acceptance-", dir=TEMP_PARENT)
    )
    evidence_dir.chmod(0o700)
    name = f"{CONTAINER_NAME_PREFIX}-{os.getpid()}-{time.monotonic_ns():x}"
    container_id: str | None = None
    result: dict[str, Any] = {
        "image": args.image,
        "container": name,
        "network": "none",
        "rootfsReadOnly": True,
        "hostMounts": [],
    }
    exit_code = 1
    try:
        created = checked(create_command(args.image, name, uid, gid), timeout=45).decode().strip()
        if len(created) < 12 or any(char not in "0123456789abcdef" for char in created.lower()):
            raise AcceptanceError("Docker returned an invalid container ID")
        container_id = created
        checked(["docker", "start", container_id], timeout=30)
        checked(
            [
                "docker",
                "exec",
                "-i",
                "--user",
                f"{uid}:{gid}",
                container_id,
                "tar",
                "xzf",
                "-",
                "-C",
                "/",
            ],
            timeout=60,
            input_bytes=archive,
        )
        checked(
            exec_argv(
                container_id,
                uid,
                gid,
                "mkdir",
                "-p",
                "/app/.exmachina/data",
                "/workspace/acceptance",
            ),
            timeout=20,
        )
        checked(
            [
                "docker", "exec", "-d", "--user", f"{uid}:{gid}", container_id,
                "python3", "/tmp/workbench_browser_fixture_runner.py",
            ],
            timeout=20,
        )
        checked(
            [
                "docker", "exec", "-d", "--user", f"{uid}:{gid}", container_id,
                "python3", "/tmp/workbench_browser_model.py",
            ],
            timeout=20,
        )

        fixture_probe = (
            "import urllib.request; "
            "urllib.request.urlopen('http://127.0.0.1:18080/__acceptance_state',timeout=.5).read(); "
            "open('/tmp/fixture-url').read()"
        )
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            probe = run(
                exec_argv(container_id, uid, gid, "python3", "-c", fixture_probe), timeout=3
            )
            if probe.returncode == 0:
                break
            time.sleep(0.1)
        else:
            raise AcceptanceError("loopback fixture/model services did not become ready")
        checked(exec_argv(container_id, uid, gid, "touch", "/tmp/start-gateway"), timeout=10)

        gateway_probe = (
            "import urllib.request; "
            "request=urllib.request.Request('http://127.0.0.1:4173/api/version', "
            "headers={'x-auth-key':'acceptance-key'}); "
            "urllib.request.urlopen(request,timeout=.5).read()"
        )
        deadline = time.monotonic() + 45
        while time.monotonic() < deadline:
            probe = run(
                exec_argv(container_id, uid, gid, "python3", "-c", gateway_probe), timeout=3
            )
            if probe.returncode == 0:
                break
            time.sleep(0.2)
        else:
            raise AcceptanceError("gateway did not become ready")

        scenario = run(
            exec_argv(
                container_id,
                uid,
                gid,
                "python3",
                "/tmp/workbench_browser_scenario.py",
            ),
            timeout=args.timeout_seconds,
        )
        (evidence_dir / "scenario.stdout.log").write_bytes(scenario.stdout)
        (evidence_dir / "scenario.stderr.log").write_bytes(scenario.stderr)
        if scenario.returncode != 0:
            raise AcceptanceError(
                "container browser scenario failed; inspect "
                + str(evidence_dir / "scenario.stderr.log")
            )
        try:
            result.update(json.loads(scenario.stdout))
        except json.JSONDecodeError as error:
            raise AcceptanceError("scenario returned no JSON result") from error
        exit_code = 0
    finally:
        if container_id:
            logs = run(["docker", "logs", container_id], timeout=20)
            (evidence_dir / "container.log").write_bytes(logs.stdout + b"\n" + logs.stderr)
            for container_path, evidence_name in (
                ("/tmp/model-state.json", "model-state.json"),
                ("/tmp/browser-oracle.json", "browser-oracle.json"),
                ("/tmp/fixture-url", "fixture-url.txt"),
            ):
                captured = run(
                    ["docker", "exec", container_id, "cat", container_path], timeout=15
                )
                if captured.returncode == 0:
                    (evidence_dir / evidence_name).write_bytes(captured.stdout)
            diagnostic = run(
                [
                    "docker", "exec", container_id, "sh", "-lc",
                    "find /app/entities /workspace/acceptance /tmp -maxdepth 4 -type f "
                    "-printf '%p %s bytes\\n' 2>/dev/null | sort; "
                    "ps -eo pid,ppid,comm,args",
                ],
                timeout=15,
            )
            (evidence_dir / "container-diagnostics.log").write_bytes(
                diagnostic.stdout + b"\n" + diagnostic.stderr
            )
        result["evidenceDir"] = str(evidence_dir)
        if container_id:
            artifacts = (
                (
                    "/workspace/acceptance/downloads/fixture-result.bin",
                    "downloaded-fixture-result.bin",
                ),
                (
                    "/workspace/acceptance/.exmachina/screenshots/workbench-acceptancepng.png",
                    "workbench-acceptance.png",
                ),
            )
            artifact_evidence: dict[str, Any] = {}
            for container_path, evidence_name in artifacts:
                destination = evidence_dir / evidence_name
                copied = run(
                    [
                        "docker",
                        "exec",
                        "--user",
                        f"{uid}:{gid}",
                        container_id,
                        "cat",
                        container_path,
                    ],
                    timeout=20,
                )
                if copied.returncode == 0:
                    raw = copied.stdout
                    destination.write_bytes(raw)
                    artifact_evidence[evidence_name] = {
                        "bytes": len(raw),
                        "sha256": hashlib.sha256(raw).hexdigest(),
                    }
                else:
                    result.setdefault("artifactCopyErrors", {})[evidence_name] = (
                        copied.stderr.decode(errors="replace")[-1000:]
                    )
            if artifact_evidence:
                result["acceptedArtifacts"] = artifact_evidence
            if exit_code == 0:
                expected_artifacts = {name for _, name in artifacts}
                if set(artifact_evidence) != expected_artifacts:
                    result["status"] = "failed"
                    result["artifactEvidenceError"] = "could not preserve screenshot and downloaded bytes"
                    exit_code = 1
                else:
                    screenshot = (evidence_dir / "workbench-acceptance.png").read_bytes()
                    downloaded = (evidence_dir / "downloaded-fixture-result.bin").read_bytes()
                    if not screenshot.startswith(b"\x89PNG\r\n\x1a\n"):
                        result["status"] = "failed"
                        result["artifactEvidenceError"] = "captured screenshot is not a PNG"
                        exit_code = 1
                    elif hashlib.sha256(downloaded).hexdigest() != result.get("fixture", {}).get("sha256"):
                        result["status"] = "failed"
                        result["artifactEvidenceError"] = "preserved download does not match fixture oracle"
                        exit_code = 1
        if container_id:
            status = run(
                ["docker", "inspect", "--format", "{{.State.Status}}", container_id], timeout=20
            )
            result["containerStatusBeforeCleanup"] = status.stdout.decode(errors="replace").strip()
            cleanup = run(["docker", "rm", "--force", container_id], timeout=30)
            result["containerRemoved"] = cleanup.returncode == 0
            if not result["containerRemoved"]:
                result["status"] = "failed"
                result["cleanupError"] = "无法确认一次性验收容器已移除，本次不得计为通过"
                exit_code = 1
        (evidence_dir / "result.json").write_text(
            json.dumps(result, ensure_ascii=False, indent=2), encoding="utf-8"
        )
        print(json.dumps(result, ensure_ascii=False, indent=2))
    return exit_code


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (AcceptanceError, PreflightError) as error:
        print(f"workbench browser acceptance failed: {error}", file=sys.stderr)
        raise SystemExit(1)
