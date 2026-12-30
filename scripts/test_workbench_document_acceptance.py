#!/usr/bin/env python3
"""文档门禁的只读隔离、版本、缺依赖与清理失败回归。"""

import contextlib
import hashlib
import io
import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import workbench_document_acceptance as acceptance


class DocumentAcceptanceTests(unittest.TestCase):
    def test_container_is_nonroot_readonly_offline_and_has_no_host_mounts(self):
        argv = acceptance.create_command('sha256:test', 'exm-document-acceptance-test')
        for value in ['--network=none', '--read-only', '--cap-drop=ALL', '--user=911:911',
                      '--security-opt=no-new-privileges', '--pull=never']:
            self.assertIn(value, argv)
        self.assertFalse(any(value.startswith(('--volume', '--mount', '--privileged', '-v=', '-p=')) for value in argv))
        self.assertNotIn('4173', ' '.join(argv))

    def test_positive_and_negative_images_cannot_be_silently_interchanged(self):
        for documents, label in [(True, None), (False, 'declared')]:
            info = [{'Id': 'sha256:test', 'Config': {'Labels': {'org.exmachina.data-workbench': label}}}]
            with self.subTest(documents=documents), mock.patch.object(acceptance, 'verify_image'), \
                    mock.patch.object(acceptance, 'checked', return_value=json.dumps(info).encode()):
                with self.assertRaises(acceptance.AcceptanceError):
                    acceptance.inspect_image('test', documents=documents)

    def test_labels_are_checked_on_the_exact_immutable_image_id(self):
        info = [{'Id': 'sha256:chosen', 'Config': {'Labels': {'org.exmachina.data-workbench': 'declared'}}}]
        with mock.patch.object(acceptance, 'verify_image') as verify, \
                mock.patch.object(acceptance, 'checked', return_value=json.dumps(info).encode()):
            self.assertEqual(acceptance.inspect_image('mutable-tag', documents=True), 'sha256:chosen')
            verify.assert_called_once_with('sha256:chosen')

    def test_only_complete_unique_document_receipts_count_as_success(self):
        markers = ['PASS PDF generated and text extracted', 'PASS DOCX generated and text extracted',
                   'PASS XLSX generated and values reread', 'PASS all declared document formats validated']
        for lines in [['not really ' + line for line in markers], markers + [markers[0]], markers[:-1]]:
            output = subprocess.CompletedProcess([], 0, '\n'.join(lines).encode(), b'')
            with self.subTest(lines=lines), self.assertRaises(acceptance.AcceptanceError):
                acceptance.verify_output(output, documents=True)

    def test_killed_process_and_broken_import_are_not_missing_dependency_evidence(self):
        for code, stderr in [(-9, b'BLOCKED: document dependencies unavailable (missing: pypdf)'),
                             (137, b'BLOCKED: document dependencies unavailable (missing: pypdf)'),
                             (1, b'BLOCKED: document dependencies unavailable (import failed: broken wheel)'),
                             (1, b'Traceback\nBLOCKED: document dependencies unavailable (missing: pypdf)')]:
            with self.subTest(code=code, stderr=stderr), self.assertRaises(acceptance.AcceptanceError):
                acceptance.verify_output(subprocess.CompletedProcess([], code, b'', stderr), documents=False)

    def test_low_resources_stop_before_docker(self):
        with mock.patch('sys.argv', ['document-acceptance']), \
                mock.patch.object(acceptance, 'preflight', side_effect=acceptance.PreflightError('磁盘不足')), \
                mock.patch.object(acceptance, 'checked') as checked:
            with self.assertRaises(acceptance.PreflightError):
                acceptance.main()
            checked.assert_not_called()

    def run_fixture(self, *, digest_matches=True, cleanup_fails=False, negative_passes=False, versions_match=True):
        source = (acceptance.ROOT / 'scripts/workbench_document_validation.py').read_bytes()
        digest = hashlib.sha256(source).hexdigest() if digest_matches else 'old-validator'

        def checked(argv, **_kwargs):
            if argv[:2] == ['docker', 'inspect']:
                return json.dumps([{'Config': {'User': '911:911'}, 'Mounts': [], 'HostConfig': {
                    'ReadonlyRootfs': True, 'NetworkMode': 'none', 'Privileged': False,
                    'CapDrop': ['ALL'], 'SecurityOpt': ['no-new-privileges'], 'Memory': 512 * 1024 ** 2,
                    'PidsLimit': 64, 'Tmpfs': {'/tmp': 'rw', '/app/.exmachina': 'rw'}}}]).encode()
            if 'hashlib' in ' '.join(argv):
                return digest.encode()
            if 'metadata.version' in ' '.join(argv):
                versions = dict(line.strip().split('==', 1)
                                for line in (acceptance.ROOT / 'scripts/workbench-data-requirements.txt').read_text().splitlines()
                                if line.strip() and not line.lstrip().startswith('#'))
                if not versions_match:
                    versions['pypdf'] = 'old-version'
                return json.dumps(versions).encode()
            if cleanup_fails and argv[:3] == ['docker', 'rm', '--force']:
                raise acceptance.AcceptanceError('模拟容器清理失败')
            return b''

        def run(argv, **_kwargs):
            if argv[-1] == acceptance.VALIDATOR:
                lines = [f'dependency {line}' for line in (acceptance.ROOT / 'scripts/workbench-data-requirements.txt').read_text().splitlines()
                         if line.strip() and not line.lstrip().startswith('#')]
                lines += ['PASS PDF generated and text extracted', 'PASS DOCX generated and text extracted',
                          'PASS XLSX generated and values reread', 'PASS all declared document formats validated']
                return subprocess.CompletedProcess(argv, 0, '\n'.join(lines).encode(), b'')
            return subprocess.CompletedProcess(argv, 0 if negative_passes else 1, b'',
                                               b'BLOCKED: document dependencies unavailable (missing: pypdf)\n')

        with tempfile.TemporaryDirectory(prefix='document-unit-', dir='/tmp/opencode') as directory, \
                mock.patch('sys.argv', ['document-acceptance']), mock.patch.object(acceptance, 'preflight'), \
                mock.patch.object(acceptance, 'inspect_image', side_effect=['sha256:data', 'sha256:base']), \
                mock.patch.object(acceptance.tempfile, 'mkdtemp', return_value=directory), \
                mock.patch.object(acceptance, 'checked', side_effect=checked), \
                mock.patch.object(acceptance, 'run', side_effect=run), contextlib.redirect_stdout(io.StringIO()):
            code = acceptance.main()
            return code, json.loads((Path(directory) / 'result.json').read_text())

    def test_both_actual_formats_and_expected_dependency_rejection_are_required(self):
        code, result = self.run_fixture()
        self.assertEqual(code, 0)
        self.assertEqual(result['status'], 'passed')
        self.assertEqual([case['exitCode'] for case in result['cases']], [0, 1])

    def test_old_validator_cannot_be_reported_as_current(self):
        code, result = self.run_fixture(digest_matches=False)
        self.assertEqual(code, 1)
        self.assertEqual(result['cases'], [])
        self.assertIn('摘要', result['error'])

    def test_unexpected_negative_success_is_failure(self):
        code, result = self.run_fixture(negative_passes=True)
        self.assertEqual(code, 1)
        self.assertIn('没有明确拒绝', result['error'])

    def test_all_pinned_including_transitive_dependency_versions_are_checked(self):
        code, result = self.run_fixture(versions_match=False)
        self.assertEqual(code, 1)
        self.assertIn('版本与固定清单不符', result['error'])

    def test_cleanup_failure_cannot_be_reported_as_passed(self):
        code, result = self.run_fixture(cleanup_fails=True)
        self.assertEqual(code, 1)
        self.assertFalse(result['cleanupConfirmed'])


if __name__ == '__main__':
    unittest.main()
