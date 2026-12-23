#!/usr/bin/env python3
"""在无宿主挂载的受限容器中门禁文档格式回读与缺依赖拒绝。"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import tempfile
import time
from pathlib import Path

from agent_acceptance import PreflightError, load_config, preflight
from workbench_browser_acceptance import AcceptanceError, checked, run, verify_image
from workbench_code_acceptance import verify_container


ROOT = Path(__file__).resolve().parents[1]
VALIDATOR = '/opt/exm-data-validation.py'


def create_command(image: str, name: str) -> list[str]:
    return ['docker', 'create', '--pull=never', '--network=none', '--read-only', '--init',
            '--cap-drop=ALL', '--security-opt=no-new-privileges', '--pids-limit=64',
            '--memory=512m', '--memory-swap=512m', '--cpus=1', '--user=911:911',
            '--tmpfs=/tmp:rw,nosuid,nodev,size=64m,mode=1777',
            '--tmpfs=/app/.exmachina:rw,nosuid,nodev,size=1m,uid=911,gid=911,mode=0700',
            '--workdir=/tmp', '--env=HOME=/tmp', '--env=PYTHONDONTWRITEBYTECODE=1',
            '--env=TMPDIR=/tmp', f'--name={name}', '--entrypoint=/bin/sh', image,
            '-c', 'sleep 180']


def inspect_image(image: str, *, documents: bool) -> str:
    info = json.loads(checked(['docker', 'image', 'inspect', image], timeout=20))[0]
    verify_image(info['Id'])
    labels = info['Config'].get('Labels') or {}
    if documents and not labels.get('org.exmachina.data-workbench'):
        raise AcceptanceError('文档正例必须显式选择 data-workbench 镜像')
    if not documents and labels.get('org.exmachina.data-workbench'):
        raise AcceptanceError('缺依赖反例不能使用声明了文档依赖的镜像')
    return info['Id']


def verify_output(output, *, documents: bool) -> None:
    if documents:
        expected = ['PASS PDF generated and text extracted', 'PASS DOCX generated and text extracted',
                    'PASS XLSX generated and values reread', 'PASS all declared document formats validated']
        lines = output.stdout.decode('utf-8').splitlines()
        if output.returncode or any(lines.count(marker) != 1 for marker in expected):
            raise AcceptanceError('文档生成/提取/回读失败，必须包含各格式唯一的完整回执行')
    elif (output.returncode != 1
          or not output.stderr.decode('utf-8').startswith('BLOCKED: document dependencies unavailable (missing: ')):
        raise AcceptanceError('缺依赖镜像没有明确拒绝文档任务；异常退出或仅依赖损坏不算缺依赖正证据')


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--image', default=os.getenv('EXM_DATA_WORKBENCH_IMAGE', 'exmachina-data-workbench:acceptance'))
    parser.add_argument('--without-dependencies-image', default='exmachina-workbench:acceptance')
    args = parser.parse_args()
    preflight(load_config())
    images = {'documents': inspect_image(args.image, documents=True),
              'missing': inspect_image(args.without_dependencies_image, documents=False)}
    source = (ROOT / 'scripts/workbench_document_validation.py').read_bytes()
    digest = hashlib.sha256(source).hexdigest()
    versions = dict(line.strip().split('==', 1)
                    for line in (ROOT / 'scripts/workbench-data-requirements.txt').read_text().splitlines()
                    if line.strip() and not line.lstrip().startswith('#'))
    evidence = Path(tempfile.mkdtemp(prefix='workbench-document-', dir='/tmp/opencode'))
    evidence.chmod(0o700)
    suffix = f'{os.getpid()}-{time.monotonic_ns():x}'
    containers: set[str] = set()
    result = {'status': 'failed', 'imageIds': images, 'validatorSha256': digest,
              'evidenceDir': str(evidence), 'network': 'none', 'rootfsReadOnly': True,
              'hostMounts': [], 'cases': [], 'cleanupErrors': []}
    try:
        for case, image in images.items():
            output = None
            name = f'exm-document-acceptance-{suffix}-{case}'
            containers.add(name)
            checked(create_command(image, name), timeout=30)
            verify_container(json.loads(checked(['docker', 'inspect', name], timeout=15))[0],
                             911, 911, {'/tmp', '/app/.exmachina'})
            checked(['docker', 'start', name], timeout=20)
            if case == 'documents':
                raw = checked(['docker', 'exec', name, 'python3', '-I', '-c',
                    f'import hashlib; print(hashlib.sha256(open({VALIDATOR!r}, "rb").read()).hexdigest())'], timeout=15)
                if raw.decode().strip() != digest:
                    raise AcceptanceError('镜像中的文档验证脚本摘要与当前源码不同，不能沿用旧镜像宣称通过')
                raw = checked(['docker', 'exec', name, 'python3', '-I', '-c',
                    'import json, sys; from importlib import metadata; '
                    'print(json.dumps({name: metadata.version(name) for name in json.loads(sys.argv[1])}))',
                    json.dumps(list(versions))], timeout=15)
                installed = json.loads(raw)
                (evidence / 'dependency-versions.json').write_bytes(raw)
                if installed != versions:
                    raise AcceptanceError('容器依赖版本与固定清单不符')
                output = run(['docker', 'exec', name, 'python3', '-I', VALIDATOR], timeout=120)
                verify_output(output, documents=True)
            else:
                output = run(['docker', 'exec', '-i', name, 'python3', '-I', '-'], input_bytes=source, timeout=30)
                verify_output(output, documents=False)
                raw = checked(['docker', 'exec', name, 'python3', '-I', '-c',
                    'from pathlib import Path; assert not list(Path("/tmp").glob("exm-doc-validation-*"))'], timeout=15)
            (evidence / f'{case}-stdout.log').write_bytes(output.stdout)
            (evidence / f'{case}-stderr.log').write_bytes(output.stderr)
            result['cases'].append({'case': case, 'status': 'passed', 'exitCode': output.returncode})
            checked(['docker', 'rm', '--force', '--volumes', name], timeout=30)
            containers.remove(name)
        result['status'] = 'passed'
    except (AcceptanceError, OSError, ValueError, KeyError, TypeError) as error:
        result['error'] = str(error)
        if 'output' in locals() and output is not None:
            (evidence / 'failed-stdout.log').write_bytes(output.stdout)
            (evidence / 'failed-stderr.log').write_bytes(output.stderr)
    finally:
        for name in containers:
            try:
                checked(['docker', 'rm', '--force', '--volumes', name], timeout=30)
            except AcceptanceError as error:
                result['cleanupErrors'].append(str(error))
        if result['cleanupErrors']:
            result['status'] = 'failed'
        result['cleanupConfirmed'] = not result['cleanupErrors']
        (evidence / 'result.json').write_text(json.dumps(result, ensure_ascii=False, indent=2), encoding='utf-8')
        print(json.dumps(result, ensure_ascii=False, indent=2))
    return 0 if result['status'] == 'passed' else 1


if __name__ == '__main__':
    try:
        raise SystemExit(main())
    except (PreflightError, AcceptanceError) as error:
        raise SystemExit(str(error))
