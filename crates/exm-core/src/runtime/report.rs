//! Evidence and acceptance checks for dispatched execution reports.

use crate::round_trace::ToolCallRecord;
use crate::types::{
    ArtifactItem, BlockerItem, DispatchOrder, EvidenceItem, EvidenceKind, EvidenceLevel,
    SyncReport, SyncStatus,
};

#[derive(Clone, Copy)]
enum CheckKind {
    Test,
    Build,
}

impl CheckKind {
    fn label(self) -> &'static str {
        match self {
            Self::Test => "测试",
            Self::Build => "构建/编译",
        }
    }

    fn matches_command(self, command: &str) -> bool {
        let words: Vec<&str> = command.split_whitespace().collect();
        let Some(executable) = words.first().map(|word| {
            word.trim_matches(['"', '\''])
                .rsplit('/')
                .next()
                .unwrap_or(word)
                .to_ascii_lowercase()
        }) else {
            return false;
        };
        let args: Vec<String> = words
            .iter()
            .skip(1)
            .map(|word| word.trim_matches(['"', '\'']).to_ascii_lowercase())
            .collect();
        match self {
            Self::Test => match executable.as_str() {
                "cargo" | "go" | "make" => args.first().is_some_and(|arg| arg == "test"),
                "npm" | "pnpm" | "yarn" => {
                    args.first().is_some_and(|arg| arg == "test")
                        || (args.first().is_some_and(|arg| arg == "run")
                            && args.get(1).is_some_and(|arg| arg == "test"))
                }
                "pytest" | "jest" | "vitest" | "mocha" | "ctest" => true,
                "npx" | "pnpmx" => args
                    .first()
                    .is_some_and(|arg| matches!(arg.as_str(), "jest" | "vitest" | "mocha")),
                "python" | "python3" | "uv" => args.windows(2).any(|pair| {
                    pair[0] == "-m" && matches!(pair[1].as_str(), "pytest" | "unittest")
                }),
                _ => false,
            },
            Self::Build => match executable.as_str() {
                "cargo" => args
                    .first()
                    .is_some_and(|arg| matches!(arg.as_str(), "build" | "check")),
                "npm" | "pnpm" | "yarn" => {
                    args.first().is_some_and(|arg| arg == "build")
                        || (args.first().is_some_and(|arg| arg == "run")
                            && args.get(1).is_some_and(|arg| arg == "build"))
                }
                "go" | "make" => args.first().is_some_and(|arg| arg == "build"),
                "tsc" | "cmake" => true,
                "npx" | "pnpmx" => args.first().is_some_and(|arg| arg == "tsc"),
                _ => false,
            },
        }
    }
}

