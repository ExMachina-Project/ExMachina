#!/usr/bin/env python3
"""使用真实网关/Core 在断网容器中验收服务生命周期、身份与重建恢复。"""

from __future__ import annotations

import argparse
import io
import json
import os
import tarfile
import tempfile
import time
from pathlib import Path

from agent_acceptance import PreflightError, load_config, preflight
from workbench_browser_acceptance import AcceptanceError, checked, create_command, exec_argv, run, verify_image
from workbench_code_acceptance import GATEWAY_TMPFS, archive_bytes, verify_container


ROOT = Path(__file__).resolve().parents[1]
UID = GID = 911
FIXTURE = '/opt/exm-service-fixture.py'


def fixture_archive(mode: str) -> bytes:
    users = {'numeric': '911', 'named': 'exm', 'missing': 'exm-acceptance-user-does-not-exist'}
    config = {
        'configVersion': 1,
        'llmProfiles': [{'id': 'default', 'name': '确定性本地夹具',
                         'baseUrl': 'http://127.0.0.1:18080/v1', 'apiKey': 'acceptance-only',
                         'apiFormat': 'openai', 'model': 'fixture'}],
        'activeProfile': 'default',
        'sandbox': {'mode': 'workspace', 'allowNetwork': False, 'useBwrap': False,
                    'memoryMb': 0, 'maxProcesses': 128},
        'security': {'chatMaxSteps': 4, 'execApproval': 'off', 'approvalWaitSecs': 0,
                     'execUser': users[mode], 'execHome': '/workspace'},
    }
    agent = {'name': '开发服务验收', 'identifier': 'machina', 'domain': 'acceptance',
             'tier': 'orchestrator', 'description': '一次性确定性工具接线夹具', 'capabilities': [],
             'tools': ['terminal'], 'dependencies': [], 'composableWith': [],
             'whenToCall': '仅用于显式验收任务', 'promptFile': 'machina/PROMPT.md', 'maxSteps': 4}
    return archive_bytes({
        'app/entities/agents/machina/agent.json': json.dumps(agent).encode(),
        'app/entities/agents/machina/PROMPT.md': '仅执行明确请求的终端动作，保留实际结果。\n'.encode(),
        'workspace/.exmachina/config.json': json.dumps(config).encode(),
        'workspace/acceptance/approval-marker': b'approved fixture may remove this marker only\n',
    })


def build_context(base_image: str) -> bytes:
    return archive_bytes({
        'Dockerfile': (f'FROM {base_image}\nCOPY --chmod=0444 fixture.py {FIXTURE}\n').encode(),
        'fixture.py': (ROOT / 'scripts/workbench_service_fixture.py').read_bytes(),
    })


def start_container(image: str, name: str, mode: str, restore: bytes | None = None) -> None:
    argv = create_command(image, name, UID, GID)
    argv.insert(argv.index(image), '--env=EXM_ACCEPTANCE_SECRET_CANARY=synthetic-do-not-inherit')
    checked(argv, timeout=30)
    raw = json.loads(checked(['docker', 'inspect', name], timeout=15))[0]
    verify_container(raw, UID, GID, GATEWAY_TMPFS)
    checked(['docker', 'start', name], timeout=20)
    checked(['docker', 'exec', '-i', '--user', f'{UID}:{GID}', name, 'tar', 'xzf', '-', '-C', '/'],
            input_bytes=fixture_archive(mode), timeout=20)
    if restore is not None:
        validate_snapshot(restore)
        checked(['docker', 'exec', '-i', '--user', f'{UID}:{GID}', name, 'tar', 'xzf', '-', '-C', '/'],
                input_bytes=restore, timeout=30)
    checked(['docker', 'exec', '-d', '--user', f'{UID}:{GID}', name,
             'python3', '-I', FIXTURE, 'serve-model'], timeout=15)
    probe = ("import urllib.request; urllib.request.build_opener(urllib.request.ProxyHandler({})).open("
             "'http://127.0.0.1:18080/__acceptance_state',timeout=.5).read()")
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        if run(exec_argv(name, UID, GID, 'python3', '-I', '-c', probe), timeout=3).returncode == 0:
            break
        time.sleep(.1)
    else:
        raise AcceptanceError('离线模型夹具未在期限内启动')
    checked(exec_argv(name, UID, GID, 'touch', '/tmp/start-gateway'), timeout=10)
    probe = ("import urllib.request; urllib.request.build_opener(urllib.request.ProxyHandler({})).open(urllib.request.Request("
             "'http://127.0.0.1:4173/api/version',headers={'x-auth-key':'acceptance-key'}),timeout=.5).read()")
    deadline = time.monotonic() + 40
    while time.monotonic() < deadline:
        if run(exec_argv(name, UID, GID, 'python3', '-I', '-c', probe), timeout=3).returncode == 0:
            return
        time.sleep(.2)
    raise AcceptanceError('隔离网关未在期限内启动')


