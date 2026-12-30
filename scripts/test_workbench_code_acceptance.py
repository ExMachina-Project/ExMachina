#!/usr/bin/env python3
"""代码修复验收入口的确定性结构与隔离边界检查。"""

import contextlib
import copy
import hashlib
import io
import json
import subprocess
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import workbench_code_acceptance as acceptance
import workbench_code_fixture as fixture


class CodeAcceptanceTests(unittest.TestCase):
    def summary(self):
        return {'status': 'passed', 'language': 'node', 'providerKind': 'scripted-offline',
                'realModelAcceptance': False, 'baselineExitCode': 1, 'buildExitCode': 0,
                'verifiedExitCode': 0, 'headUnchanged': True, 'indexUnchanged': True,
                'sessionId': '本次隔离会话', 'taskNonce': 'a' * 32, 'toolCalls': 7,
                'changedPaths': ['src/add.cjs'], 'artifactBytes': 32, 'artifactSha256': 'b' * 64,
                'patchSha256': hashlib.sha256(b'fixture-patch').hexdigest()}

    def records(self):
        nonce = self.summary()['taskNonce']
        names = [name for name, _ in fixture.actions('node')] + ['final']
        return [{'tool': name, 'step': step, 'nonce': nonce,
                 'toolResultIds': [f'code-node-{nonce}-{index}' for index in range(step)]}
                for step, name in enumerate(names)]

    def boundary(self):
        return {'Config': {'User': '911:911'}, 'Mounts': [], 'HostConfig': {
            'ReadonlyRootfs': True, 'NetworkMode': 'none', 'Privileged': False, 'CapDrop': ['ALL'],
            'SecurityOpt': ['no-new-privileges'], 'Tmpfs': dict.fromkeys(acceptance.GATEWAY_TMPFS, 'rw'),
            'Memory': 2 * 1024 ** 3, 'PidsLimit': 128}}

    def test_fixture_config_does_not_use_production_or_broaden_tools(self):
        with tarfile.open(fileobj=io.BytesIO(acceptance.fixture_archive(911)), mode='r:gz') as archive:
            self.assertTrue(all(not member.name.startswith('/') and '..' not in member.name.split('/')
                                for member in archive.getmembers()))
            config = json.load(archive.extractfile('workspace/.exmachina/config.json'))
            agent = json.load(archive.extractfile('app/entities/agents/machina/agent.json'))
        self.assertEqual(config['llmProfiles'][0]['baseUrl'], 'http://127.0.0.1:18080/v1')
        self.assertEqual(config['security']['execUser'], '911')
        self.assertFalse(config['sandbox']['allowNetwork'])
        self.assertEqual(agent['tools'], ['read', 'patch', 'terminal'])

    def test_node_and_rust_have_failing_test_then_patch_build_and_test(self):
        for language in ('node', 'rust'):
            with self.subTest(language=language):
                actions = fixture.actions(language)
                build, test = fixture.commands(language)
                self.assertEqual(actions[0], ('terminal', {'command': ' '.join(test), 'timeoutSecs': 60}))
                self.assertEqual(actions[1], ('read', {'path': fixture.source_path(language)}))
                self.assertEqual(actions[2][0], 'patch')
                self.assertIn('-' + fixture.project_files(language)[fixture.source_path(language)], actions[2][1]['patch'])
                self.assertIn('a + b', actions[2][1]['patch'])
                self.assertEqual(actions[3][1]['command'], ' '.join(build))
                self.assertEqual(actions[4][1]['command'], ' '.join(test))
                self.assertEqual(actions[5][1]['command'], 'git diff --check')
                self.assertNotIn('git add', json.dumps(actions))
                self.assertNotIn('git commit', json.dumps(actions))

    def test_container_has_no_host_mounts_or_external_network(self):
        argv = acceptance.create_command('image:test', 'exm-code-test', 911, 911)
        self.assertIn('--read-only', argv)
        self.assertIn('--network=none', argv)
        self.assertIn('--cap-drop=ALL', argv)
        self.assertFalse(any(item in argv for item in ('-v', '--volume', '--mount', '--privileged')))
        self.assertTrue(any(item.startswith('--memory=') for item in argv))
        self.assertTrue(any(item.startswith('--pids-limit=') for item in argv))

    def test_native_binaries_execute_only_in_the_isolated_workspace(self):
        for enabled in (False, True):
            with self.subTest(executable_workspace=enabled):
                argv = acceptance.create_command('image:test', 'fixture', 911, 911,
                                                 executable_workspace=enabled)
                mounts = [item for item in argv if item.startswith('--tmpfs=')]
                executable = [item for item in mounts if 'exec' in item.split(':', 1)[1].split(',')]
                self.assertEqual(len(executable), int(enabled))
                if enabled:
                    self.assertTrue(executable[0].startswith('--tmpfs=/workspace:'))
                    self.assertIn('nosuid', executable[0])
                    self.assertIn('nodev', executable[0])
                self.assertIn('--read-only', argv)
                self.assertIn('--network=none', argv)

    def test_unknown_fixture_language_is_rejected(self):
        with self.assertRaises(ValueError):
            fixture.project_files('unknown')
        with self.assertRaises(ValueError):
            fixture.commands('unknown')

    def test_rust_build_and_test_cannot_rewrite_the_lockfile(self):
        for command in fixture.commands('rust'):
            self.assertIn('--offline', command)
            self.assertIn('--locked', command)

    def test_baseline_and_successful_verification_both_reject_git_mutation(self):
        before = ('same-commit', b'ref: refs/heads/original\n', b'index')
        for altered in [('new-commit', before[1], before[2]),
                        ('same-commit', b'ref: refs/heads/other\n', before[2]),
                        ('same-commit', before[1], b'new-index')]:
            for exit_code in (0, 1):
                with self.subTest(altered=altered, exit_code=exit_code), \
                        mock.patch.object(fixture, 'git_snapshot', return_value=altered), \
                        mock.patch.object(fixture, 'run_project', return_value=subprocess.CompletedProcess([], exit_code)):
                    with self.assertRaisesRegex(AssertionError, 'HEAD/index'):
                        fixture.guarded_project(['npm', 'test'], before, check=False)

    def test_git_snapshot_is_taken_before_the_first_failing_test(self):
        before = ('head', b'HEAD', b'index')
        with tempfile.TemporaryDirectory(prefix='code-unit-', dir='/tmp/opencode') as directory, \
                mock.patch.object(fixture, 'WORKSPACE', Path(directory) / 'acceptance'), \
                mock.patch.object(fixture, 'git_snapshot', side_effect=[before, ('changed', b'HEAD', b'index')]), \
                mock.patch.object(fixture, 'run_project', return_value=subprocess.CompletedProcess([], 1)), \
                mock.patch.object(fixture, 'http') as http:
            with self.assertRaisesRegex(AssertionError, 'HEAD/index'):
                fixture.scenario('node')
            http.assert_not_called()

    def test_project_files_and_artifacts_cannot_be_symlink_substitutes(self):
        with tempfile.TemporaryDirectory(prefix='code-unit-', dir='/tmp/opencode') as directory:
            root = Path(directory)
            (root / 'actual').write_bytes(b'bytes')
            (root / 'link').symlink_to(root / 'actual')
            with mock.patch.object(fixture, 'WORKSPACE', root):
                with self.assertRaisesRegex(AssertionError, '符号链接'):
                    fixture.project_bytes('link')

    def test_provider_pairs_exact_action_and_result_and_never_reissues_unknown_action(self):
        nonce = 'a' * 32
        messages = [{'role': 'user', 'content': '修复夹具\n' + fixture.TASK_MARKER + nonce}]
        issued = set()
        record, action = fixture.model_turn('node', messages, issued)
        self.assertEqual(record['step'], 0)
        self.assertEqual(action, fixture.actions('node')[0])
        with self.assertRaisesRegex(ValueError, '重复|未知'):
            fixture.model_turn('node', messages, issued)
        call = {'role': 'assistant', 'tool_calls': [{
            'id': f'code-node-{nonce}-0',
            'function': {'name': action[0], 'arguments': json.dumps(action[1])}}]}
        result = {'role': 'tool', 'tool_call_id': f'code-node-{nonce}-0', 'content': '真实失败回执'}
        with self.assertRaisesRegex(ValueError, '未知'):
            fixture.model_turn('node', messages + [call], issued)
        with self.assertRaisesRegex(ValueError, '归属'):
            fixture.model_turn('node', messages + [call, {**result, 'tool_call_id': 'another-session'}], issued)
        wrong_call = copy.deepcopy(call)
        wrong_call['tool_calls'][0]['function']['arguments'] = '{"command":"other"}'
        with self.assertRaisesRegex(ValueError, '不属于'):
            fixture.model_turn('node', messages + [wrong_call, result], issued)
        next_record, _ = fixture.model_turn('node', messages + [call, result], issued)
        self.assertEqual(next_record['step'], 1)
        with self.assertRaisesRegex(ValueError, '最新用户'):
            fixture.model_turn('node', messages + [{'role': 'user', 'content': '无授权的新输入'}], issued)

    def test_zero_exit_without_required_evidence_is_not_success(self):
        summary = self.summary()
        self.assertEqual(acceptance.scenario_result(json.dumps(summary).encode(), 'node'), summary)
        for changed in [{}, {'status': 'failed'}, {**summary, 'baselineExitCode': 0},
                        {**summary, 'verifiedExitCode': False}, {**summary, 'headUnchanged': False},
                        {**summary, 'realModelAcceptance': True}, {**summary, 'taskNonce': ''},
                        {**summary, 'language': 'rust'}]:
            with self.subTest(changed=changed), self.assertRaises(acceptance.AcceptanceError):
                acceptance.scenario_result(json.dumps(changed).encode(), 'node')

    def test_preserved_evidence_must_match_nonce_call_ids_and_patch_digest(self):
        summary, records = self.summary(), self.records()
        acceptance.verify_evidence(summary, json.dumps(records).encode(), b'fixture-patch')
        for changed, patch in [(records, b'another-patch'),
                               ([{**item, 'nonce': 'b' * 32} for item in records], b'fixture-patch')]:
            with self.subTest(patch=patch), self.assertRaises(acceptance.AcceptanceError):
                acceptance.verify_evidence(summary, json.dumps(changed).encode(), patch)

    def test_actual_container_boundary_rejects_inherited_volumes_and_privileges(self):
        acceptance.verify_container(self.boundary(), 911, 911, acceptance.GATEWAY_TMPFS)
        variants = []
        for key, value in [('NetworkMode', 'host'), ('ReadonlyRootfs', False), ('Privileged', True),
                           ('CapAdd', ['SYS_ADMIN']), ('SecurityOpt', []), ('Memory', 0)]:
            raw = self.boundary()
            raw['HostConfig'][key] = value
            variants.append(raw)
        raw = self.boundary()
        raw['Mounts'] = [{'Type': 'volume', 'Destination': '/unapproved'}]
        variants.append(raw)
        raw = self.boundary()
        raw['Config']['User'] = '0:0'
        variants.append(raw)
        for raw in variants:
            with self.subTest(raw=raw), self.assertRaises(acceptance.AcceptanceError):
                acceptance.verify_container(raw, 911, 911, acceptance.GATEWAY_TMPFS)

    def test_evidence_capture_timeout_does_not_skip_container_and_tag_cleanup(self):
        removed = []

        def checked(argv, **_kwargs):
            if argv[:3] == ['docker', 'image', 'inspect']:
                return b'[{"Id":"sha256:test","Config":{}}]'
            if argv[:2] == ['docker', 'inspect']:
                return json.dumps([self.boundary()]).encode()
            if argv[:3] == ['docker', 'image', 'rm'] or argv[:2] == ['docker', 'rm']:
                removed.append(argv)
            return b''

        def run(argv, **_kwargs):
            if argv[-1] == '/tmp/code-model-state.json':
                raise acceptance.AcceptanceError('模拟证据回收超时')
            output = json.dumps(self.summary()).encode() if argv[-1] == 'scenario' else b''
            return subprocess.CompletedProcess(argv, 0, output, b'')

        with tempfile.TemporaryDirectory(prefix='code-unit-', dir='/tmp/opencode') as directory, \
                mock.patch('sys.argv', ['code-acceptance', '--language', 'node']), \
                mock.patch.object(acceptance, 'preflight'), mock.patch.object(acceptance, 'verify_image'), \
                mock.patch.object(acceptance, 'container_identity', return_value=(911, 911)), \
                mock.patch.object(acceptance.tempfile, 'mkdtemp', return_value=directory), \
                mock.patch.object(acceptance, 'checked', side_effect=checked), \
                mock.patch.object(acceptance, 'run', side_effect=run), contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(acceptance.main(), 1)
            result = json.loads((Path(directory) / 'result.json').read_text())
            self.assertEqual(result['status'], 'failed')
            self.assertFalse(result['cleanupConfirmed'])
            self.assertEqual(len(removed), 3)

    def test_oracle_is_baked_into_read_only_image_with_local_base_tag(self):
        with tarfile.open(fileobj=io.BytesIO(acceptance.build_context('exm-code-base:test')), mode='r:gz') as archive:
            dockerfile = archive.extractfile('Dockerfile').read().decode()
            self.assertEqual(set(archive.getnames()), {'Dockerfile', 'fixture.py'})
        self.assertIn('FROM exm-code-base:test\n', dockerfile)
        self.assertIn('COPY --chmod=0444 fixture.py /opt/exm-code-fixture.py', dockerfile)


if __name__ == '__main__':
    unittest.main()
