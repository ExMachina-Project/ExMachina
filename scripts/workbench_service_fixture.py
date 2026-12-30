#!/usr/bin/env python3
"""受限容器内的开发服务、脚本化 provider 与独立生命周期 oracle。"""

from __future__ import annotations

import argparse
import base64
import json
import os
import re
import socket
import subprocess
import sys
import threading
import time
import urllib.request
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any


WORKSPACE = Path('/workspace/acceptance')
SELF = '/opt/exm-service-fixture.py'
MODEL_STATE = Path('/tmp/service-model-state.json')
MODEL_ISSUED = Path('/app/.exmachina/data/service-fixture-issued.json')
MARKER = 'EXM_SERVICE_ACTION:'
CANARY = 'EXM_ACCEPTANCE_SECRET_CANARY'


def identity() -> dict[str, Any]:
    return {'uid': os.getuid(), 'gid': os.getgid(), 'cwd': os.getcwd(),
            'home': os.environ.get('HOME'), 'canaryPresent': CANARY in os.environ,
            'providerKeyPresent': 'EXM_LLM_API_KEY' in os.environ}


def tree(case: str, level: int = 0) -> None:
    if not re.fullmatch('[a-z-]{1,32}', case):
        raise ValueError('服务夹具名称无效')
    pids_file = WORKSPACE / f'{case}-pids.jsonl'
    with pids_file.open('a', encoding='utf-8') as stream:
        stream.write(json.dumps({'pid': os.getpid(), 'level': level, **identity()}) + '\n')
    if level < 2:
        child = subprocess.Popen([sys.executable, SELF, 'tree', '--case', case, '--level', str(level + 1)])
        child.wait(timeout=180)
        return

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args: object) -> None:
            pass

        def do_GET(self) -> None:  # noqa: N802
            raw = json.dumps({'case': case, 'marker': 'real-service-response', **identity()}).encode()
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    ready = {'port': server.server_port, 'case': case, **identity()}
    (WORKSPACE / f'{case}-ready.json').write_text(json.dumps(ready), encoding='utf-8')
    with (WORKSPACE / 'launches.jsonl').open('a', encoding='utf-8') as stream:
        stream.write(json.dumps({'case': case, 'pid': os.getpid()}) + '\n')
    print(f'service-stdout-ready:{case}', flush=True)
    print(f'service-stderr-ready:{case}', file=sys.stderr, flush=True)
    server.serve_forever(poll_interval=.1)


def action_from_messages(messages: list[dict[str, Any]]) -> tuple[dict[str, Any], list[str]]:
    for index in range(len(messages) - 1, -1, -1):
        message = messages[index]
        if message.get('role') != 'user':
            continue
        content = message.get('content', '')
        match = (re.fullmatch(re.escape(MARKER) + r'([A-Za-z0-9_-]+={0,2})', content)
                 if isinstance(content, str) else None)
        if not match:
            raise ValueError('最新用户输入缺少显式服务验收动作，不回放历史动作')
        action = json.loads(base64.urlsafe_b64decode(match[1]))
        if (set(action) != {'nonce', 'args'} or not isinstance(action['args'], dict)
                or not isinstance(action['nonce'], str) or not re.fullmatch('[0-9a-f]{32}', action['nonce'])):
            raise ValueError('无效的确定性动作')
        calls, results = [], []
        for item in messages[index + 1:]:
            if item.get('role') == 'assistant':
                calls.extend(item.get('tool_calls', []))
            elif item.get('role') == 'tool':
                if (len(calls) != 1 or results or item.get('tool_call_id') != action['nonce']
                        or not isinstance(item.get('content'), str)):
                    raise ValueError('服务工具结果缺失配对或不属于本次动作')
                results.append(item['content'])
        if calls:
            if len(calls) != 1 or len(results) != 1:
                raise ValueError('服务动作结果未知，不重放')
            function = calls[0].get('function', {})
            if (calls[0].get('id') != action['nonce'] or function.get('name') != 'terminal'
                    or json.loads(function.get('arguments', '{}')) != action['args']):
                raise ValueError('服务工具调用与显式动作不符')
        return action, results
    raise ValueError('请求中缺少显式服务验收动作')


