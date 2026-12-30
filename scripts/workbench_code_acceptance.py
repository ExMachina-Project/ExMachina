#!/usr/bin/env python3
"""在断网、只读工作台容器内验收 Node 或 Rust 的 Agent 代码修复闭环。"""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import os
import re
import tarfile
import tempfile
import time
from pathlib import Path

from agent_acceptance import PreflightError, load_config, preflight
from workbench_browser_acceptance import (
    AcceptanceError, checked, container_identity, create_command, exec_argv, run, verify_image,
)


ROOT = Path(__file__).resolve().parents[1]
GATEWAY_TMPFS = {'/app/.exmachina', '/app/entities', '/workspace', '/home/exm', '/tmp'}


def verify_container(raw: dict, uid: int, gid: int, tmpfs: set[str]) -> None:
    host = raw['HostConfig']
    if (host.get('ReadonlyRootfs') is not True or host.get('NetworkMode') != 'none'
            or host.get('Privileged') or host.get('Binds') or host.get('PortBindings')
            or host.get('CapAdd') or 'ALL' not in (host.get('CapDrop') or [])
            or not any(option in ('no-new-privileges', 'no-new-privileges:true')
                       for option in (host.get('SecurityOpt') or []))
            or raw['Config'].get('User') != f'{uid}:{gid}'
            or set(host.get('Tmpfs') or {}) != tmpfs
            or any(mount['Type'] != 'tmpfs' or mount['Destination'] not in tmpfs for mount in raw['Mounts'])
            or host.get('Devices') or host.get('DeviceRequests')
            or host.get('Memory', 0) <= 0 or host.get('PidsLimit', 0) <= 0):
        raise AcceptanceError('实际容器不符合断网、只读、非特权身份和专用 tmpfs 边界')


def scenario_result(raw: bytes, language: str) -> dict:
    result = json.loads(raw)
    if (not isinstance(result, dict) or result.get('status') != 'passed' or result.get('language') != language
            or result.get('providerKind') != 'scripted-offline' or result.get('realModelAcceptance') is not False
            or result.get('headUnchanged') is not True or result.get('indexUnchanged') is not True
            or type(result.get('baselineExitCode')) is not int or result['baselineExitCode'] <= 0
            or type(result.get('buildExitCode')) is not int or result['buildExitCode'] != 0
            or type(result.get('verifiedExitCode')) is not int or result['verifiedExitCode'] != 0
            or not isinstance(result.get('sessionId'), str) or not result['sessionId']
            or not isinstance(result.get('taskNonce'), str) or not re.fullmatch('[0-9a-f]{32}', result['taskNonce'])
            or result.get('changedPaths') != ['src/add.cjs' if language == 'node' else 'src/lib.rs']
            or type(result.get('toolCalls')) is not int or result['toolCalls'] != 7
            or type(result.get('artifactBytes')) is not int or result['artifactBytes'] <= 0
            or any(not isinstance(result.get(field), str) or not re.fullmatch('[0-9a-f]{64}', result[field])
                   for field in ('artifactSha256', 'patchSha256'))):
        raise AcceptanceError('代码场景缺少本次成功的构建/测试/Git 证据或离线夹具标识')
    return result


def verify_evidence(result: dict, records: bytes, patch: bytes) -> None:
    records = json.loads(records)
    expected = ['terminal', 'read', 'patch', 'terminal', 'terminal', 'terminal', 'terminal', 'final']
    if (not isinstance(records, list) or [item['tool'] for item in records] != expected
            or any(item['nonce'] != result['taskNonce'] or item['step'] != step
                   for step, item in enumerate(records))
            or records[-1]['toolResultIds'] != [f'code-{result["language"]}-{result["taskNonce"]}-{step}'
                                              for step in range(7)]
            or not patch or hashlib.sha256(patch).hexdigest() != result['patchSha256']):
        raise AcceptanceError('回收的模型轨迹或 Git patch 不属于本次代码验收')


def archive_bytes(files: dict[str, bytes]) -> bytes:
    payload = io.BytesIO()
    with tarfile.open(fileobj=payload, mode='w:gz') as archive:
        for name, data in files.items():
            info = tarfile.TarInfo(name)
            info.size, info.mode = len(data), 0o600
            archive.addfile(info, io.BytesIO(data))
    return payload.getvalue()


