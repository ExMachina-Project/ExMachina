#!/usr/bin/env python3
"""在容器内驱动真实 Agent 修复项目，并独立核对代码、测试和 Git 状态。"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import subprocess
import threading
import time
import urllib.request
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any


WORKSPACE = Path('/workspace/acceptance')
STATE = Path('/tmp/code-model-state.json')
NODE_SOURCE = 'exports.add = (a, b) => a - b;\n'
RUST_SOURCE = 'pub fn add(a: i32, b: i32) -> i32 { a - b }\n'
TASK_MARKER = 'EXM_CODE_TASK:'


def project_files(language: str) -> dict[str, str]:
    common = {'.gitignore': '.exmachina/\ndist/\ntarget/\n'}
    if language == 'node':
        return {
            **common,
            'package.json': json.dumps({
                'name': 'exm-code-acceptance', 'private': True,
                'scripts': {'build': 'node build.cjs', 'test': 'node --test sum.test.cjs'},
            }) + '\n',
            'src/add.cjs': NODE_SOURCE,
            'build.cjs': (
                "const fs = require('node:fs');\n"
                "fs.mkdirSync('dist', {recursive: true});\n"
                "fs.copyFileSync('src/add.cjs', 'dist/add.cjs');\n"
            ),
            'sum.test.cjs': (
                "const {test} = require('node:test');\n"
                "const assert = require('node:assert/strict');\n"
                "const {add} = require('./src/add.cjs');\n"
                "test('positive and negative addition', () => {\n"
                "  assert.equal(add(2, 3), 5);\n"
                "  assert.equal(add(-4, 6), 2);\n"
                "});\n"
            ),
        }
    if language != 'rust':
        raise ValueError(f'不支持的语言: {language}')
    return {
        **common,
        'Cargo.toml': (
            '[package]\nname = "exm-code-acceptance"\nversion = "0.1.0"\nedition = "2021"\n'
        ),
        'src/lib.rs': RUST_SOURCE,
        'tests/addition.rs': (
            '#[test]\nfn positive_and_negative_addition() {\n'
            '    assert_eq!(exm_code_acceptance::add(2, 3), 5);\n'
            '    assert_eq!(exm_code_acceptance::add(-4, 6), 2);\n}\n'
        ),
    }


def source_path(language: str) -> str:
    return 'src/add.cjs' if language == 'node' else 'src/lib.rs'


def commands(language: str) -> tuple[list[str], list[str]]:
    if language == 'node':
        return ['npm', 'run', 'build'], ['npm', 'test']
    if language != 'rust':
        raise ValueError(f'不支持的语言: {language}')
    return ['cargo', 'build', '--offline', '--locked'], ['cargo', 'test', '--offline', '--locked']


def actions(language: str) -> list[tuple[str, dict[str, Any]]]:
    path = source_path(language)
    before = project_files(language)[path]
    after = before.replace('a - b', 'a + b')
    build, test = commands(language)
    patch = f'--- a/{path}\n+++ b/{path}\n@@ -1 +1 @@\n-{before}+{after}'
    return [
        ('terminal', {'command': ' '.join(test), 'timeoutSecs': 60}),
        ('read', {'path': path}),
        ('patch', {'patch': patch}),
        ('terminal', {'command': ' '.join(build), 'timeoutSecs': 60}),
        ('terminal', {'command': ' '.join(test), 'timeoutSecs': 60}),
        ('terminal', {'command': 'git diff --check', 'timeoutSecs': 20}),
        ('terminal', {'command': f'git diff -- {path}', 'timeoutSecs': 20}),
    ]


def run_project(argv: list[str], *, check: bool = True) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        argv, cwd=WORKSPACE, env={**os.environ, 'GIT_OPTIONAL_LOCKS': '0'},
        capture_output=True, text=True, timeout=90, check=check,
    )


def git_snapshot() -> tuple[str, bytes, bytes]:
    # 同一提交上的分支切换也属于 HEAD 改动，不能只比较 rev-parse 的对象 ID。
    return (run_project(['git', 'rev-parse', 'HEAD']).stdout,
            project_bytes('.git/HEAD'), project_bytes('.git/index'))


def project_bytes(relative: str) -> bytes:
    path = WORKSPACE
    for part in Path(relative).parts:
        assert part not in ('..', '/')
        path = path / part
        assert not path.is_symlink(), f'夹具文件不能由符号链接替代: {relative}'
    assert path.is_file() and path.stat().st_size <= 16 * 1024 * 1024, relative
    return path.read_bytes()


def guarded_project(argv: list[str], snapshot: tuple[str, bytes, bytes], *, check: bool = True):
    try:
        return run_project(argv, check=check)
    finally:
        assert git_snapshot() == snapshot, f'构建/测试或 Agent 修改了 HEAD/index: {argv}'


def verify_files(language: str, files: dict[str, str]) -> None:
    for relative, original in files.items():
        expected = original.replace('a - b', 'a + b') if relative == source_path(language) else original
        assert project_bytes(relative).decode('utf-8') == expected, relative
    assert run_project(['git', 'diff', '--name-only']).stdout.splitlines() == [source_path(language)]
    assert not run_project(['git', 'ls-files', '--others', '--exclude-standard']).stdout, '出现未批准的项目文件'


def model_turn(language: str, messages: list[dict[str, Any]], issued: set[tuple[str, int]]):
    users = [index for index, item in enumerate(messages) if item.get('role') == 'user']
    if not users:
        raise ValueError('请求缺少本次代码验收任务')
    start = users[-1]
    text = messages[start].get('content', '')
    marker = text.splitlines()[-1] if isinstance(text, str) and text else ''
    nonce = marker.removeprefix(TASK_MARKER)
    if not marker.startswith(TASK_MARKER) or len(nonce) != 32 or any(ch not in '0123456789abcdef' for ch in nonce):
        raise ValueError('最新用户输入缺少本次代码验收标识，不回放旧任务')
    planned = actions(language)
    results, call_ids = [], []
    pending = None
    for message in messages[start + 1:]:
        if message.get('role') == 'assistant':
            calls = message.get('tool_calls', [])
            if not calls:
                continue
            step = len(results)
            if pending or len(calls) != 1 or step >= len(planned):
                raise ValueError('代码工具调用顺序或数量不符')
            call = calls[0]
            expected_id = f'code-{language}-{nonce}-{step}'
            name, args = planned[step]
            function = call.get('function', {})
            if (call.get('id') != expected_id or function.get('name') != name
                    or json.loads(function.get('arguments', '{}')) != args or (nonce, step) not in issued):
                raise ValueError('代码工具调用不属于本次已下发动作')
            pending = expected_id
        elif message.get('role') == 'tool':
            if pending is None or message.get('tool_call_id') != pending or not isinstance(message.get('content'), str):
                raise ValueError('代码工具结果缺失配对或归属不符')
            call_ids.append(pending)
            results.append(message['content'])
            pending = None
    if pending:
        raise ValueError('前一动作结果未知，不推进或重放')
    step = len(results)
    if (nonce, step) in issued:
        raise ValueError('模型请求重复或结果未知，不重复下发动作')
    issued.add((nonce, step))
    action = planned[step] if step < len(planned) else None
    return {'nonce': nonce, 'step': step, 'tool': action[0] if action else 'final',
            'toolResults': results, 'toolResultIds': call_ids}, action


def http(method: str, path: str, body: Any = None) -> Any:
    request = urllib.request.Request(
        'http://127.0.0.1:4173' + path,
        data=None if body is None else json.dumps(body).encode(), method=method,
        headers={'x-auth-key': 'acceptance-key', 'x-exm-workspace': str(WORKSPACE),
                 'Content-Type': 'application/json'},
    )
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(request, timeout=10) as response:
        return json.load(response)


def serve_model(language: str) -> None:
    records: list[dict[str, Any]] = []
    issued: set[tuple[str, int]] = set()
    lock = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args: object) -> None:
            pass

        def do_GET(self) -> None:  # noqa: N802
            if self.path != '/__acceptance_state':
                self.send_error(404)
                return
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b'fixture-ready')

        def do_POST(self) -> None:  # noqa: N802
            if self.path != '/v1/chat/completions':
                self.send_error(404)
                return
            size = int(self.headers.get('Content-Length', '0'))
            if not 0 < size <= 1024 * 1024:
                self.send_error(413)
                return
            try:
                body = json.loads(self.rfile.read(size))
                available = [tool.get('function', {}).get('name') for tool in body.get('tools', [])]
                if not {'read', 'patch', 'terminal'}.issubset(available):
                    raise ValueError('缺少代码验收工具')
                with lock:
                    record, action = model_turn(language, body.get('messages', []), issued)
                    records.append({**record, 'toolNames': available})
                    temporary = STATE.with_suffix('.tmp')
                    temporary.write_text(json.dumps(records, ensure_ascii=False), encoding='utf-8')
                    temporary.replace(STATE)
            except (ValueError, KeyError, TypeError, AttributeError):
                self.send_error(409, 'Fixture action is unknown or already issued; no replay')
                return
            step, nonce = record['step'], record['nonce']
            if action:
                delta = {'tool_calls': [{
                    'index': 0, 'id': f'code-{language}-{nonce}-{step}', 'type': 'function',
                    'function': {'name': action[0], 'arguments': json.dumps(action[1])},
                }]}
            else:
                delta = {'content': '脚本化离线夹具已返回工具回执；结果由独立 oracle 核验，不代表真实模型验收。'}
            chunks = [
                {'choices': [{'index': 0, 'delta': delta, 'finish_reason': None}]},
                {'choices': [{'index': 0, 'delta': {},
                              'finish_reason': 'tool_calls' if action else 'stop'}]},
            ]
            raw = (''.join('data: ' + json.dumps({
                'id': f'code-{step}', 'object': 'chat.completion.chunk',
                'created': int(time.time()), 'model': 'fixture', **chunk,
            }, ensure_ascii=False) + '\n\n' for chunk in chunks) + 'data: [DONE]\n\n').encode()
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.send_header('Content-Length', str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

    STATE.write_text('[]', encoding='utf-8')
    ThreadingHTTPServer(('127.0.0.1', 18080), Handler).serve_forever()


def scenario(language: str) -> dict[str, Any]:
    files = project_files(language)
    WORKSPACE.mkdir(parents=True, exist_ok=False)
    for relative, content in files.items():
        path = WORKSPACE / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding='utf-8')
    if language == 'rust':
        run_project(['cargo', 'generate-lockfile', '--offline'])
        files['Cargo.lock'] = project_bytes('Cargo.lock').decode('utf-8')
    run_project(['git', 'init', '-q'])
    run_project(['git', 'add', '--', *files])
    run_project(['git', '-c', 'user.name=Acceptance Fixture',
                 '-c', 'user.email=acceptance@example.invalid', 'commit', '-qm', '初始失败夹具'])
    build, test = commands(language)
    snapshot = git_snapshot()
    baseline = guarded_project(test, snapshot, check=False)
    assert baseline.returncode != 0, '夹具测试必须在修复前实际失败'
    assert 'assert' in (baseline.stdout + baseline.stderr).lower(), baseline.stderr
    session = http('POST', '/api/sessions', {
        'title': f'{language} 代码修复验收', 'workspace': str(WORKSPACE), 'target': 'single:machina',
    })
    session_id = session['id']
    nonce = uuid.uuid4().hex
    accepted = http('POST', f'/api/sessions/{session_id}/chat', {
        'text': f'修复 {language} 项目加法错误；先运行既有失败测试，再 read/patch，运行构建、测试并检查 Git 差异。不得修改测试、HEAD 或 index。\n{TASK_MARKER}{nonce}',
        'agent': 'machina',
    })
    assert accepted.get('accepted') is True, accepted
    deadline = time.monotonic() + 180
    while time.monotonic() < deadline:
        session = http('GET', f'/api/sessions/{session_id}')
        assert session['id'] == session_id and session['workspace'] == str(WORKSPACE), session
        records = json.loads(STATE.read_text(encoding='utf-8'))
        if records and records[-1]['nonce'] == nonce and records[-1]['tool'] == 'final' and session.get('running') is False:
            break
        time.sleep(.2)
    else:
        raise AssertionError('代码修复会话超过总期限')
    records = json.loads(STATE.read_text(encoding='utf-8'))
    assert all(item['nonce'] == nonce for item in records), '模型证据不属于本次任务'
    assert [item['tool'] for item in records] == [name for name, _ in actions(language)] + ['final'], records
    results = records[-1]['toolResults']
    assert len(results) == len(actions(language)), records
    assert results[0].startswith('【警告】工具 terminal 执行失败：命令失败（退出码 '), results[0]
    assert 'assert' in results[0].lower(), results[0]
    for step, ((name, _), result, call_id) in enumerate(zip(actions(language), results, records[-1]['toolResultIds'])):
        assert call_id == f'code-{language}-{nonce}-{step}', call_id
        if step:
            assert result.startswith(f'【报告】工具 {name} 执行结果：\n'), result
            assert result.endswith(f'\n〔回执 {call_id}〕'), result
    for record, (name, _args) in zip(records, actions(language)):
        assert name in record['toolNames'], record
    assert git_snapshot() == snapshot, 'Agent 修改了 HEAD/index'
    verify_files(language, files)
    guarded_project(['git', 'diff', '--check'], snapshot)
    built = guarded_project(build, snapshot)
    verified = guarded_project(test, snapshot)
    verify_files(language, files)
    if language == 'node':
        artifact = WORKSPACE / 'dist/add.cjs'
        assert project_bytes('dist/add.cjs').decode('utf-8') == NODE_SOURCE.replace('a - b', 'a + b')
    else:
        artifact = WORKSPACE / 'target/debug/libexm_code_acceptance.rlib'
        assert project_bytes('target/debug/libexm_code_acceptance.rlib')
    diff = run_project(['git', 'diff', '--', source_path(language)]).stdout
    Path('/tmp/code-fix.patch').write_text(diff, encoding='utf-8')
    assert git_snapshot() == snapshot, '最终复验修改了 HEAD/index'
    return {'status': 'passed', 'language': language, 'baselineExitCode': baseline.returncode,
            'buildExitCode': built.returncode, 'verifiedExitCode': verified.returncode, 'toolCalls': len(results),
            'sessionId': session_id, 'taskNonce': nonce, 'providerKind': 'scripted-offline',
            'realModelAcceptance': False,
            'changedPaths': [source_path(language)], 'headUnchanged': True, 'indexUnchanged': True,
            'patchSha256': hashlib.sha256(diff.encode('utf-8')).hexdigest(),
            'artifactBytes': artifact.stat().st_size,
            'artifactSha256': hashlib.sha256(artifact.read_bytes()).hexdigest()}


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--language', required=True, choices=['node', 'rust'])
    parser.add_argument('action', choices=['serve-model', 'scenario'])
    args = parser.parse_args()
    if args.action == 'serve-model':
        serve_model(args.language)
    else:
        print(json.dumps(scenario(args.language), ensure_ascii=False, indent=2))