/// Add evidence from actual calls and enforce only explicit build/test criteria.
/// Ordinary chat does not use this function and remains free to answer without tools.
pub(crate) fn attach_execution_results(
    report: &mut SyncReport,
    order: &DispatchOrder,
    trace: &str,
    records: &[ToolCallRecord],
    terminal_jobs: &[crate::store::TerminalJobRecord],
    outbox: &[serde_json::Value],
) {
    for record in records {
        let reference = format!("session:{trace}/tool:{}", record.call_id);
        let command = command_text(record);
        let kind = if command
            .as_deref()
            .is_some_and(|command| CheckKind::Test.matches_command(command))
        {
            EvidenceKind::Test
        } else if record.tool == "terminal" {
            EvidenceKind::Command
        } else {
            EvidenceKind::Log
        };
        let tool_evidence = EvidenceItem {
            level: if tool_record_is_successful(record, trace, terminal_jobs).is_ok() {
                EvidenceLevel::B
            } else {
                EvidenceLevel::C
            },
            kind,
            reference: reference.clone(),
            note: format!(
                "真实工具回执：{}({})；{}",
                record.tool,
                if record.tool == "terminal" && record.args["background"] == true {
                    if record.ok {
                        "已启动"
                    } else {
                        "启动失败"
                    }
                } else if record.ok {
                    "成功"
                } else {
                    "失败"
                },
                record.summary.chars().take(400).collect::<String>()
            ),
        };
        if let Some(existing) = report
            .evidence
            .iter_mut()
            .find(|item| item.reference == reference)
        {
            *existing = tool_evidence;
        } else {
            report.evidence.push(tool_evidence);
        }

        if record.tool == "terminal" && record.args["background"] == true {
            let job_id = task_id_from_summary(&record.summary);
            let job = job_id.and_then(|id| {
                terminal_jobs
                    .iter()
                    .find(|job| job.id == id && job.session_id == trace)
            });
            let job_reference = job_id
                .map(|id| format!("session:{trace}/terminal-job:{id}"))
                .unwrap_or_else(|| format!("session:{trace}/terminal-job:unknown"));
            let (level, note) = match job {
                Some(job) => (
                    if job.status == "exited"
                        && job.exit_code == Some(0)
                        && job.receipt_recorded_at_ms.is_some()
                    {
                        EvidenceLevel::B
                    } else {
                        EvidenceLevel::C
                    },
                    format!(
                        "后台终态回执：status={} exitCode={:?} output={}",
                        job.status,
                        job.exit_code,
                        crate::tools::redact_str(&job.output_preview)
                            .chars()
                            .take(300)
                            .collect::<String>()
                    ),
                ),
                None => (
                    EvidenceLevel::C,
                    "后台任务尚无可验证的本会话持久化终态回执；启动成功不代表验收通过".into(),
                ),
            };
            let job_evidence = EvidenceItem {
                level,
                kind: if command
                    .as_deref()
                    .is_some_and(|command| CheckKind::Test.matches_command(command))
                {
                    EvidenceKind::Test
                } else {
                    EvidenceKind::Command
                },
                reference: job_reference.clone(),
                note,
            };
            if let Some(existing) = report
                .evidence
                .iter_mut()
                .find(|item| item.reference == job_reference)
            {
                *existing = job_evidence;
            } else {
                report.evidence.push(job_evidence);
            }
        }
    }

    // Model-provided artifact claims are not authoritative. Only attach files
    // that an execution tool registered in this trace's outbox.
    report.artifacts = outbox
        .iter()
        .filter_map(|item| {
            Some(ArtifactItem {
                kind: item.get("kind")?.as_str()?.to_string(),
                reference: crate::tools::redact_str(item.get("path")?.as_str()?),
                caption: crate::tools::redact_str(
                    item.get("caption")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default(),
                ),
            })
        })
        .collect();

    if report.status != SyncStatus::Done {
        return;
    }

    let mut checks = Vec::new();
    for criterion in &order.acceptance {
        let lower = criterion.to_lowercase();
        if ["test", "测试", "回归", "单元", "集成"]
            .iter()
            .any(|word| lower.contains(word))
        {
            checks.push((CheckKind::Test, criterion.as_str()));
        }
        if ["build", "构建", "编译", "compile"]
            .iter()
            .any(|word| lower.contains(word))
        {
            checks.push((CheckKind::Build, criterion.as_str()));
        }
    }

    let mut failures = Vec::new();
    for (kind, criterion) in checks {
        let latest = records
            .iter()
            .filter(|record| record.tool == "terminal")
            .filter_map(|record| {
                command_text(record)
                    .filter(|command| kind.matches_command(command))
                    .map(|_| record)
            })
            .next_back();
        match latest {
            Some(record) => {
                if let Err(reason) = tool_record_is_successful(record, trace, terminal_jobs) {
                    failures.push(format!(
                        "必需的{}验收未通过：{}（回执 {}；{}）",
                        kind.label(),
                        command_text(record).unwrap_or_default(),
                        record.call_id,
                        reason
                    ));
                }
            }
            None => failures.push(format!("缺少必需的{}验收命令：{}", kind.label(), criterion)),
        }
    }

    if failures.is_empty() {
        return;
    }

    for reason in &failures {
        if !report
            .blockers
            .iter()
            .any(|blocker| blocker.reason == *reason)
        {
            report.blockers.push(BlockerItem {
                reason: reason.clone(),
                unblock_condition: "完成该验收并提供本次执行的成功工具回执".into(),
            });
        }
    }
    report.status = SyncStatus::Blocked;
    let note = format!("验收门禁未通过：{}。", failures.join("；"));
    if !report
        .statements
        .iter()
        .any(|statement| statement.text == note)
    {
        report
            .statements
            .push(crate::types::Statement::warn(note.clone()));
    }
    let suffix = format!("；{note}");
    let available = 2_000usize.saturating_sub(suffix.chars().count());
    report.summary = format!(
        "{}{}",
        report.summary.chars().take(available).collect::<String>(),
        suffix
    );
}