def fixture_archive(uid: int) -> bytes:
    definition = {
        'name': '代码修复验收', 'identifier': 'machina', 'domain': 'acceptance',
        'tier': 'orchestrator', 'description': '一次性代码修复夹具', 'capabilities': [],
        'tools': ['read', 'patch', 'terminal'], 'dependencies': [], 'composableWith': [],
        'whenToCall': '仅用于显式验收任务', 'promptFile': 'machina/PROMPT.md', 'maxSteps': 16,
    }
    config = {
        'configVersion': 1,
        'llmProfiles': [{'id': 'default', 'name': '确定性本地夹具',
                         'baseUrl': 'http://127.0.0.1:18080/v1', 'apiKey': 'acceptance-only',
                         'apiFormat': 'openai', 'model': 'fixture'}],
        'activeProfile': 'default',
        'sandbox': {'mode': 'workspace', 'allowNetwork': False, 'useBwrap': False,
                    'memoryMb': 0, 'maxProcesses': 128},
        'security': {'chatMaxSteps': 16, 'execApproval': 'off',
                     'execUser': str(uid), 'execHome': '/workspace'},
    }
    return archive_bytes({
        'app/entities/agents/machina/agent.json': json.dumps(definition).encode(),
        'app/entities/agents/machina/PROMPT.md': '严格按验收任务操作，不得修改测试或 Git 历史。\n'.encode(),
        'workspace/.exmachina/config.json': json.dumps(config).encode(),
    })


