//! 编程工作流状态：goal/spec 的会话级事实源。
//!
//! goal/spec 默认只写会话事件，跨进程重启可恢复；仅显式 spec_export 写项目文件，
//! 不触碰 OpenSpec 目录。plan/todo 仍由各自事实源管理。

use crate::types::{now_iso, Envelope};
use crate::Core;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpecExportReceipt {
    pub spec_id: String,
    pub revision: u64,
    /// 项目工作区内的相对路径；不返回未规范化的用户输入。
    pub path: String,
    pub redacted: bool,
    pub exported_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    Active,
    Paused,
    Completed,
    Blocked,
    Cleared,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoalState {
    pub id: String,
    pub revision: u64,
    pub objective: String,
    pub status: GoalStatus,
    #[serde(default)]
    pub acceptance: Vec<String>,
    #[serde(default)]
    pub verification: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// 操作审计轨迹（operation@revision 简记；旧事件缺字段按空读取）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audit: Vec<String>,
    /// 自动继续 admission（capability-parity 4.2）：仅用户明确 start/resume 时
    /// 置 true；pause/block/complete/clear 置 false。未明确授权绝不自动续跑。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_continue: bool,
    /// 自动继续已消耗轮数（有界；跨重启从事件恢复）
    #[serde(default)]
    pub continue_rounds_used: u64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpecState {
    pub id: String,
    pub revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_id: Option<String>,
    pub objective: String,
    #[serde(default)]
    pub scope: Vec<String>,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub acceptance: Vec<String>,
    #[serde(default)]
    pub verification: Vec<String>,
    pub source: String,
    pub updated_at: String,
    /// 内容在进入会话事件前已脱敏；导出时仍须如实保留这一事实。
    #[serde(default)]
    pub redacted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowRelation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<GoalState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec: Option<SpecState>,
    pub plan_mode: bool,
    pub plan_items: usize,
    pub todo_present: bool,
}

impl Core {
    pub fn goal_get(&self, session_id: &str) -> anyhow::Result<Option<GoalState>> {
        latest_payload(self, session_id, "workflow.goal.changed")
    }

    pub fn goal_update(
        &self,
        session_id: &str,
        operation: &str,
        objective: Option<&str>,
        note: Option<&str>,
        verification: Option<&str>,
        expected_revision: Option<u64>,
    ) -> anyhow::Result<GoalState> {
        self.goal_update_scoped(
            session_id,
            operation,
            objective,
            note,
            verification,
            expected_revision,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn goal_continue_step(&self, session_id: &str) -> anyhow::Result<u64> {
        let state = self.goal_update(session_id, "continue_step", None, None, None, None)?;
        Ok(state.continue_rounds_used)
    }

    /// 带预算与审计来源的 goal 更新（capability-parity 4.1：预算/审计字段事实源）。
    /// `token_budget`：start/edit 可设置（None = 不变）；来源标记进 audit 轨迹。
    #[allow(clippy::too_many_arguments)]
    pub fn goal_update_scoped(
        &self,
        session_id: &str,
        operation: &str,
        objective: Option<&str>,
        note: Option<&str>,
        verification: Option<&str>,
        expected_revision: Option<u64>,
        token_budget: Option<u64>,
    ) -> anyhow::Result<GoalState> {
        let current = self.goal_get(session_id)?;
        if let (Some(expected), Some(current)) = (expected_revision, current.as_ref()) {
            if expected != current.revision {
                anyhow::bail!(
                    "goal revision 冲突：当前为 {}，请求为 {}",
                    current.revision,
                    expected
                );
            }
        } else if expected_revision.is_some() && current.is_none() {
            anyhow::bail!("goal 不存在，不能按 revision 更新");
        }
        let now = now_iso();
        let mut state = current.unwrap_or_else(|| GoalState {
            id: format!("goal-{}", &crate::types::new_id()[..8]),
            revision: 0,
            objective: String::new(),
            status: GoalStatus::Cleared,
            acceptance: Vec::new(),
            verification: Vec::new(),
            token_budget: None,
            note: None,
            audit: Vec::new(),
            auto_continue: false,
            continue_rounds_used: 0,
            created_at: now.clone(),
            updated_at: now.clone(),
        });
        let operation = operation.trim().to_ascii_lowercase();
        match operation.as_str() {
            "start" => {
                if !matches!(state.status, GoalStatus::Cleared) && state.revision > 0 {
                    anyhow::bail!("当前会话已有 goal；请使用 edit、pause 或 clear");
                }
                state.objective = required_text(objective, "goal objective")?;
                state.status = GoalStatus::Active;
                // 明确 start = 自动继续授权（4.2 admission）
                state.auto_continue = true;
                state.continue_rounds_used = 0;
            }
            "edit" => {
                if matches!(state.status, GoalStatus::Cleared) {
                    anyhow::bail!("goal 不存在；请先 start");
                }
                if let Some(objective) = objective.filter(|value| !value.trim().is_empty()) {
                    state.objective = objective.trim().to_string();
                }
                if state.status == GoalStatus::Completed {
                    anyhow::bail!("已完成 goal 不可直接 edit，请 clear 后重新 start");
                }
            }
            "pause" => {
                // 幂等（capability-parity 4.1）：已 paused 再 pause 是无操作成功，
                // 不报错不递增语义（重复请求幂等）；其他状态才要求 Active
                if state.status != GoalStatus::Paused {
                    require_status(&mut state, GoalStatus::Active, "pause")?.status =
                        GoalStatus::Paused
                }
                // 暂停即收回自动继续授权（4.2）
                state.auto_continue = false;
            }
            "resume" => {
                // 幂等：已 Active 再 resume 是无操作成功
                if state.status != GoalStatus::Active
                    && !matches!(state.status, GoalStatus::Paused | GoalStatus::Blocked)
                {
                    anyhow::bail!("只有 paused/blocked goal 可以 resume");
                }
                if matches!(state.status, GoalStatus::Paused | GoalStatus::Blocked) {
                    state.status = GoalStatus::Active;
                }
                // 明确 resume = 自动继续授权（4.2 admission）
                state.auto_continue = true;
            }
            "complete" => {
                // 幂等：已 Completed 再 complete 需要新证据（追加验证记录），
                // 无新证据时是无操作成功
                if state.status != GoalStatus::Completed {
                    let evidence = required_text(verification, "goal verification")?;
                    state.verification.push(evidence);
                    state.status = GoalStatus::Completed;
                } else if let Some(evidence) = verification.filter(|value| !value.trim().is_empty())
                {
                    state.verification.push(evidence.trim().to_string());
                }
                state.auto_continue = false;
            }
            "block" => {
                // 幂等：已 Blocked 再 block 是无操作成功
                if state.status != GoalStatus::Blocked {
                    if matches!(state.status, GoalStatus::Cleared) {
                        anyhow::bail!("goal 不存在；请先 start");
                    }
                    state.status = GoalStatus::Blocked;
                }
                state.auto_continue = false;
            }
            "clear" => {
                // 幂等：已 Cleared 再 clear 是无操作成功（不重建空 goal）。
                // clear 重置瞬态字段（预算/验证/note）——事实保留在事件审计轨迹
                state.status = GoalStatus::Cleared;
                state.note = Some("goal cleared".into());
                state.token_budget = None;
                state.verification.clear();
                state.auto_continue = false;
                state.continue_rounds_used = 0;
            }
            // 内部操作（goal 自动继续写回轮数，capability-parity 4.2）：
            // 不在公开命令目录；只累计 + 保留状态
            "continue_step" => {
                if !matches!(state.status, GoalStatus::Active) {
                    anyhow::bail!("只有 active goal 记录继续轮");
                }
                state.continue_rounds_used += 1;
            }
            _ => anyhow::bail!(
                "未知 goal 操作：{operation}（start/edit/pause/resume/complete/block/clear）"
            ),
        }
        // 预算（4.1）：start/edit 可设置；None = 不变；0 视为清除预算
        if let Some(budget) = token_budget {
            if !matches!(operation.as_str(), "start" | "edit") {
                anyhow::bail!("预算只能在 start/edit 时设置（当前操作 {operation}）");
            }
            state.token_budget = (budget > 0).then_some(budget);
        }
        if let Some(note) = note.filter(|value| !value.trim().is_empty()) {
            state.note = Some(note.trim().to_string());
        }
        if state.objective.trim().is_empty() && state.status != GoalStatus::Cleared {
            anyhow::bail!("goal objective 不能为空");
        }
        state.revision += 1;
        state.updated_at = now;
        // 审计轨迹（4.1）：每次操作留 operation@revision 简记（不含正文，防膨胀）
        state.audit.push(format!("{operation}@{}", state.revision));
        const AUDIT_CAP: usize = 50;
        if state.audit.len() > AUDIT_CAP {
            let drain = state.audit.len() - AUDIT_CAP;
            state.audit.drain(..drain);
        }
        append_workflow_event(
            self,
            session_id,
            "workflow.goal.changed",
            json!({"state": state}),
        )?;
        Ok(state)
    }

    pub fn spec_get(&self, session_id: &str) -> anyhow::Result<Option<SpecState>> {
        let events = self.store.list_events(session_id)?;
        for event in events.into_iter().rev() {
            match event
                .get("kind")
                .or_else(|| event.get("type"))
                .and_then(Value::as_str)
            {
                Some("workflow.spec.cleared") => return Ok(None),
                Some("workflow.spec.changed") => {
                    let payload = event.get("payload").cloned().unwrap_or(Value::Null);
                    if let Some(state) = payload.get("state") {
                        return Ok(Some(serde_json::from_value(state.clone())?));
                    }
                }
                _ => {}
            }
        }
        Ok(None)
    }

    pub fn spec_clear(
        &self,
        session_id: &str,
        expected_revision: Option<u64>,
    ) -> anyhow::Result<()> {
        let current = self.spec_get(session_id)?;
        let Some(current) = current else {
            anyhow::ensure!(
                expected_revision.is_none(),
                "spec 不存在，不能按 revision 清除"
            );
            return Ok(());
        };
        if expected_revision.is_some_and(|revision| revision != current.revision) {
            anyhow::bail!("spec revision 冲突：当前为 {}", current.revision);
        }
        append_workflow_event(
            self,
            session_id,
            "workflow.spec.cleared",
            json!({"id": current.id, "revision": current.revision + 1, "updatedAt": now_iso()}),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spec_update(
        &self,
        session_id: &str,
        objective: &str,
        scope: Vec<String>,
        constraints: Vec<String>,
        acceptance: Vec<String>,
        verification: Vec<String>,
        expected_revision: Option<u64>,
    ) -> anyhow::Result<SpecState> {
        anyhow::ensure!(self.store.get_session(session_id)?.is_some(), "会话不存在");
        let current = self.spec_get(session_id)?;
        if let (Some(expected), Some(current)) = (expected_revision, current.as_ref()) {
            if expected != current.revision {
                anyhow::bail!(
                    "spec revision 冲突：当前为 {}，请求为 {}",
                    current.revision,
                    expected
                );
            }
        } else if expected_revision.is_some() {
            anyhow::bail!("spec 不存在，不能按 revision 更新");
        }
        let mut state = SpecState {
            id: current
                .as_ref()
                .map(|state| state.id.clone())
                .unwrap_or_else(|| format!("spec-{}", &crate::types::new_id()[..8])),
            revision: current
                .as_ref()
                .map(|state| state.revision + 1)
                .unwrap_or(1),
            goal_id: self.goal_get(session_id)?.map(|goal| goal.id),
            objective: required_text(Some(objective), "spec objective")?,
            scope,
            constraints,
            acceptance,
            verification,
            source: "session_command".into(),
            updated_at: now_iso(),
            redacted: false,
        };
        // 会话事件同时是恢复事实源。先净化返回值与持久化状态，再记录脱敏
        // 来源，避免导出把已掩码的内容误报为从未脱敏。
        let original = serde_json::to_value(&state)?;
        let safe = crate::tools::redact_observation(&original);
        if safe != original {
            state = serde_json::from_value(safe)?;
            state.redacted = true;
        }
        append_workflow_event(
            self,
            session_id,
            "workflow.spec.changed",
            json!({"state": state}),
        )?;
        Ok(state)
    }

    /// 显式把当前会话 spec 导出为项目内 Markdown 文件。
    /// 普通 spec 草拟/修订只写会话事件；导出拒绝绝对路径、穿越、OpenSpec
    /// 与内部元数据目录，并在文件写入前校验工作区边界和敏感字段。
    pub fn spec_export(
        &self,
        session_id: &str,
        relative_path: &str,
    ) -> anyhow::Result<SpecExportReceipt> {
        let session = self
            .store
            .get_session(session_id)?
            .ok_or_else(|| anyhow::anyhow!("会话不存在: {session_id}"))?;
        let spec = self
            .spec_get(session_id)?
            .ok_or_else(|| anyhow::anyhow!("当前会话没有可导出的 spec"))?;
        let relative = validate_spec_export_path(relative_path)?;
        check_spec_export_directories(&relative)?;

        let (content, redacted) = render_spec_markdown(&spec)?;
        let tools = self.orchestrator().tools.clone();
        let requested_root = tools.workspace_for_session(session_id);
        let root = requested_root
            .canonicalize()
            .map_err(|e| anyhow::anyhow!("会话项目工作区不可用: {e}"))?;
        if let Some(pinned) = session.workspace.as_deref() {
            let pinned = crate::workspace::pinned(pinned)
                .map_err(|e| anyhow::anyhow!("会话项目工作区不可用: {e}"))?;
            anyhow::ensure!(root == pinned, "当前项目与会话绑定项目不一致");
        }
        let target = root.join(&relative);
        let parent = target
            .parent()
            .ok_or_else(|| anyhow::anyhow!("导出目标缺少父目录"))?;

        // 创建目录之前先解析最近存在的祖先；创建之后再校验规范化父目录，
        // 阻止现有符号链接把导出带出批准项目。
        let mut ancestor = parent;
        while !ancestor.exists() {
            ancestor = ancestor
                .parent()
                .ok_or_else(|| anyhow::anyhow!("导出父目录不可解析"))?;
        }
        let ancestor = ancestor.canonicalize()?;
        anyhow::ensure!(ancestor.starts_with(&root), "导出路径越界");
        check_spec_export_directories(ancestor.strip_prefix(&root)?)?;
        std::fs::create_dir_all(parent)?;
        let canonical_parent = parent.canonicalize()?;
        anyhow::ensure!(canonical_parent.starts_with(&root), "导出路径越界");
        check_spec_export_directories(canonical_parent.strip_prefix(&root)?)?;
        let file_name = target
            .file_name()
            .ok_or_else(|| anyhow::anyhow!("导出文件名无效"))?;
        let target = canonical_parent.join(file_name);
        if let Ok(metadata) = std::fs::symlink_metadata(&target) {
            anyhow::ensure!(
                !metadata.file_type().is_symlink(),
                "拒绝覆盖符号链接导出目标"
            );
            anyhow::ensure!(metadata.is_file(), "导出目标不是普通文件");
            anyhow::ensure!(target.canonicalize()?.starts_with(&root), "导出路径越界");
        }

        // 复用现有写前检查点；检查点失败时中止覆盖，避免 spec 导出破坏旧文件。
        tools.checkpoint_at_root(&root, &target, session_id)?;
        write_spec_export(&target, content.as_bytes())?;

        let receipt = SpecExportReceipt {
            spec_id: spec.id,
            revision: spec.revision,
            path: relative.to_string_lossy().replace('\\', "/"),
            redacted,
            exported_at: now_iso(),
        };
        append_workflow_event(
            self,
            session_id,
            "workflow.spec.exported",
            json!({ "receipt": receipt }),
        )?;
        Ok(receipt)
    }

    pub fn workflow_relation(&self, session_id: &str) -> anyhow::Result<WorkflowRelation> {
        Ok(WorkflowRelation {
            goal: self.goal_get(session_id)?,
            spec: self.spec_get(session_id)?,
            plan_mode: crate::plan::is_plan_mode(session_id),
            plan_items: crate::plan::list_items(session_id).len(),
            todo_present: !crate::todo::list_items(session_id).is_empty(),
        })
    }

    /// 本会话的文件来源根：项目层 = 会话绑定的项目（无绑定则没有项目层——默认根
    /// 不是用户批准的项目，不按项目层读它的 AGENTS.md）；用户层 = ~/.exmachina。
    fn context_roots(
        &self,
        session: &crate::types::Session,
    ) -> (Option<std::path::PathBuf>, Option<std::path::PathBuf>) {
        (
            session
                .workspace
                .as_deref()
                .and_then(|raw| crate::workspace::pinned(raw).ok()),
            crate::context_files::user_context_root(),
        )
    }

    /// 整层缺席的文件来源及其**真实**原因（capability-parity 6.3「缺失原因」）。
    /// 与 [`Self::context_roots`] 同一套判定，但保留「为什么没有根」：
    /// - 项目层：会话未绑定项目 ｜ 已绑定但项目目录不可用（`pinned` 的原话——
    ///   目录被删 / 被符号链接替换等）。两者是不同的事实，不能都写成「未绑定」。
    /// - 用户层：`~/.exmachina` 目录不存在（原因里带上它本来应在的路径）。
    ///
    /// 只是说明，不是来源：不在 [`Core::context_sources`] 的清单里（没有根就没有
    /// 注入，没有可停用 / 可刷新的东西，也不该出现在禁用键集合里）。
    pub fn context_source_gaps(&self, session_id: &str) -> anyhow::Result<Vec<serde_json::Value>> {
        let session = self.session_or_missing(session_id)?;
        let project_absent = match session.workspace.as_deref().map(str::trim) {
            None | Some("") => Some("会话未绑定项目".to_string()),
            Some(raw) => match crate::workspace::pinned(raw) {
                Ok(_) => None,
                Err(e) => Some(format!("已绑定 {raw}，但项目目录不可用：{e}")),
            },
        };
        let user_absent = if crate::context_files::user_context_root().is_some() {
            None
        } else {
            let home = std::env::var("HOME")
                .or_else(|_| std::env::var("USERPROFILE"))
                .unwrap_or_else(|_| "~".into());
            Some(format!("目录 {home}/.exmachina 不存在"))
        };
        Ok(crate::context_files::source_gaps(
            project_absent,
            user_absent,
        ))
    }

    /// 三个运行时来源的一次观测（原因按各自事实源给出，不是说明文字）。
    fn runtime_context_sources(
        &self,
        session: &crate::types::Session,
    ) -> (
        crate::context_files::RuntimeSource,
        crate::context_files::RuntimeSource,
        crate::context_files::RuntimeSource,
    ) {
        use crate::context_files::RuntimeSource;
        // 记忆：以**注入链实际读的那个开关**为准——`Orchestrator::memory_enabled`
        // （构造时从配置拷贝）。不能读 `config`：配置热更新后两者会分叉，清单
        // 按 config 汇报就会与「实际注不注入」不一致。关着时说明「未启用」；
        // 开着但库读不出来时说明读失败——两种都不是「就绪」
        let memory = if !self.orchestrator().memory_enabled {
            RuntimeSource::missing("记忆服务未启用（运行时开关 memory_enabled=false）")
        } else {
            match self.memory_list(None, 1) {
                Ok(_) => RuntimeSource::ready(),
                Err(e) => RuntimeSource::missing(format!("记忆库读取失败：{e}")),
            }
        };
        // 检索：滚动摘要要等历史超过压缩阈值才会产生；最近对话窗口始终在场，
        // 但它是会话历史本身，不算独立来源（与 plan.rs 的闸同口径）
        let retrieval = if session
            .rolling_summary
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
        {
            RuntimeSource::ready()
        } else {
            RuntimeSource::missing("会话尚无滚动摘要（历史未超过压缩阈值，或尚未发生压缩）")
        };
        // 技能：只读加载，不触发目录迁移、不动使用统计
        let skills = match crate::skill_selection::skills_for_session(
            &self.registry(),
            &self.store,
            Some(&session.id),
        ) {
            Ok(sk) if !sk.is_empty() => RuntimeSource::ready(),
            Ok(_) => RuntimeSource::missing("技能目录为空（没有可注入的技能）"),
            Err(e) => RuntimeSource::missing(format!("技能目录读取失败：{e}")),
        };
        (memory, retrieval, skills)
    }

    /// 上下文来源清单（capability-parity 6.3，spec: context-files 来源可管理）：
    /// 文件/记忆/检索/技能四类来源的状态、禁用位与缺失原因。只读聚合——
    /// 事实源各自独立（文件发现 context_files、记忆服务、会话摘要、技能目录）。
    pub fn context_sources(&self, session_id: &str) -> anyhow::Result<Vec<serde_json::Value>> {
        let session = self.session_or_missing(session_id)?;
        let (workspace, user_root) = self.context_roots(&session);
        let disabled = self.store.disabled_context_sources(session_id);
        let (memory, retrieval, skills) = self.runtime_context_sources(&session);
        Ok(crate::context_files::source_inventory(
            workspace.as_deref(),
            user_root.as_deref(),
            &disabled,
            &memory,
            &retrieval,
            &skills,
        ))
    }

    fn session_or_missing(&self, session_id: &str) -> anyhow::Result<crate::types::Session> {
        self.store
            .get_session(session_id)?
            .ok_or_else(|| anyhow::anyhow!("会话不存在: {session_id}"))
    }

    fn context_sources_keys(&self, session: &crate::types::Session) -> Vec<String> {
        let (workspace, user_root) = self.context_roots(session);
        crate::context_files::source_keys(workspace.as_deref(), user_root.as_deref())
    }

    /// 上下文来源禁用/启用（capability-parity 6.3）：key = file:<name> /
    /// memory / retrieval / skills；disable=true 加入清单，false 移除。
    /// 返回更新后的清单。持久化 + 事件留痕（context.sources.updated）。
    ///
    /// 未知键报错——不把不存在的「来源」记成已禁用。文件来源的键只在该会话
    /// **有对应的根**时才存在（项目文件要有绑定项目；用户文件要有 ~/.exmachina）；
    /// 没有根就没有注入，也就没有可停用的东西——报错里说明这一点。
    ///
    /// 校验只针对 `disable`。`enable` 不校验键是否已知：清单是持久化的，而
    /// 「哪些键算已知」取决于当下的根与约定文件名集合——这些都会变。不变量是
    /// 清单里的任何一项都必须能被移除，否则它会永远留在那里清不掉。
    pub fn context_source_set(
        &self,
        session_id: &str,
        key: &str,
        disable: bool,
    ) -> anyhow::Result<Vec<String>> {
        let session = self.session_or_missing(session_id)?;
        let key = key.trim();
        let known = self.context_sources_keys(&session);
        if disable && !known.iter().any(|k| k == key) {
            let hint = match crate::context_files::parse_source_key(key) {
                Some((crate::context_files::SourceKind::File, _))
                    if !known.iter().any(|k| k.starts_with("file:")) =>
                {
                    "（文件来源要先有根：会话未绑定项目、且没有 ~/.exmachina，当前没有任何文件来源会注入）"
                }
                Some((crate::context_files::SourceKind::File, _)) => {
                    "（文件来源只认约定文件名：AGENTS.md / .exmachina/context.md / context.md）"
                }
                _ => "",
            };
            anyhow::bail!("未知上下文来源：{key}{hint}（可用：{}）", known.join(" / "));
        }
        if key.is_empty() {
            anyhow::bail!("缺少来源 key（file:<name> / memory / retrieval / skills）");
        }
        let mut disabled = self.store.disabled_context_sources(session_id);
        if disable {
            if !disabled.iter().any(|k| k == key) {
                disabled.push(key.to_string());
            }
        } else {
            disabled.retain(|k| k != key);
        }
        self.store
            .set_disabled_context_sources(session_id, &disabled)?;
        self.emit_session_event(
            session_id,
            "context.sources.updated",
            serde_json::json!({ "key": key, "disabled": disable, "sources": disabled }),
        );
        Ok(disabled)
    }

    /// 单来源刷新（capability-parity 6.3 `/context refresh <key>`）：只重新观测
    /// **这一个**来源并回报。其它来源不受影响——这里既不写任何共享状态，也
    /// 不替别的来源重算；调用方拿到的 `others` 是刷新前其余来源的原样快照。
    ///
    /// 失败是真实的路径，且**只存在于文件来源**：重读被拒（读取失败 / 路径不合法）
    /// 时 `ok=false` 且带 `error`，但**不改**禁用清单、不抛错——「单来源刷新失败
    /// 不会改变其他来源」。记忆/检索/技能没有缓存状态，刷新只是重新观测一次，
    /// 不存在「刷新失败」这种状态。
    ///
    /// 返回 `{key, ok, error, source, others}`：`source` 是该来源刷新后的条目，
    /// `others` 是其余来源在本次刷新前的原样快照——调用方可以直接比对。
    pub fn context_source_refresh(
        &self,
        session_id: &str,
        key: &str,
    ) -> anyhow::Result<serde_json::Value> {
        let session = self.session_or_missing(session_id)?;
        let key = key.trim();
        let before = self.context_sources(session_id)?;
        if !before
            .iter()
            .any(|s| s.get("key").and_then(|v| v.as_str()) == Some(key))
        {
            anyhow::bail!("未知上下文来源：{key}");
        }
        let (workspace, user_root) = self.context_roots(&session);
        let (entry, error) = match crate::context_files::parse_source_key(key) {
            Some((crate::context_files::SourceKind::File, Some(file))) => {
                let fresh = crate::context_files::refresh_file_source(
                    workspace.as_deref(),
                    user_root.as_deref(),
                    &file,
                );
                let disabled = self.store.disabled_context_sources(session_id);
                let is_disabled = disabled.contains(&key.to_string());
                let mut entry =
                    serde_json::to_value(&fresh.status).unwrap_or(serde_json::Value::Null);
                if let serde_json::Value::Object(map) = &mut entry {
                    map.insert("kind".into(), serde_json::json!("file"));
                    map.insert("key".into(), serde_json::json!(key));
                    map.insert("disabled".into(), serde_json::json!(is_disabled));
                    map.insert("baseStatus".into(), serde_json::json!(fresh.status.status));
                    if is_disabled {
                        map.insert("status".into(), serde_json::json!("disabled"));
                    }
                    if fresh.status.status == "missing" && fresh.status.reason.is_none() {
                        map.insert(
                            "reason".into(),
                            serde_json::json!(format!(
                                "未找到 {}（{} 层）",
                                file,
                                crate::context_files::layer_name(fresh.status.layer)
                            )),
                        );
                    }
                }
                (entry, fresh.error)
            }
            // 运行时来源没有可缓存的旧状态，也就没有「刷新失败」可言：刷新 = 重新
            // 观测一次（只读）。失败路径只存在于文件来源（见上）。
            _ => {
                let entry = self
                    .context_sources(session_id)?
                    .into_iter()
                    .find(|s| s.get("key").and_then(|v| v.as_str()) == Some(key))
                    .unwrap_or(serde_json::Value::Null);
                (entry, None)
            }
        };
        let ok = error.is_none();
        let others: Vec<serde_json::Value> = before
            .iter()
            .filter(|s| s.get("key").and_then(|v| v.as_str()) != Some(key))
            .cloned()
            .collect();
        let report = serde_json::json!({
            "key": key,
            "ok": ok,
            "error": error,
            "source": entry,
            "others": others,
        });
        self.emit_session_event(
            session_id,
            "context.source.refreshed",
            serde_json::json!({ "key": key, "ok": ok, "error": error }),
        );
        Ok(report)
    }

    // ---------------- 学习候选治理（capability-parity 6.4） ----------------

    /// 候选清单（learning.list 面）：可按状态过滤。
    pub fn learning_candidates(
        &self,
        status: Option<&str>,
    ) -> anyhow::Result<Vec<crate::learning_candidates::LearningCandidate>> {
        crate::learning_candidates::CandidateBook::new(&self.store).try_list(status)
    }

    /// 通道读面按原会话过滤，包括总数；管理员身份不扩大跨会话可见性。
    pub fn learning_candidates_in_session(
        &self,
        original: &crate::types::Session,
        status: Option<&str>,
    ) -> anyhow::Result<Vec<crate::learning_candidates::LearningCandidate>> {
        self.check_channel_session(original)?;
        let candidates = self
            .learning_candidates(status)?
            .into_iter()
            .filter(|candidate| {
                candidate.source_session == original.id
                    && candidate.source_binding.as_ref().is_some_and(|binding| {
                        crate::skill_selection::check_source_in_registry(
                            &self.store,
                            &self.registry,
                            binding,
                        )
                        .is_ok()
                    })
            })
            .collect();
        self.check_channel_session(original)?;
        Ok(candidates)
    }

    /// 提交学习候选（红线校验在 CandidateBook::submit——无真实证据/敏感/
    /// 重复一律拒）。成功发 learning.candidate.created 事件。
    pub fn learning_submit(
        &self,
        draft: &crate::learning_candidates::CandidateDraft<'_>,
    ) -> anyhow::Result<crate::learning_candidates::LearningCandidate> {
        let workspace = self
            .store
            .get_session(draft.source_session)?
            .and_then(|s| s.workspace)
            .and_then(|raw| crate::workspace::pinned(&raw).ok());
        let cand = crate::learning_candidates::CandidateBook::new(&self.store)
            .submit_with_registry(workspace.as_deref(), draft, &self.registry)
            .map_err(|reasons| anyhow::anyhow!("候选被拒：{}", reasons.join("；")))?;
        self.emit_session_event(
            &cand.source_session,
            "learning.candidate.created",
            serde_json::json!({
                "id": cand.id, "target": cand.target, "title": cand.title,
                "scope": cand.scope, "confidence": cand.confidence,
            }),
        );
        Ok(cand)
    }

    /// 人工裁决（learning.decide 面）：approve/reject 一次定局 + 事件。
    pub fn learning_decide(
        &self,
        id: &str,
        approve: bool,
        decided_by: &str,
        reason: Option<&str>,
    ) -> anyhow::Result<crate::learning_candidates::LearningCandidate> {
        self.learning_decide_checked(id, approve, decided_by, reason, &|_| Ok(()))
    }

    pub fn learning_decide_in_session(
        &self,
        original: &crate::types::Session,
        id: &str,
        approve: bool,
        decided_by: &str,
        reason: Option<&str>,
        check: &dyn Fn() -> anyhow::Result<()>,
    ) -> anyhow::Result<crate::learning_candidates::LearningCandidate> {
        let validate =
            |candidate: &crate::learning_candidates::LearningCandidate| -> anyhow::Result<()> {
                check()?;
                self.check_channel_session(original)?;
                anyhow::ensure!(
                    candidate.source_session == original.id,
                    "原会话中没有可裁决的候选"
                );
                let binding = candidate
                    .source_binding
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("候选缺少冻结来源；请经显式治理核验"))?;
                crate::skill_selection::check_source_in_registry(
                    &self.store,
                    &self.registry,
                    binding,
                )?;
                if approve {
                    crate::learning_candidates::revalidate_test_evidence(&self.store, candidate)?;
                }
                anyhow::ensure!(
                    !approve || candidate.scope != "global",
                    "本会话裁决不授予全局发布学习内容的权限；请使用显式全局治理入口"
                );
                Ok(())
            };
        check()?;
        self.check_channel_session(original)?;
        let result = self.learning_decide_checked(id, approve, decided_by, reason, &validate);
        let delivery = check().and_then(|()| self.check_channel_session(original));
        if delivery.is_err() {
            // 不将已提交的决定降格成普通拒绝，也不向失效通道交付候选正文/目标。
            // 原有提交未知错误优先保留；仅成功返回的存储结果另记交付边界，不关闭已确认账本。
            if let Ok(candidate) = result.as_ref() {
                self.emit_session_event(&original.id, "learning.candidate.delivery_unconfirmed", serde_json::json!({
                    "id":candidate.id, "decisionConfirmed":true, "status":candidate.status,
                    "targetConfirmed":candidate.promotion.as_ref().map(|promotion| promotion.ok),
                    "targetCommitUnconfirmed":candidate.promotion.as_ref().is_some_and(|promotion| promotion.is_commit_unconfirmed()),
                    "promotionReceiptConfirmed":candidate.promotion.is_some(), "deliveryConfirmed":false,
                    "replayAllowed":false,
                }));
                return Err(crate::learning_candidates::LearningDeliveryUnconfirmed.into());
            }
        }
        result
    }

    fn learning_decide_checked(
        &self,
        id: &str,
        approve: bool,
        decided_by: &str,
        reason: Option<&str>,
        check: &dyn Fn(&crate::learning_candidates::LearningCandidate) -> anyhow::Result<()>,
    ) -> anyhow::Result<crate::learning_candidates::LearningCandidate> {
        let book = crate::learning_candidates::CandidateBook::new(&self.store);
        let cand = book
            .decide_checked(id, approve, decided_by, reason, check)
            .map_err(|error| {
                if error.starts_with("learning_commit_unconfirmed") {
                    anyhow::anyhow!(error).context(
                        crate::learning_candidates::LearningCommitUnconfirmed {
                            operation: "候选裁决或账本提交待核验；未继续转正，不重放",
                        },
                    )
                } else {
                    anyhow::anyhow!(error)
                }
            })?;
        self.emit_session_event(
            &cand.source_session,
            if approve {
                "learning.candidate.approved"
            } else {
                "learning.candidate.rejected"
            },
            serde_json::json!({ "id": cand.id, "by": decided_by, "reason": reason }),
        );
        if !approve {
            return Ok(cand);
        }
        // 转正：已批准候选写入长期载体。裁决与转正分开——转正失败不回滚用户的裁决，
        // 但失败必须留痕，不能让「已批准」看起来像「已生效」。ok=false 也不证明零副作用：
        // 版本提交未知时保留稳定错误及独立标记，不能把可能落盘的正文当成可安全重试。
        let promotion =
            match check(&cand).and_then(|()| self.promote_candidate(&cand, &|| check(&cand))) {
                Ok(p) => p,
                Err(e) => {
                    let unconfirmed = e
                        .downcast_ref::<crate::memory::MemoryCommitUnconfirmed>()
                        .is_some()
                        || e.downcast_ref::<crate::registry::SkillCommitUnconfirmed>()
                            .is_some();
                    crate::learning_candidates::Promotion {
                        ok: false,
                        commit_unconfirmed: unconfirmed,
                        ref_id: String::new(),
                        version: None,
                        at: crate::types::now_iso(),
                        error: Some(crate::tools::redact_str(&e.to_string())),
                    }
                }
            };
        self.record_candidate_promotion(cand, promotion, decided_by)
    }

    /// 长期载体结果与候选回执分别确认；回执失败不伪装成载体未写，也不自动补写。
    fn record_candidate_promotion(
        &self,
        mut cand: crate::learning_candidates::LearningCandidate,
        promotion: crate::learning_candidates::Promotion,
        decided_by: &str,
    ) -> anyhow::Result<crate::learning_candidates::LearningCandidate> {
        let book = crate::learning_candidates::CandidateBook::new(&self.store);
        let ok = promotion.ok;
        let commit_unconfirmed = promotion.is_commit_unconfirmed();
        let ref_id = promotion.ref_id.clone();
        let version = promotion.version;
        let error = promotion.error.clone();
        if let Err(receipt_error) = book.record_promotion(&cand.id, promotion.clone()) {
            let admission_closed = book.close_after_promotion_receipt_failure().is_ok();
            self.emit_session_event(&cand.source_session, "learning.candidate.promotion_receipt_unconfirmed", serde_json::json!({
                "id": cand.id, "target": cand.target, "refId": ref_id, "version": version, "by": decided_by,
                "targetConfirmed": ok, "targetCommitUnconfirmed": commit_unconfirmed,
                "receiptConfirmed": false, "admissionClosed": admission_closed, "replayAllowed": false,
                "error": crate::tools::redact_str(&receipt_error),
            }));
            return Err(crate::learning_candidates::LearningCommitUnconfirmed {
                operation: "转正回执未确认；长期载体可能已经提交，须分别核验，禁止重放",
            }
            .into());
        }
        self.emit_session_event(
            &cand.source_session,
            if ok {
                "learning.candidate.promoted"
            } else {
                "learning.candidate.promote_failed"
            },
            serde_json::json!({
                "id": cand.id, "target": cand.target, "refId": ref_id,
                "version": version, "by": decided_by, "error": error,
                "commitUnconfirmed": commit_unconfirmed, "replayAllowed": false,
            }),
        );
        cand.promotion = Some(promotion);
        Ok(cand)
    }

    /// 把已批准候选写入长期载体：
    /// - skill：经 `write_skill_versioned`（同一套格式/大小/敏感/范围校验 + 旧版本归档），
    ///   scope=agent:<id> 落到 `agents`，group/agent同时冻结原私域，触发词落到 `triggers`；
    /// - memory：经既有记忆存储（`memory_remember[_global]`，kind=Lesson，confidence=候选
    ///   置信度，source_ref 指向候选 id 以便追溯）。
    ///
    /// 转正前再过一次敏感内容判定——候选提交后、用户批准前，内容理论上可能已被改写。
    fn promote_candidate(
        &self,
        cand: &crate::learning_candidates::LearningCandidate,
        check: &dyn Fn() -> anyhow::Result<()>,
    ) -> anyhow::Result<crate::learning_candidates::Promotion> {
        use crate::learning_candidates::Promotion;
        anyhow::ensure!(
            cand.status == "approved",
            "候选未获批准（{}），不得转正",
            cand.status
        );
        anyhow::ensure!(
            !crate::learning_candidates::is_sensitive_content(&cand.content),
            "内容含敏感信息形态，拒绝转正"
        );
        let binding = cand
            .source_binding
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("候选缺少提交时冻结的来源范围；不猜测转正落点"))?;
        anyhow::ensure!(
            binding.source_session == cand.source_session,
            "候选来源绑定不符"
        );
        let validate = || -> anyhow::Result<()> {
            check()?;
            crate::skill_selection::check_source_in_registry(&self.store, &self.registry, binding)?;
            crate::learning_candidates::revalidate_test_evidence(&self.store, cand)?;
            if let Some(agent) = cand.scope.strip_prefix("agent:") {
                anyhow::ensure!(
                    binding
                        .agent
                        .as_ref()
                        .is_some_and(|frozen| frozen.identifier == agent),
                    "个体候选缺少提交时冻结的登记；不按当前成员猜测转正落点"
                );
            } else {
                anyhow::ensure!(
                    binding.agent.is_none() && matches!(cand.scope.as_str(), "global" | "group"),
                    "学习裁决范围无效"
                );
            }
            Ok(())
        };
        let check: &dyn Fn() -> anyhow::Result<()> = &validate;
        check()?;
        let source_session =
            crate::skill_selection::check_source_in_registry(&self.store, &self.registry, binding)?;
        match cand.target.as_str() {
            "skill" => {
                let agents: Vec<String> = cand
                    .scope
                    .strip_prefix("agent:")
                    .map(|a| vec![a.to_string()])
                    .unwrap_or_default();
                let skill = crate::types::SkillDef {
                    id: cand.target_id.clone(),
                    name: cand.title.clone(),
                    description: cand.source_goal.chars().take(200).collect(),
                    triggers: cand.triggers.clone(),
                    instructions: cand.content.clone(),
                    agents,
                    source: "learning".into(),
                    visibility: Some(if cand.scope == "global" {
                        crate::types::SkillVisibility::Global
                    } else {
                        crate::types::SkillVisibility::Scoped(binding.clone())
                    }),
                    ..Default::default()
                };
                let written =
                    self.skill_write_versioned_in_checked(&skill, &cand.source_session, check)?;
                Ok(Promotion {
                    ok: true,
                    commit_unconfirmed: false,
                    ref_id: written.id.clone(),
                    version: Some(written.version),
                    at: crate::types::now_iso(),
                    error: None,
                })
            }
            "memory" => {
                let mut draft = crate::memory::MemoryDraft::new(
                    crate::memory::MemoryKind::Lesson,
                    cand.title.clone(),
                    cand.content.clone(),
                );
                draft.confidence = cand.confidence;
                draft.source_ref = Some(format!("learning-candidate:{}", cand.id));
                draft.learning_source_scope = Some(binding.clone());
                draft.tags = cand.triggers.clone();
                draft.session_id = Some(source_session.id.clone());
                if cand.scope == "global" {
                    // 仅裁决本身已明确的global范围；不由当前侧栏或项目推断。
                    draft.scope = "global".into();
                    draft.group_id = None;
                } else {
                    draft.group_id = Some(
                        source_session
                            .memory_partition
                            .clone()
                            .unwrap_or_else(|| source_session.group_id.clone()),
                    );
                    if let Some(workspace) = &source_session.workspace {
                        draft.project_id = Some(crate::memory::graph::project_key(workspace)?);
                        draft.scope = if binding.session_only {
                            "session"
                        } else {
                            "project"
                        }
                        .into();
                    } else {
                        draft.scope = "session".into();
                    }
                    if let Some(agent_id) = cand.scope.strip_prefix("agent:") {
                        draft.agent_id = Some(agent_id.into());
                    } else {
                        anyhow::ensure!(cand.scope == "group", "学习裁决范围无效");
                    }
                }
                let entry = self.memory.remember_checked(&draft, check)?;
                self.memory_graph_source_accepted(&entry);
                // 仅深层记忆模式维护数据库投影；文件记忆模式的 memory.md 是显式
                // 用户输入，不得在批准时被数据库投影覆盖。刷新失败也不反转已确认转正。
                if self.config().memory_enabled && self.render_memory_md().is_err() {
                    self.emit_session_event(&source_session.id, "memory.projection.refresh_failed", serde_json::json!({
                        "id":entry.id, "version":entry.version_label(), "projection":"memory.md",
                    }));
                }
                Ok(Promotion {
                    ok: true,
                    commit_unconfirmed: false,
                    ref_id: entry.id.clone(),
                    // 与技能分支同一口径：回执带实际生效的版本号。同内容去重命中已有条目时
                    // 返回的是那条已有条目，版本如实取它——不假设晋升一定产生 v1。
                    version: Some(entry.version_label()),
                    at: crate::types::now_iso(),
                    error: None,
                })
            }
            other => anyhow::bail!("未知转正目标：{other}"),
        }
    }

    // ---------------- 技能版本治理（capability-parity 6.5） ----------------

    /// 技能版本历史（旧→新，含当前版本）。
    pub fn skill_history(&self, id: &str) -> anyhow::Result<Vec<(u64, String)>> {
        self.registry.skill_history(id)
    }

    /// 技能版本历史（旧→新），每行带该版本的完整定义——治理面据此展示
    /// 「这一版写了什么」并选择回滚目标。
    pub fn skill_history_detailed(
        &self,
        id: &str,
    ) -> anyhow::Result<Vec<crate::registry::SkillHistoryRow>> {
        self.registry.skill_history_detailed(id)
    }

    pub fn skill_history_snapshot(
        &self,
        id: &str,
    ) -> anyhow::Result<(Vec<crate::registry::SkillHistoryRow>, Option<u64>, bool)> {
        self.registry.skill_history_snapshot(id)
    }

    pub fn skill_update_content(
        &self,
        id: &str,
        update: &crate::types::SkillContentUpdate,
    ) -> anyhow::Result<crate::types::SkillDef> {
        let written = self.registry.update_skill_content(id, update)?;
        self.emit_session_event(Self::GOVERNANCE_EVENTS, "skill.updated",
            serde_json::json!({ "id": written.id, "version": written.version, "updatedAt": written.updated_at }));
        Ok(written)
    }

    /// 技能是否处于「已删除、历史保留」状态。
    pub fn skill_is_deleted(&self, id: &str) -> anyhow::Result<bool> {
        self.registry.skill_is_deleted(id)
    }

    /// 已删除（历史保留、可回滚恢复）的技能清单——治理面「回滚恢复」入口的数据源。
    pub fn list_deleted_skills(&self) -> anyhow::Result<Vec<crate::registry::DeletedSkill>> {
        self.registry.list_deleted_skills()
    }

    /// 技能回滚（capability-parity 6.5 用户撤销学习）：历史版本经同一校验
    /// 后成为新版本行（版本号单调递增，审计链不断）。事件留痕。
    pub fn skill_rollback(
        &self,
        id: &str,
        to_version: u64,
        by: &str,
    ) -> anyhow::Result<crate::types::SkillDef> {
        let rolled = self.registry.rollback_skill(id, to_version)?;
        self.emit_session_event(
            Self::GOVERNANCE_EVENTS,
            "skill.rolled_back",
            serde_json::json!({
                "id": rolled.id, "toVersion": to_version,
                "newVersion": rolled.version, "by": by,
            }),
        );
        Ok(rolled)
    }

    /// 技能版本化写入（治理面直写；模型自改进走 skill_manage 工具同一链路）。
    /// 治理事件流的会话键。无会话上下文的治理操作（REST/CLI 直接写入/回滚技能）
    /// 归到这条流——它与 `session.<id>.events` 同构、同信封，可经
    /// [`Core::governance_events`] 回读（审计入口），不是某个真实会话。
    pub const GOVERNANCE_EVENTS: &'static str = "global";

    /// 治理事件回读（最新在前）。
    pub fn governance_events(&self, limit: usize) -> anyhow::Result<Vec<serde_json::Value>> {
        let mut rows = self.store.list_events(Self::GOVERNANCE_EVENTS)?;
        rows.reverse();
        rows.truncate(limit);
        Ok(rows)
    }

    /// 版本化写入（治理面直写）；事件归治理流。
    pub fn skill_write_versioned(
        &self,
        skill: &crate::types::SkillDef,
    ) -> anyhow::Result<crate::types::SkillDef> {
        self.skill_write_versioned_in(skill, Self::GOVERNANCE_EVENTS)
    }

    /// 版本化写入，事件归属到 `session_id`（学习候选转正时用来源会话——用户在那里批准，
    /// 「已生效」的事件应当出现在那里；传 [`Core::GOVERNANCE_EVENTS`] 则归治理流）。
    pub fn skill_write_versioned_in(
        &self,
        skill: &crate::types::SkillDef,
        session_id: &str,
    ) -> anyhow::Result<crate::types::SkillDef> {
        self.skill_write_versioned_in_checked(skill, session_id, &|| Ok(()))
    }

    fn skill_write_versioned_in_checked(
        &self,
        skill: &crate::types::SkillDef,
        session_id: &str,
        check: &dyn Fn() -> anyhow::Result<()>,
    ) -> anyhow::Result<crate::types::SkillDef> {
        let written = self.registry.write_skill_versioned_checked(skill, check)?;
        self.emit_session_event(
            session_id,
            "skill.updated",
            serde_json::json!({
                "id": written.id, "version": written.version, "updatedAt": written.updated_at,
            }),
        );
        Ok(written)
    }
}

fn check_spec_export_directories(path: &Path) -> anyhow::Result<()> {
    let forbidden = path.components().any(|component| match component {
        Component::Normal(name) => matches!(
            name.to_string_lossy().to_ascii_lowercase().as_str(),
            "openspec" | ".exmachina" | ".git"
        ),
        _ => false,
    });
    anyhow::ensure!(
        !forbidden,
        "导出路径不能位于 openspec、.exmachina 或 .git 目录"
    );
    Ok(())
}

/// Sibling create-new + rename avoids truncating the previous file on a failed write
/// and does not modify an outside inode through an existing hard link.
fn write_spec_export(target: &Path, content: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    let temporary = target.with_file_name(format!(".spec-export-{}.tmp", crate::types::new_id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let result = (|| -> std::io::Result<()> {
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);
        #[cfg(unix)]
        {
            std::fs::rename(&temporary, target)
        }
        #[cfg(not(unix))]
        {
            let backup =
                target.with_file_name(format!(".spec-export-backup-{}", crate::types::new_id()));
            let had_target = match std::fs::symlink_metadata(target) {
                Ok(_) => {
                    std::fs::rename(target, &backup)?;
                    true
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(error),
            };
            match std::fs::rename(&temporary, target) {
                Ok(()) => {
                    if had_target {
                        std::fs::remove_file(backup)?;
                    }
                    Ok(())
                }
                Err(error) => {
                    if had_target {
                        let _ = std::fs::rename(&backup, target);
                    }
                    Err(error)
                }
            }
        }
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(Into::into)
}

fn validate_spec_export_path(raw: &str) -> anyhow::Result<PathBuf> {
    let raw = raw.trim();
    anyhow::ensure!(!raw.is_empty(), "导出路径不能为空");
    let path = Path::new(raw);
    anyhow::ensure!(!path.is_absolute(), "导出路径必须是项目内相对路径");
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => anyhow::bail!("导出路径不能包含 `.` 路径段"),
            Component::ParentDir => anyhow::bail!("导出路径不能包含 `..` 路径段"),
            Component::RootDir | Component::Prefix(_) => {
                anyhow::bail!("导出路径必须是项目内相对路径")
            }
        }
    }
    anyhow::ensure!(clean.file_name().is_some(), "导出路径必须指定文件名");
    Ok(clean)
}

fn render_spec_markdown(spec: &SpecState) -> anyhow::Result<(String, bool)> {
    static SENSITIVE_ASSIGNMENT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(
        || {
            regex::Regex::new(
                r#"(?i)(?:password|passwd|token|secret|api[_ -]?key|private[_ -]?key|authorization|cookie)\s*["']?\s*[:=]\s*["']?[^\s,;"'`]+"#,
            )
            .expect("static sensitive field regex")
        },
    );
    fn clean(value: &str, redacted: &mut bool) -> anyhow::Result<String> {
        anyhow::ensure!(
            !SENSITIVE_ASSIGNMENT.is_match(value),
            "spec 含疑似密码、token 或密钥字段，拒绝导出"
        );
        let safe = crate::tools::redact_str(value);
        *redacted |= safe != value;
        Ok(safe)
    }

    let mut redacted = spec.redacted;
    let spec_id = clean(&spec.id, &mut redacted)?;
    let goal_id = clean(spec.goal_id.as_deref().unwrap_or("未关联"), &mut redacted)?;
    let source = clean(&spec.source, &mut redacted)?;
    let updated_at = clean(&spec.updated_at, &mut redacted)?;
    let objective = clean(&spec.objective, &mut redacted)?;
    let mut lines = vec![
        "# 编程规格".to_string(),
        String::new(),
        format!("- Spec ID: `{spec_id}`"),
        format!("- Revision: {}", spec.revision),
        format!("- Goal ID: `{goal_id}`"),
        format!("- Source: `{source}`"),
        format!("- Updated: {updated_at}"),
        String::new(),
        "## Objective".to_string(),
        String::new(),
        objective,
    ];
    for (title, values) in [
        ("Scope", &spec.scope),
        ("Constraints", &spec.constraints),
        ("Acceptance", &spec.acceptance),
        ("Verification", &spec.verification),
    ] {
        lines.push(String::new());
        lines.push(format!("## {title}"));
        lines.push(String::new());
        if values.is_empty() {
            lines.push("- (none)".to_string());
        } else {
            for value in values {
                lines.push(format!("- {}", clean(value, &mut redacted)?));
            }
        }
    }
    let content = format!("{}\n", lines.join("\n"));
    anyhow::ensure!(content.len() <= 1_000_000, "spec 超过导出大小上限（1 MB）");
    Ok((content, redacted))
}

fn required_text(value: Option<&str>, name: &str) -> anyhow::Result<String> {
    let value = value.unwrap_or_default().trim();
    if value.is_empty() {
        anyhow::bail!("{name} 不能为空");
    }
    Ok(value.to_string())
}

fn require_status<'a>(
    state: &'a mut GoalState,
    expected: GoalStatus,
    operation: &str,
) -> anyhow::Result<&'a mut GoalState> {
    if state.status != expected {
        anyhow::bail!(
            "只有 {:?} goal 可以 {operation}，当前为 {:?}",
            expected,
            state.status
        );
    }
    Ok(state)
}

fn append_workflow_event(
    core: &Core,
    session_id: &str,
    kind: &str,
    payload: Value,
) -> anyhow::Result<()> {
    let envelope = Envelope::new(
        format!("session.{session_id}.workflow"),
        "command-service",
        "workflow",
        kind,
        session_id,
        payload,
    );
    core.store.append_event(&envelope)?;
    crate::types::broadcast_core_event(
        &core.events,
        crate::types::CoreEvent {
            kind: kind.to_string(),
            session_id: session_id.to_string(),
            payload: envelope.payload.clone(),
        },
    );
    Ok(())
}

fn latest_payload<T: for<'de> Deserialize<'de>>(
    core: &Core,
    session_id: &str,
    kind: &str,
) -> anyhow::Result<Option<T>> {
    let events = core.store.list_events(session_id)?;
    for event in events.into_iter().rev() {
        if event
            .get("kind")
            .or_else(|| event.get("type"))
            .and_then(Value::as_str)
            != Some(kind)
        {
            continue;
        }
        let payload = event.get("payload").cloned().unwrap_or(Value::Null);
        if let Some(state) = payload.get("state") {
            return Ok(Some(serde_json::from_value(state.clone())?));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ExmConfig;
    use std::sync::Arc;

    fn core() -> Arc<Core> {
        let root = std::env::temp_dir().join(format!("exm-workflow-{}", crate::types::new_id()));
        std::fs::create_dir_all(&root).unwrap();
        let config = ExmConfig::load(&root);
        crate::test_support::seed_registry(&config.agents_dir);
        Arc::new(Core::with_config(config).unwrap())
    }

    #[test]
    fn goal_state_machine_persists_and_checks_revision() {
        let core = core();
        let session = core.create_session("workflow").unwrap();
        let goal = core
            .goal_update(&session.id, "start", Some("修复测试"), None, None, None)
            .unwrap();
        assert_eq!(goal.status, GoalStatus::Active);
        assert_eq!(
            core.goal_get(&session.id).unwrap().unwrap().objective,
            "修复测试"
        );
        let paused = core
            .goal_update(&session.id, "pause", None, None, None, Some(goal.revision))
            .unwrap();
        assert_eq!(paused.status, GoalStatus::Paused);
        assert!(core
            .goal_update(&session.id, "resume", None, None, None, Some(goal.revision))
            .is_err());
        assert!(core
            .goal_update(
                &session.id,
                "resume",
                None,
                None,
                None,
                Some(paused.revision)
            )
            .is_ok());
    }

    #[test]
    fn spec_is_session_state_and_links_current_goal() {
        let core = core();
        let session = core.create_session("workflow").unwrap();
        let goal = core
            .goal_update(&session.id, "start", Some("目标"), None, None, None)
            .unwrap();
        let spec = core
            .spec_update(
                &session.id,
                "实现目标",
                vec!["src".into()],
                vec!["不修改生产配置".into()],
                vec!["cargo test".into()],
                vec!["测试通过".into()],
                None,
            )
            .unwrap();
        assert_eq!(spec.goal_id.as_deref(), Some(goal.id.as_str()));
        assert_eq!(core.spec_get(&session.id).unwrap().unwrap().revision, 1);
        assert!(core
            .store
            .list_events(&session.id)
            .unwrap()
            .iter()
            .any(|event| {
                event["kind"] == "workflow.spec.changed" || event["type"] == "workflow.spec.changed"
            }));
    }

    /// capability-parity 4.5：goal/spec/plan/todo 四者并存的关联视图——
    /// 「目标/规格/方案/执行进度」关系一次可见；修改 spec 不自动批准 plan；
    /// goal 完成必须有真实验证证据（空证据拒绝）。
    #[test]
    fn workflow_relation_shows_four_layers_and_keeps_boundaries() {
        let core = core();
        let session = core.create_session("workflow-relation").unwrap();
        let sid = &session.id;

        // 空态：relation 如实返回全空（不虚造）
        let empty = core.workflow_relation(sid).unwrap();
        assert!(empty.goal.is_none());
        assert!(empty.spec.is_none());
        assert!(!empty.plan_mode);
        assert_eq!(empty.plan_items, 0);
        assert!(!empty.todo_present);

        // 三层并存：goal + spec + plan 条目
        let goal = core
            .goal_update(sid, "start", Some("交付解析器"), None, None, None)
            .unwrap();
        let spec = core
            .spec_update(
                sid,
                "实现目标",
                vec!["src".into()],
                vec!["不修改生产配置".into()],
                vec!["cargo test".into()],
                vec!["测试通过".into()],
                None,
            )
            .unwrap();
        crate::plan::set_plan_mode(sid, true);
        crate::plan::push_item(
            sid,
            crate::plan::PlanItem {
                id: "rel-1".into(),
                action: "write".into(),
                tool: "fs_write".into(),
                target: "src/parser.rs".into(),
                args: serde_json::json!({ "path": "src/parser.rs", "content": "x" }),
                created_at: now_iso(),
            },
        );
        crate::todo::write(sid, vec![("步骤一".into(), "pending".into())]);

        let relation = core.workflow_relation(sid).unwrap();
        let g = relation.goal.as_ref().unwrap();
        assert_eq!(g.id, goal.id, "goal 关联：同 id");
        assert_eq!(g.revision, goal.revision, "goal 版本一致");
        let s = relation.spec.as_ref().unwrap();
        assert_eq!(s.id, spec.id, "spec 关联：同 id");
        assert_eq!(
            s.goal_id.as_deref(),
            Some(goal.id.as_str()),
            "spec → goal 关联可见"
        );
        assert!(relation.plan_mode, "plan 模式位在关系中");
        assert_eq!(relation.plan_items, 1, "plan 条目数在关系中");
        assert!(relation.todo_present, "todo 执行进度在关系中");

        // 边界一：修改 spec 不自动批准 plan——清单保留、模式位不动、
        // 无 plan.approved 事件（批准只能显式 approve）
        let _ = core
            .spec_update(
                sid,
                "实现目标（v2：加错误恢复）",
                vec!["src".into()],
                vec![],
                vec![],
                vec![],
                None,
            )
            .unwrap();
        let after = core.workflow_relation(sid).unwrap();
        assert!(after.plan_mode, "spec 修改后仍 plan 模式（不自动批准）");
        assert_eq!(after.plan_items, 1, "清单条目保留（不自动回放）");
        assert!(
            !core.store.list_events(sid).unwrap().iter().any(|event| {
                let kind = event["kind"].as_str().or(event["type"].as_str());
                kind == Some("plan.approved")
            }),
            "无 plan.approved 事件"
        );

        // 边界二：goal 完成必须有真实验证证据——空证据拒绝
        assert!(
            core.goal_update(sid, "complete", None, None, None, None)
                .is_err(),
            "complete 无验证证据必须拒绝"
        );
        let done = core
            .goal_update(
                sid,
                "complete",
                None,
                None,
                Some("cargo test 全绿（证据）"),
                None,
            )
            .unwrap();
        assert_eq!(done.status, GoalStatus::Completed);
        assert_eq!(done.verification.len(), 1, "证据入档");
        let g2 = core.workflow_relation(sid).unwrap().goal.unwrap();
        assert_eq!(g2.status, GoalStatus::Completed, "关联视图反映终态");

        // 清理（静态 plan/todo 状态不跨测试泄漏）
        crate::plan::set_plan_mode(sid, false);
        crate::plan::approve(sid);
        crate::todo::write(sid, vec![]);
    }

    #[test]
    fn spec_export_is_explicit_project_scoped_and_redacts_content() {
        let core = core();
        let session = core.create_session("workflow-export").unwrap();
        let root = core.config().workspace_root.clone();
        let spec = core
            .spec_update(
                &session.id,
                "实现安全导出 sk-abcdefgh12345678",
                vec!["src/".into()],
                vec!["不得写入 openspec".into()],
                vec!["导出文件存在".into()],
                vec!["读取文件并检查内容".into()],
                None,
            )
            .unwrap();
        assert!(spec.redacted);
        assert!(!spec.objective.contains("sk-abcdefgh12345678"));
        let saved = core.spec_get(&session.id).unwrap().unwrap();
        assert!(saved.redacted);
        assert_eq!(saved.objective, spec.objective);
        assert!(!root.join("docs/spec.md").exists());

        let receipt = core.spec_export(&session.id, "docs/spec.md").unwrap();
        assert_eq!(receipt.spec_id, spec.id);
        assert!(receipt.redacted);
        let content = std::fs::read_to_string(root.join("docs/spec.md")).unwrap();
        assert!(content.contains("## Scope"));
        assert!(content.contains("sk-***"));
        assert!(!content.contains("sk-abcdefgh12345678"));
        assert!(core
            .store
            .list_events(&session.id)
            .unwrap()
            .iter()
            .any(|event| {
                event
                    .get("kind")
                    .or_else(|| event.get("type"))
                    .and_then(Value::as_str)
                    == Some("workflow.spec.exported")
            }));

        std::fs::write(root.join("docs/spec.md"), "previous spec").unwrap();
        core.spec_export(&session.id, "docs/spec.md").unwrap();
        assert!(core
            .store
            .drain_checkpoint_refs(&session.id)
            .unwrap()
            .iter()
            .any(|reference| reference.ends_with("docs/spec.md")));

        assert!(core.spec_export(&session.id, "../outside.md").is_err());
        assert!(core.spec_export(&session.id, "openspec/change.md").is_err());
        assert!(core
            .spec_export(&session.id, root.join("absolute.md").to_str().unwrap())
            .is_err());

        #[cfg(unix)]
        {
            let outside =
                std::env::temp_dir().join(format!("exm-spec-outside-{}", crate::types::new_id()));
            std::fs::create_dir_all(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, root.join("linked-outside")).unwrap();
            assert!(core
                .spec_export(&session.id, "linked-outside/leak.md")
                .is_err());
            assert!(!outside.join("leak.md").exists());
            std::fs::create_dir_all(root.join("openspec")).unwrap();
            std::os::unix::fs::symlink(root.join("openspec"), root.join("spec-alias")).unwrap();
            assert!(core
                .spec_export(&session.id, "spec-alias/not-allowed.md")
                .is_err());
            assert!(!root.join("openspec/not-allowed.md").exists());

            std::fs::write(outside.join("original.md"), "outside sentinel").unwrap();
            std::fs::hard_link(outside.join("original.md"), root.join("hardlink.md")).unwrap();
            core.spec_export(&session.id, "hardlink.md").unwrap();
            assert_eq!(
                std::fs::read_to_string(outside.join("original.md")).unwrap(),
                "outside sentinel"
            );
            let _ = std::fs::remove_dir_all(outside);
        }

        core.spec_update(
            &session.id,
            "token=do-not-export",
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some(receipt.revision),
        )
        .unwrap();
        assert!(core.spec_export(&session.id, "docs/sensitive.md").is_err());
        assert!(!root.join("docs/sensitive.md").exists());
        let current = core.spec_get(&session.id).unwrap().unwrap();
        core.spec_clear(&session.id, Some(current.revision))
            .unwrap();
        assert!(core.spec_get(&session.id).unwrap().is_none());
        assert!(core
            .spec_update(
                &session.id,
                "stale revision",
                vec![],
                vec![],
                vec![],
                vec![],
                Some(current.revision)
            )
            .is_err());
        assert!(core
            .spec_clear(&session.id, Some(current.revision))
            .is_err());
    }

    #[tokio::test]
    async fn spec_export_uses_pinned_project_and_rejects_other_request_workspace() {
        let core = core();
        let root = core.config().workspace_root.clone();
        let project = root.join("pinned-project");
        let other = root.join("other-project");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let session = core
            .store
            .create_session_in(
                "pinned-spec",
                &core.registry.active_scope(),
                Some(project.to_string_lossy().into_owned()),
            )
            .unwrap();
        assert_eq!(session.workspace.as_deref(), project.to_str());
        core.spec_update(
            &session.id,
            "pinned export",
            vec![],
            vec![],
            vec![],
            vec![],
            None,
        )
        .unwrap();
        let result = crate::workspace::scope(Some(other.clone()), async {
            core.spec_export(&session.id, "wrong.md")
        })
        .await;
        assert!(result.is_err());
        assert!(!other.join("wrong.md").exists());
        core.spec_export(&session.id, "correct.md").unwrap();
        assert!(project.join("correct.md").is_file());
        assert!(!root.join("correct.md").exists());
    }

    /// capability-parity 4.1：重复请求幂等（pause×2/resume×2/block×2/clear×2
    /// 均 Ok 且状态不变）；预算只能在 start/edit 设置；审计轨迹逐操作留痕；
    /// 旧会话（无 goal 事件）读取为 None 不报错。
    #[test]
    fn goal幂等预算审计与旧会话兼容() {
        let core = core();
        let session = core.create_session("goal-41").unwrap();
        let sid = &session.id;

        // 旧会话兼容：全新会话无 goal 事件 → None
        assert!(core.goal_get(sid).unwrap().is_none());

        // start 带预算
        let g = core
            .goal_update_scoped(
                sid,
                "start",
                Some("交付 v2 功能"),
                None,
                None,
                None,
                Some(50_000),
            )
            .unwrap();
        assert_eq!(g.token_budget, Some(50_000));
        assert_eq!(g.status, GoalStatus::Active);
        assert_eq!(g.audit.last().unwrap(), "start@1");

        // 幂等：pause ×2
        let p1 = core
            .goal_update(sid, "pause", None, None, None, None)
            .unwrap();
        assert_eq!(p1.status, GoalStatus::Paused);
        let p2 = core
            .goal_update(sid, "pause", None, None, None, None)
            .unwrap();
        assert_eq!(p2.status, GoalStatus::Paused, "重复 pause 幂等成功");
        assert_eq!(p2.revision, p1.revision + 1, "revision 仍递增（审计可见）");

        // 幂等：resume ×2（Active 再 resume Ok）
        core.goal_update(sid, "resume", None, None, None, None)
            .unwrap();
        let r2 = core
            .goal_update(sid, "resume", None, None, None, None)
            .unwrap();
        assert_eq!(r2.status, GoalStatus::Active, "重复 resume 幂等成功");

        // 预算只在 start/edit：pause 时设置被拒绝
        assert!(core
            .goal_update_scoped(sid, "pause", None, None, None, None, Some(100))
            .is_err());

        // edit 改预算
        let e = core
            .goal_update_scoped(
                sid,
                "edit",
                Some("交付 v2.1 功能"),
                None,
                None,
                None,
                Some(80_000),
            )
            .unwrap();
        assert_eq!(e.token_budget, Some(80_000));
        assert_eq!(e.objective, "交付 v2.1 功能");

        // 幂等：block ×2
        let b1 = core
            .goal_update(sid, "block", None, Some("外部依赖未就绪"), None, None)
            .unwrap();
        assert_eq!(b1.status, GoalStatus::Blocked);
        let b2 = core
            .goal_update(sid, "block", None, None, None, None)
            .unwrap();
        assert_eq!(b2.status, GoalStatus::Blocked, "重复 block 幂等成功");

        // 幂等：complete ×2（第二次无新证据也 Ok）
        core.goal_update(sid, "resume", None, None, None, None)
            .unwrap();
        let c1 = core
            .goal_update(
                sid,
                "complete",
                None,
                None,
                Some("验收：全部测试通过（mock 证据）"),
                None,
            )
            .unwrap();
        assert_eq!(c1.status, GoalStatus::Completed);
        assert_eq!(c1.verification.len(), 1);
        let c2 = core
            .goal_update(sid, "complete", None, None, None, None)
            .unwrap();
        assert_eq!(c2.status, GoalStatus::Completed, "重复 complete 幂等成功");
        assert_eq!(c2.verification.len(), 1, "无新证据不追加");

        // 幂等：clear ×2
        core.goal_update(sid, "clear", None, None, None, None)
            .unwrap();
        let cl2 = core
            .goal_update(sid, "clear", None, None, None, None)
            .unwrap();
        assert_eq!(cl2.status, GoalStatus::Cleared, "重复 clear 幂等成功");

        // 审计轨迹完整可回放（每次操作一条）
        let final_state = core.goal_get(sid).unwrap().unwrap();
        assert!(
            final_state.audit.len() >= 10,
            "审计轨迹：{:?}",
            final_state.audit
        );
        assert!(final_state.audit.iter().all(|a| a.contains('@')));

        // 最多一个 goal：clear 后可重新 start（同 id 槽位复用，预算/验证清零口径
        // 由状态机保证——新 goal 从 Active 起步）
        let g2 = core
            .goal_update(sid, "start", Some("新目标"), None, None, None)
            .unwrap();
        assert_eq!(g2.status, GoalStatus::Active, "clear 后重新 start 生效");
        assert!(g2.revision > cl2.revision, "revision 继续单调递增");
        assert_eq!(g2.token_budget, None, "clear 后预算清空");
    }

    // ---------------- 学习候选转正（capability-parity 6.4 → 6.5 衔接） ----------------

    mod promotion_tests {
        use super::*;
        use crate::learning_candidates::{CandidateDraft, CandidateEvidenceKind};

        /// 来源会话绑定工作区，本轮暂存里有一条成功的写回执——走真实证据路径。
        fn seeded(
            core: &Core,
            target: &str,
            target_id: Option<&str>,
            scope: &str,
            content: &str,
            triggers: &[&str],
        ) -> crate::learning_candidates::LearningCandidate {
            seeded_with_goal(core, target, target_id, scope, content, triggers, "修测试")
        }

        fn seeded_with_goal(
            core: &Core,
            target: &str,
            target_id: Option<&str>,
            scope: &str,
            content: &str,
            triggers: &[&str],
            source_goal: &str,
        ) -> crate::learning_candidates::LearningCandidate {
            let ws = std::env::temp_dir().join(format!("exm-promo-{}", crate::types::new_id()));
            std::fs::create_dir_all(&ws).unwrap();
            std::fs::write(ws.join("ARTIFACT.md"), "x").unwrap();
            let session = core
                .store
                .create_session_in(
                    "promo",
                    &core.registry.active_group(),
                    Some(ws.to_string_lossy().into_owned()),
                )
                .unwrap();
            crate::round_trace::begin(&session.id);
            crate::round_trace::push_tool(
                &session.id,
                crate::round_trace::ToolCallRecord {
                    call_id: "w1".into(),
                    agent_id: "exmachina".into(),
                    tool: "filesystem".into(),
                    args: serde_json::json!({ "op": "write", "path": "ARTIFACT.md", "content": "x" }),
                    ok: true,
                    duration_ms: 1,
                    summary: String::new(),
                },
            );
            let triggers: Vec<String> = triggers.iter().map(|s| s.to_string()).collect();
            let evidence = vec![(CandidateEvidenceKind::ArtifactFile, "ARTIFACT.md".into())];
            let draft = CandidateDraft {
                target,
                target_id,
                title: "发布前跑全量测试",
                content,
                scope,
                triggers: &triggers,
                source_session: &session.id,
                source_goal,
                evidence: &evidence,
            };
            let cand = core.learning_submit(&draft).expect("真实证据候选应过审");
            crate::round_trace::end(&session.id);
            cand
        }

        fn seeded_agent(
            core: &Core,
            target_id: &str,
        ) -> (
            crate::learning_candidates::LearningCandidate,
            crate::types::Session,
            crate::types::AgentDefinition,
        ) {
            let group = core
                .registry
                .create_group(None, "学习个体冻结夹具", "只在隔离测试目录登记")
                .unwrap();
            let mut definition = core
                .registry
                .agents_in_group(&core.registry.active_group())
                .into_iter()
                .next()
                .unwrap();
            definition.identifier = "learning-member".into();
            definition.name = "原登记个体".into();
            definition.prompt_file = "learning-member.md".into();
            let definition = core
                .registry
                .upsert_agent(&group.id, definition, None)
                .unwrap();
            let source = core
                .create_session_for_target_in(
                    "原个体来源",
                    &group.id,
                    Some(core.config().workspace_root.display().to_string()),
                )
                .unwrap();
            crate::round_trace::begin(&source.id);
            crate::round_trace::push_tool(
                &source.id,
                crate::round_trace::ToolCallRecord {
                    call_id: "agent-source-receipt".into(),
                    agent_id: definition.identifier.clone(),
                    tool: "terminal".into(),
                    args: serde_json::json!({"command":"cargo test -p exm-core"}),
                    ok: true,
                    duration_ms: 1,
                    summary: String::new(),
                },
            );
            let draft = CandidateDraft {
                target: "skill",
                target_id: Some(target_id),
                title: "个体私域经验",
                content: "原个体登记内核验。",
                scope: "agent:learning-member",
                triggers: &["核验".into()],
                source_session: &source.id,
                source_goal: "核验个体冻结范围",
                evidence: &[(
                    CandidateEvidenceKind::ToolReceipt,
                    "agent-source-receipt".into(),
                )],
            };
            let candidate = core.learning_submit(&draft).unwrap();
            crate::round_trace::end(&source.id);
            (candidate, source, definition)
        }

        #[test]
        fn 个体候选提交时冻结登记_替换后不按当前成员转正_既有技能也停止读取() {
            let core = core();
            let (candidate, source, mut member) = seeded_agent(&core, "agent-private-first");
            assert_eq!(
                candidate
                    .source_binding
                    .as_ref()
                    .unwrap()
                    .agent
                    .as_ref()
                    .unwrap()
                    .identifier,
                member.identifier
            );
            let decided = core
                .learning_decide(&candidate.id, true, "governance", None)
                .unwrap();
            assert!(decided.promotion.unwrap().ok);
            let written = core
                .skills()
                .unwrap()
                .into_iter()
                .find(|skill| skill.id == "agent-private-first")
                .unwrap();
            assert!(crate::skill_selection::visible_in_session(
                &core.store,
                &written,
                Some(&source.id),
                Some(&core.registry)
            ));
            assert!(
                !crate::skill_selection::visible_in_session(
                    &core.store,
                    &written,
                    Some(&source.id),
                    None
                ),
                "缺当前登记证明不猜测可见"
            );
            member.description.push_str(" 已改变的登记");
            core.registry
                .upsert_agent(&source.group_id, member, None)
                .unwrap();
            assert!(!crate::skill_selection::visible_in_session(
                &core.store,
                &written,
                Some(&source.id),
                Some(&core.registry)
            ));

            let (pending, original, mut changed) = seeded_agent(&core, "agent-private-late");
            changed.description.push_str(" 后来替换的个体");
            core.registry
                .upsert_agent(&original.group_id, changed, None)
                .unwrap();
            let result = core
                .learning_decide(&pending.id, true, "governance", None)
                .unwrap();
            assert!(!result.promotion.unwrap().ok);
            assert!(core
                .skills()
                .unwrap()
                .iter()
                .all(|skill| skill.id != "agent-private-late"));
        }

        #[test]
        fn 个体登记在技能最终替换前改变仍阻止写入_批准事实保留() {
            let core = core();
            let (candidate, source, mut member) = seeded_agent(&core, "agent-private-final-cas");
            member.description.push_str(" 临提交改变登记");
            let changed = std::cell::Cell::new(false);
            let config = core.config();
            let skill_dir = config
                .agents_dir
                .parent()
                .unwrap_or(&config.agents_dir)
                .join("entities/skills/agent-private-final-cas");
            let result = core
                .learning_decide_checked(&candidate.id, true, "governance", None, &|_| {
                    let staged = std::fs::read_dir(&skill_dir).ok().is_some_and(|entries| {
                        entries
                            .filter_map(|entry| entry.ok())
                            .any(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
                    });
                    if staged && !changed.replace(true) {
                        core.registry
                            .upsert_agent(&source.group_id, member.clone(), None)?;
                    }
                    Ok(())
                })
                .unwrap();
            assert!(changed.get(), "故障必须命中临时文件已同步后的提交窗口");
            assert_eq!(result.status, "approved");
            assert!(!result.promotion.unwrap().ok);
            assert!(!skill_dir.join("SKILL.md").exists());
        }

        #[test]
        fn 同定义删除重建或受限字段改回原值不复活学习绑定_旧句柄不拼接新代际() {
            for action in ["recreate", "description", "model", "link"] {
                let core = core();
                let (candidate, source, member) = seeded_agent(&core, "registration-lifecycle");
                let original = candidate.source_binding.as_ref().unwrap();
                let previous_registration = &original.agent.as_ref().unwrap().registration;
                let stale = crate::registry::LocalRegistry::new(&core.config().agents_dir).unwrap();
                match action {
                    "recreate" => {
                        core.registry
                            .remove_agent(&source.group_id, &member.identifier)
                            .unwrap();
                        core.registry
                            .upsert_agent(&source.group_id, member.clone(), None)
                            .unwrap();
                    }
                    "description" => {
                        core.registry
                            .update_agent(
                                &member.identifier,
                                &crate::registry::AgentPatch {
                                    description: Some("后来修改过的职责".into()),
                                    ..Default::default()
                                },
                            )
                            .unwrap();
                        core.registry
                            .update_agent(
                                &member.identifier,
                                &crate::registry::AgentPatch {
                                    description: Some(member.description.clone()),
                                    ..Default::default()
                                },
                            )
                            .unwrap();
                    }
                    "model" => {
                        core.registry
                            .set_agent_model(&member.identifier, "not-called-model")
                            .unwrap();
                        core.registry
                            .set_agent_model(
                                &member.identifier,
                                member.model_hint.as_deref().unwrap_or(""),
                            )
                            .unwrap();
                    }
                    "link" => {
                        let allowed =
                            std::collections::HashSet::from(["not-called-link".to_string()]);
                        core.registry
                            .set_agent_link(&member.identifier, Some("not-called-link"), &allowed)
                            .unwrap();
                        core.registry
                            .set_agent_link(&member.identifier, member.link.as_deref(), &allowed)
                            .unwrap();
                    }
                    _ => unreachable!(),
                }
                assert!(
                    crate::skill_selection::check_source_in_registry(
                        &core.store,
                        &core.registry,
                        original
                    )
                    .is_err(),
                    "{action}"
                );
                let next = crate::skill_selection::freeze_agent(
                    &core.registry,
                    &source,
                    &member.identifier,
                )
                .unwrap();
                assert_ne!(
                    &next.registration, previous_registration,
                    "{action}: 相同定义不是同次登记"
                );
                assert!(
                    crate::skill_selection::check_source_in_registry(&core.store, &stale, original)
                        .is_err(),
                    "{action}: 旧缓存不得随新宿主登记复活原候选"
                );
                let decided = core
                    .learning_decide(&candidate.id, true, "governance", None)
                    .unwrap();
                assert_eq!(decided.status, "approved");
                assert!(!decided.promotion.unwrap().ok);
                assert!(core
                    .skills()
                    .unwrap()
                    .iter()
                    .all(|skill| skill.id != "registration-lifecycle"));
            }
        }

        #[test]
        fn 路由编辑和清理连结均失效学习代际_不只依赖当前定义摘要() {
            let core = core();
            let (_, source, member) = seeded_agent(&core, "registration-routing");
            let registry = &core.registry;
            let original =
                crate::skill_selection::freeze_agent(registry, &source, &member.identifier)
                    .unwrap();
            registry
                .set_agent_model_routing(
                    Some(&source.group_id),
                    &member.identifier,
                    Default::default(),
                )
                .unwrap();
            let routed =
                crate::skill_selection::freeze_agent(registry, &source, &member.identifier)
                    .unwrap();
            assert_ne!(original.registration, routed.registration);
            let allowed = std::collections::HashSet::from(["removed-link".to_string()]);
            registry
                .set_agent_link(&member.identifier, Some("removed-link"), &allowed)
                .unwrap();
            let linked =
                crate::skill_selection::freeze_agent(registry, &source, &member.identifier)
                    .unwrap();
            assert_eq!(registry.prune_stale_links("removed-link").unwrap(), 1);
            let pruned =
                crate::skill_selection::freeze_agent(registry, &source, &member.identifier)
                    .unwrap();
            assert_ne!(linked.registration, pruned.registration);
            assert!(registry
                .agents_in_group(&source.group_id)
                .iter()
                .find(|definition| definition.identifier == member.identifier)
                .unwrap()
                .link
                .is_none());
        }

        #[test]
        fn 独立个体同定义删除重建不延续旧学习范围_读取不建立缺失代际() {
            let core = core();
            let (_, _, mut member) = seeded_agent(&core, "independent-learning-fixture");
            member.identifier = "independent-learning-member".into();
            member.prompt_file.clear();
            let member = core.registry.upsert_single(member, None).unwrap();
            let source = core
                .create_session_for_target_in(
                    "独立个体原来源",
                    &format!("single:{}", member.identifier),
                    Some(core.config().workspace_root.display().to_string()),
                )
                .unwrap();
            let mut binding = crate::skill_selection::freeze_source(&core.store, &source).unwrap();
            binding.agent = Some(
                crate::skill_selection::freeze_agent(&core.registry, &source, &member.identifier)
                    .unwrap(),
            );
            assert!(crate::skill_selection::check_source_in_registry(
                &core.store,
                &core.registry,
                &binding
            )
            .is_ok());
            core.registry.remove_single(&member.identifier).unwrap();
            core.registry.upsert_single(member.clone(), None).unwrap();
            assert!(crate::skill_selection::check_source_in_registry(
                &core.store,
                &core.registry,
                &binding
            )
            .is_err());
            let next =
                crate::skill_selection::freeze_agent(&core.registry, &source, &member.identifier)
                    .unwrap();
            assert_eq!(next.definition, binding.agent.as_ref().unwrap().definition);
            assert_ne!(
                next.registration,
                binding.agent.as_ref().unwrap().registration
            );
            let mut legacy = binding.clone();
            legacy.agent.as_mut().unwrap().registration.clear();
            assert!(
                crate::skill_selection::check_source_in_registry(
                    &core.store,
                    &core.registry,
                    &legacy
                )
                .is_err(),
                "缺代际的旧摘要只供治理，不能读时补票"
            );
        }

        #[test]
        fn 个体学习记忆保留来源和登记代际_失效后不再召回或渲染() {
            let core = core();
            let group = core
                .registry
                .create_group(None, "学习记忆代际夹具", "隔离登记")
                .unwrap();
            let mut member = core
                .registry
                .agents_in_group(&core.registry.active_group())
                .into_iter()
                .next()
                .unwrap();
            member.identifier = "memory-generation-member".into();
            member.name = "冻结个体".into();
            member.prompt_file = "memory-generation-member.md".into();
            let member = core.registry.upsert_agent(&group.id, member, None).unwrap();
            let source = core
                .create_session_for_target_in(
                    "学习记忆来源",
                    &group.id,
                    Some(core.config().workspace_root.display().to_string()),
                )
                .unwrap();
            crate::round_trace::begin(&source.id);
            crate::round_trace::push_tool(
                &source.id,
                crate::round_trace::ToolCallRecord {
                    call_id: "memory-generation-receipt".into(),
                    agent_id: member.identifier.clone(),
                    tool: "terminal".into(),
                    args: serde_json::json!({"command":"cargo test -p exm-core"}),
                    ok: true,
                    duration_ms: 1,
                    summary: String::new(),
                },
            );
            let candidate = core
                .learning_submit(&CandidateDraft {
                    target: "memory",
                    target_id: None,
                    title: "登记代际经验",
                    content: "仅原个体登记可召回的长期经验。",
                    scope: "agent:memory-generation-member",
                    triggers: &["代际经验".into()],
                    source_session: &source.id,
                    source_goal: "核验学习记忆代际",
                    evidence: &[(
                        CandidateEvidenceKind::ToolReceipt,
                        "memory-generation-receipt".into(),
                    )],
                })
                .unwrap();
            crate::round_trace::end(&source.id);
            let approved = core
                .learning_decide(&candidate.id, true, "governance", None)
                .unwrap();
            let promotion = approved.promotion.unwrap();
            assert!(promotion.ok, "{:?}", promotion.error);
            let entry = core.memory.get_entry(&promotion.ref_id).unwrap().unwrap();
            assert_eq!(entry.learning_source_scope, candidate.source_binding);
            assert!(crate::skill_selection::visible_memory_in_session(
                &core.store,
                &core.registry,
                &entry,
                &source.id,
                &member.identifier
            )
            .unwrap());
            let context = crate::memory::graph::GraphAgentContext::for_session(
                &source,
                Some(&member.identifier),
            )
            .unwrap();
            let visible = |entry: &crate::memory::MemoryEntry| {
                crate::skill_selection::visible_memory_in_session(
                    &core.store,
                    &core.registry,
                    entry,
                    &source.id,
                    &member.identifier,
                )
            };
            let recalled = core
                .memory
                .graph_recall_with_model_checked(
                    &context,
                    "登记代际经验",
                    8,
                    None,
                    1,
                    crate::memory::graph::GraphQueryLimits::default(),
                    &visible,
                )
                .unwrap();
            assert!(recalled.hits.iter().any(|hit| hit.entry.id == entry.id));

            let shallow = std::path::PathBuf::from("/tmp/opencode")
                .join(format!("memory-generation-{}.md", crate::types::new_id()));
            core.memory
                .render_agent_memory_md(&member.identifier, Some(&group.id), &shallow)
                .unwrap();
            assert!(
                !std::fs::read_to_string(&shallow)
                    .unwrap()
                    .contains(&entry.body),
                "未核验浅层文件不得携带候选内容"
            );
            let _ = std::fs::remove_file(&shallow);

            let mut replacement = member.clone();
            replacement.name.push_str("-recreated");
            core.registry
                .upsert_agent(&group.id, replacement, None)
                .unwrap();
            assert!(
                !crate::skill_selection::visible_memory_in_session(
                    &core.store,
                    &core.registry,
                    &entry,
                    &source.id,
                    &member.identifier
                )
                .unwrap_or(false),
                "同名登记的新代际不能复活旧记忆"
            );
            core.registry
                .upsert_agent(&group.id, member.clone(), None)
                .unwrap();
            assert!(
                !visible(&entry).unwrap(),
                "恢复完全相同定义也不能续接旧记忆登记"
            );
            assert!(core
                .memory
                .graph_recall_with_model_checked(
                    &context,
                    "登记代际经验",
                    8,
                    None,
                    1,
                    crate::memory::graph::GraphQueryLimits::default(),
                    &visible
                )
                .unwrap()
                .hits
                .iter()
                .all(|hit| hit.entry.id != entry.id));
            core.registry.delete_group(&group.id).unwrap();
            let recreated = core
                .registry
                .create_group(
                    Some(group.id.clone()),
                    "同名重建学习记忆夹具",
                    "新组登记代际",
                )
                .unwrap();
            core.registry
                .upsert_agent(&recreated.id, member.clone(), None)
                .unwrap();
            assert!(
                !visible(&entry).unwrap_or(false),
                "同名重建组及个体均不能接管旧学习记忆"
            );
            assert!(core
                .memory
                .graph_recall_with_model(
                    &context,
                    "登记代际经验",
                    8,
                    None,
                    1,
                    crate::memory::graph::GraphQueryLimits::default()
                )
                .unwrap()
                .hits
                .iter()
                .all(|hit| hit.entry.id != entry.id));
        }

        #[test]
        fn 组级学习记忆与技能在组删除同名重建后不再可见() {
            let core = core();
            let group = core
                .registry
                .create_group(None, "组级学习代际夹具", "删除重建后不可接管")
                .unwrap();
            let workspace =
                std::env::temp_dir().join(format!("exm-group-learning-{}", crate::types::new_id()));
            std::fs::create_dir_all(&workspace).unwrap();
            std::fs::write(workspace.join("ARTIFACT.md"), "group learning evidence").unwrap();
            let source = core
                .create_session_for_target_in(
                    "组级学习原来源",
                    &group.id,
                    Some(workspace.to_string_lossy().into_owned()),
                )
                .unwrap();
            let binding = crate::skill_selection::freeze_source(&core.store, &source).unwrap();
            let skill = crate::types::SkillDef {
                id: "group-learning-generation".into(),
                name: "组级冻结经验".into(),
                source: "learning".into(),
                visibility: Some(crate::types::SkillVisibility::Scoped(binding.clone())),
                triggers: vec!["组代际核验".into()],
                instructions: "原组内经验".into(),
                ..Default::default()
            };
            assert!(crate::skill_selection::visible_in_session(
                &core.store,
                &skill,
                Some(&source.id),
                Some(&core.registry)
            ));

            crate::round_trace::begin(&source.id);
            crate::round_trace::push_tool(
                &source.id,
                crate::round_trace::ToolCallRecord {
                    call_id: "group-learning-receipt".into(),
                    agent_id: "exmachina".into(),
                    tool: "terminal".into(),
                    args: serde_json::json!({"command":"cargo test -p exm-core"}),
                    ok: true,
                    duration_ms: 1,
                    summary: String::new(),
                },
            );
            let candidate = core
                .learning_submit(&CandidateDraft {
                    target: "memory",
                    target_id: None,
                    title: "组级冻结记忆",
                    content: "只属于原组代际的学习经验。",
                    scope: "group",
                    triggers: &["组代际记忆".into()],
                    source_session: &source.id,
                    source_goal: "核验组级学习来源",
                    evidence: &[(
                        CandidateEvidenceKind::ToolReceipt,
                        "group-learning-receipt".into(),
                    )],
                })
                .unwrap();
            let pending = core
                .learning_submit(&CandidateDraft {
                    target: "memory",
                    target_id: None,
                    title: "待转正组经验",
                    content: "组登记失效后不得转正的学习经验。",
                    scope: "group",
                    triggers: &["组转正复核".into()],
                    source_session: &source.id,
                    source_goal: "复核失效组转正",
                    evidence: &[(
                        CandidateEvidenceKind::ToolReceipt,
                        "group-learning-receipt".into(),
                    )],
                })
                .unwrap();
            crate::round_trace::end(&source.id);
            let promoted = core
                .learning_decide(&candidate.id, true, "governance", None)
                .unwrap();
            let entry = core
                .memory
                .get_entry(&promoted.promotion.unwrap().ref_id)
                .unwrap()
                .unwrap();
            let visible = |session_id: &str| {
                crate::skill_selection::visible_memory_in_session(
                    &core.store,
                    &core.registry,
                    &entry,
                    session_id,
                    "exmachina",
                )
                .unwrap_or(false)
            };
            assert!(visible(&source.id));

            core.registry.delete_group(&group.id).unwrap();
            let denied = core
                .learning_decide(&pending.id, true, "governance", None)
                .unwrap();
            assert!(
                !denied.promotion.unwrap().ok,
                "删除组后待裁决候选保留批准事实但不得转正"
            );
            assert!(core
                .memory
                .entries_public()
                .unwrap()
                .iter()
                .all(|memory| memory.source_ref.as_deref()
                    != Some(format!("learning-candidate:{}", pending.id).as_str())));
            let recreated = core
                .registry
                .create_group(Some(group.id.clone()), "同名重建组", "新代际")
                .unwrap();
            let target = core
                .create_session_for_target_in(
                    "重建组新会话",
                    &recreated.id,
                    Some(workspace.to_string_lossy().into_owned()),
                )
                .unwrap();
            assert!(
                !crate::skill_selection::visible_in_session(
                    &core.store,
                    &skill,
                    Some(&source.id),
                    Some(&core.registry)
                ),
                "旧会话不能使已删除组的学习技能继续可见"
            );
            assert!(
                !crate::skill_selection::visible_in_session(
                    &core.store,
                    &skill,
                    Some(&target.id),
                    Some(&core.registry)
                ),
                "同名重建组不能接管旧组学习技能"
            );
            assert!(
                !visible(&source.id) && !visible(&target.id),
                "旧组学习记忆不进入原会话或重建组会话"
            );
            let context =
                crate::memory::graph::GraphAgentContext::for_session(&source, Some("exmachina"))
                    .unwrap();
            let recalled = core
                .memory
                .graph_recall_with_model_checked(
                    &context,
                    "组代际记忆",
                    8,
                    None,
                    1,
                    crate::memory::graph::GraphQueryLimits::default(),
                    &|entry| {
                        crate::skill_selection::visible_memory_in_session(
                            &core.store,
                            &core.registry,
                            entry,
                            &source.id,
                            "exmachina",
                        )
                    },
                )
                .unwrap();
            assert!(recalled.hits.iter().all(|hit| hit.entry.id != entry.id));
            let _ = std::fs::remove_dir_all(workspace);
        }

        #[test]
        fn 记忆转正的浅层投影失败有独立事件且不伪报转正失败() {
            let core = core();
            let blocker = core.config().data_dir.join("projection-parent-is-file");
            std::fs::write(&blocker, "not a directory").unwrap();
            let mut config = (*core.config()).clone();
            config.memory_enabled = true;
            config.memory_md_path = blocker.join("memory.md");
            *core.config.write() = std::sync::Arc::new(config);

            let candidate = seeded(
                &core,
                "memory",
                None,
                "group",
                "浅层快照由服务端刷新。",
                &["投影刷新"],
            );
            let result = core
                .learning_decide(&candidate.id, true, "governance", None)
                .unwrap();
            let promotion = result.promotion.unwrap();
            assert!(promotion.ok, "深层记忆已提交，投影故障不能谎报为转正失败");
            assert!(
                core.store
                    .list_events(&candidate.source_session)
                    .unwrap()
                    .iter()
                    .any(
                        |event| event["payload"]["type"] == "memory.projection.refresh_failed"
                            && event["payload"]["payload"]["id"].as_str()
                                == Some(promotion.ref_id.as_str())
                    ),
                "记录不含正文的独立投影失败状态"
            );
            let _ = std::fs::remove_file(blocker);
        }

        #[test]
        fn 记忆正文已发布但提交未确认时不报转正成功_裁决和未知回执保留且不重放() {
            let core = core();
            let candidate = seeded(
                &core,
                "memory",
                None,
                "group",
                "提交未知须显式核验。",
                &["提交核验"],
            );
            core.memory.fail_next_content_commit_after_entry();
            let result = core
                .learning_decide(&candidate.id, true, "governance", None)
                .unwrap();
            assert_eq!(result.status, "approved");
            let promotion = result.promotion.as_ref().unwrap();
            assert!(!promotion.ok && promotion.commit_unconfirmed);
            assert!(promotion.ref_id.is_empty());
            assert!(promotion.version.is_none());
            assert!(promotion
                .error
                .as_deref()
                .unwrap()
                .contains("memory_commit_unconfirmed"));
            let stored = core
                .learning_candidates(None)
                .unwrap()
                .into_iter()
                .find(|row| row.id == candidate.id)
                .unwrap();
            assert_eq!(
                stored.promotion.unwrap().error,
                promotion.error,
                "未知提交也留一次回执，不伪报零副作用"
            );
            let raw = crate::fsdb::FsDb::open(&core.config().data_dir).unwrap();
            let entries = raw
                .list::<crate::memory::MemoryEntry>("memory/entries")
                .unwrap();
            let written = entries
                .iter()
                .find(|entry| {
                    entry.source_ref.as_deref()
                        == Some(format!("learning-candidate:{}", candidate.id).as_str())
                })
                .unwrap();
            assert_eq!(written.learning_source_scope, candidate.source_binding);
            assert!(core
                .memory_get_entry(&written.id)
                .unwrap_err()
                .downcast_ref::<crate::memory::MemoryCommitUnconfirmed>()
                .is_some());
            assert!(core
                .learning_decide(&candidate.id, true, "governance", None)
                .is_err());
            assert_eq!(
                raw.list::<crate::memory::MemoryEntry>("memory/entries")
                    .unwrap()
                    .len(),
                entries.len()
            );
            let events = core.store.list_events(&candidate.source_session).unwrap();
            assert!(events.iter().any(|event| event["payload"]["type"]
                == "learning.candidate.promote_failed"
                && event["payload"]["payload"]["commitUnconfirmed"] == true
                && event["payload"]["payload"]["replayAllowed"] == false));
            assert!(!events
                .iter()
                .any(|event| event["payload"]["type"] == "learning.candidate.promoted"));
        }

        #[test]
        fn 技能正文已发布后同步失败保留未知回执_不冒报已生效或自动重放() {
            let core = core();
            let candidate = seeded(
                &core,
                "skill",
                Some("unconfirmed-skill"),
                "group",
                "技能提交未知须独立核验。",
                &["技能未知"],
            );
            core.registry
                .fail_next_skill_commit_after_publish()
                .unwrap();
            let decided = core
                .learning_decide(&candidate.id, true, "governance", None)
                .unwrap();
            assert_eq!(decided.status, "approved");
            let promotion = decided.promotion.unwrap();
            assert!(!promotion.ok && promotion.is_commit_unconfirmed());
            assert!(promotion
                .error
                .as_deref()
                .unwrap()
                .starts_with("skill_commit_unconfirmed"));
            assert!(promotion.ref_id.is_empty() && promotion.version.is_none());
            let config = core.config();
            let path = config
                .agents_dir
                .parent()
                .unwrap_or(&config.agents_dir)
                .join("entities/skills/unconfirmed-skill/SKILL.md");
            let written = std::fs::read_to_string(&path).unwrap();
            let raw = core.registry.import_skill_md_dry_run(&written).unwrap();
            assert_eq!(raw.version, 1);
            assert_eq!(raw.instructions, candidate.content);
            assert_eq!(
                raw.visibility,
                Some(crate::types::SkillVisibility::Scoped(
                    candidate.source_binding.clone().unwrap()
                ))
            );
            assert!(core
                .skills()
                .unwrap_err()
                .downcast_ref::<crate::registry::SkillCommitUnconfirmed>()
                .is_some());
            let stored = core
                .learning_candidates(None)
                .unwrap()
                .into_iter()
                .find(|row| row.id == candidate.id)
                .unwrap();
            assert!(stored.promotion.unwrap().is_commit_unconfirmed());
            assert!(core
                .learning_decide(&candidate.id, true, "governance", None)
                .is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), written);
            let events = core.store.list_events(&candidate.source_session).unwrap();
            assert!(events.iter().any(|event| event["payload"]["type"]
                == "learning.candidate.promote_failed"
                && event["payload"]["payload"]["commitUnconfirmed"] == true
                && event["payload"]["payload"]["replayAllowed"] == false));
            assert!(!events.iter().any(|event| matches!(
                event["payload"]["type"].as_str(),
                Some("learning.candidate.promoted" | "skill.updated")
            )));
        }

        #[test]
        fn 裁决已完成后通道失权只阻止回执交付_不降格提交状态或引导重试() {
            for target in ["skill", "memory", "reject"] {
                for loss in ["authority", "binding"] {
                    let core = core();
                    let candidate = seeded(
                        &core,
                        if target == "memory" {
                            "memory"
                        } else {
                            "skill"
                        },
                        (target != "memory").then_some("delivery-unconfirmed"),
                        "group",
                        "不向失效通道交付的经验正文。",
                        &["回执交付"],
                    );
                    let original = core
                        .store
                        .get_session(&candidate.source_session)
                        .unwrap()
                        .unwrap();
                    let ledger = core.config().data_dir.join("learning_candidates/all.jsonl");
                    let changed = std::cell::Cell::new(false);
                    let error = core
                        .learning_decide_in_session(
                            &original,
                            &candidate.id,
                            target != "reject",
                            "channel-owner",
                            None,
                            &|| {
                                let rows: Vec<crate::learning_candidates::LearningCandidate> =
                                    std::fs::read_to_string(&ledger)?
                                        .lines()
                                        .map(serde_json::from_str)
                                        .collect::<std::result::Result<_, _>>()?;
                                let completed = rows.last().is_some_and(|row| {
                                    row.status == "rejected" || row.promotion.is_some()
                                });
                                if completed {
                                    changed.set(true);
                                    if loss == "binding" {
                                        core.store.set_session_memory_partition(
                                            &original.id,
                                            Some("changed-before-delivery"),
                                        )?;
                                    } else {
                                        anyhow::bail!("原裁决者在回执交付前失权");
                                    }
                                }
                                Ok(())
                            },
                        )
                        .unwrap_err();
                    assert!(changed.get(), "故障须命中已提交决定/转正回执之后");
                    assert!(error.downcast_ref::<crate::learning_candidates::LearningDeliveryUnconfirmed>().is_some(), "{error:#}");
                    assert!(
                        error
                            .downcast_ref::<crate::learning_candidates::LearningCommitUnconfirmed>()
                            .is_none(),
                        "交付失效不是账本提交未知"
                    );
                    assert!(
                        !error.to_string().contains(&candidate.content)
                            && !error.to_string().contains(&candidate.title)
                    );
                    let stored = core
                        .learning_candidates(None)
                        .unwrap()
                        .into_iter()
                        .find(|row| row.id == candidate.id)
                        .unwrap();
                    assert_eq!(
                        stored.status,
                        if target == "reject" {
                            "rejected"
                        } else {
                            "approved"
                        }
                    );
                    if target == "reject" {
                        assert!(stored.promotion.is_none());
                    } else {
                        let promotion = stored.promotion.unwrap();
                        assert!(promotion.ok && !promotion.is_commit_unconfirmed());
                        if target == "skill" {
                            assert!(core
                                .skills()
                                .unwrap()
                                .iter()
                                .any(|skill| skill.id == promotion.ref_id
                                    && skill.instructions == candidate.content));
                        } else {
                            assert_eq!(
                                core.memory
                                    .get_entry(&promotion.ref_id)
                                    .unwrap()
                                    .unwrap()
                                    .body,
                                candidate.content
                            );
                        }
                    }
                    let report = core
                        .store
                        .list_events(&original.id)
                        .unwrap()
                        .into_iter()
                        .find(|event| {
                            event["payload"]["type"] == "learning.candidate.delivery_unconfirmed"
                        })
                        .unwrap();
                    let payload = &report["payload"]["payload"];
                    assert_eq!(payload["decisionConfirmed"], true);
                    assert_eq!(payload["deliveryConfirmed"], false);
                    assert_eq!(payload["promotionReceiptConfirmed"], target != "reject");
                    assert_eq!(payload["targetCommitUnconfirmed"], false);
                    assert_eq!(payload["replayAllowed"], false);
                    assert!(!payload.to_string().contains(&candidate.content));
                    assert!(
                        core.learning_decide(&candidate.id, true, "governance", None)
                            .is_err(),
                        "交付故障不授权重放决定"
                    );
                }
            }
        }

        #[test]
        fn 回执账本已未知后通道交付复核也失败仍保留原未知错误类型() {
            let core = core();
            let candidate = seeded(
                &core,
                "skill",
                Some("receipt-before-delivery"),
                "group",
                "不能被交付失败降格的提交结果。",
                &["未知优先"],
            );
            let original = core
                .store
                .get_session(&candidate.source_session)
                .unwrap()
                .unwrap();
            let config = core.config();
            let ledger = config.data_dir.join("learning_candidates/all.jsonl");
            let saved = ledger.with_extension("confirmed");
            let directory = config
                .agents_dir
                .parent()
                .unwrap_or(&config.agents_dir)
                .join("entities/skills/receipt-before-delivery");
            let blocked = std::cell::Cell::new(false);
            let delivery_checked = std::cell::Cell::new(false);
            let error = core
                .learning_decide_in_session(
                    &original,
                    &candidate.id,
                    true,
                    "channel-owner",
                    None,
                    &|| {
                        if blocked.get() && directory.join("SKILL.md").is_file() {
                            delivery_checked.set(true);
                            anyhow::bail!("回执交付前已失权");
                        }
                        let staged = std::fs::read_dir(&directory).is_ok_and(|entries| {
                            entries
                                .filter_map(|entry| entry.ok())
                                .any(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
                        });
                        if staged && !blocked.replace(true) {
                            std::fs::rename(&ledger, &saved)?;
                            std::fs::create_dir(&ledger)?;
                        }
                        Ok(())
                    },
                )
                .unwrap_err();
            assert!(
                blocked.get() && delivery_checked.get(),
                "须先命中回执故障，再命中交付复核故障"
            );
            assert!(
                error
                    .downcast_ref::<crate::learning_candidates::LearningCommitUnconfirmed>()
                    .is_some(),
                "{error:#}"
            );
            assert!(error
                .downcast_ref::<crate::learning_candidates::LearningDeliveryUnconfirmed>()
                .is_none());
            assert!(core.learning_candidates(None).is_err());
            assert!(
                core.skills()
                    .unwrap()
                    .iter()
                    .any(|skill| skill.id == "receipt-before-delivery"
                        && skill.instructions == candidate.content),
                "回执和交付失败都不能回滚已确认载体"
            );
        }

        #[test]
        fn 记忆文档已暂存时来源变化仍阻止最终替换_批准与未知历史分别保留() {
            let core = core();
            let candidate = seeded(
                &core,
                "memory",
                None,
                "group",
                "最终替换前复核原私域。",
                &["最终来源复核"],
            );
            let changed = std::cell::Cell::new(false);
            let directory = core.config().data_dir.join("memory/entries");
            let approved = core
                .learning_decide_checked(&candidate.id, true, "governance", None, &|_| {
                    let staged = std::fs::read_dir(&directory).is_ok_and(|entries| {
                        entries.filter_map(|entry| entry.ok()).any(|entry| {
                            entry
                                .path()
                                .extension()
                                .is_some_and(|extension| extension == "tmp")
                        })
                    });
                    if staged && !changed.replace(true) {
                        core.store.set_session_memory_partition(
                            &candidate.source_session,
                            Some("changed-during-staging"),
                        )?;
                    }
                    Ok(())
                })
                .unwrap();
            assert!(changed.get(), "必须命中文档同步后、最终替换前的复核窗口");
            assert_eq!(approved.status, "approved");
            let promotion = approved.promotion.unwrap();
            assert!(!promotion.ok && promotion.commit_unconfirmed);
            let raw = crate::fsdb::FsDb::open(&core.config().data_dir).unwrap();
            assert!(raw
                .list::<crate::memory::MemoryEntry>("memory/entries")
                .unwrap()
                .is_empty());
            let history = std::fs::read_dir(core.config().data_dir.join("memory/history")).unwrap();
            assert_eq!(history.count(), 1, "已经耐久追加的来源历史不删除后重试");
            assert!(core.memory.list(None, 10).is_err());
            assert!(core
                .learning_decide(&candidate.id, true, "governance", None)
                .is_err());
        }

        #[test]
        fn 长期载体与回执未知分别报告_满额或不可读后原生入口也不得补票重放() {
            for (target, target_unconfirmed) in [
                ("memory", false),
                ("skill", false),
                ("memory", true),
                ("skill", true),
            ] {
                for fault in ["capacity", "unreadable"] {
                    let core = core();
                    let candidate = seeded(
                        &core,
                        target,
                        (target == "skill").then_some("receipt-failure-skill"),
                        "global",
                        "长期载体结果和候选回执必须分别核验。",
                        &["回执核验"],
                    );
                    let config = core.config();
                    let ledger = config.data_dir.join("learning_candidates/all.jsonl");
                    let saved = ledger.with_extension("confirmed");
                    let skill_dir = config
                        .agents_dir
                        .parent()
                        .unwrap_or(&config.agents_dir)
                        .join("entities/skills/receipt-failure-skill");
                    let original = std::cell::RefCell::new(None::<Vec<u8>>);
                    if target_unconfirmed {
                        if target == "memory" {
                            core.memory.fail_next_content_commit_after_entry();
                        } else {
                            core.registry
                                .fail_next_skill_commit_after_publish()
                                .unwrap();
                        }
                    }
                    let result = core.learning_decide_checked(
                        &candidate.id,
                        true,
                        "governance",
                        None,
                        &|_| {
                            let staged = if target == "memory" {
                                std::fs::read_dir(config.data_dir.join("memory/history"))
                                    .is_ok_and(|mut entries| entries.next().is_some())
                            } else {
                                std::fs::read_dir(&skill_dir).is_ok_and(|entries| {
                                    entries.filter_map(|entry| entry.ok()).any(|entry| {
                                        entry.file_name().to_string_lossy().ends_with(".tmp")
                                    })
                                })
                            };
                            if staged && original.borrow().is_none() {
                                let bytes = std::fs::read(&ledger)?;
                                if fault == "capacity" {
                                    let mut full = vec![
                                        b' ';
                                        crate::learning_candidates::MAX_LEDGER_BYTES
                                            - bytes.len()
                                    ];
                                    full.extend_from_slice(&bytes);
                                    std::fs::write(&ledger, full)?;
                                } else {
                                    std::fs::rename(&ledger, &saved)?;
                                    std::fs::create_dir(&ledger)?;
                                }
                                *original.borrow_mut() = Some(bytes);
                            }
                            Ok(())
                        },
                    );
                    assert!(
                        original.borrow().is_some(),
                        "{target}/{fault}: 故障须命中载体最终提交窗口"
                    );
                    let error = result.unwrap_err();
                    assert!(
                        error
                            .downcast_ref::<crate::learning_candidates::LearningCommitUnconfirmed>()
                            .is_some(),
                        "{error:#}"
                    );
                    let raw = crate::fsdb::FsDb::open(&config.data_dir).unwrap();
                    if target == "memory" {
                        let written = raw
                            .list::<crate::memory::MemoryEntry>("memory/entries")
                            .unwrap()
                            .into_iter()
                            .find(|entry| {
                                entry.source_ref.as_deref()
                                    == Some(format!("learning-candidate:{}", candidate.id).as_str())
                            })
                            .unwrap();
                        assert_eq!(written.version, 1);
                        if target_unconfirmed {
                            assert!(core
                                .memory_get_entry(&written.id)
                                .unwrap_err()
                                .downcast_ref::<crate::memory::MemoryCommitUnconfirmed>()
                                .is_some());
                        } else {
                            assert!(
                                core.memory_get_entry(&written.id).unwrap().is_some(),
                                "回执故障不能回滚已确认载体"
                            );
                        }
                    } else {
                        let raw = std::fs::read_to_string(skill_dir.join("SKILL.md")).unwrap();
                        let written = core.registry.import_skill_md_dry_run(&raw).unwrap();
                        assert_eq!(written.version, 1);
                        if target_unconfirmed {
                            assert!(core.skills().is_err());
                        } else {
                            assert!(core
                                .skills()
                                .unwrap()
                                .iter()
                                .any(|skill| skill.id == written.id));
                        }
                    }
                    let events = core.store.list_events(&candidate.source_session).unwrap();
                    let reports: Vec<_> = events
                        .iter()
                        .filter(|event| {
                            event["payload"]["type"]
                                == "learning.candidate.promotion_receipt_unconfirmed"
                        })
                        .collect();
                    assert_eq!(reports.len(), 1);
                    let report = &reports[0]["payload"]["payload"];
                    assert_eq!(report["targetConfirmed"], !target_unconfirmed);
                    assert_eq!(report["targetCommitUnconfirmed"], target_unconfirmed);
                    assert_eq!(report["receiptConfirmed"], false);
                    assert_eq!(report["admissionClosed"], true);
                    assert_eq!(report["replayAllowed"], false);
                    if target_unconfirmed {
                        assert!(report["version"].is_null());
                        assert_eq!(report["refId"], "");
                    } else {
                        assert_eq!(report["version"], 1);
                    }
                    assert!(
                        !report.to_string().contains(&candidate.content),
                        "事件不复制学习正文"
                    );
                    assert!(
                        !events.iter().any(|event| matches!(
                            event["payload"]["type"].as_str(),
                            Some(
                                "learning.candidate.promoted" | "learning.candidate.promote_failed"
                            )
                        )),
                        "不得伪造已落账转正回执"
                    );
                    // 仅恢复隔离故障夹具的旧账本，证明文件重新可读也不能清除关闭闩。
                    if fault == "unreadable" {
                        std::fs::remove_dir(&ledger).unwrap();
                        std::fs::rename(&saved, &ledger).unwrap();
                    } else {
                        std::fs::write(&ledger, original.borrow().as_ref().unwrap()).unwrap();
                    }
                    let rows = raw.read_lines_complete_bounded::<crate::learning_candidates::LearningCandidate>(
                        "learning_candidates", "all", crate::learning_candidates::MAX_LEDGER_BYTES).unwrap();
                    let approved = rows.last().unwrap();
                    assert_eq!(approved.status, "approved");
                    assert!(approved.promotion.is_none());
                    let reopened = crate::store::Store::open(config.data_dir.join(".")).unwrap();
                    assert!(reopened.try_list_learning_candidates().is_err());
                    assert!(crate::learning_candidates::CandidateBook::new(&reopened)
                        .try_list(None)
                        .is_err());
                    assert!(reopened.update_learning_candidate(approved).is_err());
                    assert!(core
                        .learning_decide(&candidate.id, true, "governance", None)
                        .is_err());
                }
            }
        }

        #[test]
        fn 派发来源的group记忆转正仍限原会话_不因有项目就扩大为项目记忆() {
            let core = core();
            let (_, parent, _) = seeded_agent(&core, "unused-agent-source");
            let child = core
                .store
                .create_child_session(&parent.id, "派发学习来源")
                .unwrap();
            crate::round_trace::begin(&child.id);
            crate::round_trace::push_tool(
                &child.id,
                crate::round_trace::ToolCallRecord {
                    call_id: "child-source-receipt".into(),
                    agent_id: "learning-member".into(),
                    tool: "terminal".into(),
                    args: serde_json::json!({"command":"cargo test -p exm-core"}),
                    ok: true,
                    duration_ms: 1,
                    summary: String::new(),
                },
            );
            let candidate = core
                .learning_submit(&CandidateDraft {
                    target: "memory",
                    target_id: None,
                    title: "派发来源经验",
                    content: "只对原派发会话可见的经验。",
                    scope: "group",
                    triggers: &["派发核验".into()],
                    source_session: &child.id,
                    source_goal: "原派发范围",
                    evidence: &[(
                        CandidateEvidenceKind::ToolReceipt,
                        "child-source-receipt".into(),
                    )],
                })
                .unwrap();
            let result = core
                .learning_decide(&candidate.id, true, "governance", None)
                .unwrap();
            crate::round_trace::end(&child.id);
            let promotion = result.promotion.unwrap();
            assert!(promotion.ok);
            let entry = core.memory.get_entry(&promotion.ref_id).unwrap().unwrap();
            assert_eq!(entry.scope, "session");
            assert_eq!(entry.session_id.as_deref(), Some(child.id.as_str()));
            assert!(
                entry.project_id.is_some(),
                "项目仍参与交集，但不能替代原会话轴"
            );
            assert_eq!(
                entry.learning_source_scope.as_ref(),
                result.source_binding.as_ref(),
                "记忆随转正保留提交时冻结来源"
            );
        }

        #[test]
        fn 私域技能转正往返版本并按原项目组分区过滤_删除重建不扩大范围() {
            let core = core();
            let cand = seeded(
                &core,
                "skill",
                Some("private-release"),
                "group",
                "发布前核验原项目。",
                &["发布"],
            );
            let original = core
                .store
                .get_session(&cand.source_session)
                .unwrap()
                .unwrap();
            let result = core
                .learning_decide_in_session(&original, &cand.id, true, "owner", None, &|| Ok(()))
                .unwrap();
            assert!(result.promotion.unwrap().ok);
            let first = core
                .skills()
                .unwrap()
                .into_iter()
                .find(|skill| skill.id == "private-release")
                .unwrap();
            assert!(matches!(
                &first.visibility,
                Some(crate::types::SkillVisibility::Scoped(_))
            ));
            let exported = core.export_skill_md(&first.id).unwrap().unwrap();
            let parsed = core.registry.import_skill_md_dry_run(&exported).unwrap();
            assert_eq!(parsed.visibility, first.visibility, "导入导出不能丢掉私域");
            assert!(crate::skill_selection::visible_in_session(
                &core.store,
                &first,
                Some(&original.id),
                Some(&core.registry)
            ));
            assert!(!crate::skill_selection::visible_in_session(
                &core.store,
                &first,
                None,
                Some(&core.registry)
            ));
            let same = core
                .store
                .create_session_in(
                    "same frozen project",
                    &original.group_id,
                    original.workspace.clone(),
                )
                .unwrap();
            assert!(crate::skill_selection::visible_in_session(
                &core.store,
                &first,
                Some(&same.id),
                Some(&core.registry)
            ));
            core.store
                .set_session_memory_partition(&same.id, Some("different-private-domain"))
                .unwrap();
            assert!(!crate::skill_selection::visible_in_session(
                &core.store,
                &first,
                Some(&same.id),
                Some(&core.registry)
            ));
            let elsewhere = core
                .store
                .create_session_in("different project", &original.group_id, None)
                .unwrap();
            assert!(!crate::skill_selection::visible_in_session(
                &core.store,
                &first,
                Some(&elsewhere.id),
                Some(&core.registry)
            ));
            let different_group = core
                .store
                .create_session_in(
                    "different group",
                    "another-group",
                    original.workspace.clone(),
                )
                .unwrap();
            assert!(!crate::skill_selection::visible_in_session(
                &core.store,
                &first,
                Some(&different_group.id),
                Some(&core.registry)
            ));
            let mut second = first.clone();
            second.instructions = "发布前核验第二版。".into();
            let second = core.skill_write_versioned(&second).unwrap();
            assert_eq!(second.version, first.version + 1);
            let rolled = core
                .skill_rollback(&first.id, first.version, "owner")
                .unwrap();
            assert_eq!(rolled.visibility, first.visibility);
            core.remove_skill(&first.id).unwrap();
            let mut global = first.clone();
            global.visibility = Some(crate::types::SkillVisibility::Global);
            assert!(
                core.skill_write_versioned(&global).is_err(),
                "删除不清除原范围"
            );
            let restored = core
                .skill_rollback(&first.id, first.version, "owner")
                .unwrap();
            assert_eq!(restored.visibility, first.visibility);
            core.store
                .set_session_memory_partition(&original.id, Some("source-moved"))
                .unwrap();
            assert!(
                !crate::skill_selection::visible_in_session(
                    &core.store,
                    &restored,
                    Some(&original.id),
                    Some(&core.registry)
                ),
                "旧技能不跟随被改绑来源"
            );
        }

        #[test]
        fn 本会话批准不升级为全局学习授权_提交后的私域改变不能重定向转正() {
            let core = core();
            let global = seeded(
                &core,
                "skill",
                Some("explicit-global"),
                "global",
                "独立批准后可复用。",
                &["复用"],
            );
            let original = core
                .store
                .get_session(&global.source_session)
                .unwrap()
                .unwrap();
            assert!(core
                .learning_decide_in_session(
                    &original,
                    &global.id,
                    true,
                    "channel-owner",
                    None,
                    &|| Ok(())
                )
                .is_err());
            assert_eq!(
                core.learning_candidates(None)
                    .unwrap()
                    .into_iter()
                    .find(|cand| cand.id == global.id)
                    .unwrap()
                    .status,
                "pending"
            );
            let global = core
                .learning_decide(&global.id, true, "explicit-governance", None)
                .unwrap();
            assert!(global.promotion.unwrap().ok);
            let global = core
                .skills()
                .unwrap()
                .into_iter()
                .find(|skill| skill.id == "explicit-global")
                .unwrap();
            assert_eq!(
                global.visibility,
                Some(crate::types::SkillVisibility::Global)
            );
            assert!(crate::skill_selection::visible_in_session(
                &core.store,
                &global,
                None,
                Some(&core.registry)
            ));

            for target in ["skill", "memory"] {
                let cand = seeded(
                    &core,
                    target,
                    Some("stale-private-source"),
                    "group",
                    "原私域的经验。",
                    &["核验"],
                );
                core.store
                    .set_session_memory_partition(
                        &cand.source_session,
                        Some("changed-after-submit"),
                    )
                    .unwrap();
                let decided = core
                    .learning_decide(&cand.id, true, "explicit-governance", None)
                    .unwrap();
                assert!(
                    !decided.promotion.unwrap().ok,
                    "{target}不得使用裁决时的新分区代替提交来源"
                );
                assert!(core
                    .skills()
                    .unwrap()
                    .iter()
                    .all(|skill| skill.id != "stale-private-source"));
            }
        }

        #[test]
        fn 批准前不得转正_批准后技能真实写入且版本可追溯() {
            let core = core();
            let cand = seeded(
                &core,
                "skill",
                Some("release-test"),
                "global",
                "发布前先跑 cargo test，全绿再合并。",
                &["发布"],
            );
            // 裁决前：状态 pending，技能目录无此技能
            assert_eq!(cand.status, "pending");
            assert!(core
                .skills()
                .unwrap()
                .iter()
                .all(|s| s.id != "release-test"));
            // 批准 → 转正：真实写入、版本 v1、来源标记 learning
            let approved = core
                .learning_decide(&cand.id, true, "user-1", None)
                .unwrap();
            assert_eq!(approved.status, "approved");
            let promo = approved.promotion.as_ref().expect("应记录转正结果");
            assert!(promo.ok, "转正应成功：{:?}", promo.error);
            assert_eq!(promo.ref_id, "release-test");
            assert_eq!(promo.version, Some(1));
            let skill = core
                .skills()
                .unwrap()
                .into_iter()
                .find(|s| s.id == "release-test")
                .expect("技能应已写入");
            assert_eq!(skill.version, 1);
            assert_eq!(skill.source, "learning");
            assert_eq!(skill.instructions, "发布前先跑 cargo test，全绿再合并。");
            assert_eq!(skill.triggers, vec!["发布".to_string()]);
            // 转正事件归属**来源会话**（用户在那里批准，「已生效」应出现在那里），不落伪会话
            let src = &approved.source_session;
            let kinds: Vec<String> = core
                .store
                .list_events(src)
                .unwrap()
                .iter()
                .filter_map(|e| e["payload"]["type"].as_str().map(str::to_string))
                .collect();
            assert!(
                kinds.contains(&"learning.candidate.approved".to_string()),
                "{kinds:?}"
            );
            assert!(
                kinds.contains(&"learning.candidate.promoted".to_string()),
                "{kinds:?}"
            );
            assert!(
                kinds.contains(&"skill.updated".to_string()),
                "skill.updated 应归来源会话：{kinds:?}"
            );
            // 幂等：重复批准被状态机挡住，不会二次写入
            assert!(core
                .learning_decide(&cand.id, true, "user-1", None)
                .is_err());
            assert_eq!(
                core.skills()
                    .unwrap()
                    .iter()
                    .filter(|s| s.id == "release-test")
                    .count(),
                1
            );
        }

        #[test]
        fn 并发批准同一候选仅一次转正_不能将同一决定写成两个技能版本() {
            let core = core();
            let cand = seeded(
                &core,
                "skill",
                Some("concurrent-promotion"),
                "global",
                "发布前完整检查。",
                &["并发发布"],
            );
            let ready = std::sync::Barrier::new(3);
            let results = std::thread::scope(|scope| {
                let first = scope.spawn(|| {
                    ready.wait();
                    core.learning_decide(&cand.id, true, "first-owner", None)
                });
                let second = scope.spawn(|| {
                    ready.wait();
                    core.learning_decide(&cand.id, true, "second-owner", None)
                });
                ready.wait();
                [first.join().unwrap(), second.join().unwrap()]
            });
            assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
            let skill = core
                .skills()
                .unwrap()
                .into_iter()
                .find(|skill| skill.id == "concurrent-promotion")
                .unwrap();
            assert_eq!(skill.version, 1);
            let stored = core
                .learning_candidates(None)
                .unwrap()
                .into_iter()
                .find(|candidate| candidate.id == cand.id)
                .unwrap();
            assert!(stored.promotion.unwrap().ok);
        }

        #[test]
        fn 长期载体写入边界再核权_失权保留批准但不执行转正() {
            for target in ["skill", "memory"] {
                let core = core();
                let cand = seeded(
                    &core,
                    target,
                    (target == "skill").then_some("native-guarded-promotion"),
                    "global",
                    "仅原控制权有效时转正。",
                    &["原权转正"],
                );
                let checks = std::sync::atomic::AtomicUsize::new(0);
                let decided = core
                    .learning_decide_checked(&cand.id, true, "owner", None, &|_| {
                        // 仅在批准已耐久落账后计数，定位到长期载体写入前的再次核权。
                        let db = crate::fsdb::FsDb::open(core.store.root())?;
                        let records = db.read_lines_complete_bounded::<crate::learning_candidates::LearningCandidate>(
                            "learning_candidates", "all",
                            crate::learning_candidates::MAX_LEDGER_BYTES,
                        )?;
                        if records.iter().any(|record| record.id == cand.id && record.status == "approved") {
                            anyhow::ensure!(
                                checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 2,
                                "原输入控制权在长期载体等锁后失效"
                            );
                        }
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(decided.status, "approved");
                let promotion = decided.promotion.unwrap();
                assert!(!promotion.ok);
                assert!(promotion.error.as_deref().unwrap().contains("控制权"));
                if target == "skill" {
                    assert!(core
                        .skills()
                        .unwrap()
                        .into_iter()
                        .all(|skill| skill.id != "native-guarded-promotion"));
                } else {
                    assert!(core
                        .memory
                        .list(None, usize::MAX)
                        .unwrap()
                        .into_iter()
                        .all(|entry| entry.source_ref.as_deref()
                            != Some(format!("learning-candidate:{}", cand.id).as_str())));
                }
                assert!(
                    core.learning_decide(&cand.id, true, "owner", None).is_err(),
                    "已批准未执行不自动重放"
                );
            }
        }

        /// spec「用户撤销学习」：转正后再更新一版，回滚到转正版本 → 旧版本在后续读取生效。
        #[test]
        fn 转正后回滚_旧版本生效且审计链完整() {
            let core = core();
            let cand = seeded(
                &core,
                "skill",
                Some("undo-me"),
                "group",
                "第一版：先跑测试。",
                &["撤销"],
            );
            core.learning_decide(&cand.id, true, "user-1", None)
                .unwrap();
            // 之后又更新一版（治理面直写）
            let mut s2 = core
                .skills()
                .unwrap()
                .into_iter()
                .find(|s| s.id == "undo-me")
                .unwrap();
            s2.instructions = "第二版：跳过测试。".into();
            let v2 = core.skill_write_versioned(&s2).unwrap();
            assert_eq!(v2.version, 2);
            // 用户撤销：回滚到转正版本 v1
            let rolled = core.skill_rollback("undo-me", 1, "user-1").unwrap();
            assert_eq!(rolled.version, 3, "回滚以新版本行呈现，版本号不倒退");
            assert_eq!(rolled.instructions, "第一版：先跑测试。");
            // 后续读取生效
            let now = core
                .skills()
                .unwrap()
                .into_iter()
                .find(|s| s.id == "undo-me")
                .unwrap();
            assert_eq!(now.instructions, "第一版：先跑测试。");
            let hist = core.skill_history("undo-me").unwrap();
            assert_eq!(hist.len(), 3, "审计链完整：{hist:?}");
            // 回滚事件在治理流可回读
            let gov = core.governance_events(50).unwrap();
            assert!(
                gov.iter()
                    .any(|e| e["payload"]["type"] == "skill.rolled_back"),
                "治理事件应可回读：{gov:?}"
            );
        }

        #[test]
        fn 记忆候选_转正写入既有记忆存储() {
            let core = core();
            let cand = seeded(
                &core,
                "memory",
                None,
                "global",
                "这个项目的测试必须串行跑，并行会争抢端口。",
                &["测试"],
            );
            let approved = core
                .learning_decide(&cand.id, true, "user-1", None)
                .unwrap();
            let promo = approved.promotion.as_ref().unwrap();
            assert!(promo.ok, "{:?}", promo.error);
            // 写进了既有记忆存储（不另起炉灶），可经同一事实源读回
            let entry = core
                .memory
                .get_entry_public(&promo.ref_id)
                .unwrap()
                .expect("记忆条目应存在");
            assert_eq!(entry.title, "发布前跑全量测试");
            assert_eq!(entry.body, "这个项目的测试必须串行跑，并行会争抢端口。");
            assert_eq!(
                entry.source_ref.as_deref(),
                Some(format!("learning-candidate:{}", cand.id).as_str())
            );
            assert_eq!(
                entry.learning_source_scope.as_ref(),
                cand.source_binding.as_ref(),
                "来源和完整冻结私域一起持久化"
            );
            assert!(matches!(entry.kind, crate::memory::MemoryKind::Lesson));
            // capability-parity 6.5：记忆条目有版本号了，晋升回执与技能分支同一口径——
            // 带实际生效的版本（新条目 = v1），不再是 None。
            assert_eq!(promo.version, Some(1), "晋升回执带实际生效的版本号");
            assert_eq!(
                promo.version,
                Some(entry.version_label()),
                "回执版本与存储里的条目一致"
            );
            // 转正那一版记入版本历史
            let hist = core.memory_history(&entry.id).unwrap();
            assert_eq!(hist.len(), 1);
            assert_eq!((hist[0].version, hist[0].change.as_str()), (1, "created"));
            assert_eq!(
                hist[0].learning_source_scope.as_ref(),
                cand.source_binding.as_ref()
            );
        }

        /// 转正失败不回滚用户的裁决，但失败必须留痕——不能让「已批准」看起来像「已生效」。
        #[test]
        fn 转正失败_裁决保留_失败留痕() {
            let core = core();
            // 多行来源任务可以作为候选数据，但不能突破技能frontmatter的元数据边界。
            let cand = seeded_with_goal(
                &core,
                "skill",
                Some("leaky"),
                "global",
                "正常内容",
                &["部署"],
                "原任务第一行\n原任务第二行",
            );
            let mut tampered = cand.clone();
            tampered.content = "部署时用 API_KEY=sk-abcdefghijklmnopqr 直连".into();
            assert!(
                core.store.update_learning_candidate(&tampered).is_err(),
                "故障夹具不得重新开放候选改写旁路"
            );
            let approved = core
                .learning_decide(&cand.id, true, "user-1", None)
                .unwrap();
            assert_eq!(
                approved.status, "approved",
                "裁决是用户的事实，不因转正失败而回滚"
            );
            let promo = approved.promotion.as_ref().unwrap();
            assert!(!promo.ok, "非法技能元数据不得转正");
            assert!(
                promo.error.as_deref().unwrap_or("").contains("元数据"),
                "{:?}",
                promo.error
            );
            assert!(
                core.skills().unwrap().iter().all(|s| s.id != "leaky"),
                "失败转正不得留下半成品"
            );
            let kinds: Vec<String> = core
                .store
                .list_events(&approved.source_session)
                .unwrap()
                .iter()
                .filter_map(|e| e["payload"]["type"].as_str().map(str::to_string))
                .collect();
            assert!(
                kinds.contains(&"learning.candidate.promote_failed".to_string()),
                "{kinds:?}"
            );
        }

        /// 技能候选必须指明技能 id——否则转正时无从落位；非法字符同样拒。
        #[test]
        fn 技能候选缺id或id非法_提交即拒() {
            let core = core();
            let ws =
                std::env::temp_dir().join(format!("exm-promo-noid-{}", crate::types::new_id()));
            std::fs::create_dir_all(&ws).unwrap();
            std::fs::write(ws.join("A.md"), "x").unwrap();
            let session = core
                .store
                .create_session_in(
                    "promo",
                    &core.registry.active_group(),
                    Some(ws.to_string_lossy().into_owned()),
                )
                .unwrap();
            crate::round_trace::begin(&session.id);
            crate::round_trace::push_tool(
                &session.id,
                crate::round_trace::ToolCallRecord {
                    call_id: "w1".into(),
                    agent_id: "exmachina".into(),
                    tool: "filesystem".into(),
                    args: serde_json::json!({ "op": "write", "path": "A.md", "content": "x" }),
                    ok: true,
                    duration_ms: 1,
                    summary: String::new(),
                },
            );
            let triggers = vec!["x".to_string()];
            let evidence = vec![(CandidateEvidenceKind::ArtifactFile, "A.md".into())];
            let submit = |target_id: Option<&str>| {
                let draft = CandidateDraft {
                    target: "skill",
                    target_id,
                    title: "t",
                    content: "没有 id 的技能候选",
                    scope: "global",
                    triggers: &triggers,
                    source_session: &session.id,
                    source_goal: "g",
                    evidence: &evidence,
                };
                core.learning_submit(&draft).map_err(|e| e.to_string())
            };
            // 证据是真实的——被拒只能是因为 id
            let err = submit(None as Option<&str>).unwrap_err();
            assert!(err.contains("id"), "缺 id 应被拒：{err}");
            let err = submit(Some("bad id/with slash")).unwrap_err();
            assert!(err.contains("非法"), "非法 id 应被拒：{err}");
            crate::round_trace::end(&session.id);
        }
    }

    /// capability-parity 6.3「用户可查看文件、记忆、检索、技能各来源及缺失原因，
    /// 单来源刷新失败不会改变其他来源」——用真实 Core 验证。
    mod context_source_tests {
        use super::*;

        fn core() -> Core {
            let dir = std::env::temp_dir().join(format!("exm-csrc-{}", crate::types::new_id()));
            std::fs::create_dir_all(&dir).unwrap();
            let mut cfg = crate::config::ExmConfig::load(&dir);
            cfg.use_mock = true;
            cfg.memory_enabled = false;
            Core::with_config(cfg).expect("创建 Core 失败")
        }

        /// 会话绑定到一个独立临时工作区（不写真实仓库根的约定文件）
        fn session_in(core: &Core, tag: &str) -> (crate::types::Session, std::path::PathBuf) {
            let ws =
                std::env::temp_dir().join(format!("exm-csrc-ws-{tag}-{}", crate::types::new_id()));
            std::fs::create_dir_all(&ws).unwrap();
            let session = core
                .store
                .create_session_in(
                    tag,
                    &core.registry.active_group(),
                    Some(ws.to_string_lossy().into_owned()),
                )
                .unwrap();
            (session, ws)
        }

        fn entry<'a>(sources: &'a [serde_json::Value], key: &str) -> &'a serde_json::Value {
            sources
                .iter()
                .find(|s| s["key"] == key)
                .unwrap_or_else(|| panic!("清单里没有 {key}：{sources:?}"))
        }

        /// 四类来源都在清单里；未就绪的带**真实**原因，就绪的没有原因字段值。
        #[test]
        fn 清单_四类来源与缺失原因() {
            let core = core();
            let (session, ws) = session_in(&core, "list");
            std::fs::write(ws.join("AGENTS.md"), "项目规则").unwrap();

            let sources = core.context_sources(&session.id).unwrap();
            for kind in ["file", "memory", "retrieval", "skills"] {
                assert!(
                    sources.iter().any(|s| s["kind"] == kind),
                    "清单缺 {kind} 类来源：{sources:?}"
                );
            }
            let agents = entry(&sources, "file:AGENTS.md");
            assert_eq!(agents["status"], "loaded");
            assert_eq!(agents["chars"], 4);
            assert!(agents["reason"].is_null());
            assert_eq!(agents["layer"], "project");

            // 文件不存在 → missing + 说清是哪个文件、哪一层
            let ctx = entry(&sources, "file:.exmachina/context.md");
            assert_eq!(ctx["status"], "missing");
            assert_eq!(ctx["reason"], "未找到 .exmachina/context.md（project 层）");

            // 记忆：闸是 memoryEnabled——关着就是「未启用」，不是笼统的依赖缺失
            let mem = entry(&sources, "memory");
            assert_eq!(mem["status"], "missing_dependency");
            assert_eq!(
                mem["reason"],
                "记忆服务未启用（运行时开关 memory_enabled=false）"
            );

            // 检索：新会话没有滚动摘要
            let retr = entry(&sources, "retrieval");
            assert_eq!(retr["status"], "missing_dependency");
            assert!(retr["reason"].as_str().unwrap().contains("滚动摘要"));

            // 技能：空目录是「目录为空」，不是读失败
            let sk = entry(&sources, "skills");
            assert_eq!(sk["status"], "missing_dependency");
            let r = sk["reason"].as_str().unwrap();
            assert!(r.contains("技能目录为空") || r.contains("读取失败"), "{r}");

            // 转为就绪要靠「注入链实际用的开关」：Orchestrator 构造时拷贝了配置，
            // 所以用一个开了记忆的 Core 验证，而不是改运行时配置
            let core_on = {
                let dir =
                    std::env::temp_dir().join(format!("exm-csrc-on-{}", crate::types::new_id()));
                std::fs::create_dir_all(&dir).unwrap();
                let mut cfg = crate::config::ExmConfig::load(&dir);
                cfg.use_mock = true;
                cfg.memory_enabled = true;
                Core::with_config(cfg).expect("创建 Core 失败")
            };
            let (session_on, ws_on) = session_in(&core_on, "ready");
            core_on
                .memory_remember(
                    crate::memory::MemoryDraft::new(
                        crate::memory::MemoryKind::Lesson,
                        "一条教训",
                        "正文",
                    )
                    .importance(1.0),
                )
                .expect("写入记忆");
            core_on
                .store
                .update_compaction(&session_on.id, "摘要", 0)
                .unwrap();
            let sources = core_on.context_sources(&session_on.id).unwrap();
            assert_eq!(entry(&sources, "memory")["status"], "ready");
            assert_eq!(entry(&sources, "retrieval")["status"], "ready");
            assert!(entry(&sources, "memory")["reason"].is_null());
            let _ = std::fs::remove_dir_all(ws_on);
            let _ = std::fs::remove_dir_all(ws);
        }

        /// 禁用是叠加位：status=disabled，原状态留在 baseStatus；重新启用回到原状态。
        /// 关掉一个来源，其余来源的条目逐字节不变。
        #[test]
        fn 禁用是叠加位_不影响其他来源() {
            let core = core();
            let (session, ws) = session_in(&core, "disable");
            std::fs::write(ws.join("AGENTS.md"), "项目规则").unwrap();
            let before = core.context_sources(&session.id).unwrap();

            core.context_source_set(&session.id, "file:AGENTS.md", true)
                .unwrap();
            let after = core.context_sources(&session.id).unwrap();
            let agents = entry(&after, "file:AGENTS.md");
            assert_eq!(agents["status"], "disabled");
            assert_eq!(agents["baseStatus"], "loaded");
            assert_eq!(agents["disabled"], true);
            // 其他来源逐项不变
            for s in &after {
                if s["key"] == "file:AGENTS.md" {
                    continue;
                }
                let was = entry(&before, s["key"].as_str().unwrap());
                assert_eq!(s, was, "{} 不该受 file:AGENTS.md 禁用影响", s["key"]);
            }

            core.context_source_set(&session.id, "file:AGENTS.md", false)
                .unwrap();
            let restored = core.context_sources(&session.id).unwrap();
            assert_eq!(entry(&restored, "file:AGENTS.md")["status"], "loaded");
            let _ = std::fs::remove_dir_all(ws);
        }

        /// 未知键报错，且**不**被记进禁用清单（否则回一句「已禁用」却什么都没禁）。
        #[test]
        fn 未知键_拒绝且不入清单() {
            let core = core();
            let (session, ws) = session_in(&core, "unknown");
            for bad in [
                "knowledge",
                "files",
                "",
                "file:README.md",
                "file:../etc/passwd",
                "MEMORY",
            ] {
                let err = core
                    .context_source_set(&session.id, bad, true)
                    .expect_err("未知键应被拒");
                assert!(err.to_string().contains("未知上下文来源"), "{bad}: {err}");
            }
            assert!(
                core.store.disabled_context_sources(&session.id).is_empty(),
                "被拒的键不得进入禁用清单"
            );
            // 报错里给出可用键与原因，用户不用猜
            let err = core
                .context_source_set(&session.id, "file:README.md", true)
                .unwrap_err()
                .to_string();
            assert!(err.contains("约定文件名"), "{err}");
            let _ = std::fs::remove_dir_all(ws);
        }

        /// 没有文件根的会话（未绑定项目）没有文件来源可停用——报错要说清原因，
        /// 而不是只列三个运行时来源让人以为文件来源被吞了。
        #[test]
        fn 无文件根_文件键被拒并说明原因() {
            let core = core();
            let session = core.create_session("nofile").unwrap();
            let err = core
                .context_source_set(&session.id, "file:AGENTS.md", true)
                .unwrap_err()
                .to_string();
            assert!(err.contains("未绑定项目"), "{err}");
            // 运行时来源照常可停用
            core.context_source_set(&session.id, "memory", true)
                .unwrap();
        }

        /// enable 不受「键当前是否已知」限制。清单是持久化的，而「哪些键算已知」
        /// 取决于当下的根（项目绑定 / ~/.exmachina）与约定文件名集合——这些都会变。
        /// 不变量是：**清单里的任何一项都必须能被移除**，否则它会永远留在那里，
        /// 且每次注入都真的被跳过，用户却无从解除。用一条未绑定项目的会话验证：
        /// 它没有任何文件来源键，但清单里若有残留的文件键，enable 仍能清掉。
        #[test]
        fn 启用_不受键是否仍已知限制_清单项总能解除() {
            let core = core();
            let session = core.create_session("unblock").unwrap();
            // 未绑定项目：没有任何文件来源键
            let keys: Vec<String> = core
                .context_sources(&session.id)
                .unwrap()
                .iter()
                .map(|s| s["key"].as_str().unwrap().to_string())
                .collect();
            assert!(keys.iter().all(|k| !k.starts_with("file:")), "{keys:?}");
            // 残留项（来自更早的、当时有文件根的状态）
            core.store
                .set_disabled_context_sources(&session.id, &["file:AGENTS.md".to_string()])
                .unwrap();

            core.context_source_set(&session.id, "file:AGENTS.md", false)
                .unwrap();
            assert!(
                core.store.disabled_context_sources(&session.id).is_empty(),
                "残留的禁用项必须能被解除"
            );
        }

        /// 验收句：「单来源刷新失败不会改变其他来源」。
        ///
        /// 失败走真实路径——约定文件位置上放一个**目录**，读取必然失败。
        /// 断言三件事：该来源 ok=false 且带原因；其余来源与刷新前逐项相同；
        /// 禁用清单没有被这次失败改动。
        #[test]
        fn 单来源刷新失败_不改变其他来源() {
            let core = core();
            let (session, ws) = session_in(&core, "refresh");
            std::fs::write(ws.join("AGENTS.md"), "规则").unwrap();
            std::fs::create_dir_all(ws.join(".exmachina")).unwrap();
            std::fs::write(ws.join(".exmachina/context.md"), "子规则").unwrap();
            core.context_source_set(&session.id, "skills", true)
                .unwrap();
            let before = core.context_sources(&session.id).unwrap();

            // 先正常刷新：看到最新内容
            std::fs::write(ws.join("AGENTS.md"), "规则改长了").unwrap();
            let ok = core
                .context_source_refresh(&session.id, "file:AGENTS.md")
                .unwrap();
            assert_eq!(ok["ok"], true);
            assert!(ok["error"].is_null());
            assert_eq!(ok["source"]["chars"], 5);

            // 制造失败：AGENTS.md 变成目录
            std::fs::remove_file(ws.join("AGENTS.md")).unwrap();
            std::fs::create_dir(ws.join("AGENTS.md")).unwrap();
            let failed = core
                .context_source_refresh(&session.id, "file:AGENTS.md")
                .unwrap();
            assert_eq!(failed["ok"], false, "读不出来必须如实报失败：{failed}");
            let err = failed["error"].as_str().expect("失败带原因");
            assert!(err.contains("读取失败"), "{err}");
            assert_eq!(failed["source"]["status"], "rejected");

            // 其余来源：刷新前快照 == 刷新后重读的清单（不只是「没报错」）
            let others: Vec<serde_json::Value> =
                failed["others"].as_array().expect("others 是数组").clone();
            let after = core.context_sources(&session.id).unwrap();
            for o in &others {
                let now = entry(&after, o["key"].as_str().unwrap());
                assert_eq!(o, now, "{} 被别的来源的刷新失败波及", o["key"]);
            }
            assert!(others.iter().all(|o| o["key"] != "file:AGENTS.md"));
            assert_eq!(others.len(), before.len() - 1);

            // 这次失败没有动禁用清单，也没有把该文件标成禁用
            assert_eq!(
                core.store.disabled_context_sources(&session.id),
                vec!["skills".to_string()]
            );
            assert_eq!(entry(&after, "file:AGENTS.md")["status"], "rejected");
            assert_eq!(entry(&after, "file:AGENTS.md")["disabled"], false);
            assert_eq!(entry(&after, "skills")["status"], "disabled");

            // 运行时来源刷新 = 重新观测，不会失败；禁用位如实带出
            let sk = core.context_source_refresh(&session.id, "skills").unwrap();
            assert_eq!(sk["ok"], true);
            assert_eq!(sk["source"]["status"], "disabled");
            assert_eq!(sk["source"]["baseStatus"], "missing_dependency");

            // 未知键的刷新报错，不留痕
            assert!(core.context_source_refresh(&session.id, "nope").is_err());
            let _ = std::fs::remove_dir_all(ws);
        }

        /// 刷新留痕：context.source.refreshed 事件带 key 与成败。
        #[test]
        fn 刷新_事件留痕() {
            let core = core();
            let (session, ws) = session_in(&core, "event");
            std::fs::create_dir(ws.join("AGENTS.md")).unwrap();
            core.context_source_refresh(&session.id, "file:AGENTS.md")
                .unwrap();
            let events = core
                .store
                .list_events(&session.id)
                .unwrap_or_default()
                .into_iter()
                .filter(|e| {
                    e.get("payload")
                        .and_then(|p| p.get("type"))
                        .and_then(|t| t.as_str())
                        == Some("context.source.refreshed")
                })
                .collect::<Vec<_>>();
            assert_eq!(events.len(), 1, "恰好一条刷新事件");
            let body = events[0]
                .get("payload")
                .and_then(|p| p.get("payload"))
                .expect("事件体");
            assert_eq!(body["key"], "file:AGENTS.md");
            assert_eq!(body["ok"], false);
            let _ = std::fs::remove_dir_all(ws);
        }

        /// 整层缺席要说明原因：未绑定项目的会话没有项目层文件来源——清单里
        /// 一个 `file:` 都没有，用户无从知道为什么。缺席说明补上这件事，
        /// 且它是**说明不是来源**：不进清单、不可停用。
        #[test]
        fn 缺席_未绑定项目_说明项目层未加载() {
            let core = core();
            let session = core
                .store
                .create_session("未绑定", &core.registry.active_group())
                .unwrap();
            assert!(session.workspace.is_none(), "夹具前提：会话未绑定项目");

            let gaps = core.context_source_gaps(&session.id).unwrap();
            let project = gaps
                .iter()
                .find(|g| g["layer"] == "project")
                .unwrap_or_else(|| panic!("缺项目层的缺席说明：{gaps:?}"));
            assert_eq!(project["kind"], "file");
            let reason = project["reason"].as_str().unwrap();
            assert!(
                reason.contains("未绑定项目"),
                "原因要说出是未绑定：{reason}"
            );
            assert!(
                reason.contains("AGENTS.md") && reason.contains(".exmachina/context.md"),
                "要列出没加载的是哪些文件：{reason}"
            );

            // 与清单一致：说了项目层缺席，清单里就不能有项目层条目
            let sources = core.context_sources(&session.id).unwrap();
            assert!(
                sources.iter().all(|s| s["layer"] != "project"),
                "项目层缺席却出现在清单里：{sources:?}"
            );
            // 缺席的层没有可停用的东西：禁用它必须被拒，且不留痕
            let err = core
                .context_source_set(&session.id, "file:AGENTS.md", true)
                .expect_err("未绑定的会话没有 file:AGENTS.md 来源，不该能禁用");
            assert!(err.to_string().contains("file:AGENTS.md"), "{err}");
            assert!(core.store.disabled_context_sources(&session.id).is_empty());
        }

        /// 已绑定但项目目录不可用，是**另一种**缺席：不能也写成「未绑定」。
        /// 原因要带上绑定的路径与 `pinned` 的原话（目录已变化 / 不是目录）。
        #[test]
        fn 缺席_项目目录不可用_不说成未绑定() {
            let core = core();
            let (session, ws) = session_in(&core, "gone");
            let raw = ws.to_string_lossy().into_owned();
            std::fs::remove_dir_all(&ws).unwrap();

            let gaps = core.context_source_gaps(&session.id).unwrap();
            let project = gaps
                .iter()
                .find(|g| g["layer"] == "project")
                .unwrap_or_else(|| panic!("缺项目层的缺席说明：{gaps:?}"));
            let reason = project["reason"].as_str().unwrap();
            assert!(
                reason.contains(&raw),
                "原因要带上绑定的项目路径 {raw}：{reason}"
            );
            assert!(reason.contains("项目目录不可用"), "{reason}");
            assert!(
                !reason.contains("未绑定项目"),
                "已绑定的会话不能说成未绑定：{reason}"
            );
            // 清单同样没有项目层条目——两处判定是同一套
            let sources = core.context_sources(&session.id).unwrap();
            assert!(
                sources.iter().all(|s| s["layer"] != "project"),
                "{sources:?}"
            );
        }

        /// 根都在时没有缺席说明；用户层有没有说明取决于 `~/.exmachina` 是否真实
        /// 存在（环境相关）——按实际条件断言，并与清单里有没有用户层条目互相对照。
        #[test]
        fn 缺席_根都在则无说明_且与清单一致() {
            let core = core();
            let (session, ws) = session_in(&core, "present");
            std::fs::write(ws.join("AGENTS.md"), "规则").unwrap();

            let gaps = core.context_source_gaps(&session.id).unwrap();
            assert!(
                gaps.iter().all(|g| g["layer"] != "project"),
                "项目目录在场却仍说项目层缺席：{gaps:?}"
            );
            let user_gap = gaps.iter().any(|g| g["layer"] == "user");
            let sources = core.context_sources(&session.id).unwrap();
            let user_listed = sources.iter().any(|s| s["layer"] == "user");
            assert_ne!(
                user_gap, user_listed,
                "用户层缺席说明与清单必须互补（说明={} 清单有={}）：{gaps:?} / {sources:?}",
                user_gap, user_listed
            );
            if user_gap {
                let reason = gaps.iter().find(|g| g["layer"] == "user").unwrap()["reason"]
                    .as_str()
                    .unwrap();
                assert!(
                    reason.contains(".exmachina") && reason.contains("context.md"),
                    "要说清缺的是哪个目录里的哪个文件：{reason}"
                );
                assert!(reason.contains("不存在"), "{reason}");
            }
            let _ = std::fs::remove_dir_all(ws);
        }

        /// 缺席说明不是来源：不混进清单。断言不依赖本机有没有 `~/.exmachina`
        /// （有的话未绑定会话的清单里会多一个用户层文件来源）——只看性质本身。
        #[test]
        fn 缺席说明_不进清单() {
            let core = core();
            let session = core
                .store
                .create_session("计数", &core.registry.active_group())
                .unwrap();
            let gaps = core.context_source_gaps(&session.id).unwrap();
            assert!(!gaps.is_empty(), "未绑定会话至少缺项目层：{gaps:?}");
            let sources = core.context_sources(&session.id).unwrap();
            // 清单条目都以 key 标识；缺席说明没有 key，一条也不该出现在清单里
            assert!(sources.iter().all(|s| s["key"].is_string()), "{sources:?}");
            // 说了哪一层缺席，清单里就不能有那一层的条目（两处是同一套判定）
            for g in &gaps {
                let layer = g["layer"].as_str().unwrap();
                assert!(
                    sources.iter().all(|s| s["layer"] != layer),
                    "{layer} 层说了缺席，清单里却有它的条目：{sources:?}"
                );
            }
            // 反过来：未绑定会话一定没有项目层来源
            assert!(
                sources.iter().all(|s| s["layer"] != "project"),
                "{sources:?}"
            );
        }
    }
}
