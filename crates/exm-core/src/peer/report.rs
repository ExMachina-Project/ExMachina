//! 交付只消费共享任务证据；模型措辞绑定快照，不能覆盖迟到的用户异议/汇报者替换。
use super::*;
use sha2::{Digest, Sha256};

pub(crate) struct PeerReportDraft {
    pub basis_digest: String,
    pub text: String,
}

pub(crate) fn report_digest(run: &PeerRun) -> anyhow::Result<String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(
            &run.tasks,
            &run.reporter,
            &run.reporter_reason,
            &run.blockers
        ))?)
    ))
}

pub(crate) fn public_report(run: &PeerRun) -> String {
    let counts = [
        PeerTaskStatus::Done,
        PeerTaskStatus::Review,
        PeerTaskStatus::Blocked,
        PeerTaskStatus::Interrupted,
        PeerTaskStatus::Cancelled,
        PeerTaskStatus::Proposed,
        PeerTaskStatus::Ready,
        PeerTaskStatus::Claimed,
        PeerTaskStatus::Running,
    ]
    .into_iter()
    .map(|state| {
        format!(
            "{state:?}={}",
            run.tasks
                .values()
                .filter(|task| task.status == state)
                .count()
        )
    })
    .collect::<Vec<_>>()
    .join(" · ");
    let mut report = format!("## 平级任务宿主状态\n运行：{}；状态：{:?}；汇报者：{}（{}）。\n{}\nreview仅表示已提交宿主记录的工具回执，尚未验收；失败/中断/未知写效果不自动重跑。完整事项/回执及未展示详情请读取原根任务板。\n",
        run.id, run.status, run.reporter, run.reporter_reason, counts);
    let mut shown = 0;
    for task in run.tasks.values() {
        let line = format!(
            "- {} · {:?} · {}；证据 {}；阻塞 {}；结果：{}\n",
            task.id,
            task.status,
            task.objective.chars().take(48).collect::<String>(),
            task.evidence.len(),
            task.blockers
                .iter()
                .map(|blocker| blocker.chars().take(48).collect::<String>())
                .take(2)
                .collect::<Vec<_>>()
                .join("；"),
            task.result
                .as_deref()
                .unwrap_or("未提交")
                .chars()
                .take(96)
                .collect::<String>()
        );
        if report.len() + line.len() > 13_000 {
            break;
        }
        report.push_str(&line);
        shown += 1;
    }
    if shown < run.tasks.len() {
        report.push_str(&format!(
            "另有{}项详情未展开，以上状态计数包含全部事项；省略不是成功或验收。\n",
            run.tasks.len() - shown
        ));
    }
    for blocker in run.blockers.iter().take(8) {
        let line = format!(
            "- 根阻塞：{}\n",
            blocker.chars().take(64).collect::<String>()
        );
        if report.len() + line.len() > 15_000 {
            break;
        }
        report.push_str(&line);
    }
    report
}