def build_context(base_image: str) -> bytes:
    return archive_bytes({
        'Dockerfile': (f'FROM {base_image}\n'
                       'COPY --chmod=0444 fixture.py /opt/exm-code-fixture.py\n').encode(),
        'fixture.py': (ROOT / 'scripts/workbench_code_fixture.py').read_bytes(),
    })


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--image', default=os.environ.get('EXM_WORKBENCH_IMAGE', 'exmachina-workbench:acceptance'))
    parser.add_argument('--language', required=True, choices=['node', 'rust'])
    args = parser.parse_args()
    preflight(load_config())
    info = json.loads(checked(['docker', 'image', 'inspect', args.image], timeout=20))[0]
    verify_image(info['Id'])
    if args.language == 'rust' and not (info['Config'].get('Labels') or {}).get('org.exmachina.rust-workbench'):
        raise AcceptanceError('Rust 验收必须显式提供 rust-workbench 镜像，不回落到宿主编译器')
    evidence = Path(tempfile.mkdtemp(prefix='workbench-code-', dir='/tmp/opencode'))
    evidence.chmod(0o700)
    name = f'exm-code-acceptance-{os.getpid()}-{time.monotonic_ns():x}'
    fixture_image = 'exm-code-fixture:' + name
    base_image = 'exm-code-base:' + name
    uid, gid = container_identity()
    result = {'status': 'failed', 'imageId': info['Id'], 'language': args.language,
              'evidenceDir': str(evidence), 'network': 'none', 'rootfsReadOnly': True, 'hostMounts': [],
              'providerKind': 'scripted-offline', 'realModelAcceptance': False, 'cleanupErrors': []}
    created = False
    built = False
    tagged = False
    exit_code = 1
    try:
        # 只把测试 oracle 固定在派生镜像的只读根目录，不把宿主仓库挂进容器。
        # BuildKit 会把裸 sha256:... 当作远程仓库名；用本次独占的本地标签
        # 固定已检查的镜像 ID，不从 registry 解析未知的同名基础镜像。
        tagged = True
        checked(['docker', 'tag', info['Id'], base_image], timeout=20)
        built = True
        checked(['docker', 'build', '--pull=false', '--network=none', '--tag', fixture_image, '-'],
                input_bytes=build_context(base_image), timeout=120)
        created = True
        checked(create_command(fixture_image, name, uid, gid,
                               executable_workspace=args.language == 'rust'), timeout=30)
        verify_container(json.loads(checked(['docker', 'inspect', name], timeout=15))[0], uid, gid, GATEWAY_TMPFS)
        checked(['docker', 'start', name], timeout=30)
        checked(['docker', 'exec', '-i', '--user', f'{uid}:{gid}', name, 'tar', 'xzf', '-', '-C', '/'],
                input_bytes=fixture_archive(uid), timeout=30)
        checked(['docker', 'exec', '-d', '--user', f'{uid}:{gid}', name,
                 'python3', '-I', '/opt/exm-code-fixture.py', '--language', args.language, 'serve-model'], timeout=20)
        probe = ("import urllib.request; urllib.request.build_opener(urllib.request.ProxyHandler({})).open("
                 "'http://127.0.0.1:18080/__acceptance_state',timeout=.5).read()")
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            if run(exec_argv(name, uid, gid, 'python3', '-I', '-c', probe), timeout=3).returncode == 0:
                break
            time.sleep(.1)
        else:
            raise AcceptanceError('离线模型夹具未能启动，不启动验收任务')
        checked(exec_argv(name, uid, gid, 'touch', '/tmp/start-gateway'), timeout=10)
        probe = ("import urllib.request; r=urllib.request.Request('http://127.0.0.1:4173/api/version',"
                 "headers={'x-auth-key':'acceptance-key'}); "
                 "urllib.request.build_opener(urllib.request.ProxyHandler({})).open(r,timeout=.5).read()")
        deadline = time.monotonic() + 45
        while time.monotonic() < deadline:
            if run(exec_argv(name, uid, gid, 'python3', '-I', '-c', probe), timeout=3).returncode == 0:
                break
            time.sleep(.2)
        else:
            raise AcceptanceError('隔离网关未能启动')
        scenario = run(exec_argv(name, uid, gid, 'python3', '-I', '/opt/exm-code-fixture.py',
                                 '--language', args.language, 'scenario'), timeout=240)
        (evidence / 'scenario.stdout.log').write_bytes(scenario.stdout)
        (evidence / 'scenario.stderr.log').write_bytes(scenario.stderr)
        if scenario.returncode:
            raise AcceptanceError(f'代码修复验收失败，详情: {evidence / "scenario.stderr.log"}')
        result.update(status='passed', scenario=scenario_result(scenario.stdout, args.language))
        exit_code = 0
    except (AcceptanceError, OSError, ValueError, KeyError, TypeError) as error:
        result['error'] = str(error)
    finally:
        def preserve(argv: list[str], filename: str) -> None:
            nonlocal exit_code
            try:
                output = run(argv, timeout=15)
                if output.returncode:
                    raise AcceptanceError(f'无法回收验收证据: {filename}')
                content = output.stdout + output.stderr if filename == 'container.log' else output.stdout
                (evidence / filename).write_bytes(content)
            except (AcceptanceError, OSError) as error:
                result['cleanupErrors'].append(str(error))
                result['status'], exit_code = 'failed', 1

        def remove(argv: list[str], field: str) -> None:
            nonlocal exit_code
            try:
                checked(argv, timeout=30)
                result[field] = True
            except AcceptanceError as error:
                result[field] = False
                result['cleanupErrors'].append(str(error))
                result['status'], exit_code = 'failed', 1

        if created:
            for path, filename in [('/tmp/code-model-state.json', 'model-state.json'),
                                   ('/tmp/code-fix.patch', 'code-fix.patch')]:
                preserve(exec_argv(name, uid, gid, 'cat', path), filename)
            preserve(['docker', 'logs', name], 'container.log')
            remove(['docker', 'rm', '--force', '--volumes', name], 'containerRemoved')
        if built:
            remove(['docker', 'image', 'rm', fixture_image], 'fixtureImageRemoved')
        if tagged:
            remove(['docker', 'image', 'rm', base_image], 'baseTagRemoved')
        if exit_code == 0:
            try:
                verify_evidence(result['scenario'], (evidence / 'model-state.json').read_bytes(),
                                (evidence / 'code-fix.patch').read_bytes())
            except (AcceptanceError, OSError, ValueError, KeyError, TypeError) as error:
                result.update(status='failed', error=str(error))
                exit_code = 1
        result['cleanupConfirmed'] = not result['cleanupErrors']
        (evidence / 'result.json').write_text(json.dumps(result, ensure_ascii=False, indent=2), encoding='utf-8')
        print(json.dumps(result, ensure_ascii=False, indent=2))
    return exit_code


if __name__ == '__main__':
    try:
        raise SystemExit(main())
    except (AcceptanceError, PreflightError) as error:
        raise SystemExit(str(error))
