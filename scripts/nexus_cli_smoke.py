"""Opt-in Nexus smoke test with installed native CLIs and a local streaming API.

    python scripts/nexus_cli_smoke.py
    python scripts/nexus_cli_smoke.py --provider anthropic-bearer
    python scripts/nexus_cli_smoke.py --opencode /absolute/path/to/opencode

Requires cached Cargo dependencies. Never supply API keys, URLs or account paths.
Each provider gets a fresh test process, home, Core workspace and loopback server.
"""

import argparse
import contextlib
import json
import os
from pathlib import Path
import platform
import shutil
import socket
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlsplit


ROOT = Path(__file__).resolve().parents[1]
TEST = "nexus_api::real_cli::gateway_cli_loopback"
PROVIDERS = ("responses", "anthropic", "anthropic-bearer")
OPENCODE = ("opencode-openai-compatible", "opencode-anthropic", "opencode-default")
HOST = "127.0.0.1"


def build_test():
    """Let Cargo identify the current lib test binary, including custom target dirs."""
    result = subprocess.run(
        ["cargo", "test", "--locked", "--offline", "-p", "exm-gateway", "--lib",
         "--no-run", "--message-format=json"],
        cwd=ROOT, stdout=subprocess.PIPE, encoding="utf-8",
    )
    binaries = []
    for line in result.stdout.splitlines():
        item = json.loads(line)
        if item["reason"] == "compiler-message" and item["message"]["level"] == "error":
            print(item["message"]["rendered"])
        if (item["reason"] == "compiler-artifact" and item.get("executable")
                and item["profile"]["test"] and item["target"]["name"] == "exm_gateway"
                and item["target"]["kind"] == ["lib"]
                and Path(item["manifest_path"]).resolve() == ROOT / "crates/exm-gateway/Cargo.toml"):
            binaries.append(Path(item["executable"]))
    result.check_returncode()
    if len(binaries) != 1 or not binaries[0].is_absolute() or not binaries[0].is_file():
        raise RuntimeError("expected one exm-gateway lib test executable from Cargo")
    return binaries[0]


def find_native(kind):
    """Look up the same native packages as nexus/cli/launch.rs, ignoring shell shims."""
    for folder in map(Path, os.get_exec_path()):
        if not folder.is_absolute():
            continue
        candidates = [folder / (kind + (".exe" if os.name == "nt" else ""))]
        if os.name == "nt":
            arch = "arm64" if platform.machine().lower() == "arm64" else "x64"
            triple = "aarch64" if arch == "arm64" else "x86_64"
            package = (f"@openai/codex/node_modules/@openai/codex-win32-{arch}/"
                       f"vendor/{triple}-pc-windows-msvc/bin/codex.exe" if kind == "codex"
                       else "@anthropic-ai/claude-code/bin/claude.exe")
            candidates.append(folder / "node_modules" / package)
        for exe in candidates:
            if exe.is_file() and os.access(exe, os.X_OK):
                return exe
    raise RuntimeError(f"no native {kind} on PATH")


