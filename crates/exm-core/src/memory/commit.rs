//! 既有记忆文档/版本日志的提交边界；不创建第二套记忆库，也不提供自动重放或修复。

use super::*;
use std::sync::atomic::Ordering;

pub(super) const MAX_MEMORY_HISTORY_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
#[error("memory_commit_unconfirmed：记忆文档或版本提交待核验；可能已发生部分写入，禁止自动重试或借新句柄续写")]
pub struct MemoryCommitUnconfirmed;

pub(super) struct PreparedMemoryHistory {
    rows: Vec<MemoryHistoryRow>,
    expected_bytes: u64,
}

struct CommitGuard<'a> {
    store: &'a MemoryStore,
    confirmed: bool,
}

impl Drop for CommitGuard<'_> {
    fn drop(&mut self) {
        if !self.confirmed {
            self.store.admission_closed.store(true, Ordering::Release);
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MemoryCommitBarrier {
    AfterHistory,
    AfterEntry,
    AfterTombstone,
    AfterRemoval,
}

impl MemoryStore {
    pub(super) fn ensure_content_available(&self) -> Result<()> {
        if self.admission_closed.load(Ordering::Acquire) {
            return Err(MemoryCommitUnconfirmed.into());
        }
        // 显式旧项目归属修复跨历史/正文/图发布；残留屏障即使进程重启也不能由
        // 普通内容路径、新句柄或路径别名清除。这里只检查，不恢复或重放。
        if let Err(error) = graph::ensure_scope_repair_available(&self.dir) {
            self.admission_closed.store(true, Ordering::Release);
            return Err(error.context(MemoryCommitUnconfirmed));
        }
        Ok(())
    }

    /// 修改任何索引/正文之前核验完整旧链、下一版本及真实日志字节预算。
    /// 旧版无历史条目只归档其当前确切正文为 v1，不给旧学习资产补冻结身份。
    pub(super) fn prepare_history_locked(
        &self,
        base: Option<&MemoryEntry>,
        next: &MemoryEntry,
        change: &str,
    ) -> Result<PreparedMemoryHistory> {
        self.ensure_content_available()?;
        anyhow::ensure!(cfg!(unix), "当前平台缺少耐久记忆版本提交后端");
        let mut history = self.history_locked(&next.id)?;
        let path = self.dir.join(HISTORY).join(format!("{}.jsonl", next.id));
        let expected_bytes = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => {
                anyhow::ensure!(
                    metadata.is_file() && !metadata.file_type().is_symlink(),
                    "记忆历史不是常规文件"
                );
                metadata.len()
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        let mut rows = Vec::new();
        if let Some(base) = base {
            anyhow::ensure!(
                base.id == next.id
                    && base.version_label().checked_add(1) == Some(next.version_label()),
                "记忆提交须续接同一条目的当前版本"
            );
            if history.is_empty() {
                anyhow::ensure!(
                    base.version == 0 && !base.is_learning(),
                    "缺少可续接的记忆历史"
                );
                rows.push(MemoryHistoryRow::from_entry(base, "created"));
            }
        } else {
            anyhow::ensure!(
                next.version == 1 && history.is_empty() && change == "created",
                "新记忆不能接管既有版本历史"
            );
        }
        rows.push(MemoryHistoryRow::from_entry(next, change));
        history.extend(rows.iter().cloned());
        next.validate_history_rows(&history)?;
        let additional_bytes = rows
            .iter()
            .try_fold(0usize, |total, row| -> Result<usize> {
                total
                    .checked_add(serde_json::to_vec(row)?.len() + 1)
                    .context("记忆历史字节预算溢出")
            })?;
        anyhow::ensure!(
            expected_bytes
                .checked_add(additional_bytes as u64)
                .is_some_and(|size| size <= MAX_MEMORY_HISTORY_BYTES as u64),
            "记忆历史已满；不裁掉旧证据续写"
        );
        Ok(PreparedMemoryHistory {
            rows,
            expected_bytes,
        })
    }

    /// 历史先耐久追加、最终条目后发布。最终复核失败也保留原历史并关闩，不能删除证据后重试。
    /// 遗忘/恢复仍使用原墓碑；多文件部分失败不宣称事务或无副作用。
    pub(super) fn commit_content_locked(
        &self,
        next: &MemoryEntry,
        prepared: PreparedMemoryHistory,
        change: &str,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        self.ensure_content_available()?;
        check()?; // 未发生版本写入的拒绝，不关闭同根准入。
        let mut guard = CommitGuard {
            store: self,
            confirmed: false,
        };
        let result = (|| -> Result<()> {
            self.db.append_lines_durable_bounded(
                HISTORY,
                &next.id,
                &prepared.rows,
                prepared.expected_bytes,
                MAX_MEMORY_HISTORY_BYTES,
            )?;
            #[cfg(test)]
            self.content_commit_barrier(MemoryCommitBarrier::AfterHistory)?;
            check()?;
            if change == "forgotten" {
                self.db
                    .put_durable_checked(TOMBSTONES, &next.id, next, check)?;
                #[cfg(test)]
                self.content_commit_barrier(MemoryCommitBarrier::AfterTombstone)?;
                self.db.delete_durable(ENTRIES, &next.id)?;
                #[cfg(test)]
                self.content_commit_barrier(MemoryCommitBarrier::AfterRemoval)?;
            } else {
                self.db
                    .put_durable_checked(ENTRIES, &next.id, next, check)?;
                #[cfg(test)]
                self.content_commit_barrier(MemoryCommitBarrier::AfterEntry)?;
                if change == "restored" {
                    self.db.delete_durable(TOMBSTONES, &next.id)?;
                }
            }
            Ok(())
        })();
        result.map_err(|error| error.context(MemoryCommitUnconfirmed))?;
        guard.confirmed = true;
        Ok(())
    }

    /// 去重命中只刷新元数据，不虚增内容版本，但返回转正成功前仍须确认正文替换耐久。
    /// 不接纳同版本正文、归属或冻结来源变化；统计等普通 best-effort 写入不走此边界。
    pub(super) fn commit_refresh_locked(
        &self,
        next: &MemoryEntry,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        self.ensure_content_available()?;
        anyhow::ensure!(cfg!(unix), "当前平台缺少耐久记忆文档提交后端");
        let current = self
            .get_entry_verified_locked(&next.id)?
            .context("记忆刷新目标已不存在")?;
        anyhow::ensure!(
            current.version == next.version
                && current.created_at == next.created_at
                && graph::same_source_content(&current, next),
            "记忆元数据刷新不得改写正文、版本或来源归属"
        );
        check()?;
        let mut guard = CommitGuard {
            store: self,
            confirmed: false,
        };
        let result = (|| -> Result<()> {
            self.db
                .put_durable_checked(ENTRIES, &next.id, next, check)?;
            #[cfg(test)]
            self.content_commit_barrier(MemoryCommitBarrier::AfterEntry)?;
            Ok(())
        })();
        if let Err(error) = result {
            // 无新历史的刷新在临发布复核拒绝时可明确证明未替换正文；不能误关闩。
            // 版本写入路径此前已经追加历史，不适用这一豁免。
            if error
                .downcast_ref::<crate::fsdb::DurableWriteRejected>()
                .is_some()
            {
                guard.confirmed = true;
                return Err(error);
            }
            return Err(error.context(MemoryCommitUnconfirmed));
        }
        guard.confirmed = true;
        Ok(())
    }

    #[cfg(test)]
    fn content_commit_barrier(&self, barrier: MemoryCommitBarrier) -> Result<()> {
        let mut fail_at = self.fail_content_at.lock();
        if *fail_at == Some(barrier) {
            *fail_at = None;
            anyhow::bail!("隔离记忆版本提交故障");
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn fail_next_content_commit_after_entry(&self) {
        *self.fail_content_at.lock() = Some(MemoryCommitBarrier::AfterEntry);
    }
}

impl MemoryHistoryRow {
    pub(super) fn from_entry(entry: &MemoryEntry, change: &str) -> Self {
        Self {
            version: entry.version_label(),
            title: entry.title.clone(),
            body: entry.body.clone(),
            tags: entry.tags.clone(),
            source_ref: entry.source_ref.clone(),
            learning_source_scope: entry.learning_source_scope.clone(),
            kind: entry.kind,
            changed_at: entry.updated_at.clone(),
            change: change.into(),
        }
    }
}