fn tool_record_is_successful(
    record: &ToolCallRecord,
    trace: &str,
    terminal_jobs: &[crate::store::TerminalJobRecord],
) -> Result<(), String> {
    if !record.ok {
        return Err("工具调用失败".into());
    }
    if record.tool != "terminal" || record.args["background"] != true {
        return Ok(());
    }
    let task_id = task_id_from_summary(&record.summary)
        .ok_or_else(|| "后台启动回执缺少 taskId".to_string())?;
    let job = terminal_jobs
        .iter()
        .find(|job| job.id == task_id && job.session_id == trace)
        .ok_or_else(|| "后台任务缺少本会话持久化终态回执".to_string())?;
    match job.status.as_str() {
        "exited" if job.exit_code == Some(0) && job.receipt_recorded_at_ms.is_some() => Ok(()),
        "exited" if job.exit_code == Some(0) => Err("后台任务缺少持久化终态回执时间".into()),
        "running" => Err("后台验证仍在运行".into()),
        "exited" => Err(format!("后台验证退出码为 {:?}", job.exit_code)),
        status => Err(format!("后台验证终态为 {status}")),
    }
}

fn task_id_from_summary(summary: &str) -> Option<&str> {
    let id = summary.split_once("taskId=")?.1;
    let id = id
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-')
        .next()?;
    (!id.is_empty()).then_some(id)
}

