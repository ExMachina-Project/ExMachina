#!/usr/bin/env python3
"""工作区本地模型引擎和只读源码检查的离线回归。"""

import json
import fnmatch
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import workbench_source as source


class SharedSourceAcceptanceTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix='source-unit-')
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name).resolve()
        (self.root / 'src').mkdir()
        (self.root / 'src/lib.rs').write_text('pub const VERSION: u8 = 1;\n')
        (self.root / 'Cargo.toml').write_text('[package]\nname = "exm-agent-core"\nversion = "0.1.0"\n')

    def test_digest_is_repeatable_readonly_and_ignores_build_cache(self):
        first = source.inspect_source(self.root)
        (self.root / 'target').mkdir()
        (self.root / 'target/unknown-cache').write_text('not source')
        before = {path.relative_to(self.root): path.read_bytes() for path in self.root.rglob('*') if path.is_file()}
        self.assertEqual(first, source.inspect_source(self.root))
        self.assertEqual(first['files'], 2)
        self.assertEqual(before, {path.relative_to(self.root): path.read_bytes() for path in self.root.rglob('*') if path.is_file()})

    def test_digest_changes_with_actual_source_not_just_version(self):
        first = source.inspect_source(self.root)
        (self.root / 'src/lib.rs').write_text('pub const VERSION: u8 = 2;\n')
        self.assertNotEqual(first['sha256'], source.inspect_source(self.root)['sha256'])

    def test_missing_source_is_not_downloaded_or_replaced(self):
        with self.assertRaises(OSError):
            source.inspect_source(self.root / 'missing')

    def test_symlink_to_external_source_is_rejected(self):
        link = self.root / 'src/external.rs'
        link.symlink_to(self.root / 'Cargo.toml')
        try:
            with self.assertRaisesRegex(ValueError, '符号链接'):
                source.inspect_source(self.root)
        finally:
            link.unlink()

    def test_directory_link_is_rejected_before_reading_its_contents(self):
        link = self.root / 'src/redirect'
        link.symlink_to(self.root, target_is_directory=True)
        try:
            with mock.patch.object(source.os, 'scandir', wraps=source.os.scandir) as scan:
                with self.assertRaisesRegex(ValueError, '符号链接'):
                    source.inspect_source(self.root)
                scan.assert_called_once_with(self.root / 'src')
        finally:
            link.unlink()

    def test_wrong_crate_and_empty_source_are_rejected(self):
        (self.root / 'Cargo.toml').write_text('[package]\nname = "other"\nversion = "0.1.0"\n')
        with self.assertRaisesRegex(ValueError, 'exm-agent-core'):
            source.inspect_source(self.root)
        (self.root / 'src/lib.rs').unlink()
        with self.assertRaisesRegex(ValueError, '缺少 Rust'):
            source.inspect_source(self.root)

    def test_source_size_and_file_count_are_bounded(self):
        with mock.patch.object(source, 'MAX_BYTES', 1), self.assertRaisesRegex(ValueError, '上限'):
            source.inspect_source(self.root)
        with mock.patch.object(source, 'MAX_FILES', 1), self.assertRaisesRegex(ValueError, '上限'):
            source.inspect_source(self.root)

    def local_project(self):
        project = self.root / 'project'
        engine = project / 'crates/exm-agent-core'
        (engine / 'src').mkdir(parents=True)
        for name in ['Cargo.toml', 'src/lib.rs']:
            (engine / name).write_bytes((self.root / name).read_bytes())
        host = project / 'crates/exm-core'
        host.mkdir()
        (host / 'Cargo.toml').write_text('[dependencies]\nexm-agent-core.workspace = true\n')
        manifest = ('[workspace]\nmembers = ["crates/exm-agent-core", "crates/exm-core"]\n'
                    '[workspace.dependencies]\nexm-agent-core = { path = "crates/exm-agent-core" }\n')
        lock = 'version = 3\n\n[[package]]\nname = "exm-agent-core"\nversion = "0.1.0"\n'
        (project / 'Cargo.toml').write_text(manifest)
        (project / 'Cargo.lock').write_text(lock)
        return project, manifest, lock

    def test_project_uses_only_bundled_engine_and_reads_source_without_writing(self):
        root, _, _ = self.local_project()
        before = {p: p.read_bytes() for p in root.rglob('*') if p.is_file()}
        result = source.inspect_dependency(root)
        self.assertEqual(result['sourceKind'], 'workspace')
        self.assertEqual(result['source'], 'crates/exm-agent-core')
        self.assertEqual(result['sha256'], source.inspect_source(self.root)['sha256'])
        self.assertIs(result['downloaded'], False)
        self.assertIs(result['compiled'], False)
        self.assertEqual(before, {p: p.read_bytes() for p in root.rglob('*') if p.is_file()})
        (root / 'crates/exm-agent-core/src/lib.rs').unlink()
        with self.assertRaisesRegex(ValueError, 'lib.rs'):
            source.inspect_dependency(root)

    def test_workspace_needs_a_real_member_list_with_both_local_crates(self):
        root, manifest, _ = self.local_project()
        members = '["crates/exm-agent-core", "crates/exm-core"]'
        for value in ['"crates/exm-agent-core"', '42', '["crates/exm-agent-core"]',
                      '["crates/exm-agent-core", "crates/exm-core", 2]',
                      '["crates/exm-agent-core", "crates/exm-core", "crates/exm-agent-core"]']:
            (root / 'Cargo.toml').write_text(manifest.replace(members, value))
            with self.subTest(members=value), self.assertRaisesRegex(ValueError, '工作区成员'):
                source.inspect_dependency(root)

    def test_workspace_rejects_external_remote_missing_and_overridden_dependencies(self):
        root, manifest, _ = self.local_project()
        path = 'path = "crates/exm-agent-core"'
        for invalid in [
            manifest.replace(path, 'path = "../ExM-Core"'),
            manifest.replace(path, 'path = "/opt/engine"'),
            manifest.replace(path, 'git = "https://example.test/core.git"'),
            manifest.replace(path, 'version = "0.1"'),
            manifest.replace(path, path + ', git = "https://example.test/core.git"'),
            manifest.replace('"crates/exm-agent-core", ', ''),
            manifest + '[patch.crates-io]\nexm-agent-core = { path = "../core" }\n',
        ]:
            (root / 'Cargo.toml').write_text(invalid)
            with self.subTest(manifest=invalid), self.assertRaises(ValueError):
                source.inspect_dependency(root)
        (root / 'Cargo.toml').write_text(manifest)
        (root / 'crates/exm-core/Cargo.toml').write_text('[dependencies]\nexm-agent-core = "0.1"\n')
        with self.assertRaisesRegex(ValueError, 'exm-core'):
            source.inspect_dependency(root)

    def test_lock_requires_exactly_one_local_package_with_same_version(self):
        root, _, lock = self.local_project()
        for invalid in [
            lock + 'source = "git+https://example.test/engine.git"\n',
            lock + 'checksum = "external"\n',
            lock.replace('0.1.0', '0.2.0'),
            lock + lock.split('\n\n', 1)[1],
            'version = 3\n',
        ]:
            (root / 'Cargo.lock').write_text(invalid)
            with self.subTest(lock=invalid), self.assertRaises(ValueError):
                source.inspect_dependency(root)
        (root / 'Cargo.lock').unlink()
        with self.assertRaises(ValueError):
            source.inspect_dependency(root)

    def test_engine_directory_cannot_redirect_to_a_sibling(self):
        root, _, _ = self.local_project()
        engine = root / 'crates/exm-agent-core'
        sibling = self.root / 'external-engine'
        engine.rename(sibling)
        engine.symlink_to(sibling, target_is_directory=True)
        try:
            with self.assertRaisesRegex(ValueError, '链接'):
                source.inspect_dependency(root)
        finally:
            engine.unlink()

    def test_workbench_gate_requires_shared_source_and_all_container_suites(self):
        root = Path(__file__).resolve().parents[1]
        workflow = (root / '.github/workflows/ci.yml').read_text(encoding='utf-8')
        workbench = workflow.split('  workbench:\n', 1)[1].split('\n  windows-check:', 1)[0]
        self.assertIn('scripts/workbench_source.py --project .', workbench)
        self.assertNotIn('../ExM-Core', workflow)
        self.assertNotIn('--build-context exm-agent-core=', workbench)
        dockerfile = (root / 'Dockerfile').read_text(encoding='utf-8')
        self.assertIn('COPY crates ./crates', dockerfile)
        self.assertNotIn('COPY --from=exm-agent-core', dockerfile)
        self.assertNotIn('FROM scratch AS exm-agent-core', dockerfile)
        self.assertIn('cargo build --locked', dockerfile)
        self.assertIn('COPY .cargo/config.toml .cargo/config.toml', dockerfile)
        self.assertNotIn('COPY .cargo/ ', dockerfile)
        self.assertNotIn('COPY .cargo ', dockerfile)
        self.assertIn('workbench_browser_acceptance.py', workbench)
        self.assertIn('workbench_code_acceptance.py --image exmachina-workbench:acceptance --language node', workbench)
        self.assertIn('workbench_code_acceptance.py --image exmachina-rust-workbench:acceptance --language rust', workbench)
        self.assertIn('workbench_service_acceptance.py', workbench)
        self.assertIn('workbench_document_acceptance.py', workbench)
        self.assertNotIn('continue-on-error', workbench)
        self.assertNotIn('docker push', workbench)
        for name in ['workbench-browser-acceptance', 'workbench-code', 'workbench-service', 'workbench-document']:
            self.assertIn('/tmp/opencode/' + name + '-*/', workbench)

    def test_public_project_and_release_builds_do_not_need_a_sibling_checkout(self):
        root = Path(__file__).resolve().parents[1]
        result = source.inspect_dependency(root)
        self.assertEqual(result['sourceKind'], 'workspace')
        self.assertNotIn('source = "git+', (root / 'Cargo.lock').read_text(encoding='utf-8'))
        release = (root / '.github/workflows/release.yml').read_text(encoding='utf-8')
        self.assertIn('cargo build --locked --release -p exm-gateway -p exm-cli', release)
        self.assertIn('cargo build --locked --release -p exm-gateway', release)
        self.assertNotIn('../ExM-Core', release)

    def test_unified_gate_includes_all_written_client_contracts_and_readonly_oracle(self):
        root = Path(__file__).resolve().parents[1]
        workflow = (root / '.github/workflows/ci.yml').read_text(encoding='utf-8')
        package = json.loads((root / 'package.json').read_text(encoding='utf-8'))
        for name in ['nexus-cli', 'peer-contract', 'context-pruning-contract', 'instruction-memory-contract',
                     'device-contract', 'device-examples', 'media-contract', 'super-agent', 'session-history', 'desktop-navigation']:
            self.assertIn(f'test:{name}', package['scripts'])
            self.assertIn(f'npm run test:{name}', workflow)
        pattern = 'test_connection_reference_*.py'
        self.assertIn(f"python -B -m unittest discover -s scripts -p '{pattern}'", workflow)
        self.assertIn(f"-p '{pattern}'", package['scripts']['test:connection-fixtures'])
        matched = {path.name for path in (root / 'scripts').glob('test_connection_reference_*.py')}
        expected = {'test_connection_reference_documents.py', 'test_connection_reference_events.py',
                    'test_connection_reference_ai.py', 'test_connection_reference_examples.py'}
        self.assertTrue(expected.issubset(matched))
        self.assertTrue(all(fnmatch.fnmatch(name, pattern) for name in expected), '文档/事件/AI及指南示例均须被真实discover入口覆盖')
        self.assertEqual(package['scripts']['test'], 'npm run test:rust && npm run test:rust-doc')
        self.assertEqual(package['scripts']['test:rust'], 'cargo nextest run --workspace --locked --test-threads=1 --retries=0 --no-fail-fast --no-tests=fail')
        self.assertEqual(package['scripts']['test:rust-doc'], 'cargo test --workspace --doc --locked')
        for name in ['build', 'test:rust', 'test:rust-doc', 'check', 'gateway', 'serve', 'exm', 'e2e']:
            self.assertIn('--locked', package['scripts'][name], f'{name}: 公共入口不能静默改锁项')

    def test_rust_extension_exports_real_toolchain_instead_of_gateway_home_proxies(self):
        root = Path(__file__).resolve().parents[1]
        dockerfile = (root / 'Dockerfile').read_text(encoding='utf-8')
        self.assertIn('RUSTUP_TOOLCHAIN=1.92.0 rustup which rustc', dockerfile)
        self.assertIn('COPY --from=rust-toolchain-export /opt/exm-rust /opt/exm-rust', dockerfile)
        self.assertIn('ENV PATH=/opt/exm-rust/bin:${PATH}', dockerfile)
        self.assertNotIn('COPY --from=rust-builder /usr/local/cargo/bin', dockerfile)
        self.assertNotIn('ENV RUSTUP_HOME=/usr/local/rustup', dockerfile)


    def test_debian_sources_default_to_official_and_mirror_is_an_explicit_build_argument(self):
        root = Path(__file__).resolve().parents[1]
        dockerfile = (root / 'Dockerfile').read_text(encoding='utf-8')
        for stage in ['rust-builder', 'runtime']:
            block = dockerfile.split(' AS ' + stage, 1)[1].split('FROM ', 1)[0]
            self.assertIn('ARG DEBIAN_MIRROR=deb.debian.org', block)
            self.assertIn('s|deb.debian.org|' + chr(36) + '{DEBIAN_MIRROR}|g', block)
            self.assertNotIn('mirrors.ustc.edu.cn', block)
            self.assertNotIn('--allow-unauthenticated', block)
            self.assertIn('apt-get update && apt-get install', block)
        guide = (root / 'docs/安装指南.md').read_text(encoding='utf-8')
        self.assertIn('--build-arg DEBIAN_MIRROR=mirrors.ustc.edu.cn', guide)


if __name__ == '__main__':
    unittest.main()