def validate_snapshot(data: bytes) -> None:
    if len(data) > 16 * 1024 * 1024:
        raise AcceptanceError('重建快照超过 16MiB 上限')
    with tarfile.open(fileobj=io.BytesIO(data), mode='r:gz') as archive:
        total = 0
        seen: set[str] = set()
        for member in archive:
            total += member.size
            name = member.name.rstrip('/')
            safe = member.name in ('app/.exmachina/data', 'workspace/acceptance') or member.name.startswith(
                ('app/.exmachina/data/', 'workspace/acceptance/'))
            if (not safe or any(part in ('', '.', '..') for part in name.split('/'))
                    or name in seen or len(seen) >= 4096 or member.mode & 0o7000 or member.size < 0
                    or not (member.isfile() or member.isdir())
                    or (name in ('app/.exmachina/data', 'workspace/acceptance') and not member.isdir())):
                raise AcceptanceError(f'重建快照含未批准路径或文件类型: {member.name}')
            seen.add(name)
            if total > 32 * 1024 * 1024:
                raise AcceptanceError('重建快照解压后超过 32MiB 上限')


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--image', default=os.environ.get('EXM_WORKBENCH_IMAGE', 'exmachina-workbench:acceptance'))
    args = parser.parse_args()
    preflight(load_config())
    image = json.loads(checked(['docker', 'image', 'inspect', args.image], timeout=20))[0]
    verify_image(image['Id'])
    evidence = Path(tempfile.mkdtemp(prefix='workbench-service-', dir='/tmp/opencode'))
    evidence.chmod(0o700)
    suffix = f'{os.getpid()}-{time.monotonic_ns():x}'
    base_image, fixture_image = f'exm-service-base:{suffix}', f'exm-service-fixture:{suffix}'
    containers: set[str] = set()
    tags: set[str] = set()
    result = {'status': 'failed', 'imageId': image['Id'], 'evidenceDir': str(evidence),
              'network': 'none', 'rootfsReadOnly': True, 'hostMounts': [], 'cases': [], 'cleanupErrors': [],
              'providerKind': 'scripted-offline', 'realModelAcceptance': False}

    def capture(name: str, label: str) -> None:
        for argv, filename in [(['docker', 'logs', name], 'container.log'),
                (exec_argv(name, UID, GID, 'cat', '/tmp/service-model-state.json'), 'model-state.json')]:
            output = run(argv, timeout=15)
            content = output.stdout + output.stderr if filename == 'container.log' else output.stdout
            (evidence / f'{label}-{filename}').write_bytes(content)
            if output.returncode:
                raise AcceptanceError(f'无法回收本次服务验收证据: {label}-{filename}')

    def scenario(name: str, label: str, *arguments: str) -> dict:
        output = run(exec_argv(name, UID, GID, 'python3', '-I', FIXTURE, *arguments), timeout=300)
        (evidence / f'{label}-stdout.log').write_bytes(output.stdout)
        (evidence / f'{label}-stderr.log').write_bytes(output.stderr)
        capture(name, label)
        if output.returncode:
            raise AcceptanceError(f'{label} 验收失败: {evidence / (label + "-stderr.log")}')
        return scenario_result(output.stdout, label)

    try:
        tags.add(base_image)
        checked(['docker', 'tag', image['Id'], base_image], timeout=20)
        tags.add(fixture_image)
        checked(['docker', 'build', '--pull=false', '--network=none', '--tag', fixture_image, '-'],
                input_bytes=build_context(base_image), timeout=120)
        for mode in ('numeric', 'named', 'missing'):
            name = f'exm-service-acceptance-{suffix}-{mode}'
            containers.add(name)
            start_container(fixture_image, name, mode)
            result['cases'].append(scenario(name, mode, 'scenario', '--mode', mode))
            if mode == 'numeric':
                snapshot = checked(exec_argv(name, UID, GID, 'tar', 'czf', '-', '-C', '/',
                    'app/.exmachina/data', 'workspace/acceptance'), timeout=30)
                validate_snapshot(snapshot)
                checked(['docker', 'kill', '--signal=KILL', name], timeout=20)
                checked(['docker', 'rm', '--force', '--volumes', name], timeout=20)
                containers.remove(name)
                rebuilt = f'exm-service-acceptance-{suffix}-rebuilt'
                containers.add(rebuilt)
                start_container(fixture_image, rebuilt, mode, snapshot)
                result['cases'].append(scenario(rebuilt, 'rebuilt', 'resume'))
                checked(['docker', 'rm', '--force', '--volumes', rebuilt], timeout=20)
                containers.remove(rebuilt)
            else:
                checked(['docker', 'rm', '--force', '--volumes', name], timeout=20)
                containers.remove(name)
        result['status'] = 'passed'
    except (AcceptanceError, OSError, AssertionError, ValueError, KeyError, TypeError, tarfile.TarError) as error:
        result['error'] = str(error)
    finally:
        for name in containers:
            try:
                capture(name, 'failed-' + name.rsplit('-', 1)[-1])
            except (AcceptanceError, OSError) as error:
                result['cleanupErrors'].append(str(error))
            try:
                checked(['docker', 'rm', '--force', '--volumes', name], timeout=30)
            except AcceptanceError as error:
                result['cleanupErrors'].append(str(error))
        for tag in (fixture_image, base_image):
            if tag in tags:
                try:
                    checked(['docker', 'image', 'rm', tag], timeout=30)
                except AcceptanceError as error:
                    result['cleanupErrors'].append(str(error))
        if result['cleanupErrors']:
            result['status'] = 'failed'
        result['cleanupConfirmed'] = not result['cleanupErrors']
        (evidence / 'result.json').write_text(json.dumps(result, ensure_ascii=False, indent=2), encoding='utf-8')
        print(json.dumps(result, ensure_ascii=False, indent=2))
    return 0 if result['status'] == 'passed' else 1