def environment(root, provider, cli, port, blocked):
    # Whitelist system essentials only. No ambient account, launcher or plugin env.
    env = {k: os.environ[k] for k in ("SystemRoot", "WINDIR", "COMSPEC") if k in os.environ}
    for key in ("HOME", "USERPROFILE", "CODEX_HOME", "CLAUDE_CONFIG_DIR", "APPDATA", "LOCALAPPDATA",
                "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "TMPDIR", "TEMP", "TMP"):
        directory = root / key.lower()
        directory.mkdir()
        env[key] = str(directory)
    paths = [str(cli.parent), *os.defpath.split(os.pathsep)]
    if os.name == "nt":
        paths = [str(cli.parent), str(Path(env["SystemRoot"]) / "System32"), env["SystemRoot"]]
        git = shutil.which("git.exe")
        if git:
            bash = Path(git).parent.parent / "bin/bash.exe"
            if bash.is_file():
                env["CLAUDE_CODE_GIT_BASH_PATH"] = str(bash)
                paths.append(str(Path(git).parent))
    env.update(PATH=os.pathsep.join(paths), LANG="C.UTF-8", TERM="dumb",
               EXM_SMOKE_ROOT=str(root), EXM_SMOKE_PROVIDER=provider,
               EXM_SMOKE_COMMAND=str(cli), EXM_SMOKE_PORT=str(port),
               CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1", DISABLE_AUTOUPDATER="1",
               DISABLE_TELEMETRY="1", DISABLE_ERROR_REPORTING="1", GIT_CONFIG_NOSYSTEM="1")
    for key in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"):
        env[key] = HOST if key == "NO_PROXY" else f"http://{HOST}:{blocked}"
        if os.name != "nt":
            env[key.lower()] = env[key]
    if provider in OPENCODE:
        env.update(OPENCODE_DISABLE_MODELS_FETCH="1", OPENCODE_DISABLE_DEFAULT_PLUGINS="1",
                   OPENCODE_DISABLE_AUTOUPDATE="1", OPENCODE_DISABLE_LSP_DOWNLOAD="1",
                   OPENCODE_DISABLE_EXTERNAL_SKILLS="1", OPENCODE_DISABLE_CLAUDE_CODE="1",
                   OPENCODE_DISABLE_PROJECT_CONFIG="1", NPM_CONFIG_OFFLINE="true",
                   NPM_CONFIG_REGISTRY=env["HTTP_PROXY"], BUN_CONFIG_REGISTRY=env["HTTP_PROXY"],
                   BUN_INSTALL_CACHE_DIR=str(root / "bun-cache"))
    return env


def events(provider, model):
    text = f"EXM-LOOPBACK-REPLY-{provider}-收到"
    usage = {"input_tokens": 12, "output_tokens": 3}
    if provider == "responses":
        item = {"type": "message", "role": "assistant", "id": "msg_local", "status": "completed",
                "content": [{"type": "output_text", "text": text, "annotations": []}]}
        response = {"id": "resp_local", "object": "response", "model": model}
        yield "response.created", {"response": dict(response, status="in_progress", output=[])}
        yield "response.output_item.added", {"output_index": 0, "item": dict(item, status="in_progress", content=[])}
        yield "response.output_text.delta", {"item_id": item["id"], "output_index": 0, "content_index": 0, "delta": text}
        yield "response.output_item.done", {"output_index": 0, "item": item}
        yield "response.completed", {"response": dict(response, status="completed", output=[item],
                                                      usage=dict(usage, total_tokens=15))}
    elif provider in ("opencode-openai-compatible", "opencode-default"):
        chunk = {"id": "chatcmpl_local", "object": "chat.completion.chunk", "model": model, "created": 1}
        for delta, reason in (({"role": "assistant", "content": text}, None), ({}, "stop")):
            yield None, dict(chunk, choices=[{"index": 0, "delta": delta, "finish_reason": reason}])
        yield None, None
    else:
        yield "message_start", {"message": {"id": "msg_local", "type": "message", "role": "assistant",
                                           "model": model, "content": [], "stop_reason": None,
                                           "stop_sequence": None, "usage": dict(usage, output_tokens=0)}}
        yield "content_block_start", {"index": 0, "content_block": {"type": "text", "text": ""}}
        yield "content_block_delta", {"index": 0, "delta": {"type": "text_delta", "text": text}}
        yield "content_block_stop", {"index": 0}
        yield "message_delta", {"delta": {"stop_reason": "end_turn", "stop_sequence": None},
                                "usage": {"output_tokens": 3}}
        yield "message_stop", {}


class LocalAPI(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass  # Never log raw headers, URLs or prompts.

    def do_POST(self):
        provider = self.server.provider
        codex = provider == "responses"
        key = f"exm-fixture-key-{provider}"
        model = f"exm-fixture-model-{provider}"
        api_key = provider in ("anthropic", "opencode-anthropic")
        path = {"responses": "/v1/responses", "opencode-openai-compatible": "/v1/chat/completions",
                "opencode-default": "/v1/chat/completions"}
        try:
            length = int(self.headers.get("Content-Length", "0"))
            if not 0 < length <= 4 * 1024 * 1024:
                raise ValueError
            body = json.loads(self.rfile.read(length))
            messages = body["input" if codex else "messages"]
            inputs = json.dumps([m["content"] for m in messages if m.get("role") == "user"], ensure_ascii=False)
            checks = {
                "path": urlsplit(self.path).path == path.get(provider, "/v1/messages"),
                "model": body.get("model") == model,
                "stream": body.get("stream") is True,
                "x-api-key": self.headers.get_all("x-api-key", []) == ([key] if api_key else []),
                "authorization": self.headers.get_all("authorization", []) == ([] if api_key else [f"Bearer {key}"]),
                "stdin": inputs.count(f"EXM-LOOPBACK-INPUT-{provider}-你好") == 1,
                "identity": "EXM-LOOPBACK-IDENTITY" in inputs,
                "key excluded from body": key not in json.dumps(body),
            }
            failed = [name for name, valid in checks.items() if not valid]
        except (AttributeError, KeyError, TypeError, ValueError):
            failed = ["request encoding or shape"]
        self.server.requests.append(failed)
        if failed:
            self.send_error(400, "unexpected request")
            return
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for name, fields in events(provider, model):
            if name:
                self.wfile.write(f"event: {name}\n".encode())
                fields["type"] = name
            payload = json.dumps(fields, ensure_ascii=False) if fields else "[DONE]"
            self.wfile.write(f"data: {payload}\n\n".encode())


@contextlib.contextmanager
def fixture(provider, cli):
    # A bound, non-listening socket reserves the proxy port for the entire run.
    with (tempfile.TemporaryDirectory(prefix="exm-nexus-loopback-") as tmp,
          socket.socket() as blocked, ThreadingHTTPServer((HOST, 0), LocalAPI) as server):
        blocked.bind((HOST, 0))
        root = Path(tmp).resolve()
        env = environment(root, provider, cli, server.server_port, blocked.getsockname()[1])
        server.provider, server.requests = provider, []
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield root, env
        finally:
            server.shutdown()
            thread.join()
        if server.requests != [[]]:
            raise RuntimeError(f"{provider}: expected one valid request, got {len(server.requests)}, "
                               f"failed checks: {server.requests}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--provider", choices=PROVIDERS + OPENCODE, help="test just this protocol")
    parser.add_argument("--opencode", type=Path, help="include OpenCode 1.x using this absolute native path")
    args = parser.parse_args()
    if args.opencode:
        name = "opencode.exe" if os.name == "nt" else "opencode"
        if not (args.opencode.is_absolute() and args.opencode.is_file() and args.opencode.name == name):
            parser.error(f"--opencode requires an absolute path to {name}")
    elif args.provider in OPENCODE:
        parser.error("this protocol requires --opencode")
    providers = [args.provider] if args.provider else PROVIDERS + (OPENCODE if args.opencode else ())
    commands = {p: args.opencode if p in OPENCODE else find_native("codex" if p == "responses" else "claude")
                for p in providers}
    binary = build_test()
    for provider, cli in commands.items():
        print(f"Running {provider} with {cli.name}", flush=True)
        with fixture(provider, cli) as (root, env):
            result = subprocess.run(
                [str(binary), "--ignored", "--exact", TEST, "--test-threads=1"],
                # OpenCode performs a separate version check and may need a cold start twice.
                env=env, cwd=root, stdin=subprocess.DEVNULL, timeout=300 if provider in OPENCODE else 120,
            )
        result.check_returncode()
        print(f"PASS {provider} gateway, CLI and loopback API", flush=True)


if __name__ == "__main__":
    main()
