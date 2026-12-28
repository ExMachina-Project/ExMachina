use super::{authority::Authority, model::*};
use crate::store::PreparedCheckpoint;
use crate::{
    config::InstructionMemoryLimits,
    context_pruning::{digest, reference},
    fsdb::FsDb,
    store::Store,
    types::{new_id, now_iso, ChatMessage},
};
use anyhow::{ensure, Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, OnceLock},
};

#[derive(Debug, thiserror::Error)]
#[error("instruction_revision_conflict：指令或来源已变化，请显式重读")]
pub(crate) struct InstructionConflict;
#[derive(Debug, thiserror::Error)]
#[error("instruction_commit_unconfirmed：指令提交待核验，禁止自动重放；停写核验后显式重开宿主")]
pub(crate) struct InstructionCommitUnconfirmed;
pub(crate) const SESSION_START: &str = "instruction-session-start";
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Mode {
    pub enabled: bool,
    pub generation: String,
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Inheritance {
    parent: String,
    child: String,
    project: String,
    task_refs: BTreeSet<String>,
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Admission {
    session: String,
    project: String,
    message_id: String,
    source_version: String,
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Tombstone {
    session: String,
}
/// 领取凭证不随undo/fork/delete回滚；同一原文来源不能换根后再次自动提取。
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Attempt {
    project: String,
    source_version: String,
    id: String,
}
#[derive(Default)]
struct Coordination {
    closed: BTreeSet<String>,
}
pub(crate) struct InstructionStore {
    db: FsDb,
    coordination: Arc<Mutex<Coordination>>,
}
pub(crate) struct InstructionHistory<'a> {
    store: &'a InstructionStore,
    guard: parking_lot::MutexGuard<'a, Coordination>,
}
pub(crate) struct InstructionRestore {
    state: InstructionState,
    archive: Option<InstructionState>,
    start: Option<(String, InstructionState)>,
    admission: Admission,
}
impl InstructionRestore {
    /// 调用方已在同一事务核对旧快照和重建主键后的完整原文副本。
    pub(crate) fn remap_copied_messages(
        &mut self,
        original: &[ChatMessage],
        copies: &[ChatMessage],
    ) -> Result<()> {
        ensure!(
            self.archive.is_none() && original.len() == copies.len(),
            "指令检查点不是同一分支前缀"
        );
        let state = &mut self.state;
        let mut mapping = BTreeMap::new();
        let mut inputs = std::mem::take(&mut state.inputs);
        for (source, copy) in original.iter().zip(copies) {
            let Some(mut input) = inputs.remove(&source.id) else {
                continue;
            };
            let version = digest(&(&copy.id, &copy.role, &copy.agent_id, &copy.statements))?;
            if input.attempt_origin.is_none() {
                input.attempt_origin = Some(input.source_version.clone());
            }
            input.message_id = copy.id.clone();
            input.source_version = version;
            ensure!(
                !state.entries.contains_key(&source.id)
                    && !state.entries.contains_key(&copy.id)
                    && mapping.insert(&source.id, &copy.id).is_none()
                    && state.inputs.insert(copy.id.clone(), input).is_none(),
                "分支指令来源身份冲突"
            );
        }
        ensure!(inputs.is_empty(), "分支指令缺少对应的原文");
        for entry in state.entries.values_mut() {
            for reference in &mut entry.sources {
                let id = *mapping
                    .get(&reference.message_id)
                    .context("分支指令缺少原文映射")?;
                reference.message_id = id.clone();
                reference.source_version = state.inputs[id].source_version.clone();
            }
        }
        for event in &mut state.history {
            for id in &mut event.ids {
                if let Some(copy) = mapping.get(&*id) {
                    *id = (*copy).clone();
                }
            }
        }
        if !self.admission.message_id.is_empty() {
            let id = *mapping
                .get(&self.admission.message_id)
                .context("分支缺少指令接纳凭证")?;
            self.admission.message_id = id.clone();
            self.admission.source_version = state.inputs[id].source_version.clone();
        }
        state.validate(&state.session_id)?;
        state.verify_sources(copies)
    }
}

impl InstructionStore {
    pub(crate) fn open(store: &Store) -> Result<Self> {
        Self::open_root(store.root())
    }
    pub(crate) fn open_root(root: impl AsRef<std::path::Path>) -> Result<Self> {
        let root = root.as_ref().canonicalize()?;
        static COORDINATORS: OnceLock<Mutex<BTreeMap<PathBuf, Arc<Mutex<Coordination>>>>> =
            OnceLock::new();
        let coordination = COORDINATORS
            .get_or_init(Default::default)
            .lock()
            .entry(root.clone())
            .or_default()
            .clone();
        Ok(Self {
            db: FsDb::open(root)?,
            coordination,
        })
    }
    fn mode_unlocked(&self) -> Result<Mode> {
        let mode = self
            .db
            .get_bounded::<Mode>("instruction_memory_policy", "mode", 4096)?
            .unwrap_or_else(|| Mode {
                enabled: false,
                generation: "disabled".into(),
            });
        reference(&mode.generation)?;
        Ok(mode)
    }
    pub(crate) fn mode(&self) -> Result<Mode> {
        let guard = self.coordination.lock();
        ensure!(
            !guard.closed.contains("policy"),
            InstructionCommitUnconfirmed
        );
        self.mode_unlocked()
    }
    pub(crate) fn configure(&self, enabled: bool) -> Result<()> {
        let mut guard = self.coordination.lock();
        ensure!(
            !guard.closed.contains("policy"),
            InstructionCommitUnconfirmed
        );
        let old = self.mode_unlocked()?;
        if old.enabled == enabled {
            return Ok(());
        }
        let mode = Mode {
            enabled,
            generation: new_id(),
        };
        if self
            .db
            .put_durable("instruction_memory_policy", "mode", &mode)
            .is_err()
        {
            guard.closed.insert("policy".into());
            return Err(InstructionCommitUnconfirmed.into());
        }
        Ok(())
    }
    fn read_unlocked(&self, session: &str, project: &str, mode: &Mode) -> Result<InstructionState> {
        reference(session)?;
        crate::store::ensure_history_ready(&self.db, session)?;
        ensure!(
            self.db
                .get_bounded::<Tombstone>("instruction_tombstones", session, 4096)?
                .is_none(),
            "会话指令已删除，不能重新激活"
        );
        let saved = self.db.get_bounded::<InstructionState>(
            "instruction_memories",
            session,
            MAX_STATE_BYTES,
        )?;
        let mut state =
            saved.unwrap_or_else(|| InstructionState::empty(session, project, &mode.generation));
        state.validate(session)?;
        ensure!(state.project == project, "指令账本冻结项目不符");
        self.merge_attempts(&mut state)?;
        if let Some(admission) =
            self.db
                .get_bounded::<Admission>("instruction_admissions", session, 4096)?
        {
            ensure!(
                state.revision > 0
                    && admission.session == session
                    && admission.project == project
                    && ((admission.message_id.is_empty()
                        && admission.source_version.is_empty()
                        && state.inputs.is_empty())
                        || state
                            .inputs
                            .get(&admission.message_id)
                            .is_some_and(|input| input.source_version == admission.source_version)),
                InstructionCommitUnconfirmed
            );
        }
        Ok(state)
    }
    fn merge_attempts(&self, state: &mut InstructionState) -> Result<()> {
        let project = state.project.as_str();
        for input in state.inputs.values_mut() {
            let origin = input.attempt_key();
            if let Some(attempt) = self.db.get_bounded::<Attempt>(
                "instruction_attempts",
                &digest(&(project, origin))?,
                4096,
            )? {
                reference(&attempt.id)?;
                ensure!(
                    attempt.project == project
                        && attempt.source_version == origin
                        && input.attempt.as_ref().is_none_or(|id| id == &attempt.id),
                    InstructionCommitUnconfirmed
                );
                input.attempt = Some(attempt.id);
            }
        }
        Ok(())
    }
    pub(crate) fn read(&self, session: &str, project: &str) -> Result<InstructionState> {
        let guard = self.coordination.lock();
        ensure!(
            !guard.closed.contains("policy") && !guard.closed.contains(session),
            InstructionCommitUnconfirmed
        );
        self.read_unlocked(session, project, &self.mode_unlocked()?)
    }
    fn prepare(
        state: &mut InstructionState,
        actor: &str,
        action: &str,
        ids: Vec<String>,
    ) -> Result<()> {
        ensure!(
            state.history.len() < MAX_HISTORY,
            "指令历史保留已满，不删除审计继续"
        );
        state.revision = state.revision.checked_add(1).context("指令版本耗尽")?;
        state.history.push(Event {
            id: new_id(),
            revision: state.revision,
            action: action.into(),
            actor: actor.into(),
            ids,
            at: now_iso(),
        });
        state.validate(&state.session_id)
    }
    fn publish(&self, guard: &mut Coordination, state: &InstructionState) -> Result<()> {
        self.publish_checked(guard, state, &|| Ok(()), true)
    }
    fn checked_write(
        &self,
        guard: &mut Coordination,
        session: &str,
        partial: bool,
        result: Result<()>,
    ) -> Result<()> {
        match result {
            Ok(()) => Ok(()),
            Err(error) if !partial && error.is::<crate::fsdb::DurableWriteRejected>() => Err(error),
            Err(error) => {
                guard.closed.insert(session.into());
                Err(error.context(InstructionCommitUnconfirmed))
            }
        }
    }
    fn publish_checked(
        &self,
        guard: &mut Coordination,
        state: &InstructionState,
        current: &dyn Fn() -> Result<()>,
        partial: bool,
    ) -> Result<()> {
        self.checked_write(
            guard,
            &state.session_id,
            partial,
            self.db
                .put_durable_checked("instruction_memories", &state.session_id, state, current),
        )
    }
    fn save(
        &self,
        guard: &mut Coordination,
        state: &mut InstructionState,
        actor: &str,
        action: &str,
        ids: Vec<String>,
    ) -> Result<()> {
        self.seed_start(guard, state)?;
        Self::prepare(state, actor, action, ids)?;
        self.publish(guard, state)
    }
    fn seed_start(&self, guard: &mut Coordination, state: &InstructionState) -> Result<bool> {
        self.seed_start_checked(guard, state, &|| Ok(()))
    }
    fn seed_start_checked(
        &self,
        guard: &mut Coordination,
        state: &InstructionState,
        current: &dyn Fn() -> Result<()>,
    ) -> Result<bool> {
        if state.revision != 0 {
            return Ok(false);
        }
        let key = digest(&(&state.session_id, SESSION_START))?;
        let empty = InstructionState::empty(&state.session_id, &state.project, &state.generation);
        if let Some(existing) = self.db.get_bounded::<InstructionState>(
            "instruction_checkpoints",
            &key,
            MAX_STATE_BYTES,
        )? {
            ensure!(
                digest(&existing)? == digest(&empty)?,
                "原会话起点已冻结，不能覆盖"
            );
            return Ok(false);
        }
        self.checked_write(
            guard,
            &state.session_id,
            false,
            self.db
                .put_durable_checked("instruction_checkpoints", &key, &empty, current),
        )?;
        Ok(true)
    }
    pub(crate) fn accept_during(
        &self,
        message: &ChatMessage,
        authority: Authority,
        persist: impl FnOnce(super::service::InputPersistence) -> Result<()>,
    ) -> Result<()> {
        authority.require_live_admission()?;
        authority.check_source(message)?;
        let mut guard = self.coordination.lock();
        let mode = self.mode_unlocked()?;
        ensure!(
            !guard.closed.contains("policy") && !guard.closed.contains(&authority.session),
            InstructionCommitUnconfirmed
        );
        if !mode.enabled {
            return persist(super::service::InputPersistence::Append { durable: false });
        }
        let mut state = self.read_unlocked(&authority.session, &authority.project, &mode)?;
        ensure!(!state.closed, "会话指令已关闭，不能隐式重新启用");
        let text = message
            .statements
            .iter()
            .map(|statement| statement.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let source_version = digest(&(
            &message.id,
            &message.role,
            &message.agent_id,
            &message.statements,
        ))?;
        if let Some(existing) = state.inputs.get(&message.id) {
            // binding不序列化：幂等比较的是已保存提出者元数据，不把旧记录的
            // 空binding与本次宿主凭证直接作结构相等；执行权仍由上方独立检查。
            ensure!(
                existing.source_version == source_version
                    && digest(&existing.authority)? == digest(&authority)?
                    && existing.text == text,
                "指令输入幂等归属冲突"
            );
            return persist(super::service::InputPersistence::VerifyExisting);
        }
        // 已知超限在原消息接纳之前拒绝；不把可预检失败写成永久未知屏障。
        ensure!(
            !text.trim().is_empty() && text.chars().count() <= 32_768,
            "可信指令输入超过完整保留上限"
        );
        ensure!(
            state.inputs.len() < MAX_INPUTS
                && state
                    .inputs
                    .values()
                    .filter(|input| !input.processed)
                    .map(|input| input.text.chars().count())
                    .sum::<usize>()
                    .saturating_add(text.chars().count())
                    <= 65_536,
            "未提取原输入超过保护保留上限，不能丢弃后继续"
        );
        let actor = authority.actor.clone();
        state.inputs.insert(
            message.id.clone(),
            Input {
                attempt_origin: None,
                message_id: message.id.clone(),
                source_version: source_version.clone(),
                authority: authority.clone(),
                text,
                task_ref: state.task_ref.clone(),
                generation: mode.generation,
                order: state.revision.checked_add(1).context("指令版本耗尽")?,
                processed: false,
                attempt: None,
            },
        );
        self.seed_start(&mut guard, &state)?;
        Self::prepare(
            &mut state,
            &actor,
            "input_accepted",
            vec![message.id.clone()],
        )?;
        // 先记录接纳屏障；超限、存储失败或崩溃后不能把已接纳输入当作从未到达。
        let admission = Admission {
            session: authority.session.clone(),
            project: authority.project.clone(),
            message_id: message.id.clone(),
            source_version: source_version.clone(),
        };
        if self
            .db
            .put_durable("instruction_admissions", &authority.session, &admission)
            .is_err()
        {
            guard.closed.insert(authority.session.clone());
            return Err(InstructionCommitUnconfirmed.into());
        }
        // 回调仅能持久原消息，不能await或反向获取指令锁。
        // 崩溃/失败后admission仍在，不允许压缩后假装输入从未到达。
        if persist(super::service::InputPersistence::Append { durable: true }).is_err() {
            guard.closed.insert(authority.session.clone());
            return Err(InstructionCommitUnconfirmed.into());
        }
        self.publish(&mut guard, &state)
    }
    /// 领取后不重试本输入，失败不前移processed；它仍以完整原文保护。
    pub(crate) fn mark_attempt(
        &self,
        session: &str,
        project: &str,
        revision: u64,
        input: &str,
        attempt: &str,
    ) -> Result<InstructionState> {
        let mut guard = self.coordination.lock();
        let mode = self.mode_unlocked()?;
        ensure!(
            mode.enabled && !guard.closed.contains(session) && !guard.closed.contains("policy"),
            InstructionCommitUnconfirmed
        );
        let mut state = self.read_unlocked(session, project, &mode)?;
        ensure!(
            state.revision == revision && state.generation == mode.generation && !state.closed,
            InstructionConflict
        );
        let source = state.inputs.get_mut(input).context("原指令输入不存在")?;
        ensure!(
            !source.processed && source.attempt.is_none(),
            InstructionConflict
        );
        reference(attempt)?;
        let key = digest(&(project, source.attempt_key()))?;
        let record = Attempt {
            project: project.into(),
            source_version: source.attempt_key().to_owned(),
            id: attempt.into(),
        };
        source.attempt = Some(attempt.into());
        Self::prepare(
            &mut state,
            "host",
            "extraction_reserved",
            vec![input.into()],
        )?;
        if self
            .db
            .put_durable("instruction_attempts", &key, &record)
            .is_err()
        {
            guard.closed.insert(session.into());
            return Err(InstructionCommitUnconfirmed.into());
        }
        self.publish(&mut guard, &state)?;
        Ok(state)
    }
    pub(crate) fn apply_explicit_input(
        &self,
        session: &str,
        project: &str,
        revision: u64,
        input_id: &str,
        limits: &InstructionMemoryLimits,
    ) -> Result<bool> {
        let mut guard = self.coordination.lock();
        let mode = self.mode_unlocked()?;
        ensure!(
            mode.enabled && !guard.closed.contains(session) && !guard.closed.contains("policy"),
            InstructionCommitUnconfirmed
        );
        let mut state = self.read_unlocked(session, project, &mode)?;
        ensure!(
            state.revision == revision && state.generation == mode.generation && !state.closed,
            InstructionConflict
        );
        let input = state.inputs.get(input_id).context("原指令输入不存在")?;
        ensure!(
            !input.processed && input.attempt.is_none(),
            InstructionConflict
        );
        if let Some(id) = explicit_revocation(&state, input) {
            let actor = input.authority.actor.clone();
            let entry = state.entries.get_mut(&id).context("原指令已变化")?;
            entry.status = InstructionStatus::Revoked;
            entry.revision = state.revision.checked_add(1).context("指令版本耗尽")?;
            entry.evidence.push(format!("user-revoked:{input_id}"));
            state
                .inputs
                .get_mut(input_id)
                .context("原指令输入不存在")?
                .processed = true;
            self.save(
                &mut guard,
                &mut state,
                &actor,
                "explicit_revocation",
                vec![id, input_id.into()],
            )?;
            return Ok(true);
        }
        let Some((old_id, text, start, end)) = explicit_revision(&state, input) else {
            return Ok(false);
        };
        let old = state.entries.get(&old_id).context("原指令已变化")?.clone();
        let actor = input.authority.actor.clone();
        let mut entry = old.clone();
        entry.id = format!("i-{}", new_id());
        entry.text = text;
        entry.revision = state.revision.checked_add(1).context("指令版本耗尽")?;
        entry.sources = vec![Source {
            message_id: input_id.into(),
            source_version: input.source_version.clone(),
            start,
            end,
        }];
        entry.evidence.clear();
        entry.pinned = false;
        if restrictive(&entry.text) {
            entry.scope = InstructionScope::Session;
            entry.kind = InstructionKind::Prohibition;
        }
        if old.pinned {
            entry.status = InstructionStatus::Clarification;
            entry.supersedes = None;
        } else {
            entry.status = InstructionStatus::Active;
            entry.supersedes = Some(old_id.clone());
            let previous = state.entries.get_mut(&old_id).context("原指令已变化")?;
            previous.status = InstructionStatus::Superseded;
            previous.revision = entry.revision;
        }
        let ids = vec![old_id, entry.id.clone(), input_id.into()];
        state.entries.insert(entry.id.clone(), entry);
        state
            .inputs
            .get_mut(input_id)
            .context("原指令输入不存在")?
            .processed = true;
        state.check_limits(limits)?;
        self.save(
            &mut guard,
            &mut state,
            &actor,
            if old.pinned {
                "pinned_clarification"
            } else {
                "explicit_revision"
            },
            ids,
        )?;
        Ok(true)
    }
    #[allow(
        clippy::too_many_arguments,
        reason = "The commit checks the original session, project, revision, input and attempt before accepting suggestions."
    )]
    pub(crate) fn finish(
        &self,
        session: &str,
        project: &str,
        revision: u64,
        input_id: &str,
        attempt: &str,
        suggestions: &[Suggestion],
        limits: &InstructionMemoryLimits,
    ) -> Result<InstructionState> {
        let mut guard = self.coordination.lock();
        let mode = self.mode_unlocked()?;
        ensure!(
            mode.enabled && !guard.closed.contains(session) && !guard.closed.contains("policy"),
            InstructionCommitUnconfirmed
        );
        let mut state = self.read_unlocked(session, project, &mode)?;
        ensure!(
            state.revision == revision && state.generation == mode.generation && !state.closed,
            InstructionConflict
        );
        let input = state.inputs.get(input_id).context("原指令输入不存在")?;
        ensure!(
            !input.processed && input.attempt.as_deref() == Some(attempt),
            InstructionConflict
        );
        let mut entries = validate_suggestions(input, suggestions, limits)?;
        let mut ids = Vec::new();
        for entry in &mut entries {
            ensure!(
                !state.entries.contains_key(&entry.id),
                "指令提取不能覆盖人工记录"
            );
            let duplicate = state
                .active()
                .find(|old| {
                    old.actor == entry.actor
                        && old.scope == entry.scope
                        && old.kind == entry.kind
                        && old.text == entry.text
                })
                .map(|old| old.id.clone());
            if let Some(id) = duplicate {
                let old = state.entries.get_mut(&id).context("原指令已变化")?;
                if !old.pinned {
                    let extra: Vec<_> = entry
                        .sources
                        .iter()
                        .filter(|source| !old.sources.contains(source))
                        .cloned()
                        .collect();
                    ensure!(
                        old.sources.len().saturating_add(extra.len()) <= 32,
                        "重复要求来源保留已满；继续保护原输入"
                    );
                    old.sources.extend(extra);
                    // 重述也是新用户输入，旧验收不能把它当作此前已验收的版本。
                    old.revision = state.revision.checked_add(1).context("指令版本耗尽")?;
                }
                ids.push(id);
                continue;
            }
            ensure!(state.entries.len() < 256, "指令历史条目已满");
            if state.active().any(|old| requires_clarification(old, entry)) {
                entry.status = InstructionStatus::Clarification;
            }
            entry.revision = state.revision.checked_add(1).context("指令版本耗尽")?;
            ids.push(entry.id.clone());
            state.entries.insert(entry.id.clone(), entry.clone());
        }
        state
            .inputs
            .get_mut(input_id)
            .context("原输入消失")?
            .processed = true;
        state.check_limits(limits)?;
        self.save(&mut guard, &mut state, "host", "extracted", ids)?;
        Ok(state)
    }
    pub(crate) fn synchronize_tasks(
        &self,
        expected: &InstructionState,
        completions: &super::lifecycle::Completions,
    ) -> Result<()> {
        let mut guard = self.coordination.lock();
        let mode = self.mode_unlocked()?;
        ensure!(
            mode.enabled
                && !guard.closed.contains("policy")
                && !guard.closed.contains(&expected.session_id),
            InstructionCommitUnconfirmed
        );
        let mut state = self.read_unlocked(&expected.session_id, &expected.project, &mode)?;
        ensure!(
            state.version()? == expected.version()?
                && !state.closed
                && state.generation == mode.generation,
            InstructionConflict
        );
        let pending: BTreeSet<_> = state
            .inputs
            .values()
            .filter(|input| !input.processed)
            .map(|input| input.task_ref.clone())
            .collect();
        let mut ids = Vec::new();
        for entry in state.entries.values_mut() {
            let InstructionScope::Task { task_ref } = &entry.scope else {
                continue;
            };
            let Some(completion) = completions.get(task_ref) else {
                continue;
            };
            let marker = completion.as_ref().map(|proof| {
                format!(
                    "{}{version}",
                    super::lifecycle::ACCEPTED,
                    version = proof.version
                )
            });
            let auto_completed = entry.status == InstructionStatus::Completed
                && entry
                    .evidence
                    .iter()
                    .any(|evidence| evidence.starts_with(super::lifecycle::ACCEPTED));
            if auto_completed
                && marker
                    .as_ref()
                    .is_some_and(|marker| entry.evidence.contains(marker))
            {
                continue;
            }
            if auto_completed {
                ensure!(
                    !entry.pinned,
                    "固定条目的任务验收证据已失效；请人工核对，不发送缺约束请求"
                );
                entry.status = InstructionStatus::Clarification;
            }
            if !entry.pinned
                && matches!(
                    entry.status,
                    InstructionStatus::Active | InstructionStatus::Clarification
                )
                && !pending.contains(task_ref)
            {
                if let Some(proof) = completion.as_ref().filter(|proof| {
                    proof.actor == entry.actor && entry.revision <= proof.instruction_revision
                }) {
                    entry.status = InstructionStatus::Completed;
                    entry
                        .evidence
                        .retain(|evidence| !evidence.starts_with(super::lifecycle::ACCEPTED));
                    entry
                        .evidence
                        .push(format!("{}{}", super::lifecycle::ACCEPTED, proof.version));
                }
            }
            if auto_completed || entry.status == InstructionStatus::Completed {
                entry.revision = state.revision.checked_add(1).context("指令版本耗尽")?;
                ids.push(entry.id.clone());
            }
        }
        if !ids.is_empty() {
            self.save(
                &mut guard,
                &mut state,
                "host",
                "task_acceptance_checked",
                ids,
            )?;
        }
        Ok(())
    }
    pub(crate) fn control(
        &self,
        authority: &Authority,
        body: &ControlRequest,
        verify: impl FnOnce(&InstructionState) -> Result<String>,
        manual: Option<&ChatMessage>,
        limits: &InstructionMemoryLimits,
        persist_manual: impl FnOnce(&ChatMessage) -> Result<()>,
    ) -> Result<InstructionState> {
        self.control_checked(
            authority,
            body,
            verify,
            manual,
            limits,
            persist_manual,
            &|| Ok(()),
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn control_checked(
        &self,
        authority: &Authority,
        body: &ControlRequest,
        verify: impl FnOnce(&InstructionState) -> Result<String>,
        manual: Option<&ChatMessage>,
        limits: &InstructionMemoryLimits,
        persist_manual: impl FnOnce(&ChatMessage) -> Result<()>,
        current: &dyn Fn() -> Result<()>,
    ) -> Result<InstructionState> {
        authority.require_live_admission()?;
        let mut guard = self.coordination.lock();
        let mode = self.mode_unlocked()?;
        ensure!(
            !guard.closed.contains("policy") && !guard.closed.contains(&authority.session),
            InstructionCommitUnconfirmed
        );
        current()?;
        let mut state = self.read_unlocked(&authority.session, &authority.project, &mode)?;
        ensure!(
            state.revision == body.expected_revision,
            InstructionConflict
        );
        let head = verify(&state)?;
        let next = state.revision.checked_add(1).context("指令版本耗尽")?;
        let action = serde_json::to_value(&body.command)?
            .get("action")
            .and_then(serde_json::Value::as_str)
            .context("缺少指令动作")?
            .to_string();
        let mut ids = Vec::new();
        match &body.command {
            InstructionControl::Reconcile {
                input_head,
                keep_ids,
                keep_input_ids,
            } => {
                ensure!(
                    mode.enabled
                        && input_head == &head
                        && keep_ids.len() <= 64
                        && keep_ids.iter().collect::<BTreeSet<_>>().len() == keep_ids.len()
                        && keep_input_ids.len() <= MAX_INPUTS
                        && keep_input_ids.iter().collect::<BTreeSet<_>>().len()
                            == keep_input_ids.len(),
                    InstructionConflict
                );
                ensure!(
                    keep_ids.iter().all(|id| state.entries.contains_key(id)),
                    "核对引用不在原账本"
                );
                ensure!(
                    keep_input_ids
                        .iter()
                        .all(|id| state.inputs.get(id).is_some_and(|input| !input.processed)),
                    "核对待处理输入引用无效"
                );
                ensure!(
                    state
                        .entries
                        .values()
                        .all(|entry| entry.actor == authority.actor
                            || (keep_ids.contains(&entry.id)
                                == matches!(
                                    entry.status,
                                    InstructionStatus::Active | InstructionStatus::Clarification
                                ))),
                    "重新核对不能撤销或恢复另一提出者的要求"
                );
                for input in state.inputs.values_mut().filter(|input| !input.processed) {
                    ensure!(
                        input.authority.actor == authority.actor
                            || keep_input_ids.contains(&input.message_id),
                        "不能丢弃另一提出者尚未提取的要求"
                    );
                    if keep_input_ids.contains(&input.message_id) {
                        input.generation = mode.generation.clone();
                    } else {
                        input.processed = true;
                    }
                    ids.push(input.message_id.clone());
                }
                for entry in state.entries.values_mut() {
                    if entry.actor != authority.actor {
                        continue;
                    }
                    // 只恢复用户逐项选择，不把关闭期间旧记录自动复活。
                    if keep_ids.contains(&entry.id) {
                        entry.status = InstructionStatus::Active;
                    } else if matches!(
                        entry.status,
                        InstructionStatus::Active | InstructionStatus::Clarification
                    ) {
                        entry.status = InstructionStatus::Revoked;
                    }
                    entry.revision = next;
                    ids.push(entry.id.clone());
                }
                state.generation = mode.generation;
                state.closed = false;
            }
            InstructionControl::BeginTask { task_ref } => {
                reference(task_ref)?;
                ensure!(!state.closed, "会话已关闭，请先显式核对重开");
                state.task_ref = task_ref.clone();
            }
            InstructionControl::BindTask { id, task_ref } => {
                reference(task_ref)?;
                let entry = state.entries.get_mut(id).context("原指令不存在")?;
                ensure!(
                    entry.actor == authority.actor && !entry.pinned,
                    "只能重新归属本人未固定的任务级要求"
                );
                ensure!(
                    matches!(entry.scope, InstructionScope::Task { .. }),
                    "会话级限制不能通过关联任务被自动清除"
                );
                entry.scope = InstructionScope::Task {
                    task_ref: task_ref.clone(),
                };
                entry.revision = next;
                ids.push(id.clone());
            }
            InstructionControl::CloseSession => {
                state.closed = true;
            }
            InstructionControl::DiscardInput { message_id } => {
                let input = state
                    .inputs
                    .get_mut(message_id)
                    .context("待处理原输入不存在")?;
                ensure!(
                    input.authority.actor == authority.actor && !input.processed,
                    "只能明确撤销本人尚未提取的原输入要求"
                );
                input.processed = true;
                ids.push(message_id.clone());
            }
            InstructionControl::EndTask { task_ref } => {
                reference(task_ref)?;
                ensure!(
                    !state
                        .inputs
                        .values()
                        .any(|input| !input.processed && input.task_ref == *task_ref),
                    "本任务仍有未提取要求，可能包含会话级禁令；请先核对，不能以任务结束丢弃原输入"
                );
                ensure!(state.active().any(|entry| matches!(&entry.scope, InstructionScope::Task { task_ref: task } if task == task_ref))
                    || &state.task_ref == task_ref, "不存在此原任务作用域");
                for entry in state.entries.values_mut() {
                    if matches!(&entry.scope, InstructionScope::Task { task_ref: task } if task == task_ref)
                        && matches!(
                            entry.status,
                            InstructionStatus::Active | InstructionStatus::Clarification
                        )
                    {
                        // 显式用户结束可完成本人的任务项；其他主体要求仍保留。
                        ensure!(
                            entry.actor == authority.actor,
                            "不能以结束任务解除另一提出者的要求"
                        );
                        entry.status = InstructionStatus::Completed;
                        entry
                            .evidence
                            .retain(|evidence| !evidence.starts_with(super::lifecycle::ACCEPTED));
                        entry
                            .evidence
                            .push(format!("user-ended:{}", authority.actor));
                        entry.revision = next;
                        ids.push(entry.id.clone());
                    }
                }
                if state.task_ref == *task_ref {
                    state.task_ref = format!("task-{}", new_id());
                }
            }
            command => {
                let id = match command {
                    InstructionControl::Pin { id }
                    | InstructionControl::Unpin { id }
                    | InstructionControl::Revoke { id }
                    | InstructionControl::Restore { id }
                    | InstructionControl::Revise { id, .. } => id,
                    _ => unreachable!(),
                };
                let old = state.entries.get(id).context("原指令不存在")?.clone();
                ensure!(
                    old.actor == authority.actor,
                    "不能修改另一提出者的要求；需要其本人或显式移交"
                );
                match command {
                    InstructionControl::Revise { text, .. } => {
                        ensure!(
                            !text.trim().is_empty()
                                && text.chars().count() <= limits.max_entry_chars,
                            "修订文本为空或超限"
                        );
                        let message = manual.context("修订缺少已持久接纳的用户原文")?;
                        authority.check_source(message)?;
                        ensure!(
                            message.statements.len() == 1 && message.statements[0].text == *text,
                            "修订原文不符"
                        );
                        let version = digest(&(
                            &message.id,
                            &message.role,
                            &message.agent_id,
                            &message.statements,
                        ))?;
                        ensure!(state.inputs.len() < MAX_INPUTS, "指令输入保留已满");
                        state.inputs.insert(
                            message.id.clone(),
                            Input {
                                attempt_origin: None,
                                message_id: message.id.clone(),
                                source_version: version.clone(),
                                authority: authority.clone(),
                                text: text.clone(),
                                task_ref: state.task_ref.clone(),
                                generation: mode.generation.clone(),
                                order: next,
                                processed: true,
                                attempt: None,
                            },
                        );
                        let mut replacement = old.clone();
                        replacement.id = format!("i-{}", new_id());
                        replacement.text = text.clone();
                        replacement.status = InstructionStatus::Active;
                        replacement.evidence.clear();
                        if restrictive(text)
                            || matches!(
                                replacement.kind,
                                InstructionKind::Prohibition | InstructionKind::Emphasis
                            )
                        {
                            replacement.scope = InstructionScope::Session;
                        }
                        replacement.revision = next;
                        replacement.supersedes = Some(id.clone());
                        replacement.sources = vec![Source {
                            message_id: message.id.clone(),
                            source_version: version,
                            start: 0,
                            end: text.chars().count(),
                        }];
                        ids.push(replacement.id.clone());
                        state.entries.insert(replacement.id.clone(), replacement);
                        state.entries.get_mut(id).context("原指令消失")?.status =
                            InstructionStatus::Superseded;
                    }
                    _ => {
                        let entry = state.entries.get_mut(id).context("原指令消失")?;
                        match command {
                            InstructionControl::Pin { .. } => entry.pinned = true,
                            InstructionControl::Unpin { .. } => entry.pinned = false,
                            InstructionControl::Revoke { .. } => {
                                entry.status = InstructionStatus::Revoked
                            }
                            InstructionControl::Restore { .. } => {
                                entry.status = InstructionStatus::Active;
                                entry.evidence.retain(|evidence| {
                                    !evidence.starts_with(super::lifecycle::ACCEPTED)
                                });
                            }
                            _ => unreachable!(),
                        }
                    }
                }
                state.entries.get_mut(id).context("原指令消失")?.revision = next;
                ids.push(id.clone());
            }
        }
        state.check_limits(limits)?;
        current()?;
        let mut partial = self.seed_start_checked(&mut guard, &state, current)?;
        Self::prepare(&mut state, &authority.actor, &action, ids)?;
        if let Some(message) = manual {
            let admission = Admission {
                session: authority.session.clone(),
                project: authority.project.clone(),
                message_id: message.id.clone(),
                source_version: digest(&(
                    &message.id,
                    &message.role,
                    &message.agent_id,
                    &message.statements,
                ))?,
            };
            self.checked_write(
                &mut guard,
                &authority.session,
                partial,
                self.db.put_durable_checked(
                    "instruction_admissions",
                    &authority.session,
                    &admission,
                    current,
                ),
            )?;
            partial = true;
            if persist_manual(message).is_err() {
                guard.closed.insert(authority.session.clone());
                return Err(InstructionCommitUnconfirmed.into());
            }
        }
        self.publish_checked(&mut guard, &state, current, partial)?;
        Ok(state)
    }
    pub(crate) fn inherit(
        &self,
        store: &Store,
        parent: &str,
        child: &str,
        task_refs: BTreeSet<String>,
    ) -> Result<()> {
        reference(parent)?;
        reference(child)?;
        ensure!(
            task_refs.len() <= 64 && parent != child,
            "子执行指令作用域过大或循环"
        );
        for task in &task_refs {
            reference(task)?;
        }
        let parent_session = store.get_session(parent)?.context("委派原会话不存在")?;
        let child_session = store.get_session(child)?.context("子执行会话不存在")?;
        ensure!(
            child_session.parent_session.as_deref() == Some(parent)
                && child_session.parent_upto.is_none()
                && child_session.workspace == parent_session.workspace,
            "不能绑定其他父会话或不同项目指令"
        );
        let project = parent_session.workspace.context("委派原项目未冻结")?;
        let mut guard = self.coordination.lock();
        ensure!(
            !guard.closed.contains(parent)
                && !guard.closed.contains(child)
                && !guard.closed.contains("policy"),
            InstructionCommitUnconfirmed
        );
        let inheritance = Inheritance {
            parent: parent.into(),
            child: child.into(),
            project,
            task_refs,
        };
        if let Some(existing) =
            self.db
                .get_bounded::<Inheritance>("instruction_inheritance", child, 16 * 1024)?
        {
            ensure!(
                digest(&existing)? == digest(&inheritance)?,
                "子执行指令绑定不可扩大或改绑"
            );
            return Ok(());
        }
        if self
            .db
            .put_durable("instruction_inheritance", child, &inheritance)
            .is_err()
        {
            guard.closed.insert(child.into());
            return Err(InstructionCommitUnconfirmed.into());
        }
        Ok(())
    }
    pub(crate) fn history(&self) -> InstructionHistory<'_> {
        InstructionHistory {
            store: self,
            guard: self.coordination.lock(),
        }
    }
    #[cfg(test)]
    pub(crate) fn checkpoint(&self, session: &str, project: &str, snapshot: &str) -> Result<()> {
        let mut history = self.history();
        let plan = history.prepare_checkpoint(session, project, snapshot, None)?;
        history.publish_checkpoint(session, plan)
    }
    #[cfg(test)]
    pub(crate) fn restore(
        &self,
        source: &str,
        target: &str,
        project: &str,
        snapshot: Option<&str>,
    ) -> Result<()> {
        let mut history = self.history();
        let plan = history.prepare_restore(source, target, Some(project), snapshot, None, None)?;
        history.publish(plan)
    }
    /// 先撤销注入资格，再清理正文；未知清理不允许恢复成可用空账本。
    /// 不删除共同根预算或未知维护预留，也不把删除当作任务验收。
    pub(crate) fn delete_session(&self, session: &str) -> Result<()> {
        reference(session)?;
        let mut guard = self.coordination.lock();
        let exists = self
            .db
            .get_bounded::<InstructionState>("instruction_memories", session, MAX_STATE_BYTES)?
            .is_some()
            || self
                .db
                .get_bounded::<Inheritance>("instruction_inheritance", session, 16 * 1024)?
                .is_some()
            || self
                .db
                .get_bounded::<Admission>("instruction_admissions", session, 4096)?
                .is_some()
            || self
                .db
                .get_bounded::<Tombstone>("instruction_tombstones", session, 4096)?
                .is_some();
        // 旧轮次可能只留有空检查点；在删除任何正文之前先完整枚举两份集合。
        let mut retained = Vec::new();
        for collection in ["instruction_checkpoints", "instruction_archives"] {
            for (key, state) in self.db.list_strict_bounded::<InstructionState>(
                collection,
                MAX_STATE_BYTES,
                4096,
                32 * 1024 * 1024,
            )? {
                if state.session_id == session {
                    retained.push((collection, key));
                }
            }
        }
        if !exists && retained.is_empty() {
            return Ok(());
        }
        if self
            .db
            .put_durable(
                "instruction_tombstones",
                session,
                &Tombstone {
                    session: session.into(),
                },
            )
            .is_err()
        {
            guard.closed.insert(session.into());
            return Err(InstructionCommitUnconfirmed.into());
        }
        for (collection, key) in retained {
            self.db.delete_durable(collection, &key)?;
        }
        for collection in [
            "instruction_memories",
            "instruction_inheritance",
            "instruction_admissions",
        ] {
            self.db.delete_durable(collection, session)?;
        }
        Ok(())
    }
}

impl InstructionHistory<'_> {
    pub(super) fn mode(&self) -> Result<Mode> {
        ensure!(
            !self.guard.closed.contains("policy"),
            InstructionCommitUnconfirmed
        );
        self.store.mode_unlocked()
    }

    pub(super) fn read(&self, session: &str, project: &str) -> Result<InstructionState> {
        ensure!(
            !self.guard.closed.contains(session),
            InstructionCommitUnconfirmed
        );
        self.store.read_unlocked(session, project, &self.mode()?)
    }

    /// 宿主绑定只允许读取适用条目，不向子执行暴露父历史或未提取的私有原输入。
    pub(super) fn inherited(
        &self,
        store: &Store,
        child: &str,
    ) -> Result<Option<(InstructionState, BTreeSet<String>)>> {
        let guard = &self.guard;
        let mode = self.mode()?;
        ensure!(
            !guard.closed.contains("policy"),
            InstructionCommitUnconfirmed
        );
        let mut current = child.to_string();
        let mut allowed: Option<BTreeSet<String>> = None;
        let mut seen = BTreeSet::new();
        loop {
            reference(&current)?;
            store.require_active_media_source(&current)?;
            ensure!(
                store
                    .get_session(&current)?
                    .context("指令继承原会话已删除")?
                    .archived_at
                    .is_none(),
                "指令继承来源已归档；不继续发送旧父域要求"
            );
            ensure!(
                !guard.closed.contains(&current)
                    && self
                        .store
                        .db
                        .get_bounded::<Tombstone>("instruction_tombstones", &current, 4096)?
                        .is_none(),
                InstructionCommitUnconfirmed
            );
            ensure!(
                seen.len() < 16 && seen.insert(current.clone()),
                "子执行指令链循环或超过硬深度"
            );
            let binding = self.store.db.get_bounded::<Inheritance>(
                "instruction_inheritance",
                &current,
                16 * 1024,
            )?;
            let Some(binding) = binding else {
                let Some(allowed) = allowed else {
                    return Ok(None);
                };
                let project = store
                    .get_session(&current)?
                    .context("委派原会话已删除")?
                    .workspace
                    .context("委派原项目缺失")?;
                return Ok(Some((
                    self.store.read_unlocked(&current, &project, &mode)?,
                    allowed,
                )));
            };
            let parent = store
                .get_session(&binding.parent)?
                .context("委派原会话已删除")?;
            let session = store.get_session(&current)?.context("子执行已删除")?;
            ensure!(
                binding.child == current
                    && session.parent_session.as_deref() == Some(binding.parent.as_str())
                    && session.parent_upto.is_none()
                    && parent.workspace.as_deref() == Some(binding.project.as_str())
                    && session.workspace == parent.workspace,
                "子执行指令继承边界失效"
            );
            allowed = Some(match allowed {
                None => binding.task_refs,
                Some(previous) => previous.intersection(&binding.task_refs).cloned().collect(),
            });
            current = binding.parent;
        }
    }

    pub(crate) fn prepare_checkpoint(
        &self,
        session: &str,
        project: &str,
        snapshot: &str,
        messages: Option<&[ChatMessage]>,
    ) -> Result<Option<PreparedCheckpoint<InstructionState>>> {
        ensure!(
            !self.guard.closed.contains(session) && !self.guard.closed.contains("policy"),
            InstructionCommitUnconfirmed
        );
        crate::store::check_snapshot_ref(snapshot)?;
        let mode = self.store.mode_unlocked()?;
        let state = self.store.read_unlocked(session, project, &mode)?;
        if let Some(messages) = messages {
            state.verify_sources(messages)?;
        }
        let key = digest(&(session, snapshot))?;
        let existing = self.store.db.get_bounded::<InstructionState>(
            "instruction_checkpoints",
            &key,
            MAX_STATE_BYTES,
        )?;
        // 新轮次的 seal 显式证明该时点没有指令，不写无内容的独立账本。
        if existing.is_none() && state.revision == 0 && (!mode.enabled || messages.is_some()) {
            return Ok(None);
        }
        PreparedCheckpoint::prepare("instruction_checkpoints", key, state, existing).map(Some)
    }

    pub(crate) fn publish_checkpoint(
        &mut self,
        session: &str,
        plan: Option<PreparedCheckpoint<InstructionState>>,
    ) -> Result<()> {
        if let Some(plan) = plan {
            self.store.checked_write(
                &mut self.guard,
                session,
                true,
                plan.publish(&self.store.db),
            )?;
        }
        Ok(())
    }

    pub(crate) fn prepare_restore(
        &self,
        source: &str,
        target: &str,
        project: Option<&str>,
        snapshot: Option<&str>,
        sealed_hash: Option<&Option<String>>,
        prefix: Option<&[ChatMessage]>,
    ) -> Result<Option<InstructionRestore>> {
        ensure!(
            !self.guard.closed.contains(source)
                && !self.guard.closed.contains(target)
                && !self.guard.closed.contains("policy"),
            InstructionCommitUnconfirmed
        );
        let mode = self.store.mode_unlocked()?;
        let Some(project) = project else {
            ensure!(
                !mode.enabled && sealed_hash.is_none_or(Option::is_none),
                "指令恢复缺少冻结项目"
            );
            return Ok(None);
        };
        let old = self.store.read_unlocked(target, project, &mode)?;
        ensure!(
            source == target || old.revision == 0,
            "分支目标已有指令记录，不能覆盖"
        );
        let parent = (source != target)
            .then(|| self.store.read_unlocked(source, project, &mode))
            .transpose()?;
        let original = parent.as_ref().unwrap_or(&old);
        let key = digest(&(source, snapshot.unwrap_or(SESSION_START)))?;
        let restored = self.store.db.get_bounded::<InstructionState>(
            "instruction_checkpoints",
            &key,
            MAX_STATE_BYTES,
        )?;
        if let Some(expected) = sealed_hash {
            ensure!(
                restored.as_ref().map(digest).transpose()?.as_ref() == expected.as_ref(),
                "指令检查点缺失或与轮次不符"
            );
        } else if restored.is_none() {
            ensure!(
                original.revision == 0,
                "原会话缺少可信指令时点；不能用空账本伪造恢复，请先核验"
            );
        }
        let mut state =
            restored.unwrap_or_else(|| InstructionState::empty(source, project, &mode.generation));
        state.validate(source)?;
        ensure!(state.project == project, "指令分支项目不符");
        ensure!(
            original.revision >= state.revision,
            "当前指令账本丢失或早于原检查点"
        );
        if snapshot.is_none() {
            ensure!(state.revision == 0, "指令会话起点不是可信空检查点");
        }
        if let Some(messages) = prefix {
            state.verify_sources(messages)?;
        }
        if state.revision == 0 && old.revision == 0 && !original.closed {
            return Ok(None);
        }
        // 核验原始检查点后再并入独立领取事实；分支也不得重领同一原文。
        self.store.merge_attempts(&mut state)?;
        for (id, input) in &mut state.inputs {
            if let Some(attempt) = original.inputs.get(id).and_then(|old| old.attempt.as_ref()) {
                ensure!(
                    input
                        .attempt
                        .as_ref()
                        .is_none_or(|existing| existing == attempt),
                    InstructionCommitUnconfirmed
                );
                input.attempt = Some(attempt.clone());
            }
        }
        // 关闭不是历史内容，历史操作不能代替显式核对重开。
        state.closed |= original.closed;
        let start = if source == target {
            None
        } else {
            super::lifecycle::freeze_fork(&mut state, source, target, snapshot)?;
            let key = digest(&(target, SESSION_START))?;
            ensure!(
                self.store
                    .db
                    .get_bounded::<InstructionState>(
                        "instruction_checkpoints",
                        &key,
                        MAX_STATE_BYTES
                    )?
                    .is_none(),
                "分支会话起点已经存在"
            );
            Some((
                key,
                InstructionState::empty(target, project, &state.generation),
            ))
        };
        state.session_id = target.into();
        state.revision = state.revision.max(old.revision);
        for input in state.inputs.values_mut() {
            input.authority.session = target.into();
        }
        let revision = state.revision.checked_add(1).context("指令版本耗尽")?;
        for entry in state.entries.values_mut() {
            entry.session_id = target.into();
            // 原时间线的旧验收不能再次吞掉恢复的有效要求。
            if matches!(
                entry.status,
                InstructionStatus::Active | InstructionStatus::Clarification
            ) {
                entry.revision = revision;
            }
        }
        InstructionStore::prepare(&mut state, "host", "checkpoint_restore", Vec::new())?;
        let latest = state.inputs.values().max_by_key(|input| input.order);
        let admission = Admission {
            session: target.into(),
            project: project.into(),
            message_id: latest
                .map(|input| input.message_id.clone())
                .unwrap_or_default(),
            source_version: latest
                .map(|input| input.source_version.clone())
                .unwrap_or_default(),
        };
        ensure!(
            serde_json::to_vec(&admission)?.len() <= 4096,
            "指令恢复接纳凭证超限"
        );
        Ok(Some(InstructionRestore {
            state,
            archive: (source == target).then_some(old),
            start,
            admission,
        }))
    }

    pub(crate) fn publish(&mut self, plan: Option<InstructionRestore>) -> Result<()> {
        let Some(plan) = plan else {
            return Ok(());
        };
        let db = &self.store.db;
        let target = &plan.state.session_id;
        let write = || -> Result<()> {
            if let Some(old) = &plan.archive {
                db.put_durable("instruction_archives", &digest(old)?, old)?;
            }
            if let Some((key, start)) = &plan.start {
                db.put_durable("instruction_checkpoints", key, start)?;
            }
            db.put_durable("instruction_memories", target, &plan.state)?;
            db.put_durable("instruction_admissions", target, &plan.admission)
        };
        self.store
            .checked_write(&mut self.guard, target, true, write())
    }
}
