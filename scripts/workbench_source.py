#!/usr/bin/env python3
"""只读核验项目的共享库 Git 锁定关系，或为显式本地源码生成独立摘要；不联网或构建。"""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import re
import tomllib
from urllib.parse import urlsplit


MAX_FILES = 1024
MAX_BYTES = 32 * 1024 * 1024


def inspect_dependency(project: Path) -> dict:
    root = project.expanduser().resolve(strict=True)
    paths = [root / 'Cargo.toml', root / 'Cargo.lock']
    for path in paths:
        if path.is_symlink() or not path.is_file() or path.stat().st_size > MAX_BYTES:
            raise ValueError('项目必须包含有界且非链接的 Cargo.toml / Cargo.lock')
    manifest, lock = [tomllib.loads(path.read_text(encoding='utf-8')) for path in paths]
    workspace = manifest.get('workspace', {})
    dependencies = workspace.get('dependencies', {}) if isinstance(workspace, dict) else None
    dependency = dependencies.get('exm-agent-core') if isinstance(dependencies, dict) else None
    if not isinstance(dependency, dict) or 'path' in dependency or 'branch' in dependency or 'tag' in dependency:
        raise ValueError('公共 exm-agent-core 依赖必须固定 Git 提交，不能依赖本机路径或浮动分支/tag')
    remote, revision = dependency.get('git'), dependency.get('rev')
    if not isinstance(remote, str) or not isinstance(revision, str) or not re.fullmatch('[0-9a-f]{40}', revision):
        raise ValueError('共享库必须声明 HTTPS Git 地址及完整40位小写提交 SHA')
    url = urlsplit(remote)
    if (url.scheme != 'https' or not url.hostname or url.username is not None or url.password is not None
            or url.query or url.fragment or not url.path.endswith('.git')
            or any(ch.isspace() or ord(ch) < 32 or 127 <= ord(ch) <= 159 for ch in remote)):
        raise ValueError('共享库 Git 地址必须为无内嵌凭据、查询或fragment的 HTTPS 仓库地址')
    patches = manifest.get('patch', {})
    if not isinstance(patches, dict):
        raise ValueError('共享库 patch 声明格式无效')
    for packages in patches.values():
        if isinstance(packages, dict) and 'exm-agent-core' in packages:
            raise ValueError('公共清单不能覆盖共享库；本地联调请使用不提交的 Cargo 配置')
    packages = lock.get('package', [])
    if not isinstance(packages, list) or any(not isinstance(row, dict) for row in packages):
        raise ValueError('Cargo.lock 的 package 列表格式无效')
    rows = [row for row in packages if row.get('name') == 'exm-agent-core']
    expected = f'git+{remote}?rev={revision}#{revision}'
    if (len(rows) != 1 or rows[0].get('source') != expected
            or not isinstance(rows[0].get('version'), str) or not rows[0]['version']):
        raise ValueError('Cargo.lock 必须恰好包含一个与清单 Git 地址和提交完全一致的共享库锁项')
    return {'crate': 'exm-agent-core', 'version': rows[0]['version'], 'sourceKind': 'git', 'git': remote,
            'revision': revision, 'lockSource': expected, 'downloaded': False, 'compiled': False}


def inspect_source(source: Path) -> dict:
    root = source.expanduser().resolve(strict=True)
    manifest = root / 'Cargo.toml'
    src = root / 'src'
    if manifest.is_symlink() or src.is_symlink() or not manifest.is_file() or not src.is_dir():
        raise ValueError('共享源码必须包含真实的 Cargo.toml 文件和 src 目录，不能用符号链接替代')
    paths = [manifest]
    # 先限制遍历条目再排序，不能先把无界目录树装入内存。
    for index, path in enumerate(src.rglob('*'), start=1):
        if index > MAX_FILES:
            raise ValueError('共享源码目录条目超过上限')
        paths.append(path)
    paths[1:] = sorted(paths[1:])
    files: list[Path] = []
    total = 0
    for path in paths:
        if path.is_symlink():
            raise ValueError('共享源码包含符号链接，不能隐式复制链接目标')
        if path.is_dir():
            continue
        if not path.is_file():
            raise ValueError('共享源码包含非常规文件，拒绝作为构建上下文')
        total += path.stat().st_size
        files.append(path)
        if len(files) > MAX_FILES or total > MAX_BYTES:
            raise ValueError('共享源码超过文件数或大小上限，不复制 target/缓存或未知输入')
    if not any(path.suffix == '.rs' for path in files[1:]):
        raise ValueError('共享源码 src 目录缺少 Rust 源文件')
    package = tomllib.loads(manifest.read_text(encoding='utf-8')).get('package', {})
    if package.get('name') != 'exm-agent-core' or not isinstance(package.get('version'), str):
        raise ValueError('共享源码不是声明了版本的 exm-agent-core crate')
    digest = hashlib.sha256()
    read_bytes = 0
    for path in files:
        before = path.stat()
        raw = path.read_bytes()
        after = path.stat()
        if (before.st_ino, before.st_size, before.st_mtime_ns) != (after.st_ino, after.st_size, after.st_mtime_ns):
            raise ValueError('共享源码在读取期间发生变化，请固定输入后重试')
        read_bytes += len(raw)
        if read_bytes > MAX_BYTES:
            raise ValueError('共享源码读取大小超过上限')
        name = path.relative_to(root).as_posix().encode()
        digest.update(len(name).to_bytes(8, 'big') + name + len(raw).to_bytes(8, 'big') + raw)
    return {'source': str(root), 'crate': package['name'], 'version': package['version'],
            'files': len(files), 'bytes': read_bytes, 'sha256': digest.hexdigest()}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--project', type=Path, help='核验项目 Cargo.toml / Cargo.lock 的固定 Git 依赖；不下载源码')
    mode.add_argument('--source', type=Path, help='可选本地联调源码摘要；不改变正式构建的 Git 依赖，不证明远端版本')
    args = parser.parse_args()
    try:
        result = inspect_dependency(args.project) if args.project is not None else inspect_source(args.source)
        print(json.dumps(result, ensure_ascii=False, indent=2))
    except (OSError, ValueError) as error:
        raise SystemExit(f'工作台构建未执行：共享源码核验失败：{error}') from error


if __name__ == '__main__':
    main()
