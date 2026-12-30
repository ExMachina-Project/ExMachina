#!/usr/bin/env python3
"""服务容器验收的身份配置、消息隔离与快照边界回归。"""

import base64
import contextlib
import io
import json
import subprocess
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import workbench_service_acceptance as acceptance
import workbench_service_fixture as fixture


class ServiceAcceptanceTests(unittest.TestCase):
    def message(self, nonce, args=None):
        raw = json.dumps({'nonce': nonce, 'args': {'op': 'list'} if args is None else args}).encode()
        return {'role': 'user', 'content': fixture.MARKER + base64.urlsafe_b64encode(raw).decode()}

    def pair(self, nonce, result='实际工具结果', args=None):
        return [{'role': 'assistant', 'tool_calls': [{'id': nonce, 'function': {
                    'name': 'terminal', 'arguments': json.dumps({'op': 'list'} if args is None else args)}}]},
                {'role': 'tool', 'tool_call_id': nonce, 'content': result}]

    def summary(self, mode):
        result = {'status': 'passed', 'providerKind': 'scripted-offline', 'realModelAcceptance': False}
        if mode == 'rebuilt':
            return {**result, 'containerRebuilt': True, 'recoveredStatus': 'interrupted',
                    'effectState': 'unknown', 'noCommandReplay': True, 'retainedOutputVerified': True}
        result.update(identityMode=mode)
        if mode == 'missing':
            return {**result, 'invalidIdentityRejected': True}
        return {**result, 'foregroundBackgroundApprovalIdentity': True, 'httpContentVerified': True,
                'outputStreamsRecovered': True, 'crossSessionRejected': True, 'crossProjectRejected': True,
                'cancelledTreeClosed': True, 'deadlineTreeClosed': True, 'rebuildPrepared': mode == 'numeric'}

    def test_numeric_named_and_invalid_identities_are_explicit(self):
        for mode, user in [('numeric', '911'), ('named', 'exm'), ('missing', 'exm-acceptance-user-does-not-exist')]:
            with self.subTest(mode=mode), tarfile.open(
                    fileobj=io.BytesIO(acceptance.fixture_archive(mode)), mode='r:gz') as archive:
                config = json.load(archive.extractfile('workspace/.exmachina/config.json'))
                agent = json.load(archive.extractfile('app/entities/agents/machina/agent.json'))
                self.assertEqual(config['security']['execUser'], user)
                self.assertEqual(config['security']['execHome'], '/workspace')
                self.assertEqual(config['security']['approvalWaitSecs'], 0)
                self.assertFalse(config['sandbox']['allowNetwork'])
                self.assertEqual(agent['tools'], ['terminal'])

    def test_provider_uses_latest_explicit_action_not_prior_tool_results(self):
        old, new = 'a' * 32, 'b' * 32
        messages = [self.message(old), *self.pair(old, 'old output'), self.message(new)]
        action, results = fixture.action_from_messages(messages)
        self.assertEqual(action['nonce'], new)
        self.assertEqual(results, [])
        messages.extend(self.pair(new, 'actual new output'))
        self.assertEqual(fixture.action_from_messages(messages)[1], ['actual new output'])

    def test_provider_does_not_fall_back_to_old_action_or_accept_unpaired_results(self):
        nonce = 'a' * 32
        messages = [self.message(nonce)]
        for suffix in [[{'role': 'user', 'content': '后续输入没有重试授权'}],
                       [{'role': 'tool', 'tool_call_id': nonce, 'content': '未配对结果'}],
                       self.pair('b' * 32), self.pair(nonce, args={'op': 'kill', 'taskId': 'other'})]:
            with self.subTest(suffix=suffix), self.assertRaises(ValueError):
                fixture.action_from_messages(messages + suffix)

    def test_provider_never_reissues_action_after_response_loss(self):
        nonce = 'a' * 32
        messages, issued = [self.message(nonce)], {}
        fixture.model_turn(messages, issued)
        with self.assertRaisesRegex(ValueError, '禁止自动重放'):
            fixture.model_turn(messages, issued)
        with self.assertRaisesRegex(ValueError, '结果未知'):
            fixture.model_turn(messages + self.pair(nonce)[:1], issued)
        self.assertEqual(fixture.model_turn(messages + self.pair(nonce), issued)[1], ['实际工具结果'])
        with self.assertRaisesRegex(ValueError, '下发记录'):
            fixture.model_turn(messages + self.pair(nonce), {})

    def test_provider_reopen_preserves_unknown_action_instead_of_replaying_it(self):
        nonce = 'a' * 32
        with tempfile.TemporaryDirectory(prefix='service-unit-', dir='/tmp/opencode') as directory:
            journal = Path(directory) / 'issued.json'
            journal.write_text(json.dumps({nonce: {'op': 'list'}}))
            with self.assertRaisesRegex(ValueError, '禁止自动重放'):
                fixture.model_turn([self.message(nonce)], fixture.load_issued(journal))
            journal.write_text('{"unattributed":{}}')
            with self.assertRaisesRegex(ValueError, '损坏'):
                fixture.load_issued(journal)

    def test_unknown_feedback_and_foreign_receipts_are_not_success(self):
        nonce = 'a' * 32
        for result in ['', '模型自述已完成', '【报告】工具 terminal 执行结果：\n无回执',
                       f'【报告】工具 terminal 执行结果：\n结果\n〔回执 {"b" * 32}〕']:
            with self.subTest(result=result), self.assertRaises(AssertionError):
                fixture.verify_feedback(result, nonce, ok=True)
        fixture.verify_feedback(f'【报告】工具 terminal 执行结果：\n结果\n〔回执 {nonce}〕', nonce, ok=True)
        fixture.verify_feedback('【警告】工具 terminal 执行失败：真实错误', nonce, ok=False)
        with self.assertRaises(AssertionError):
            fixture.verify_feedback('【警告】工具 terminal 执行失败：', nonce, ok=False)

    def test_snapshot_rejects_escape_links_and_wrong_roots(self):
        for name, kind in [('workspace/acceptance/../../bad', tarfile.REGTYPE),
                           ('etc/passwd', tarfile.REGTYPE), ('/workspace/acceptance', tarfile.DIRTYPE),
                           ('workspace/acceptance/link', tarfile.SYMTYPE)]:
            with self.subTest(name=name):
                payload = io.BytesIO()
                with tarfile.open(fileobj=payload, mode='w:gz') as archive:
                    member = tarfile.TarInfo(name)
                    member.type = kind
                    archive.addfile(member)
                with self.assertRaises(acceptance.AcceptanceError):
                    acceptance.validate_snapshot(payload.getvalue())

    def test_snapshot_accepts_only_test_project_and_state(self):
        acceptance.validate_snapshot(acceptance.archive_bytes({
            'workspace/acceptance/launches.jsonl': b'{"case":"rebuild"}\n',
            'app/.exmachina/data/terminal_jobs/test.json': b'{}',
        }))

    def test_snapshot_rejects_duplicates_aliases_and_special_permission_bits(self):
        for names, mode in [(['workspace/acceptance/a', 'workspace/acceptance/a'], 0o600),
                            (['workspace/acceptance/./a'], 0o600),
                            (['workspace/acceptance//a'], 0o600),
                            (['workspace/acceptance/a'], 0o4600)]:
            payload = io.BytesIO()
            with tarfile.open(fileobj=payload, mode='w:gz') as archive:
                for name in names:
                    member = tarfile.TarInfo(name)
                    member.mode = mode
                    archive.addfile(member)
            with self.subTest(names=names, mode=mode), self.assertRaises(acceptance.AcceptanceError):
                acceptance.validate_snapshot(payload.getvalue())

    def test_oracle_is_baked_into_read_only_image(self):
        with tarfile.open(fileobj=io.BytesIO(acceptance.build_context('exm-service-base:test')), mode='r:gz') as archive:
            dockerfile = archive.extractfile('Dockerfile').read().decode()
            self.assertEqual(set(archive.getnames()), {'Dockerfile', 'fixture.py'})
        self.assertIn('COPY --chmod=0444 fixture.py /opt/exm-service-fixture.py', dockerfile)

    def test_page_decodes_native_report_without_treating_receipt_as_json(self):
        output = {'status': 'running', 'taskId': 'bg-test', 'workspace': str(fixture.WORKSPACE), 'chunks': []}
        report = '【报告】工具 terminal 执行结果：\n' + json.dumps(output) + '\n〔回执 ' + 'a' * 32 + '〕'
        with mock.patch.object(fixture, 'tool', return_value=report):
            self.assertEqual(fixture.page('owner', 'bg-test')['status'], 'running')

    def test_page_rejects_foreign_task_project_and_extra_json(self):
        valid = {'status': 'running', 'taskId': 'bg-test', 'workspace': str(fixture.WORKSPACE), 'chunks': []}
        for output, suffix in [({**valid, 'taskId': 'bg-other'}, ''),
                               ({**valid, 'workspace': '/workspace/other'}, ''), (valid, '\n{}')]:
            report = ('【报告】工具 terminal 执行结果：\n' + json.dumps(output) + suffix
                      + '\n〔回执 ' + 'a' * 32 + '〕')
            with self.subTest(output=output, suffix=suffix), mock.patch.object(fixture, 'tool', return_value=report):
                with self.assertRaises(AssertionError):
                    fixture.page('owner', 'bg-test')

    def test_each_case_requires_matching_identity_and_real_lifecycle_evidence(self):
        for mode in ('numeric', 'named', 'missing', 'rebuilt'):
            summary = self.summary(mode)
            self.assertEqual(acceptance.scenario_result(json.dumps(summary).encode(), mode), summary)
            for changed in [{'status': 'passed'}, {**summary, 'status': 'failed'},
                            {**summary, 'realModelAcceptance': True}]:
                with self.subTest(mode=mode, changed=changed), self.assertRaises(acceptance.AcceptanceError):
                    acceptance.scenario_result(json.dumps(changed).encode(), mode)
        with self.assertRaises(acceptance.AcceptanceError):
            acceptance.scenario_result(json.dumps(self.summary('named')).encode(), 'numeric')
        with self.assertRaises(acceptance.AcceptanceError):
            acceptance.scenario_result(json.dumps({**self.summary('rebuilt'), 'noCommandReplay': False}).encode(), 'rebuilt')

    def test_low_resources_fail_before_any_docker_call(self):
        with mock.patch('sys.argv', ['service-acceptance']), \
                mock.patch.object(acceptance, 'preflight', side_effect=acceptance.PreflightError('磁盘不足')), \
                mock.patch.object(acceptance, 'checked') as checked:
            with self.assertRaises(acceptance.PreflightError):
                acceptance.main()
            checked.assert_not_called()

    def test_cleanup_failure_cannot_be_reported_as_passed(self):
        snapshot = acceptance.archive_bytes({'workspace/acceptance/rebuild-context.json': b'{}'})

        def checked(argv, **_kwargs):
            if argv[:3] == ['docker', 'image', 'inspect']:
                return b'[{"Id":"sha256:test"}]'
            if argv[:3] == ['docker', 'image', 'rm'] and argv[3].startswith('exm-service-fixture:'):
                raise acceptance.AcceptanceError('模拟镜像清理失败')
            if 'czf' in argv:
                return snapshot
            return b''

        def run(argv, **_kwargs):
            if 'scenario' in argv:
                output = json.dumps(self.summary(argv[-1])).encode()
            elif 'resume' in argv:
                output = json.dumps(self.summary('rebuilt')).encode()
            else:
                output = b'[]'
            return subprocess.CompletedProcess(argv, 0, output, b'')

        with tempfile.TemporaryDirectory(prefix='service-unit-', dir='/tmp/opencode') as directory, \
                mock.patch('sys.argv', ['service-acceptance']), \
                mock.patch.object(acceptance, 'preflight'), \
                mock.patch.object(acceptance, 'verify_image'), \
                mock.patch.object(acceptance.tempfile, 'mkdtemp', return_value=directory), \
                mock.patch.object(acceptance, 'start_container'), \
                mock.patch.object(acceptance, 'checked', side_effect=checked), \
                mock.patch.object(acceptance, 'run', side_effect=run), \
                contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(acceptance.main(), 1)
            result = json.loads((acceptance.Path(directory) / 'result.json').read_text())
            self.assertEqual(result['status'], 'failed')
            self.assertFalse(result['cleanupConfirmed'])
            self.assertEqual(len(result['cases']), 4)
            self.assertIn('模拟镜像清理失败', result['cleanupErrors'][0])


if __name__ == '__main__':
    unittest.main()
