#!/usr/bin/env python3
"""共享库 Git 锁定和可选本地源码诊断的离线开发回归；按用户安排统一后置执行。"""

import json
import fnmatch
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import workbench_source as source


class SharedSourceAcceptanceTests(unittest.TestCase):
    REMOTE = 'https://github.com/ExMachina-Project/ExM-Core.git'
    REVISION = '0123456789abcdef0123456789abcdef01234567'

    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix='source-unit-', dir='/tmp/opencode')
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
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
        (self.root / 'src/external.rs').symlink_to(self.root / 'Cargo.toml')
        with self.assertRaisesRegex(ValueError, '符号链接'):
            source.inspect_source(self.root)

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

    def pinned_project(self):
        dependency = f'git = "{self.REMOTE}", rev = "{self.REVISION}"'
        manifest = f'[workspace.dependencies]\nexm-agent-core = {{ {dependency} }}\n'
        lock = ('version = 3\n\n[[package]]\nname = "exm-agent-core"\nversion = "0.1.0"\n'
                f'source = "git+{self.REMOTE}?rev={self.REVISION}#{self.REVISION}"\n')
        (self.root / 'Cargo.toml').write_text(manifest)
        (self.root / 'Cargo.lock').write_text(lock)
        return manifest, lock

    def test_git_pin_inspection_is_readonly_without_local_source_or_network_claim(self):
        self.pinned_project()
        (self.root / 'src/lib.rs').unlink()
        before = {path.name: path.read_bytes() for path in self.root.iterdir() if path.is_file()}
        with mock.patch.object(source, 'inspect_source', side_effect=AssertionError('不读取本地共享源码')):
            result = source.inspect_dependency(self.root)
        self.assertEqual(result['revision'], self.REVISION)
        self.assertEqual(result['git'], self.REMOTE)
        self.assertEqual(result['sourceKind'], 'git')
        self.assertIs(result['downloaded'], False)
        self.assertIs(result['compiled'], False)
        self.assertEqual(before, {path.name: path.read_bytes() for path in self.root.iterdir() if path.is_file()})

    def test_path_floating_abbreviated_and_embedded_credentials_are_rejected(self):
        self.pinned_project()
        for dependency in [
            {'path': '../not-required'},
            {'git': self.REMOTE},
            {'git': self.REMOTE, 'rev': self.REVISION[:7]},
            {'git': self.REMOTE, 'rev': self.REVISION.upper()},
            {'git': self.REMOTE, 'rev': self.REVISION, 'branch': 'main'},
            {'git': self.REMOTE, 'rev': self.REVISION, 'tag': 'v0.1.0'},
            {'git': 'https://user:fixture-value@github.com/org/core.git', 'rev': self.REVISION},
            {'git': 'git@github.com:org/core.git', 'rev': self.REVISION},
            {'git': self.REMOTE + '?token=fixture-value', 'rev': self.REVISION},
            {'git': self.REMOTE + '#main', 'rev': self.REVISION},
            {'git': self.REMOTE.replace('/ExM-Core.git', '/ExM\u0000-Core.git'), 'rev': self.REVISION},
        ]:
            fields = ', '.join(f'{key} = {json.dumps(value)}' for key, value in dependency.items())
            (self.root / 'Cargo.toml').write_text(f'[workspace.dependencies]\nexm-agent-core = {{ {fields} }}\n')
            with self.subTest(dependency=dependency), self.assertRaises(ValueError):
                source.inspect_dependency(self.root)

    def test_lock_must_match_the_complete_source_and_revision_exactly_once(self):
        _, lock = self.pinned_project()
        for invalid in [
            lock.replace('source = ', '# omitted source = '),
            lock.replace(f'#{self.REVISION}', '#' + 'f' * 40),
            lock.replace(self.REMOTE, 'https://github.com/other/core.git'),
            lock + lock.split('\n\n', 1)[1],
        ]:
            (self.root / 'Cargo.lock').write_text(invalid)
            with self.subTest(lock=invalid), self.assertRaises(ValueError):
                source.inspect_dependency(self.root)
        (self.root / 'Cargo.lock').unlink()
        with self.assertRaises(ValueError):
            source.inspect_dependency(self.root)

    def test_committed_patch_cannot_silently_override_the_public_pin(self):
        manifest, _ = self.pinned_project()
        patch = f'\n[patch."{self.REMOTE}"]\nexm-agent-core = {{ path = "../local" }}\n'
        (self.root / 'Cargo.toml').write_text(manifest + patch)
        with self.assertRaisesRegex(ValueError, '本地联调'):
            source.inspect_dependency(self.root)

    def test_workbench_gate_requires_shared_source_and_all_container_suites(self):
        root = Path(__file__).resolve().parents[1]
        workflow = (root / '.github/workflows/ci.yml').read_text()
        workbench = workflow.split('  workbench:\n', 1)[1].split('\n  windows-check:', 1)[0]
        self.assertIn('scripts/workbench_source.py --project .', workbench)
        self.assertNotIn('../ExM-Core', workflow)
        self.assertNotIn('--build-context exm-agent-core=', workbench)
        dockerfile = (root / 'Dockerfile').read_text()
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

    def test_public_project_pin_and_release_builds_do_not_need_a_sibling_checkout(self):
        root = Path(__file__).resolve().parents[1]
        result = source.inspect_dependency(root)
        self.assertEqual(result['git'], self.REMOTE)
        release = (root / '.github/workflows/release.yml').read_text()
        self.assertIn('cargo build --locked --release -p exm-gateway -p exm-cli', release)
        self.assertIn('cargo build --locked --release -p exm-gateway', release)
        self.assertNotIn('../ExM-Core', release)

    def test_unified_gate_includes_all_written_client_contracts_and_readonly_oracle(self):
        root = Path(__file__).resolve().parents[1]
        workflow = (root / '.github/workflows/ci.yml').read_text()
        package = json.loads((root / 'package.json').read_text())
        for name in ['peer-contract', 'context-pruning-contract', 'instruction-memory-contract',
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
        dockerfile = (root / 'Dockerfile').read_text()
        self.assertIn('RUSTUP_TOOLCHAIN=1.92.0 rustup which rustc', dockerfile)
        self.assertIn('COPY --from=rust-toolchain-export /opt/exm-rust /opt/exm-rust', dockerfile)
        self.assertIn('ENV PATH=/opt/exm-rust/bin:${PATH}', dockerfile)
        self.assertNotIn('COPY --from=rust-builder /usr/local/cargo/bin', dockerfile)
        self.assertNotIn('ENV RUSTUP_HOME=/usr/local/rustup', dockerfile)


if __name__ == '__main__':
    unittest.main()
