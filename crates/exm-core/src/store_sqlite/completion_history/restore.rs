//! Rewind complete SQLite turns in a single transaction. The lower-level
//! snapshot and message trimming methods deliberately do not restore a cycle.
use super::*;

impl SqliteStore {
    /// Restore the selected checkpoint, returning retired snapshots from newest
    /// to oldest so the caller can apply its own file-recovery policy. Editing
    /// turn n uses n-1 and starts a fresh attempt only after this succeeds.
    pub fn restore_turn(
        &self,
        expected: &CompletionHistory,
        turn: usize,
    ) -> Result<Vec<TurnSnapshot>> {
        let session = expected.session_id();
        let projections = crate::context_pruning::ProjectionStore::open_root(&self.root)?;
        let instructions = crate::instruction_memory::InstructionStore::open_root(&self.root)?;
        let mut projection = projections.history();
        let mut instruction = instructions.history();
        let _outbox = self.outbox_lock.lock();
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        crate::store::ensure_history_ready(&self.fsdb, session)?;
        ensure!(
            !crate::media_delivery::sources::retired(&self.fsdb, session)?,
            "SQLite原会话已退役"
        );
        let mut state = SqliteHistory::load(&tx, session)?.context("SQLite恢复目标不存在")?;
        let rows = Self::instruction_messages_conn(&tx, session)?;
        ensure!(
            &state.view(&self.root, &rows)? == expected,
            "SQLite恢复所依据的来源、历史或摘要已变化"
        );
        let (snapshot, seal, keep) = if let Some(index) = turn.checked_sub(1) {
            let selected = state.turns.get(index).context("SQLite选定的轮次不存在")?;
            (
                Some(selected.id.as_str()),
                state.seals[index].as_ref(),
                selected.message_count,
            )
        } else {
            (None, None, 0)
        };
        let prefix = rows.get(..keep).context("SQLite恢复所需的原文缺失")?;
        if let Some(saved) = seal {
            ensure!(saved.prefix == digest(&prefix)?, "SQLite选定快照原文已变化");
        }
        let instruction_plan = instruction.prepare_restore(
            session,
            session,
            state.session.workspace.as_deref(),
            snapshot,
            seal.map(|s| &s.instruction),
            Some(prefix),
        )?;
        let projection_plan =
            projection.prepare_restore(session, session, snapshot, seal.map(|s| &s.projection))?;
        let cross_file = instruction_plan.is_some() || projection_plan.is_some();
        if cross_file {
            ensure!(cfg!(unix), "当前平台不支持耐久跨文件恢复");
            if let Some(project) = state.session.workspace.as_deref() {
                crate::workspace::pinned(project)?;
            }
        }
        SummaryAtTurn::restore(seal.and_then(|s| s.summary.as_ref()), &mut state.session);
        state.session.ledger = seal.and_then(|s| s.ledger.clone()).unwrap_or_default();
        state.session.updated_at = now_iso();
        cycle::verify_summary_boundary(&state.session, prefix)?;
        ensure!(
            serde_json::to_vec(&state.session)?.len() <= 2 * 1024 * 1024,
            "SQLite恢复会话元数据超限"
        );
        state.source.lineage = Some(new_id());
        if turn == 0 && state.source.base.is_some() {
            state.source.base = Some(BranchBase::at_start(
                &state.session,
                state.source.domain()?,
            )?);
        }
        let saved_cycle = seal.and_then(|s| s.cycle.as_ref());
        ensure!(
            saved_cycle.is_none() || state.source.cycle.is_some(),
            "SQLite当前周期丢失，不能借检查点补签"
        );
        state.source.cycle = state
            .source
            .cycle
            .as_ref()
            .map(|current| {
                current.restored_at(
                    &state.session,
                    state.source.lineage.clone(),
                    saved_cycle,
                    turn == 0,
                    seal.is_some_and(|s| s.ledger.is_none() && s.summary.is_none()),
                )
            })
            .transpose()?;
        let later = state.turns.drain(turn..).rev().collect::<Vec<_>>();
        state.seals.truncate(turn);
        state.view(&self.root, prefix)?;
        let archived = tx.execute(
            "UPDATE messages SET archived=1 WHERE session_id=?1 AND archived=0 AND seq>?2",
            params![session, keep],
        )?;
        ensure!(archived == rows.len() - keep, "SQLite原文归档数量不符");
        Self::retire_snapshots(&tx, session, &state.turns)?;
        let source = &state.session;
        let updated = tx.execute(
            "UPDATE sessions SET rolling_summary=?2, summary_upto=?3, summary_cursor=?4,
            ledger=?5, updated_at=?6 WHERE id=?1",
            params![
                session,
                source.rolling_summary,
                source.summary_upto,
                source.summary_cursor,
                serde_json::to_string(&source.ledger)?,
                source.updated_at
            ],
        )?;
        ensure!(updated == 1, "SQLite恢复会话丢失");
        state.save(&tx)?;
        let published = SqliteHistory::load(&tx, session)?.context("SQLite恢复后缺少历史头")?;
        let active = Self::instruction_messages_conn(&tx, session)?;
        ensure!(
            published.view(&self.root, &active)? == state.view(&self.root, prefix)?
                && digest(&published.session.ledger)? == digest(&source.ledger)?,
            "SQLite恢复后的历史或会话账本不符"
        );
        crate::store::ensure_history_ready(&self.fsdb, session)?;
        if cross_file {
            crate::store::publish_history(&self.fsdb, session, "sqlite_undo", turn, || {
                instruction.publish(instruction_plan)?;
                projection.publish(projection_plan)?;
                tx.commit()?;
                Ok(())
            })?;
        } else {
            tx.commit()?;
        }
        Ok(later)
    }
}
