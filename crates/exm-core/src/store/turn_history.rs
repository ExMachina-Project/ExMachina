//! 轮次文档最后发布。恢复时同一次严格枚举定位消息前缀、两个实验账本和文件检查点。
//! 单写进程内锁序：投影 → 指令 → 消息 → 会话 → 用量；跨文件提交未确认时保留耐久屏障。
use super::completed_exchange::{
    self, CompletedExchange, EvidenceRows, ExchangeStart, Observation,
};
use super::{session_source, Store};
use crate::{
    compaction::progress::{
        CompletedSnapshot, CompletionHistory, CompletionHistoryUnavailable, CompletionScope,
    },
    context_pruning::{digest, reference, ProjectionStore},
    fsdb::{sanitize, FsDb},
    instruction_memory::InstructionStore,
    types::{new_id, now_iso, Session, SessionLedger, TurnSnapshot},
};
use anyhow::{ensure, Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

const TURNS: &str = "turn_snapshots";
const HEADS: &str = "turn_heads";
const HEAD_RECEIPTS: &str = "turn_head_receipts";
const RECOVERY: &str = "turn_recovery";
const RETIRED: &str = "turn_retired_ids";
const MAX_TURN_BYTES: usize = 4 * 1024 * 1024;

pub(crate) mod cycle;

#[derive(Default)]
pub(super) struct HistoryLocks {
    pub messages: Arc<Mutex<()>>,
    pub ledger: Arc<Mutex<()>>,
    usage: Mutex<()>,
    runs: Mutex<BTreeMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>,
}

pub(super) fn history_locks(root: &Path) -> Result<Arc<HistoryLocks>> {
    // 同根的不同 Core 也必须竞争同一个运行锁。这里只复用活锁，未知提交另由 pending 保留。
    static LOCKS: OnceLock<Mutex<BTreeMap<PathBuf, std::sync::Weak<HistoryLocks>>>> =
        OnceLock::new();
    let root = root.canonicalize()?;
    let mut locks = LOCKS.get_or_init(Default::default).lock();
    locks.retain(|_, lock| lock.strong_count() > 0);
    let entry = locks.entry(root).or_default();
    if let Some(existing) = entry.upgrade() {
        return Ok(existing);
    }
    let shared = Arc::new(HistoryLocks::default());
    *entry = Arc::downgrade(&shared);
    Ok(shared)
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetiredUsage {
    prompt: u64,
    completion: u64,
}

/// 分支的继承前缀不占用独立轮号。首轮对话之前也必须能识别缺行、迟到附件和私域变更。
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BranchBase {
    pub(crate) count: usize,
    prefix: String,
    domain: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inherited: Option<InheritedCompletions>,
    // 显式回到零轮或从零轮分支，与缺少继承依据的旧分支区分。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    empty_start: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct InheritedCompletions {
    checkpoint: String,
    positions: Vec<CompletedSnapshot>,
}

impl BranchBase {
    /// 分支头只保存已经核验过的完成位置和目标消息摘要，不复制父分支的轮次、用量或检查点。
    pub(crate) fn capture(
        target: &Session,
        rows: &[crate::types::ChatMessage],
        domain: String,
        verified: Option<(&CompletionHistory, &TurnSnapshot)>,
    ) -> Result<Self> {
        let inherited = if let Some((history, checkpoint)) = verified {
            ensure!(
                validate_snapshot(checkpoint)?
                    && checkpoint.session_id == history.session_id()
                    && target.parent_session.as_deref() == Some(history.session_id())
                    && target.parent_upto == Some(checkpoint.turn)
                    && checkpoint.message_count == rows.len(),
                "分支继承依据不属于选定的父会话与检查点"
            );
            let positions = history.inherited_prefix(&target.id, rows.len());
            ensure!(positions.len() <= 8192, "分支继承的完整问答超限");
            Some(InheritedCompletions {
                checkpoint: checkpoint.id.clone(),
                positions,
            })
        } else {
            None
        };
        let base = Self {
            count: rows.len(),
            prefix: digest(&rows)?,
            domain,
            inherited,
            empty_start: None,
        };
        ensure!(
            serde_json::to_vec(&base)?.len() <= MAX_TURN_BYTES - 64 * 1024,
            "分支继承依据超限"
        );
        Ok(base)
    }

    pub(crate) fn at_start(target: &Session, domain: String) -> Result<Self> {
        let parent = target
            .parent_session
            .as_deref()
            .context("空分支缺少父会话")?;
        let turn = target.parent_upto.context("空分支缺少原时点")?;
        ensure!(parent != target.id, "分支不能继承自己");
        let mut base = Self::capture(target, &[], domain, None)?;
        base.empty_start = Some(digest(&(&target.id, parent, turn))?);
        Ok(base)
    }

    pub(crate) fn is_start(&self) -> bool {
        self.empty_start.is_some()
    }

    pub(crate) fn positions(&self, source: &Session) -> Result<Vec<CompletedSnapshot>> {
        let parent = source.parent_session.as_deref().context("分支缺少父会话")?;
        let turn = source.parent_upto.context("分支缺少分叉时点")?;
        if let Some(binding) = &self.empty_start {
            ensure!(
                self.count == 0
                    && self.inherited.is_none()
                    && parent != source.id
                    && *binding == digest(&(&source.id, parent, turn))?,
                "空分支来源与选定时点不符"
            );
            return Ok(Vec::new());
        }
        let inherited = self
            .inherited
            .as_ref()
            .context(CompletionHistoryUnavailable::Inherited)?;
        ensure!(
            turn > 0
                && parent != source.id
                && inherited
                    .checkpoint
                    .starts_with(&format!("{parent}:{turn}:"))
                && inherited.positions.len() <= 8192
                && inherited.positions.iter().all(|position| {
                    position.inherited_by.as_deref() == Some(source.id.as_str())
                        && position.message_count <= self.count
                }),
            "分支继承依据与来源或消息前缀不符"
        );
        Ok(inherited.positions.clone())
    }

    pub(crate) fn verify(
        &self,
        domain: Option<&String>,
        rows: &[crate::types::ChatMessage],
    ) -> Result<()> {
        let prefix = rows.get(..self.count).context("分支继承的原消息缺失")?;
        ensure!(
            domain == Some(&self.domain) && digest(&prefix)? == self.prefix,
            "分支继承的消息或私域已变化"
        );
        Ok(())
    }
}

/// 一份轮次文档本身无法证明后面没有别的轮次。单独记录有序清单及已裁剪费用，
/// 否则丢掉最后一份文件后会把同一轮的旧用量和文件引用归给下一次执行。
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TurnHead {
    // 追加一轮不会改变排队输入的目标。只有改写时间线才退休等锁前的输入凭据。
    lineage: Option<String>,
    base: Option<BranchBase>,
    manifest: String,
    retired: RetiredUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compaction_cycle: Option<String>,
}

impl TurnHead {
    fn manifest<'a>(
        &self,
        session: &str,
        records: impl IntoIterator<Item = &'a StoredTurn>,
    ) -> Result<String> {
        let entries: Vec<_> = records
            .into_iter()
            .map(|r| (&r.snapshot, &r.commit))
            .collect();
        match &self.compaction_cycle {
            Some(cycle) => digest(&(
                session,
                entries,
                self.retired,
                &self.lineage,
                &self.base,
                cycle,
            )),
            None => digest(&(session, entries, self.retired, &self.lineage, &self.base)),
        }
    }

    fn empty() -> Self {
        Self {
            lineage: None,
            base: None,
            manifest: String::new(),
            retired: RetiredUsage::default(),
            compaction_cycle: None,
        }
    }

    /// 首次发布核对整条旧链；重复收束核对移除本次快照后的同一条旧链。
    /// 保留当前lineage/base/retired，不能把撤销后的相同原文当成同一代历史。
    fn verify_exchange_predecessor(
        &self,
        session: &str,
        records: &[StoredTurn],
        expected: Option<&str>,
    ) -> Result<()> {
        let matches = match expected {
            Some(expected) => self.manifest(session, records)? == expected,
            None => {
                self.lineage.is_none()
                    && self.compaction_cycle.is_none()
                    && self.base.is_none()
                    && self.retired.prompt == 0
                    && self.retired.completion == 0
                    && records
                        .iter()
                        .all(|record| record.seal.is_none() && record.commit.is_none())
            }
        };
        ensure!(matches, "问答的前序历史已变化，不能补签或重复收束");
        Ok(())
    }

    fn verify_prefix(
        &self,
        records: &[StoredTurn],
        source: &Session,
        domain: Option<&String>,
        rows: &[crate::types::ChatMessage],
    ) -> Result<()> {
        if let Some(base) = &self.base {
            base.verify(domain, rows)?;
        }
        if let Some(last) = records.last() {
            last.verify_prefix(source, domain, rows)?;
        }
        Ok(())
    }

    fn save(&self, db: &FsDb, session: &str) -> Result<()> {
        // 全部撤销之后也需要证明已发生的费用；缺失头不能当作首次使用。
        if cfg!(unix) {
            db.put_durable(HEADS, session, self)?;
            db.put_durable(HEAD_RECEIPTS, session, &self.manifest)
        } else {
            db.put(HEADS, session, self)?;
            db.put(HEAD_RECEIPTS, session, &self.manifest)
        }
    }

    fn load(db: &FsDb, session: &str) -> Result<Option<Self>> {
        let head = db.get_bounded::<Self>(HEADS, session, MAX_TURN_BYTES)?;
        let receipt = db.get_bounded::<String>(HEAD_RECEIPTS, session, 256)?;
        ensure!(
            head.as_ref().map(|head| &head.manifest) == receipt.as_ref(),
            "轮次清单或发布回执丢失、回退"
        );
        Ok(head)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CheckpointSeal {
    binding: String,
    history_domain: Option<String>,
    prefix: String,
    pub(crate) instruction: Option<String>,
    pub(crate) projection: Option<String>,
    ledger: SessionLedger,
    rolling_summary: Option<String>,
    summary_upto: Option<usize>,
    summary_cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    completed_exchange: Option<CompletedExchange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compaction_cycle: Option<cycle::CycleState>,
}

/// 两个领域共享先预检、后发布的顺序；不以同一 ID 覆盖曾经保存的状态。
pub(crate) struct PreparedCheckpoint<T> {
    collection: &'static str,
    key: String,
    state: Option<T>,
    hash: String,
}

impl<T: Serialize> PreparedCheckpoint<T> {
    pub(crate) fn hash(&self) -> &str {
        &self.hash
    }

    pub(crate) fn prepare(
        collection: &'static str,
        key: String,
        state: T,
        existing: Option<T>,
    ) -> Result<Self> {
        let hash = digest(&state)?;
        if let Some(previous) = &existing {
            ensure!(digest(previous)? == hash, "不能覆盖历史检查点");
        }
        Ok(Self {
            collection,
            key,
            state: existing.is_none().then_some(state),
            hash,
        })
    }

    pub(crate) fn publish(self, db: &FsDb) -> Result<()> {
        if let Some(state) = self.state {
            db.put_durable(self.collection, &self.key, &state)?;
        }
        Ok(())
    }
}

/// 私有检查点信息不进入 TurnSnapshot 的 API、事件或列表回执。
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredTurn {
    #[serde(flatten)]
    snapshot: TurnSnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seal: Option<CheckpointSeal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    commit: Option<String>,
}

impl StoredTurn {
    fn verify_prefix(
        &self,
        source: &Session,
        domain: Option<&String>,
        rows: &[crate::types::ChatMessage],
    ) -> Result<()> {
        let Some(seal) = &self.seal else {
            return Ok(());
        };
        let saved = rows
            .get(..self.snapshot.message_count)
            .context("已确认的轮次原消息缺失")?;
        ensure!(
            seal.history_domain.as_ref() == domain
                && seal.binding == session_source::binding(source)?
                && seal.prefix == digest(&saved)?,
            "轮次原会话、项目或消息前缀已变化，不能恢复或追加新轮次"
        );
        if let Some(completed) = &seal.completed_exchange {
            completed.verify_rows(&self.snapshot, rows)?;
        }
        Ok(())
    }
}

pub(crate) struct HistoryResult {
    pub(crate) cursor: usize,
    pub(crate) archived: usize,
    pub(crate) later: Vec<TurnSnapshot>,
}

pub(crate) fn check_snapshot_ref(id: &str) -> Result<()> {
    // 会话本身允许 128 字节，拼接十进制轮号和 UUID 后不再是普通片段引用。
    ensure!(
        !id.is_empty()
            && id.len() <= 192
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_:-".contains(&c)),
        "轮次快照引用无效"
    );
    Ok(())
}

fn check_session_key(id: &str) -> Result<()> {
    reference(id)?;
    ensure!(sanitize(id) == id, "轮次会话键无效");
    Ok(())
}

pub(crate) fn validate_snapshot(snap: &TurnSnapshot) -> Result<bool> {
    check_session_key(&snap.session_id)?;
    check_snapshot_ref(&snap.id)?;
    ensure!(snap.turn > 0, "轮次零保留给会话起点");
    let legacy = format!("{}:{}", snap.session_id, snap.turn);
    if snap.id == legacy {
        return Ok(false);
    }
    let nonce = snap
        .id
        .strip_prefix(&legacy)
        .and_then(|tail| tail.strip_prefix(':'))
        .context("快照与会话/轮号不符")?;
    ensure!(
        uuid::Uuid::parse_str(nonce).is_ok_and(|id| !id.is_nil() && id.to_string() == nonce),
        "快照代号无效"
    );
    Ok(true)
}

fn history_key(db: &FsDb, session: &str) -> Result<(PathBuf, String)> {
    Ok((db.root().canonicalize()?, sanitize(session)))
}

// 即使 unlink 后的目录同步失败，Drop/路径别名/新句柄也不能在原进程中解除未知状态。
type Pending = BTreeSet<(PathBuf, String)>;
fn pending() -> &'static Mutex<Pending> {
    static PENDING: OnceLock<Mutex<Pending>> = OnceLock::new();
    PENDING.get_or_init(Default::default)
}

pub(super) fn history_ready(db: &FsDb, session: &str) -> Result<bool> {
    let blocked = pending().lock();
    if !blocked.is_empty() && blocked.contains(&history_key(db, session)?) {
        return Ok(false);
    }
    drop(blocked);
    let key = digest(&sanitize(session))?;
    Ok(db
        .get_bounded::<serde_json::Value>(RECOVERY, &key, 4096)?
        .is_none())
}

pub(crate) fn ensure_history_ready(db: &FsDb, session: &str) -> Result<()> {
    ensure!(
        history_ready(db, session)?,
        TurnCommitUnconfirmed {
            barrier_confirmed: false
        }
    );
    Ok(())
}

#[derive(Debug, thiserror::Error)]
#[error("turn_commit_unconfirmed：轮次提交未确认，保留原事实，禁止自动重放")]
pub struct TurnCommitUnconfirmed {
    pub(crate) barrier_confirmed: bool,
}

pub(crate) fn publish_history<T>(
    db: &FsDb,
    target: &str,
    action: &str,
    turn: usize,
    write: impl FnOnce() -> Result<T>,
) -> Result<T> {
    ensure_history_ready(db, target)?;
    let scope = history_key(db, target)?;
    let key = digest(&target)?;
    ensure!(pending().lock().insert(scope.clone()), "轮次提交尚未收束");
    let mut barrier_confirmed = false;
    let result = (|| {
        db.put_durable(RECOVERY, &key, &serde_json::json!({"session":target,"action":action,"turn":turn,"replayAllowed":false}))?;
        barrier_confirmed = true;
        let value = write()?;
        // unlink 后若目录没有确认同步，只剩进程关闩也有可能，不能报告屏障已确认。
        barrier_confirmed = false;
        db.delete_durable(RECOVERY, &key)?;
        Ok::<T, anyhow::Error>(value)
    })();
    if result.is_ok() {
        pending().lock().remove(&scope);
    }
    result.context(TurnCommitUnconfirmed { barrier_confirmed })
}

impl Store {
    pub(crate) fn session_run_lock(&self, session: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut runs = self.history_locks.runs.lock();
        runs.retain(|_, lock| lock.strong_count() > 0);
        let entry = runs.entry(session.to_owned()).or_default();
        if let Some(existing) = entry.upgrade() {
            return existing;
        }
        let shared = Arc::new(tokio::sync::Mutex::new(()));
        *entry = Arc::downgrade(&shared);
        shared
    }

    /// 已发生的费用即使失去会话准入也要保留。只与轮次取数/裁剪串行，锁内不反向获取领域锁。
    pub(super) fn append_usage(
        &self,
        session: &str,
        entry: &serde_json::Value,
        durable: bool,
    ) -> Result<()> {
        let _usage = self.history_locks.usage.lock();
        if durable || cfg!(unix) {
            self.db.append_line_durable("usage", session, entry)
        } else {
            self.db.append_line("usage", session, entry)
        }
    }

    /// 保留总用量及根预留。被撤销轮次已发生的费用不再计作重写轮的新费用。
    fn active_turn_usage(&self, session: &str, retired: RetiredUsage) -> Result<(u64, u64)> {
        let (prompt, completion, _) = self.usage_total_checked(session)?;
        Ok((
            prompt
                .checked_sub(retired.prompt)
                .context("已归档输入用量超过总账")?,
            completion
                .checked_sub(retired.completion)
                .context("已归档输出用量超过总账")?,
        ))
    }

    fn stored_turns(&self, session: &str) -> Result<(Vec<StoredTurn>, TurnHead)> {
        check_session_key(session)?;
        ensure_history_ready(&self.db, session)?;
        let prefix = format!("{session}_");
        let documents = self.db.list_strict_matching::<StoredTurn>(
            TURNS,
            MAX_TURN_BYTES,
            8192,
            64 * 1024 * 1024,
            |key| {
                let Some(tail) = key.strip_prefix(&prefix) else {
                    return false;
                };
                let turn = if let Some((turn, nonce)) = tail.split_once('_') {
                    if uuid::Uuid::parse_str(nonce).is_err() {
                        return false;
                    }
                    turn
                } else {
                    tail
                };
                !turn.is_empty() && turn.bytes().all(|byte| byte.is_ascii_digit())
            },
        )?;
        let mut records = Vec::with_capacity(documents.len());
        for (key, record) in documents {
            let snap = &record.snapshot;
            let sealed = validate_snapshot(snap)?;
            ensure!(
                snap.session_id == session && sanitize(&snap.id) == key,
                "轮次快照与原文档身份不符"
            );
            ensure!(
                self.db
                    .get_bounded::<String>(RETIRED, &digest(&(session, &snap.id))?, 256)?
                    .is_none(),
                "轮次已被裁剪，不能恢复旧身份"
            );
            ensure!(
                record.seal.is_some() == sealed && record.commit.is_some() == sealed,
                "轮次检查点证明不完整"
            );
            if let Some(seal) = &record.seal {
                ensure!(
                    record.commit.as_ref() == Some(&digest(&(snap, seal))?),
                    "轮次检查点内容不符"
                );
                if let Some(completed) = &seal.completed_exchange {
                    completed.validate(snap)?;
                }
                if let Some(state) = &seal.compaction_cycle {
                    state.validate(session)?;
                }
            }
            records.push(record);
        }
        records.sort_by_key(|record| record.snapshot.turn);
        ensure!(
            records
                .iter()
                .enumerate()
                .all(|(index, record)| record.snapshot.turn == index + 1)
                && records
                    .windows(2)
                    .all(|pair| pair[0].snapshot.message_count <= pair[1].snapshot.message_count),
            "轮次缺失、重复或快照游标倒退"
        );
        let mut attempts = BTreeSet::new();
        let mut previous_count = 0;
        for record in &records {
            if let Some(completed) = record
                .seal
                .as_ref()
                .and_then(|seal| seal.completed_exchange.as_ref())
            {
                ensure!(
                    completed.before() >= previous_count && attempts.insert(completed.attempt_id()),
                    "完整问答重复收束或复用了前轮原文"
                );
            }
            previous_count = record.snapshot.message_count;
        }
        let head = match TurnHead::load(&self.db, session)? {
            Some(head) => {
                ensure!(
                    head.manifest == head.manifest(session, &records)?,
                    "轮次清单与已发布历史不符，不采用残缺快照"
                );
                head
            }
            None => {
                ensure!(
                    records.iter().all(|record| record.seal.is_none()),
                    "轮次清单丢失，不能按旧记录恢复"
                );
                TurnHead::empty()
            }
        };
        ensure_history_ready(&self.db, session)?;
        Ok((records, head))
    }

    pub(super) fn confirmed_message_count(&self, session: &str) -> Result<usize> {
        let (records, head) = self.stored_turns(session)?;
        Ok(records
            .last()
            .map(|record| record.snapshot.message_count)
            .or_else(|| head.base.map(|base| base.count))
            .unwrap_or_default())
    }

    /// 没有任何实验条目时也不能让 undo 到相同字节的历史重新激活旧请求。
    pub(crate) fn history_version(&self, session: &str) -> Result<Option<String>> {
        ensure_history_ready(&self.db, session)?;
        Ok(TurnHead::load(&self.db, session)?.map(|head| head.manifest))
    }

    pub(crate) fn history_lineage(&self, session: &str) -> Result<Option<String>> {
        ensure_history_ready(&self.db, session)?;
        Ok(TurnHead::load(&self.db, session)?.and_then(|head| head.lineage))
    }

    /// 发送前核对最后发布的完整前缀。调用方可能持指令或投影锁，不能在此重新取领域锁。
    pub(crate) fn verify_history_source(
        &self,
        source: &Session,
        rows: &[crate::types::ChatMessage],
    ) -> Result<()> {
        self.verified_request_history(source, rows).map(|_| ())
    }

    /// 请求正文绑定全部快照、分支和时间线。单独推进片段周期不改变原文，
    /// 不应使同一请求刚装配的指令过期。投影版本由其独立凭证核验。
    pub(crate) fn verified_request_history(
        &self,
        source: &Session,
        rows: &[crate::types::ChatMessage],
    ) -> Result<Option<String>> {
        let (records, mut head) = self.stored_turns(&source.id)?;
        if let Some(state) = cycle::load(self, &source.id, &records)? {
            state.verify_source(self, source, &head)?;
            state.verify_summary(source)?;
        }
        if head.base.is_some() || records.last().is_some_and(|record| record.seal.is_some()) {
            let domain = if cfg!(unix) {
                self.registered_generation(source)?
                    .map(|(_, history)| history)
            } else {
                None
            };
            head.verify_prefix(&records, source, domain.as_ref(), rows)?;
        }
        if head.manifest.is_empty() {
            return Ok(None);
        }
        if head.compaction_cycle.take().is_some() {
            head.manifest = head.manifest(&source.id, &records)?;
        }
        Ok(Some(head.manifest))
    }

    /// 在接纳下一轮输入前先拒绝残缺的既有历史，不能执行完业务后才发现轮次链无法续写。
    pub(crate) fn check_run_history(&self, source: &Session) -> Result<()> {
        let _messages = self.message_lock.lock();
        let _ledger = self.ledger_lock.lock();
        self.check_session_binding(source)?;
        self.verify_history_source(source, &self.context_source_messages(&source.id)?)
    }

    pub fn list_turn_snapshots(&self, session: &str) -> Result<Vec<TurnSnapshot>> {
        Ok(self
            .stored_turns(session)?
            .0
            .into_iter()
            .map(|record| record.snapshot)
            .collect())
    }

    /// 一次读取同一代轮次和消息。分支前缀、人工修订和 steering 都会让“第 N 条 user”错位。
    pub fn turn_previews(&self, session: &str) -> Result<Vec<(TurnSnapshot, String)>> {
        let _messages = self.message_lock.lock();
        let _ledger = self.ledger_lock.lock();
        self.require_active_media_source(session)?;
        let (records, head) = self.stored_turns(session)?;
        let rows = self.context_source_messages(session)?;
        if head.base.is_some() || records.last().is_some_and(|record| record.seal.is_some()) {
            let source = self.get_session(session)?.context("轮次原会话不存在")?;
            let domain = if cfg!(unix) {
                self.registered_generation(&source)?
                    .map(|(_, history)| history)
            } else {
                None
            };
            head.verify_prefix(&records, &source, domain.as_ref(), &rows)?;
        }
        let mut start = head.base.map_or(0, |base| base.count);
        let mut result = Vec::with_capacity(records.len());
        for record in records {
            let end = record.snapshot.message_count;
            let range = rows.get(start..end).context("预览所需的轮次原文不完整")?;
            let preview: String = range
                .iter()
                .rev()
                .find(|message| {
                    message.role == crate::types::MessageRole::User
                        && message.agent_id.as_deref().is_none_or(|origin| {
                            !origin.starts_with("steer:") && !origin.starts_with("control:")
                        })
                })
                .map(|message| {
                    message
                        .statements
                        .iter()
                        .map(|s| s.text.as_str())
                        .collect::<Vec<_>>()
                        .join("；")
                        .chars()
                        .take(80)
                        .collect()
                })
                .unwrap_or_default();
            result.push((record.snapshot, preview));
            start = end;
        }
        Ok(result)
    }

    pub fn latest_turn_snapshot(&self, session: &str) -> Result<Option<TurnSnapshot>> {
        Ok(self.list_turn_snapshots(session)?.pop())
    }

    /// 只读核验显式完成问答。它不迁移旧历史、不发布周期或摘要、不授予执行权限。
    /// 读取未知来源/未接分支时拒绝，不用旧done、轮号或消息数制造零进度。
    pub fn completed_exchange_history(&self, session: &str) -> Result<CompletionHistory> {
        let _messages = self.message_lock.lock();
        let _ledger = self.ledger_lock.lock();
        self.completed_exchange_history_locked(session)
    }

    fn completed_exchange_history_locked(&self, session: &str) -> Result<CompletionHistory> {
        let source = self.get_session(session)?.context("完整问答原会话不存在")?;
        self.check_session_binding(&source)?;
        ensure!(
            source.id == session
                && source.archived_at.is_none()
                && source.collaboration_id.is_none()
                && (source.parent_session.is_none() || source.parent_upto.is_some()),
            "归档或内部会话不是完整问答进度来源"
        );
        ensure!(cfg!(unix), CompletionHistoryUnavailable::Backend);
        let (source_generation, domain) = self
            .registered_generation(&source)?
            .context(CompletionHistoryUnavailable::Source)?;
        let (records, head) = self.stored_turns(session)?;
        let rows = self.context_source_messages(session)?;
        head.verify_prefix(&records, &source, Some(&domain), &rows)?;
        // 已发布head绑定最后完整前缀与每份seal的commit；各问答引用复用同一原文索引。
        let index = EvidenceRows::new(session, &rows)?;
        let binding = session_source::binding(&source)?;
        let mut completed = match &head.base {
            Some(base) => base.positions(&source)?,
            None if source.parent_session.is_none() && source.parent_upto.is_none() => Vec::new(),
            None => return Err(CompletionHistoryUnavailable::Inherited.into()),
        };
        for record in &records {
            if let Some(proof) = record
                .seal
                .as_ref()
                .and_then(|seal| seal.completed_exchange.as_ref())
            {
                let seal = record.seal.as_ref().context("完整问答缺少原快照seal")?;
                ensure!(
                    seal.binding == binding && seal.history_domain.as_ref() == Some(&domain),
                    "完整问答原来源或历史域不符"
                );
                proof.verify_index(&record.snapshot, &index)?;
                completed.push(CompletedSnapshot {
                    snapshot_id: record.snapshot.id.clone(),
                    attempt_id: proof.attempt_id().into(),
                    message_count: record.snapshot.message_count,
                    inherited_by: None,
                });
            }
        }
        let history_version = self.history_version(session)?;
        ensure!(
            history_version.as_deref()
                == (!head.manifest.is_empty()).then_some(head.manifest.as_str()),
            "读取完成问答期间历史版本变化"
        );
        self.check_session_binding(&source)?;
        ensure!(
            self.registered_generation(&source)?
                == Some((source_generation.clone(), domain.clone())),
            "读取完成问答期间来源已换代"
        );
        CompletionHistory::verified(
            CompletionScope {
                storage_root: self.db.root().canonicalize()?,
                session_id: session.into(),
                source_generation,
                history_domain: domain,
                lineage: head.lineage,
            },
            history_version,
            digest(&rows)?,
            cycle::summary_version(&source)?,
            completed,
            records.is_empty() && rows.is_empty(),
        )
    }

    pub(super) fn pending_checkpoint_refs(&self, session: &str) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Entry {
            r#ref: String,
        }
        let entries: Vec<Entry> =
            self.db
                .read_lines_complete_bounded("turn_checkpoints", session, MAX_TURN_BYTES)?;
        Ok(entries.into_iter().map(|entry| entry.r#ref).collect())
    }

    pub fn put_turn_snapshot(&self, snap: &TurnSnapshot) -> Result<()> {
        self.store_turn(&snap.session_id, false, None, |_, _, _| Ok(snap.clone()))
            .map(|_| ())
    }

    pub(crate) fn finish_turn(&self, session: &str, status: &str) -> Result<TurnSnapshot> {
        let observation = if status == "done" {
            completed_exchange::observation(session)
        } else {
            None
        };
        self.store_turn(
            session,
            true,
            observation.as_ref(),
            |previous, message_count, retired| {
                let turn = previous
                    .last()
                    .map_or(0, |last| last.snapshot.turn)
                    .checked_add(1)
                    .context("轮次耗尽")?;
                let (prompt_tokens, completion_tokens) = Self::turn_usage_delta(
                    self.active_turn_usage(session, retired)?,
                    previous.iter().map(|record| &record.snapshot),
                )?;
                Ok(TurnSnapshot {
                    id: format!("{session}:{turn}:{}", new_id()),
                    session_id: session.into(),
                    turn,
                    message_count,
                    checkpoint_ids: self.pending_checkpoint_refs(session)?,
                    prompt_tokens,
                    completion_tokens,
                    status: status.into(),
                    created_at: now_iso(),
                })
            },
        )
    }

    /// 与真实入口共用运行锁；这里只冻结来源和原文，不为旧历史补签完成证据。
    pub(super) fn capture_exchange_start(&self, session: &str) -> Result<Option<ExchangeStart>> {
        let _messages = self.message_lock.lock();
        let _ledger = self.ledger_lock.lock();
        let source = self
            .get_session(session)?
            .with_context(|| format!("会话不存在: {session}"))?;
        self.check_session_binding(&source)?;
        let rows = self.context_source_messages(session)?;
        self.verify_history_source(&source, &rows)?;
        if !cfg!(unix)
            || source.archived_at.is_some()
            || source.collaboration_id.is_some()
            || (source.parent_session.is_some() && source.parent_upto.is_none())
        {
            return Ok(None);
        }
        let Some(generation) = self.registered_generation(&source)? else {
            return Ok(None);
        };
        Ok(Some(ExchangeStart {
            root: self.db.root().canonicalize()?,
            session: session.into(),
            binding: session_source::binding(&source)?,
            generation,
            history: self.history_version(session)?,
            before: rows.len(),
            prefix: digest(&rows)?,
        }))
    }

    fn verify_exchange_start(
        &self,
        observation: &Observation,
        source: &Session,
        rows: &[crate::types::ChatMessage],
    ) -> Result<()> {
        let start = &observation.start;
        let prefix = rows.get(..start.before).context("问答开始前的原文缺失")?;
        ensure!(
            start.root == self.db.root().canonicalize()?
                && start.session == source.id
                && start.binding == session_source::binding(source)?
                && self.registered_generation(source)?.as_ref() == Some(&start.generation)
                && start.prefix == digest(&prefix)?,
            "问答开始后的原来源或历史前缀已变化"
        );
        Ok(())
    }

    pub(crate) fn turn_usage_delta<'a>(
        cumulative: (u64, u64),
        previous: impl IntoIterator<Item = &'a TurnSnapshot>,
    ) -> Result<(u64, u64)> {
        previous
            .into_iter()
            .try_fold(cumulative, |(prompt, completion), snapshot| {
                Ok((
                    prompt
                        .checked_sub(snapshot.prompt_tokens)
                        .context("原轮次输入费用超过当前用量账本")?,
                    completion
                        .checked_sub(snapshot.completion_tokens)
                        .context("原轮次输出费用超过当前用量账本")?,
                ))
            })
    }

    /// 真实轮次已经执行，即使快照预检失败，也不能把本轮文件引用、用量或原消息交给下一轮。
    /// 已有跨文件提交标记保留原样。标记本身写失败仍保持进程内关闭。
    fn block_failed_turn_locked(&self, session: &str) -> Result<()> {
        check_session_key(session)?;
        let key = digest(&session)?;
        let first = pending().lock().insert(history_key(&self.db, session)?);
        ensure!(
            first
                && self
                    .db
                    .get_bounded::<serde_json::Value>(RECOVERY, &key, 4096)?
                    .is_none(),
            "先前的轮次标记提交未确认，不覆盖或重发"
        );
        self.db.put_durable(
            RECOVERY,
            &key,
            &serde_json::json!({
                "session": session, "action": "snapshot_failed", "replayAllowed": false,
            }),
        )
    }

    fn store_turn(
        &self,
        session: &str,
        collect_refs: bool,
        observation: Option<&Observation>,
        build: impl FnOnce(&[StoredTurn], usize, RetiredUsage) -> Result<TurnSnapshot>,
    ) -> Result<TurnSnapshot> {
        let projection_store = ProjectionStore::open(self);
        let instruction_store = InstructionStore::open(self);
        let mut projection = projection_store.as_ref().map(|store| store.history());
        let mut instruction = instruction_store.as_ref().map(|store| store.history());
        let _messages = self.message_lock.lock();
        let _ledger = self.ledger_lock.lock();
        let _usage = self.history_locks.usage.lock();
        let result = (|| -> Result<TurnSnapshot> {
            let projection = projection
                .as_mut()
                .map_err(|_| anyhow::anyhow!("投影存储不可用"))?;
            let instruction = instruction
                .as_mut()
                .map_err(|_| anyhow::anyhow!("指令存储不可用"))?;
            let (previous, mut head) = self.stored_turns(session)?;
            let cycle_state = cycle::load(self, session, &previous)?;
            self.require_active_media_source(session)?;
            let rows = self.context_source_messages(session)?;
            let snap = build(&previous, rows.len(), head.retired)?;
            let completed = observation
                .map(|observation| observation.completed(&snap.status))
                .transpose()?
                .flatten();
            if let Some(completed) = &completed {
                if let Some(existing) = previous.iter().find(|record| {
                    record
                        .seal
                        .as_ref()
                        .and_then(|seal| seal.completed_exchange.as_ref())
                        .is_some_and(|saved| saved.attempt_id() == completed.attempt_id())
                }) {
                    let observation = observation.context("问答尝试缺失")?;
                    let source = self.get_session(session)?.context("原问答会话不存在")?;
                    self.verify_exchange_start(observation, &source, &rows)?;
                    let seal = existing.seal.as_ref().context("原问答检查点缺失")?;
                    ensure!(
                        previous
                            .last()
                            .is_some_and(|last| last.snapshot.id == existing.snapshot.id)
                            && seal.completed_exchange.as_ref() == Some(completed)
                            && rows.len() == existing.snapshot.message_count
                            && snap.status == existing.snapshot.status
                            && snap.prompt_tokens == 0
                            && snap.completion_tokens == 0
                            && snap.checkpoint_ids.is_empty()
                            && seal.compaction_cycle == cycle_state,
                        "问答尝试已经收束，不能改绑新答复或重复推进历史"
                    );
                    existing.verify_prefix(
                        &source,
                        Some(&observation.start.generation.1),
                        &rows,
                    )?;
                    head.verify_exchange_predecessor(
                        session,
                        &previous[..previous.len() - 1],
                        observation.start.history.as_deref(),
                    )?;
                    completed.verify_rows(&existing.snapshot, &rows)?;
                    let (prompt_tokens, completion_tokens) = Self::turn_usage_delta(
                        self.active_turn_usage(session, head.retired)?,
                        previous.iter().map(|record| &record.snapshot),
                    )?;
                    ensure!(
                        prompt_tokens == 0 && completion_tokens == 0,
                        "问答原检查点后新增真实用量，不能由重复收束消费"
                    );
                    return Ok(existing.snapshot.clone());
                }
            }
            let sealed = validate_snapshot(&snap)?;
            ensure!(snap.session_id == session, "快照会话身份不符");
            ensure!(
                self.db
                    .get_bounded::<String>(RETIRED, &digest(&(session, &snap.id))?, 256)?
                    .is_none(),
                "已裁剪的轮次身份不可复用"
            );
            ensure!(
                snap.turn == previous.len() + 1
                    && previous
                        .last()
                        .is_none_or(|last| last.snapshot.message_count <= snap.message_count),
                "轮次不连续或游标倒退，禁止覆盖"
            );
            ensure!(
                sealed
                    || (cycle_state.is_none()
                        && head.base.is_none()
                        && previous.last().is_none_or(|last| last.seal.is_none())),
                "已受管的历史不能追加无证明的旧轮次"
            );
            ensure!(previous.len() < 8192, "轮次快照保留达到上限");
            let source = self.get_session(session)?;
            if sealed {
                let original = source.as_ref().context("原会话不存在，不能发布检查点")?;
                ensure!(
                    original.id == session
                        && original.archived_at.is_none()
                        && rows.len() == snap.message_count,
                    "会话或轮次消息游标在收束前变化"
                );
            }
            if let Some(completed) = &completed {
                let source = source.as_ref().context("原问答会话不存在")?;
                let observation = observation.context("问答尝试缺失")?;
                self.verify_exchange_start(observation, source, &rows)?;
                head.verify_exchange_predecessor(
                    session,
                    &previous,
                    observation.start.history.as_deref(),
                )?;
                ensure!(
                    completed.before()
                        >= previous.last().map_or_else(
                            || head.base.as_ref().map_or(0, |base| base.count),
                            |record| record.snapshot.message_count,
                        ),
                    "完整问答复用了前轮或分支继承的原文"
                );
                completed.verify_rows(&snap, &rows)?;
            }
            let instructions = source
                .as_ref()
                .and_then(|s| s.workspace.as_deref())
                .map(|project| {
                    instruction.prepare_checkpoint(session, project, &snap.id, Some(&rows))
                })
                .transpose()?
                .flatten();
            let projections = projection.prepare_checkpoint(session, &snap.id)?;
            let seal = if sealed {
                let source = source.context("原会话不存在")?;
                if let Some(state) = &cycle_state {
                    state.verify_source(self, &source, &head)?;
                    state.verify_summary(&source)?;
                }
                let history_domain = if cfg!(unix) {
                    self.registered_generation(&source)?
                        .map(|(_, history)| history)
                } else {
                    None
                };
                head.verify_prefix(&previous, &source, history_domain.as_ref(), &rows)?;
                ensure!(
                    history_domain.is_some() || (instructions.is_none() && projections.is_none()),
                    "原会话缺少受管检查点的来源证明"
                );
                Some(CheckpointSeal {
                    binding: session_source::binding(&source)?,
                    history_domain,
                    prefix: digest(&rows)?,
                    instruction: instructions.as_ref().map(|plan| plan.hash.clone()),
                    projection: projections.as_ref().map(|plan| plan.hash.clone()),
                    ledger: source.ledger,
                    rolling_summary: source.rolling_summary,
                    summary_upto: source.summary_upto,
                    summary_cursor: source.summary_cursor,
                    completed_exchange: completed,
                    compaction_cycle: cycle_state,
                })
            } else {
                None
            };
            let commit = seal
                .as_ref()
                .map(|seal| digest(&(&snap, seal)))
                .transpose()?;
            let record = StoredTurn {
                snapshot: snap,
                seal,
                commit,
            };
            let snap = &record.snapshot;
            head.manifest =
                head.manifest(session, previous.iter().chain(std::iter::once(&record)))?;
            let key = sanitize(&snap.id);
            let size = if cfg!(unix) {
                serde_json::to_vec(&record)?
            } else {
                serde_json::to_vec_pretty(&record)?
            }
            .len();
            ensure!(size <= MAX_TURN_BYTES, "轮次快照超过单条上限");
            let total = previous
                .iter()
                .try_fold(size as u64, |bytes, record| -> Result<u64> {
                    let key = sanitize(&record.snapshot.id);
                    let path = self.db.root().join(TURNS).join(format!("{key}.json"));
                    Ok(bytes.saturating_add(std::fs::symlink_metadata(path)?.len()))
                })?;
            ensure!(total <= 64 * 1024 * 1024, "轮次快照总量超过完整读取上限");
            ensure!(
                self.db
                    .get_bounded::<StoredTurn>(TURNS, &key, MAX_TURN_BYTES)?
                    .is_none(),
                "轮次文档已存在"
            );
            if !cfg!(unix) {
                // 未接耐久后端的平台仅维持默认关闭实验的原文档语义。
                ensure!(
                    instructions.is_none() && projections.is_none(),
                    "当前平台不支持耐久实验检查点"
                );
                self.db.put(TURNS, &key, &record)?;
                head.save(&self.db, session)?;
                if collect_refs && !snap.checkpoint_ids.is_empty() {
                    self.db
                        .rewrite_lines::<String>("turn_checkpoints", &snap.session_id, &[])?;
                }
                return Ok(record.snapshot);
            }
            publish_history(&self.db, &snap.session_id, "snapshot", snap.turn, || {
                instruction.publish_checkpoint(session, instructions)?;
                projection.publish_checkpoint(session, projections)?;
                self.db.put_durable(TURNS, &key, &record)?;
                head.save(&self.db, session)?;
                if collect_refs && !snap.checkpoint_ids.is_empty() {
                    self.db.rewrite_lines_durable::<String>(
                        "turn_checkpoints",
                        &snap.session_id,
                        &[],
                    )?;
                }
                Ok(())
            })?;
            Ok(record.snapshot)
        })();
        match result {
            Err(error) if collect_refs && !error.is::<TurnCommitUnconfirmed>() => {
                let barrier_confirmed = self.block_failed_turn_locked(session).is_ok();
                Err(error.context(TurnCommitUnconfirmed { barrier_confirmed }))
            }
            other => other,
        }
    }

    fn remove_turns(&self, later: &[TurnSnapshot]) -> Result<()> {
        for snap in later {
            let key = sanitize(&snap.id);
            if cfg!(unix) {
                self.db
                    .put_durable(RETIRED, &digest(&(&snap.session_id, &snap.id))?, &snap.id)?;
                self.db.delete_durable(TURNS, &key)?;
            } else {
                self.db
                    .put(RETIRED, &digest(&(&snap.session_id, &snap.id))?, &snap.id)?;
                self.db.delete(TURNS, &key)?;
            }
        }
        Ok(())
    }

    pub fn prune_turn_snapshots_after(&self, session: &str, turn: usize) -> Result<()> {
        let _messages = self.message_lock.lock();
        let _ledger = self.ledger_lock.lock();
        let (mut records, head) = self.stored_turns(session)?;
        let current_cycle = cycle::load(self, session, &records)?;
        if turn >= records.len() {
            return Ok(());
        }
        let later: Vec<_> = records.drain(turn..).rev().map(|r| r.snapshot).collect();
        let mut head = Self::trimmed_head(session, &records, &later, head)?;
        let cycle = cycle::prepare_trim(current_cycle, &head)?;
        cycle::bind_head(&mut head, cycle.as_ref())?;
        head.manifest = head.manifest(session, &records)?;
        let trim = || {
            cycle::publish(self, cycle.as_ref())?;
            self.remove_turns(&later)?;
            head.save(&self.db, session)
        };
        if cfg!(unix) {
            publish_history(&self.db, session, "prune", turn, trim)
        } else {
            trim()
        }
    }

    fn trimmed_head(
        session: &str,
        kept: &[StoredTurn],
        later: &[TurnSnapshot],
        mut head: TurnHead,
    ) -> Result<TurnHead> {
        let retired = &mut head.retired;
        for snap in later {
            retired.prompt = retired
                .prompt
                .checked_add(snap.prompt_tokens)
                .context("已归档输入用量溢出")?;
            retired.completion = retired
                .completion
                .checked_add(snap.completion_tokens)
                .context("已归档输出用量溢出")?;
        }
        head.lineage = Some(new_id());
        head.manifest = head.manifest(session, kept)?;
        Ok(head)
    }

    pub(crate) fn restore_turn(
        &self,
        source: &Session,
        turn: usize,
        fork: Option<&mut Session>,
    ) -> Result<HistoryResult> {
        let session = source.id.as_str();
        check_session_key(session)?;
        ensure!(
            source.archived_at.is_none()
                && source.collaboration_id.is_none()
                && (source.parent_session.is_none() || source.parent_upto.is_some()),
            "归档或委派私域不可独立恢复"
        );
        let generation = self.registered_generation(source)?;
        let projection = ProjectionStore::open(self)?;
        let instruction = InstructionStore::open(self)?;
        let mut projection = projection.history();
        let mut instruction = instruction.history();
        let _messages = self.message_lock.lock();
        let _ledger = self.ledger_lock.lock();
        let _usage = self.history_locks.usage.lock();
        self.check_session_binding(source)?;
        ensure!(
            self.registered_generation(source)? == generation,
            "等待历史恢复期间原会话已换代"
        );
        let mut current = self.get_session(session)?.context("原会话已删除")?;
        let target = fork
            .as_ref()
            .map_or(session, |branch| branch.id.as_str())
            .to_owned();
        if let Some(branch) = &fork {
            check_session_key(&target)?;
            self.require_active_media_source(&target)?;
            ensure!(
                self.get_session(&target)?.is_none()
                    && branch.parent_session.as_deref() == Some(session)
                    && branch.parent_upto == Some(turn)
                    && branch.workspace == source.workspace
                    && branch.memory_partition == source.memory_partition
                    && branch.group_id == source.group_id
                    && branch.group_type == source.group_type
                    && digest(&branch.group_snapshot)? == digest(&source.group_snapshot)?,
                "分支归属、项目或时点不符"
            );
            ensure!(
                self.context_source_messages(&target)?.is_empty()
                    && self.stored_turns(&target)?.0.is_empty()
                    && self.history_version(&target)?.is_none()
                    && cycle::load(self, &target, &[])?.is_none(),
                "分支目标已有历史，不可覆盖"
            );
        }
        let (mut records, head) = self.stored_turns(session)?;
        let current_cycle = cycle::load(self, session, &records)?;
        if let Some(state) = &current_cycle {
            state.verify_source(self, &current, &head)?;
            state.verify_summary(&current)?;
        }
        let selected = if turn == 0 {
            None
        } else {
            Some(records.get(turn - 1).with_context(|| {
                format!("轮次快照不存在: turn {turn}（该轮未落快照或已被裁剪）")
            })?)
        };
        let cursor = selected.map_or(0, |record| record.snapshot.message_count);
        let snapshot = selected.map(|record| record.snapshot.id.as_str());
        let seal = selected.and_then(|record| record.seal.as_ref());
        let messages = self.context_source_messages(session)?;
        let domain = generation.as_ref().map(|(_, history)| history);
        head.verify_prefix(&records, &current, domain, &messages)?;
        let prefix = messages
            .get(..cursor)
            .context("快照所需原消息缺失，不能复制短前缀")?;
        if let Some(record) = selected.filter(|_| turn != records.len()) {
            record.verify_prefix(&current, domain, &messages)?;
        }
        let instructions = instruction.prepare_restore(
            session,
            &target,
            current.workspace.as_deref(),
            snapshot,
            seal.map(|seal| &seal.instruction),
            Some(prefix),
        )?;
        let projections = projection.prepare_restore(
            session,
            &target,
            snapshot,
            seal.map(|seal| &seal.projection),
        )?;
        if instructions.is_some()
            || projections.is_some()
            || seal.is_some_and(|s| s.instruction.is_some() || s.projection.is_some())
        {
            ensure!(
                generation.is_some(),
                "旧来源缺少耐久代际，不能恢复受管检查点"
            );
            if let Some(project) = &current.workspace {
                crate::workspace::pinned(project)?;
            }
        }
        let is_fork = fork.is_some();
        let inherited = if is_fork
            && seal.is_some()
            && generation.is_some()
            && (source.parent_session.is_none()
                || head
                    .base
                    .as_ref()
                    .is_some_and(|base| base.inherited.is_some() || base.is_start()))
        {
            Some(self.completed_exchange_history_locked(session)?)
        } else {
            None
        };
        let restored_cycle = seal
            .and_then(|seal| seal.compaction_cycle.as_ref())
            .cloned();
        let restored = match fork {
            Some(branch) => branch,
            None => &mut current,
        };
        // 无私有检查点的旧记录只重建已知前缀，绝不借用父分支当前的任务证据或滚动摘要。
        restored.ledger = seal.map(|seal| seal.ledger.clone()).unwrap_or_default();
        restored.rolling_summary = seal.and_then(|seal| seal.rolling_summary.clone());
        restored.summary_upto = seal.and_then(|seal| seal.summary_upto);
        restored.summary_cursor = seal.and_then(|seal| seal.summary_cursor.clone());
        restored.updated_at = now_iso();
        ensure!(
            serde_json::to_vec(&restored)?.len() <= 2 * 1024 * 1024,
            "恢复会话元数据超限"
        );
        let later: Vec<_> = records
            .drain(turn..)
            .rev()
            .map(|record| record.snapshot)
            .collect();
        let archive = if !is_fork && cursor < messages.len() {
            self.prepare_archive(session, &messages[cursor..])?
        } else {
            Vec::new()
        };
        let archived = if is_fork {
            let branch = Self::branch_messages(session, &target, messages, cursor)?;
            let mut base = if turn == 0 {
                BranchBase::at_start(restored, String::new())?
            } else {
                BranchBase::capture(
                    restored,
                    &branch,
                    String::new(),
                    inherited
                        .as_ref()
                        .zip(records.last().map(|record| &record.snapshot)),
                )?
            };
            if restored_cycle.is_some() {
                cycle::verify_summary_boundary(restored, &branch)?;
            }
            let prepared = cycle::prepare_branch(
                restored,
                &base,
                &cycle::summary_version(restored)?,
                current_cycle.as_ref(),
                restored_cycle.as_ref(),
            )?;
            publish_history(&self.db, &target, "fork", turn, || {
                self.db
                    .rewrite_lines_durable("messages", &target, &branch)?;
                instruction.publish(instructions)?;
                projection.publish(projections)?;
                base.domain = self.publish_new_branch(restored)?;
                let mut head = TurnHead::empty();
                let cycle = prepared
                    .map(|plan| plan.bind(restored, base.domain.clone(), head.lineage.clone()))
                    .transpose()?;
                head.base = Some(base);
                cycle::publish(self, cycle.as_ref())?;
                cycle::bind_head(&mut head, cycle.as_ref())?;
                head.manifest = head.manifest(&target, &[])?;
                head.save(&self.db, &target)
            })?;
            0
        } else {
            let mut head = Self::trimmed_head(session, &records, &later, head)?;
            if turn == 0 && restored.parent_session.is_some() {
                let domain = domain.context("清空分支缺少历史身份")?;
                head.base = Some(BranchBase::at_start(restored, domain.clone())?);
            }
            let cycle = cycle::prepare_restore(
                restored,
                &head,
                &records,
                current_cycle.as_ref(),
                restored_cycle.as_ref(),
            )?;
            cycle::bind_head(&mut head, cycle.as_ref())?;
            head.manifest = head.manifest(session, &records)?;
            Self::turn_usage_delta(
                self.active_turn_usage(session, head.retired)?,
                records.iter().map(|r| &r.snapshot),
            )?;
            publish_history(&self.db, session, "undo", turn, || {
                let archived = self.truncate_locked(session, messages, cursor, archive)?;
                instruction.publish(instructions)?;
                projection.publish(projections)?;
                cycle::publish(self, cycle.as_ref())?;
                self.remove_turns(&later)?;
                head.save(&self.db, session)?;
                self.put_session_with_source_generation(restored, true)?;
                Ok(archived)
            })?
        };
        Ok(HistoryResult {
            cursor,
            archived,
            later,
        })
    }
}