fn command_text(record: &ToolCallRecord) -> Option<String> {
    if record.tool != "terminal" {
        return None;
    }
    record
        .args
        .get("command")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{SpeechTag, Statement};

    fn report() -> SyncReport {
        SyncReport {
            source_agent: "coding-agent".into(),
            task_node_id: "T1".into(),
            status: SyncStatus::Done,
            statements: vec![Statement::new(SpeechTag::报告, "测试已通过")],
            summary: "构建和测试全部成功".into(),
            evidence: vec![],
            artifacts: vec![ArtifactItem {
                kind: "file".into(),
                reference: "invented.txt".into(),
                caption: "model claim".into(),
            }],
            risks: vec![],
            blockers: vec![],
            conflicts: None,
            next_suggestion: Default::default(),
            confidence: 1.0,
            repaired: None,
        }
    }

    fn order(acceptance: &[&str]) -> DispatchOrder {
        DispatchOrder {
            task_node_id: "T1".into(),
            objective: "implement code".into(),
            acceptance: acceptance.iter().map(|text| (*text).into()).collect(),
            boundary: crate::types::DispatchBoundary {
                in_scope: vec![],
                forbidden: vec![],
            },
            inputs: vec![],
            tool_allowlist: vec![],
            constraints: crate::types::DispatchConstraints {
                max_steps: 1,
                timeout_ms: 0,
            },
            report_format: "SyncReport".into(),
            model_selection: None,
        }
    }

    fn terminal(id: &str, command: &str, ok: bool) -> ToolCallRecord {
        ToolCallRecord {
            call_id: id.into(),
            agent_id: "coding-agent".into(),
            tool: "terminal".into(),
            args: serde_json::json!({"command": command}),
            ok,
            duration_ms: 1,
            summary: if ok {
                "exitCode=0"
            } else {
                "exitCode=1: test failed"
            }
            .into(),
        }
    }

    #[test]
    fn failed_required_test_overrides_claimed_success_and_keeps_real_receipt() {
        let records = vec![terminal("test-1", "cargo test", false)];
        let mut report = report();
        attach_execution_results(
            &mut report,
            &order(&["cargo test must pass"]),
            "child-trace",
            &records,
            &[],
            &[],
        );
        assert_eq!(report.status, SyncStatus::Blocked);
        assert_eq!(
            report.completion_reason(),
            crate::types::CompletionReason::Blocked
        );
        assert!(report.blockers[0].reason.contains("验收未通过"));
        assert_eq!(
            report.evidence[0].reference,
            "session:child-trace/tool:test-1"
        );
        assert!(report.artifacts.is_empty(), "未登记产物不能接受模型自述");
    }

    #[test]
    fn missing_required_test_blocks_but_latest_successful_retry_passes() {
        let mut missing = report();
        attach_execution_results(
            &mut missing,
            &order(&["回归测试通过"]),
            "child",
            &[],
            &[],
            &[],
        );
        assert_eq!(missing.status, SyncStatus::Blocked);
        assert!(missing.blockers[0].reason.contains("缺少必需的测试"));

        let records = vec![
            terminal("test-1", "npm test", false),
            terminal("test-2", "npm test", true),
        ];
        let mut retried = report();
        attach_execution_results(
            &mut retried,
            &order(&["npm test must pass"]),
            "child",
            &records,
            &[],
            &[serde_json::json!({"kind":"file","path":"dist/app.js","caption":"build output"})],
        );
        assert_eq!(retried.status, SyncStatus::Done);
        assert_eq!(retried.artifacts.len(), 1);
        assert_eq!(retried.artifacts[0].reference, "dist/app.js");
    }

    #[test]
    fn only_real_verification_commands_satisfy_acceptance() {
        assert!(CheckKind::Test.matches_command("cargo test -p exm-core"));
        assert!(CheckKind::Test.matches_command("python -m pytest tests/"));
        assert!(CheckKind::Build.matches_command("npm run build"));
        assert!(CheckKind::Build.matches_command("cargo check"));
        assert!(!CheckKind::Test.matches_command("echo test"));
        assert!(!CheckKind::Build.matches_command("echo build"));
        assert!(!CheckKind::Build.matches_command("git diff --check"));
    }

    #[test]
    fn legacy_sync_report_without_artifacts_remains_readable() {
        let mut value = serde_json::to_value(report()).unwrap();
        value.as_object_mut().unwrap().remove("artifacts");
        let decoded: SyncReport = serde_json::from_value(value).unwrap();
        assert!(decoded.artifacts.is_empty());
    }

    #[test]
    fn background_test_start_is_not_acceptance_until_scoped_job_exits_zero() {
        use crate::store::TerminalJobRecord;

        let record = ToolCallRecord {
            call_id: "start-test".into(),
            agent_id: "coding-agent".into(),
            tool: "terminal".into(),
            args: serde_json::json!({"command":"cargo test", "background":true}),
            ok: true,
            duration_ms: 1,
            summary: "后台任务已启动：taskId=job-1\n命令：cargo test".into(),
        };
        let job = |status: &str, exit_code| TerminalJobRecord {
            id: "job-1".into(),
            session_id: "child".into(),
            workspace: "/workspace/project".into(),
            command: "cargo test".into(),
            started_at_ms: 1,
            deadline_at_ms: 100,
            finished_at_ms: (status != "running").then_some(2),
            status: status.into(),
            exit_code,
            output_bytes: 0,
            log_bytes: 0,
            output_chunks: 0,
            output_truncated: false,
            output_end_byte: Some(0),
            output_preview: "".into(),
            error: None,
            action_phase: "completed".into(),
            action_started_at_ms: Some(1),
            action_finished_at_ms: Some(2),
            effect_state: "possible".into(),
            receipt_recorded_at_ms: Some(2),
            verification_action: None,
        };

        let mut missing_receipt = job("exited", Some(0));
        missing_receipt.receipt_recorded_at_ms = None;
        for (job_record, expected) in [
            (job("running", None), SyncStatus::Blocked),
            (job("exited", Some(1)), SyncStatus::Blocked),
            (missing_receipt, SyncStatus::Blocked),
            (job("exited", Some(0)), SyncStatus::Done),
        ] {
            let mut report = report();
            attach_execution_results(
                &mut report,
                &order(&["cargo test must pass"]),
                "child",
                std::slice::from_ref(&record),
                &[job_record],
                &[],
            );
            assert_eq!(report.status, expected);
        }

        let mut foreign = report();
        let foreign_job = TerminalJobRecord {
            session_id: "another-child".into(),
            ..job("exited", Some(0))
        };
        attach_execution_results(
            &mut foreign,
            &order(&["cargo test must pass"]),
            "child",
            std::slice::from_ref(&record),
            &[foreign_job],
            &[],
        );
        assert_eq!(foreign.status, SyncStatus::Blocked);
        assert!(foreign.evidence.iter().any(|item| {
            item.reference == "session:child/terminal-job:job-1"
                && item.note.contains("本会话持久化终态回执")
        }));
    }
}