def scenario_result(raw: bytes, label: str) -> dict:
    result = json.loads(raw)
    if (not isinstance(result, dict) or result.get('status') != 'passed'
            or result.get('providerKind') != 'scripted-offline' or result.get('realModelAcceptance') is not False):
        raise AcceptanceError('服务场景缺少成功状态或离线夹具标识')
    if label == 'rebuilt':
        if (result.get('containerRebuilt') is not True or result.get('recoveredStatus') != 'interrupted'
                or result.get('effectState') != 'unknown' or result.get('noCommandReplay') is not True
                or result.get('retainedOutputVerified') is not True):
            raise AcceptanceError('服务重建缺少中断/未知效果/不重放证据')
    elif result.get('identityMode') != label:
        raise AcceptanceError('服务场景身份归属不符')
    else:
        required = (['invalidIdentityRejected'] if label == 'missing' else [
            'foregroundBackgroundApprovalIdentity', 'httpContentVerified', 'outputStreamsRecovered',
            'crossSessionRejected', 'crossProjectRejected', 'cancelledTreeClosed', 'deadlineTreeClosed',
        ])
        if label == 'numeric':
            required.append('rebuildPrepared')
        if any(result.get(field) is not True for field in required):
            raise AcceptanceError('服务场景缺少身份、权限或生命周期必需证据')
    return result


if __name__ == '__main__':
    try:
        raise SystemExit(main())
    except (PreflightError, AcceptanceError) as error:
        raise SystemExit(str(error))
