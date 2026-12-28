#!/usr/bin/env python3
"""只读核验工作区内的模型引擎与锁文件，或为指定的本地源码计算摘要。"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import stat
import tomllib


MAX_FILES = 1024
MAX_BYTES = 32 * 1024 * 1024


ENGINE = 'exm-agent-core'
ENGINE_PATH = 'crates/exm-agent-core'


def is_link(path: Path) -> bool:
    # Junctions can point outside the checkout on Windows, including in Python 3.11.
    info = path.lstat()
    return stat.S_ISLNK(info.st_mode) or (
        hasattr(info, 'st_file_attributes') and bool(info.st_file_attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT)
    )


def read_manifest(path: Path) -> dict:
    if not path.is_file() or is_link(path) or path.stat().st_size > MAX_BYTES:
        raise ValueError(f'需要有界且非链接的清单或锁文件：{path.name}')
    return tomllib.loads(path.read_text(encoding='utf-8'))


def inspect_dependency(project: Path) -> dict:
    root = project.expanduser().resolve(strict=True)
    manifest = read_manifest(root / 'Cargo.toml')
    lock = read_manifest(root / 'Cargo.lock')
    workspace = manifest.get('workspace')
    members = workspace.get('members') if isinstance(workspace, dict) else None
    if (not isinstance(members, list) or not all(isinstance(member, str) for member in members)
            or members.count(ENGINE_PATH) != 1 or 'crates/exm-core' not in members):
        raise ValueError(f'{ENGINE_PATH} 与 crates/exm-core 必须是本仓工作区成员')
    deps = workspace.get('dependencies')
    if not isinstance(deps, dict) or deps.get(ENGINE) != {'path': ENGINE_PATH}:
        raise ValueError(f'{ENGINE} 只能使用本仓路径 {ENGINE_PATH}')
    patches = manifest.get('patch', {})
    if not isinstance(patches, dict) or any(ENGINE in group for group in patches.values() if isinstance(group, dict)):
        raise ValueError('工作区清单不能覆盖本地模型引擎')

    engine = root / ENGINE_PATH
    core = root / 'crates/exm-core'
    for path in (root / 'crates', engine, core):
        if not path.is_dir() or is_link(path):
            raise ValueError('核心源码目录缺失或使用了链接')
    host = read_manifest(core / 'Cargo.toml').get('dependencies', {})
    if not isinstance(host, dict) or host.get(ENGINE) != {'workspace': True}:
        raise ValueError('exm-core 必须使用工作区声明的模型引擎')
    if not (engine / 'src/lib.rs').is_file():
        raise ValueError('本地模型引擎缺少 src/lib.rs')
    source = inspect_source(engine)
    packages = lock.get('package')
    if not isinstance(packages, list) or any(not isinstance(row, dict) for row in packages):
        raise ValueError('Cargo.lock 的 package 列表格式无效')
    rows = [row for row in packages if row.get('name') == ENGINE]
    if (len(rows) != 1 or rows[0].get('version') != source['version']
            or 'source' in rows[0] or 'checksum' in rows[0]):
        raise ValueError('Cargo.lock 必须恰好包含一个与本仓引擎版本一致的本地锁项')
    return {**source, 'source': ENGINE_PATH, 'sourceKind': 'workspace', 'downloaded': False, 'compiled': False}


def inspect_source(source: Path) -> dict:
    directory = source.expanduser()
    if is_link(directory):
        raise ValueError('源码目录不能是符号链接')
    root = directory.resolve(strict=True)
    manifest = root / 'Cargo.toml'
    src = root / 'src'
    if not manifest.is_file() or not src.is_dir() or is_link(manifest) or is_link(src):
        raise ValueError('共享源码必须包含真实的 Cargo.toml 文件和 src 目录，不能用符号链接替代')
    # 在进入下级目录前拦截目录链接和 Windows junction，按条目限制遍历与排序。
    paths = [manifest]
    pending = [src]
    while pending:
        with os.scandir(pending.pop()) as entries:
            for entry in entries:
                if len(paths) > MAX_FILES:
                    raise ValueError('共享源码目录条目超过上限')
                path = Path(entry.path)
                if is_link(path):
                    raise ValueError('共享源码包含符号链接，不能隐式访问链接目标')
                paths.append(path)
                if entry.is_dir(follow_symlinks=False):
                    pending.append(path)
    paths[1:] = sorted(paths[1:], key=lambda path: path.relative_to(root).as_posix())
    files: list[Path] = []
    total = 0
    for path in paths:
        if is_link(path):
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
    package = read_manifest(manifest).get('package', {})
    if (not isinstance(package, dict) or package.get('name') != ENGINE
            or not isinstance(package.get('version'), str) or not package['version']):
        raise ValueError('源码必须声明 exm-agent-core 包名与独立版本')
    digest = hashlib.sha256()
    read_bytes = 0
    for path in files:
        before = path.lstat()
        if not stat.S_ISREG(before.st_mode) or is_link(path):
            raise ValueError('共享源码在读取前被替换')
        with path.open('rb') as handle:
            raw = handle.read(MAX_BYTES - read_bytes + 1)
        after = path.lstat()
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
    mode.add_argument('--project', type=Path, help='核验工作区路径、核心源码和 Cargo.lock')
    mode.add_argument('--source', type=Path, help='单独计算本地引擎源码摘要，不改变构建输入')
    args = parser.parse_args()
    try:
        result = inspect_dependency(args.project) if args.project is not None else inspect_source(args.source)
        print(json.dumps(result, ensure_ascii=False, indent=2))
    except (OSError, ValueError) as error:
        raise SystemExit(f'工作台构建未执行：共享源码核验失败：{error}') from error


if __name__ == '__main__':
    main()
