//! 摘要的预读和发布绑定同一份历史。运行中新增消息、撤销或其他发布都会使旧结果失效。
use super::*;
use crate::types::ChatMessage;

#[derive(PartialEq, Eq)]
pub(crate) struct SummaryTarget {
    root: PathBuf,
    binding: String,
    generation: Option<(String, String)>,
    head: Option<String>,
    summary: String,
    prefix: String,
    history: Option<CompletionHistory>,
    completed_turns: Option<u64>,
}

impl SummaryTarget {
    pub(crate) fn completed_turns(&self) -> Option<u64> {
        self.completed_turns
    }

    pub(crate) fn same_source(&self, current: &Self) -> bool {
        self.root == current.root
            && self.binding == current.binding
            && self.generation == current.generation
            && self.prefix == current.prefix
            && self.history.as_ref().map(CompletionHistory::scope)
                == current.history.as_ref().map(CompletionHistory::scope)
    }

    pub(crate) fn boundary(&self, limit: usize) -> usize {
        match &self.history {
            Some(history) => history.completed_boundary(limit).unwrap_or(0),
            None => limit,
        }
    }
}

impl Store {
    pub(crate) fn summary_input(
        &self,
        session: &str,
    ) -> Result<(Session, Vec<ChatMessage>, SummaryTarget)> {
        let _messages = self.message_lock.lock();
        let _ledger = self.ledger_lock.lock();
        self.summary_input_locked(session)
    }

    fn summary_input_locked(
        &self,
        session: &str,
    ) -> Result<(Session, Vec<ChatMessage>, SummaryTarget)> {
        let source = self.get_session(session)?.context("压缩会话已不存在")?;
        ensure!(
            source.id == session && source.archived_at.is_none(),
            "压缩会话已变化或归档"
        );
        self.check_session_binding(&source)?;
        let rows = self.context_source_messages(session)?;
        let (records, head) = self.stored_turns(session)?;
        let generation = if cfg!(unix) {
            self.registered_generation(&source)?
        } else {
            None
        };
        head.verify_prefix(
            &records,
            &source,
            generation.as_ref().map(|(_, domain)| domain),
            &rows,
        )?;
        let (history, completed_turns) = if let Some(state) = load(self, session, &records)? {
            let history = self.completed_exchange_history_locked(session)?;
            state.verify_history(&source, &history)?;
            let progress = state.progress(&history)?;
            verify_summary_boundary(&source, &rows)?;
            (Some(history), Some(progress.completed_turns()))
        } else {
            (None, None)
        };
        let target = SummaryTarget {
            root: self.db.root().canonicalize()?,
            binding: session_source::binding(&source)?,
            generation,
            head: (!head.manifest.is_empty()).then_some(head.manifest),
            summary: summary_version(&source)?,
            prefix: digest(&rows)?,
            history,
            completed_turns,
        };
        Ok((source, rows, target))
    }