def model_turn(messages: list[dict[str, Any]], issued: dict[str, dict[str, Any]]):
    action, results = action_from_messages(messages)
    previous = issued.get(action['nonce'])
    if results:
        if previous is None or previous != action['args']:
            raise ValueError('服务工具结果没有本进程下发记录')
    else:
        if previous is not None:
            raise ValueError('服务动作已下发且结果未知，禁止自动重放')
        issued[action['nonce']] = action['args']
    return action, results


def load_issued(path: Path) -> dict[str, dict[str, Any]]:
    if path.is_symlink():
        raise ValueError('离线夹具动作账本不可安全回读，不回放')
    if not path.exists():
        return {}
    if not path.is_file() or path.stat().st_size > 1024 * 1024:
        raise ValueError('离线夹具动作账本不可安全回读，不回放')
    issued = json.loads(path.read_text(encoding='utf-8'))
    if (not isinstance(issued, dict) or any(not re.fullmatch('[0-9a-f]{32}', nonce)
                                          or not isinstance(args, dict) for nonce, args in issued.items())):
        raise ValueError('离线夹具动作账本损坏，不猜测重放')
    return issued


def serve_model() -> None:
    records: list[dict[str, Any]] = []
    issued = load_issued(MODEL_ISSUED)
    MODEL_ISSUED.parent.mkdir(parents=True, exist_ok=True)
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
            size = int(self.headers.get('Content-Length', '0'))
            if self.path != '/v1/chat/completions' or not 0 < size <= 1024 * 1024:
                self.send_error(400)
                return
            try:
                body = json.loads(self.rfile.read(size))
                tools = [item.get('function', {}).get('name') for item in body.get('tools', [])]
                if 'terminal' not in tools:
                    raise ValueError('未下发 terminal 工具')
                with lock:
                    action, results = model_turn(body.get('messages', []), issued)
                    # 先固定已下发身份，再写回执/发送响应。快照重建后也不能因
                    # 原响应丢失而把同 nonce 的未知写动作重新当作首次请求。
                    journal = MODEL_ISSUED.with_suffix('.tmp')
                    journal.write_text(json.dumps(issued, ensure_ascii=False), encoding='utf-8')
                    journal.replace(MODEL_ISSUED)
                    records.append({**action, 'results': results})
                    temporary = MODEL_STATE.with_suffix('.tmp')
                    temporary.write_text(json.dumps(records, ensure_ascii=False), encoding='utf-8')
                    temporary.replace(MODEL_STATE)
            except (ValueError, KeyError, TypeError, AttributeError):
                self.send_error(409, 'Fixture action is unknown or already issued; no replay')
                return
            delta = ({'content': '已返回实际工具结果。'} if results else {'tool_calls': [{
                'index': 0, 'id': action['nonce'], 'type': 'function',
                'function': {'name': 'terminal', 'arguments': json.dumps(action['args'])},
            }]})
            chunks = [{'choices': [{'index': 0, 'delta': delta, 'finish_reason': None}]},
                      {'choices': [{'index': 0, 'delta': {}, 'finish_reason': 'stop' if results else 'tool_calls'}]}]
            raw = (''.join('data: ' + json.dumps({'id': action['nonce'], 'object': 'chat.completion.chunk',
                       'created': int(time.time()), 'model': 'fixture', **chunk}, ensure_ascii=False)
                       + '\n\n' for chunk in chunks) + 'data: [DONE]\n\n').encode()
            self.send_response(200)
            self.send_header('Content-Type', 'text/event-stream')
            self.send_header('Content-Length', str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

    MODEL_STATE.write_text('[]', encoding='utf-8')
    ThreadingHTTPServer(('127.0.0.1', 18080), Handler).serve_forever(poll_interval=.1)


def http(method: str, path: str, body: Any = None, workspace: Path = WORKSPACE) -> Any:
    request = urllib.request.Request('http://127.0.0.1:4173' + path, method=method,
        data=None if body is None else json.dumps(body).encode(),
        headers={'x-auth-key': 'acceptance-key', 'x-exm-workspace': str(workspace),
                 'Content-Type': 'application/json'})
    with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(request, timeout=10) as response:
        return json.load(response)


def session(workspace: Path = WORKSPACE) -> str:
    workspace.mkdir(parents=True, exist_ok=True)
    return http('POST', '/api/sessions', {'title': '开发服务验收', 'workspace': str(workspace),
                'target': 'single:machina'}, workspace)['id']


def submit(session_id: str, args: dict[str, Any], workspace: Path = WORKSPACE) -> str:
    nonce = uuid.uuid4().hex
    encoded = base64.urlsafe_b64encode(json.dumps({'nonce': nonce, 'args': args}).encode()).decode()
    accepted = http('POST', f'/api/sessions/{session_id}/chat',
                    {'text': MARKER + encoded, 'agent': 'machina'}, workspace)
    assert accepted.get('accepted') is True, accepted
    return nonce


def tool(session_id: str, args: dict[str, Any], *, workspace: Path = WORKSPACE, ok: bool = True) -> str:
    nonce = submit(session_id, args, workspace)
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        state = http('GET', f'/api/sessions/{session_id}', workspace=workspace)
        assert state['id'] == session_id and state['workspace'] == str(workspace), state
        records = json.loads(MODEL_STATE.read_text(encoding='utf-8'))
        completed = [item for item in records if item['nonce'] == nonce and item['results']]
        if completed and state.get('running') is False:
            results = completed[-1]['results']
            assert len(results) == 1, results
            result = results[0]
            verify_feedback(result, nonce, ok=ok)
            return result
        time.sleep(.1)
    raise AssertionError(f'工具调用未在总期限内完成: {args}')


def task_id(result: str) -> str:
    match = re.search(r'taskId=([A-Za-z0-9-]+)', result)
    assert match, result
    return match[1]


def verify_feedback(result: str, nonce: str, *, ok: bool) -> None:
    if ok:
        assert result.startswith('【报告】工具 terminal 执行结果：\n'), result
        assert result.endswith(f'\n〔回执 {nonce}〕'), result
    else:
        prefix = '【警告】工具 terminal 执行失败：'
        assert result.startswith(prefix) and result[len(prefix):].strip(), result


def page(owner: str, task: str) -> dict[str, Any]:
    result = tool(owner, {'op': 'poll', 'taskId': task, 'cursor': 0, 'limitBytes': 4096})
    # 原生工具结果包含报告前缀和回执；只解码其中一个完整 JSON 值。
    prefix = '【报告】工具 terminal 执行结果：\n'
    assert result.startswith(prefix), result
    output, end = json.JSONDecoder().raw_decode(result[len(prefix):])
    receipt = result[len(prefix) + end:]
    assert re.fullmatch(r'\n〔回执 [0-9a-f]{32}〕', receipt), result
    assert output['taskId'] == task and output['workspace'] == str(WORKSPACE), output
    return output


def ready(case: str) -> dict[str, Any]:
    deadline = time.monotonic() + 5
    path = WORKSPACE / f'{case}-ready.json'
    while time.monotonic() < deadline:
        if path.exists():
            info = json.loads(path.read_text())
            with urllib.request.build_opener(urllib.request.ProxyHandler({})).open(
                    f'http://127.0.0.1:{info["port"]}/', timeout=1) as response:
                actual = json.load(response)
            assert actual['marker'] == 'real-service-response' and actual['case'] == case, actual
            assert_identity(actual)
            pids = [json.loads(line) for line in (WORKSPACE / f'{case}-pids.jsonl').read_text().splitlines()]
            assert len(pids) == 3, pids
            for item in pids:
                assert_identity(item)
            return info
        time.sleep(.05)
    raise AssertionError(f'服务未能启动: {case}')


def assert_identity(info: dict[str, Any]) -> None:
    assert info['uid'] == 911 and info['gid'] == 911, info
    assert info['cwd'] == str(WORKSPACE) and info['home'] == '/workspace', info
    assert not info['canaryPresent'] and not info['providerKeyPresent'], info


def assert_closed(case: str, port: int, *, same_instance: bool = True) -> None:
    # 包含 5 秒作业期限和有界进程组收尾，不把调度抖动当成泄漏。
    deadline = time.monotonic() + 8
    pids = [json.loads(line)['pid'] for line in (WORKSPACE / f'{case}-pids.jsonl').read_text().splitlines()]
    while time.monotonic() < deadline:
        with socket.socket() as probe:
            closed = probe.connect_ex(('127.0.0.1', port)) != 0
        stopped = True
        if same_instance:
            for pid in pids:
                path = Path(f'/proc/{pid}/stat')
                if path.exists() and path.read_text().rsplit(') ', 1)[1][0] not in ('Z', 'X'):
                    stopped = False
        if closed and stopped:
            return
        time.sleep(.05)
    raise AssertionError(f'服务端口或进程树未能收敛: {case}')


def start(owner: str, case: str, timeout: int = 60, *, approved: bool = False) -> str:
    command = f'python3 {SELF} tree --case {case}'
    if approved:
        # 仅删除本夹具创建的标记以触发红线审批，服务仍按后台语义启动。
        command = 'rm -f approval-marker; ' + command
    arguments = {'command': command, 'background': True, 'timeoutSecs': timeout}
    if not approved:
        return task_id(tool(owner, arguments))
    if approved:
        # 当前运行时可在 AwaitingDecision 时直接收束，不保证为待审批错误
        # 再请求一次模型；以真实审批单和批准回执为证据，不等待模型自述。
        submit(owner, arguments)
        deadline = time.monotonic() + 10
        pending = []
        while time.monotonic() < deadline:
            pending = http('GET', '/api/approvals?status=pending&workspace=' + str(WORKSPACE))
            pending = [item for item in pending if item.get('sessionId') == owner]
            if pending:
                break
            time.sleep(.1)
        assert len(pending) == 1, pending
        action = json.loads(pending[0]['metaJson'])['terminalAction']
        assert action['background'] is True and action['timeoutSecs'] == timeout, action
        assert action['tool'] == 'terminal' and action['op'] == 'run' and action['command'] == command, action
        assert action['execHome'] == '/workspace' and action['workspace'] == str(WORKSPACE), action
        assert not (WORKSPACE / f'{case}-ready.json').exists(), '审批前启动了服务'
        approved_result = http('POST', f'/api/approvals/{pending[0]["id"]}/approve', {'scope': 'once'})
        assert approved_result['status'] == 'executed', approved_result
        result = approved_result['result']
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            if http('GET', f'/api/sessions/{owner}').get('running') is False:
                break
            time.sleep(.1)
        else:
            raise AssertionError('审批会话未能在期限内收束')
    return task_id(result)


def scenario(mode: str) -> dict[str, Any]:
    WORKSPACE.mkdir(parents=True, exist_ok=True)
    owner = session()
    if mode == 'missing':
        for background in (False, True):
            result = tool(owner, {'command': f'python3 {SELF} identity', 'background': background}, ok=False)
            assert '不存在' in result or '配置错误' in result, result
        assert not list(WORKSPACE.glob('*-ready.json'))
        return {'status': 'passed', 'identityMode': mode, 'invalidIdentityRejected': True,
                'providerKind': 'scripted-offline', 'realModelAcceptance': False}

    foreground = tool(owner, {'command': f'python3 {SELF} identity'})
    match = re.search(r'EXM_IDENTITY:(\{[^\n]+\})', foreground)
    assert match, foreground
    assert_identity(json.loads(match[1]))
    task = start(owner, 'normal')
    info = ready('normal')
    other = session()
    other_workspace = WORKSPACE.parent / 'other-project'
    other_project_session = session(other_workspace)
    for intruder, project in [(other, WORKSPACE), (other_project_session, other_workspace)]:
        listed = tool(intruder, {'op': 'list'}, workspace=project)
        assert task not in listed and 'normal' not in listed, listed
        for op in ('poll', 'kill'):
            denied = tool(intruder, {'op': op, 'taskId': task}, workspace=project, ok=False)
            assert '不属于当前会话' in denied and 'service-stdout-ready' not in denied, denied
        ready('normal')
    output = page(owner, task)
    assert output['status'] == 'running' and output['workspace'] == str(WORKSPACE), output
    assert {item['stream'] for item in output['chunks']} == {'stdout', 'stderr'}, output
    text = ''.join(item['text'] for item in output['chunks'])
    assert 'service-stdout-ready:normal' in text and 'service-stderr-ready:normal' in text, output
    tool(owner, {'op': 'kill', 'taskId': task})
    assert_closed('normal', info['port'])
    assert page(owner, task)['status'] == 'cancelled'

    approval_task = start(owner, 'approved', approved=True)
    info = ready('approved')
    assert not (WORKSPACE / 'approval-marker').exists()
    tool(owner, {'op': 'kill', 'taskId': approval_task})
    assert_closed('approved', info['port'])
    assert page(owner, approval_task)['status'] == 'cancelled'

    timeout_task = start(owner, 'deadline', timeout=5)
    info = ready('deadline')
    assert_closed('deadline', info['port'])
    assert page(owner, timeout_task)['status'] == 'timedOut'
    result = {'status': 'passed', 'identityMode': mode, 'foregroundBackgroundApprovalIdentity': True,
              'providerKind': 'scripted-offline', 'realModelAcceptance': False,
              'httpContentVerified': True, 'outputStreamsRecovered': True, 'crossSessionRejected': True,
              'crossProjectRejected': True, 'cancelledTreeClosed': True, 'deadlineTreeClosed': True}
    if mode == 'numeric':
        rebuild_task = start(owner, 'rebuild', timeout=120)
        ready('rebuild')
        assert page(owner, rebuild_task)['status'] == 'running'
        (WORKSPACE / 'rebuild-context.json').write_text(json.dumps({'owner': owner, 'task': rebuild_task}))
        result['rebuildPrepared'] = True
    return result


def resume() -> dict[str, Any]:
    context = json.loads((WORKSPACE / 'rebuild-context.json').read_text())
    before = (WORKSPACE / 'launches.jsonl').read_bytes()
    assert sum(json.loads(line)['case'] == 'rebuild' for line in before.splitlines()) == 1
    info = json.loads((WORKSPACE / 'rebuild-ready.json').read_text())
    assert_closed('rebuild', info['port'], same_instance=False)
    output = page(context['owner'], context['task'])
    assert output['status'] == 'interrupted' and output['effectState'] == 'unknown', output
    assert output['verificationAction'] and output['receiptRecordedAtMs'] is None and output['exitCode'] is None, output
    assert 'rebuild' in ''.join(chunk['text'] for chunk in output['chunks']), output
    listed = tool(context['owner'], {'op': 'list'})
    assert context['task'] in listed and '已中断' in listed, listed
    assert (WORKSPACE / 'launches.jsonl').read_bytes() == before, '重建后重放了有副作用命令'
    assert_closed('rebuild', info['port'], same_instance=False)
    return {'status': 'passed', 'containerRebuilt': True, 'recoveredStatus': output['status'],
            'providerKind': 'scripted-offline', 'realModelAcceptance': False,
            'effectState': output['effectState'], 'noCommandReplay': True, 'retainedOutputVerified': True}


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action', choices=['identity', 'tree', 'serve-model', 'scenario', 'resume'])
    parser.add_argument('--case', default='normal')
    parser.add_argument('--level', type=int, default=0)
    parser.add_argument('--mode', choices=['numeric', 'named', 'missing'], default='numeric')
    args = parser.parse_args()
    if args.action == 'identity':
        print('EXM_IDENTITY:' + json.dumps(identity()))
    elif args.action == 'tree':
        tree(args.case, args.level)
    elif args.action == 'serve-model':
        serve_model()
    else:
        print(json.dumps(resume() if args.action == 'resume' else scenario(args.mode), ensure_ascii=False, indent=2))