    /// 调用方先持有投影锁。只有本批实际缩短的持久原文属于已完成的
    /// 历史前缀，才把投影、费用预留结算、周期和历史头作为同一发布。
    pub(crate) fn publish_projection_change(
        &self,
        session: &str,
        expected: &SummaryTarget,
        affected_rows: &BTreeMap<&str, &str>,
        write: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let _messages = self.message_lock.lock();
        let _ledger = self.ledger_lock.lock();
        let (source, rows, current) = self.summary_input_locked(session)?;
        ensure!(
            &current == expected,
            "片段治理所依据的历史、来源或摘要已变化"
        );
        // The wire path can contain both transient messages and exact historical
        // copies. Never infer a completed exchange from a wire position or role.
        let mut matched = 0;
        let mut historical = false;
        let complete = current
            .history
            .as_ref()
            .and_then(|history| history.completed_boundary(rows.len()))
            .unwrap_or(0);
        for (index, row) in rows.iter().enumerate() {
            if let Some(version) = affected_rows.get(row.id.as_str()) {
                ensure!(
                    crate::context_pruning::history_source_version(row)? == *version,
                    "治理片段的原文版本已变化"
                );
                matched += 1;
                historical |= index < complete;
            }
        }
        ensure!(matched == affected_rows.len(), "治理片段缺少对应的持久原文");
        let Some(history) = current.history.as_ref() else {
            return write();
        };
        if !historical || current.completed_turns == Some(0) {
            return write();
        }
        let position = history.position()?.context("片段治理缺少当前完整答复")?;
        let (records, mut head) = self.stored_turns(session)?;
        let previous =
            load(self, session, &records)?.context(CompletionHistoryUnavailable::Baseline)?;
        previous.verify_history(&source, history)?;
        previous.progress(history)?;
        let mut cycle = next(previous, head.lineage.clone())?;
        cycle.baseline = Some(Baseline {
            source: CycleBaselineSource::Governance,
            position: Some(position),
            summary_version: summary_version(&source)?,
        });
        cycle.verify_history(&source, history)?;
        bind_head(&mut head, Some(&cycle))?;
        head.manifest = head.manifest(session, &records)?;
        publish_history(
            &self.db,
            session,
            "compaction_projection",
            records.len(),
            || {
                write()?;
                publish(self, Some(&cycle))?;
                head.save(&self.db, session)
            },
        )?;
        completed_exchange::confirm_summary_publication(history, head.manifest);
        Ok(())
    }

    /// 兼容未初始化周期的原有会话，同时要求版本与原文仍符合领取时的依据。
    pub(crate) fn publish_rolling_summary(
        &self,
        session: &str,
        target: &SummaryTarget,
        summary: &str,
        upto: usize,
    ) -> Result<()> {
        if let Some(history) = &target.history {
            ensure!(session == history.session_id(), "摘要目标会话不符");
            self.publish_compaction_summary(history, summary, upto)?;
            return Ok(());
        }
        let _messages = self.message_lock.lock();
        let _ledger = self.ledger_lock.lock();
        let (mut source, rows, current) = self.summary_input_locked(session)?;
        ensure!(
            &current == target,
            "待发布摘要所依据的会话、历史或原文已变化"
        );
        ensure!(
            !summary.trim().is_empty() && upto > 0 && upto <= rows.len(),
            "摘要或覆盖位置无效"
        );
        source.rolling_summary = Some(summary.to_owned());
        source.summary_upto = Some(upto);
        source.summary_cursor = Some(rows[upto - 1].id.clone());
        source.updated_at = now_iso();
        self.put_session_with_source_generation(&source, false)
    }

    pub fn publish_compaction_summary(
        &self,
        expected: &CompletionHistory,
        summary: &str,
        upto: usize,
    ) -> Result<CompactionCycleProgress> {
        self.publish_summary_checked(expected, summary, upto, &|| Ok(()))
    }

    pub(super) fn publish_summary_checked(
        &self,
        expected: &CompletionHistory,
        summary: &str,
        upto: usize,
        after_summary: &dyn Fn() -> Result<()>,
    ) -> Result<CompactionCycleProgress> {
        let session = expected.session_id();
        let _messages = self.message_lock.lock();
        let _ledger = self.ledger_lock.lock();
        let history = self.completed_exchange_history_locked(session)?;
        ensure!(
            &history == expected,
            "待发布摘要所依据的来源、历史或摘要已变化"
        );
        let mut source = self.get_session(session)?.context("周期原会话不存在")?;
        let (records, mut head) = self.stored_turns(session)?;
        let previous =
            load(self, session, &records)?.context(CompletionHistoryUnavailable::Baseline)?;
        let rows = self.context_source_messages(session)?;
        let cycle = previous.advance_summary(&mut source, &history, &rows, summary, upto)?;
        let progress = cycle.progress(&history)?;
        bind_head(&mut head, Some(&cycle))?;
        head.manifest = head.manifest(session, &records)?;
        publish_history(
            &self.db,
            session,
            "compaction_summary",
            records.len(),
            || {
                self.put_session_with_source_generation(&source, true)?;
                after_summary()?;
                publish(self, Some(&cycle))?;
                head.save(&self.db, session)
            },
        )?;
        completed_exchange::confirm_summary_publication(expected, head.manifest);
        Ok(progress)
    }
}
