//! 片段治理的具名宿主回执入口；不经过普通peer chat，不签发第二个模型claim。
//! PeerStore接线必须在同根锁内核对下列冻结事实；领域类型本身不是耐久提交证明。
use super::{current, PeerContext};
use crate::{
    provider::{ChatRequest, ChatResponse, LlmProvider},
    registry::LocalRegistry,
    round_trace::ModelRequestFence,
    store::Store,
    types::{LearningAgentScope, LearningSourceScope},
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// 已接同次真实provider返回后，panic/JoinErr/Drop也不能把未确认落账降为普通失败。
/// 不释放预留、不写推测usage；正常结算确认后才解除这个内存收尾闩。
pub(super) struct KnownReceiptAccounting {
    service: Arc<super::PeerStore>,
    run_id: String,
    root_session: String,
    confirmed: bool,
}
impl KnownReceiptAccounting {
    pub(super) fn new(context: &PeerContext) -> Self {
        Self {
            service: context.service.clone(),
            run_id: context.run_id.clone(),
            root_session: context.root_session.clone(),
            confirmed: false,
        }
    }
    pub(super) fn confirm(&mut self) {
        self.confirmed = true;
    }
}
impl Drop for KnownReceiptAccounting {
    fn drop(&mut self) {
        if !self.confirmed {
            let _ = self
                .service
                .halt_model_usage_unconfirmed_bound(&self.run_id, &self.root_session);
        }
    }
}

/// 写日志时只允许从原领取记录选择用途，不能接受provider正文或任意string改签。
/// instruction_memory的旧静态入口保持不变；Store可将其静态分支转换成此枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PeerMaintenancePurpose {
    InstructionMemory,
    ContextPruning,
}
impl PeerMaintenancePurpose {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::InstructionMemory => "instruction_memory",
            Self::ContextPruning => "context_pruning",
        }
    }
}

/// 这些字段来自CURRENT与实际round，不接受模型提供的actor/root/execution。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PeerPruningCaller {
    pub(crate) run_id: String,
    pub(crate) root_session: String,
    pub(crate) instance_id: String,
    pub(crate) agent_id: String,
    pub(crate) evidence_session: String,
    pub(crate) root_round: String,
    pub(crate) member_round: String,
}

/// PeerStore在原根锁内签发/复核。reporter_epoch须耐久且单调；A→B→A不能续签旧owner。
/// execution_id是member动作轴，caller.run_id才是治理预算轴，两者不得相互替换。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PeerPruningOwner {
    pub(crate) caller: PeerPruningCaller,
    pub(crate) execution_id: String,
    pub(crate) turn_id: String,
    pub(crate) reporter: String,
    pub(crate) reporter_epoch: u64,
}

/// 与ProjectionStore的原领取逐字段相符；reserve_pruning_model_checked不能另造ID。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PeerPruningClaim {
    id: String,
    purpose: PeerMaintenancePurpose,
    owner: PeerPruningOwner,
    projection_session: String,
    projection_revision: u64,
    candidate_digest: String,
    model: String,
    reserved_tokens: u64,
    request_fingerprint: String,
}
impl PeerPruningClaim {
    pub(crate) fn id(&self) -> &str {
        &self.id
    }
    pub(crate) fn purpose(&self) -> PeerMaintenancePurpose {
        self.purpose
    }
    pub(crate) fn owner(&self) -> &PeerPruningOwner {
        &self.owner
    }
    pub(crate) fn projection_session(&self) -> &str {
        &self.projection_session
    }
    pub(crate) fn projection_revision(&self) -> u64 {
        self.projection_revision
    }
    pub(crate) fn candidate_digest(&self) -> &str {
        &self.candidate_digest
    }
    pub(crate) fn model(&self) -> &str {
        &self.model
    }
    pub(crate) fn reserved_tokens(&self) -> u64 {
        self.reserved_tokens
    }
    pub(crate) fn request_fingerprint(&self) -> &str {
        &self.request_fingerprint
    }
    pub(crate) fn validate(&self) -> Result<()> {
        let owner = &self.owner;
        let caller = &owner.caller;
        for value in [
            &self.id,
            &self.projection_session,
            &caller.run_id,
            &caller.root_session,
            &caller.instance_id,
            &caller.agent_id,
            &caller.evidence_session,
            &caller.root_round,
            &caller.member_round,
            &owner.execution_id,
            &owner.turn_id,
            &owner.reporter,
        ] {
            super::model::id(value)?;
        }
        let hash = |value: &str| {
            value.len() == 64
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        };
        ensure!(
            self.purpose == PeerMaintenancePurpose::ContextPruning
                && owner.reporter == caller.instance_id
                && owner.reporter_epoch > 0
                && self.projection_revision > 0
                && self.reserved_tokens > 0
                && self.reserved_tokens <= 262_144
                && !self.model.is_empty()
                && self.model.len() <= 1024
                && !self.model.chars().any(char::is_control)
                && hash(&self.candidate_digest)
                && hash(&self.request_fingerprint)
                && (self.projection_session == caller.root_session
                    || self.projection_session == caller.evidence_session),
            "片段治理票据的用途、owner、预算、候选或模型无效"
        );
        Ok(())
    }
}

/// 仅本文件从同一次provider返回构造，不可反序列化或从模型正文解析。
pub(crate) struct PeerPruningUsage {
    claim: PeerPruningClaim,
    prompt: u64,
    completion: u64,
}
impl PeerPruningUsage {
    pub(crate) fn claim(&self) -> &PeerPruningClaim {
        &self.claim
    }
    pub(crate) fn tokens(&self) -> (u64, u64) {
        (self.prompt, self.completion)
    }
}

/// 仅在两条原usage日志和peer根快照均已确认提交后构造；不能用Ok(provider文本)冒充。
/// ProjectionStore仍须独立核验原治理票据、精确日志和最终发布权限。
pub(crate) struct PeerPruningReceipt {
    response: ChatResponse,
    usage: PeerPruningUsage,
}
impl PeerPruningReceipt {
    pub(crate) fn response(&self) -> &ChatResponse {
        &self.response
    }
    pub(crate) fn claim(&self) -> &PeerPruningClaim {
        self.usage.claim()
    }
    pub(crate) fn tokens(&self) -> (u64, u64) {
        self.usage.tokens()
    }
    #[cfg(test)]
    #[cfg(unix)]
    pub(crate) fn usage(&self) -> &PeerPruningUsage {
        &self.usage
    }
}

pub(crate) struct PeerPruningHost {
    context: PeerContext,
    store: Arc<Store>,
    registry: Arc<LocalRegistry>,
    owner: PeerPruningOwner,
    projection_session: String,
    root_source: LearningSourceScope,
    member_source: LearningSourceScope,
    root_fence: ModelRequestFence,
    member_fence: ModelRequestFence,
}
impl PeerPruningHost {
    /// 无实际round/当前维护owner时只允许keep，不能从持久Running或缺省owner补签。
    pub(crate) fn capture(
        context: &PeerContext,
        store: Arc<Store>,
        registry: Arc<LocalRegistry>,
        agent: &str,
        session: &str,
    ) -> Result<Option<Self>> {
        ensure!(
            !context.service.model_usage_unconfirmed(&context.run_id),
            crate::tools::ModelUsageCommitUnconfirmed
        );
        ensure!(
            context.agent_id == agent
                && (session == context.root_session || session == context.session_id),
            "平级片段治理不属于原宿主成员/会话"
        );
        let root_fence = ModelRequestFence::capture(&context.root_session);
        let member_fence = ModelRequestFence::capture(&context.session_id);
        let (Some(root_round), Some(member_round)) = (
            crate::round_trace::execution_id(&context.root_session),
            crate::round_trace::execution_id(&context.session_id),
        ) else {
            return Ok(None);
        };
        context.check()?;
        let caller = PeerPruningCaller {
            run_id: context.run_id.clone(),
            root_session: context.root_session.clone(),
            instance_id: context.instance_id.clone(),
            agent_id: context.agent_id.clone(),
            evidence_session: context.session_id.clone(),
            root_round,
            member_round,
        };
        let Some(owner) = context.service.capture_pruning_owner(&caller)? else {
            return Ok(None);
        };
        ensure!(
            owner.caller == caller
                && owner.reporter == caller.instance_id
                && owner.reporter_epoch > 0
                && !owner.turn_id.is_empty()
                && !owner.execution_id.is_empty(),
            "片段治理缺少原汇报者实际本轮owner"
        );
        let root = store
            .get_session(&context.root_session)?
            .context("片段治理原根会话不存在")?;
        let member = store
            .get_session(&context.session_id)?
            .context("片段治理原成员会话不存在")?;
        let root_source = crate::skill_selection::freeze_source(&store, &root)?;
        let mut member_source = crate::skill_selection::freeze_source(&store, &member)?;
        // 这里只读已存在的宿主登记代际，不在治理capture中补发学习登记/生产owner。
        // runner缺登记接线时明确keep；不能把同名当前定义当作原成员持续授权。
        let Ok((definition, group, registration)) =
            registry.learning_agent_snapshot(&member, agent, false)
        else {
            return Ok(None);
        };
        let run = context
            .service
            .read(&context.root_session, &context.run_id)?;
        ensure!(
            run.instances
                .get(&context.instance_id)
                .is_some_and(|member| crate::context_pruning::digest(&member.definition)
                    .is_ok_and(|frozen| crate::context_pruning::digest(&definition)
                        .is_ok_and(|current| frozen == current))),
            "片段治理当前成员定义不再是原roster冻结授权，不以新定义补签旧执行"
        );
        member_source.agent = Some(LearningAgentScope {
            version: 1,
            identifier: agent.into(),
            definition: crate::context_pruning::digest(&definition)?,
            registration,
            group_created_at: group.map(|group| group.created_at),
        });
        let host = Self {
            context: context.clone(),
            store,
            registry,
            owner,
            projection_session: session.into(),
            root_source,
            member_source,
            root_fence,
            member_fence,
        };
        host.check()?;
        Ok(Some(host))
    }

    /// 可在PeerStore锁内调用：不重入peer/投影锁，不读模型或网络。
    /// 来源/登记的耐久代际防止公开字段恢复相同后的ABA。
    fn check_external(&self) -> Result<()> {
        self.root_fence.check()?;
        self.member_fence.check()?;
        let caller = &self.owner.caller;
        ensure!(
            crate::round_trace::execution_id(&caller.root_session).as_deref()
                == Some(caller.root_round.as_str())
                && crate::round_trace::execution_id(&caller.evidence_session).as_deref()
                    == Some(caller.member_round.as_str()),
            "片段治理原根/成员round已失效；缺owner不继续发送"
        );
        ensure!(
            current().is_some_and(
                |current| Arc::ptr_eq(&current.service, &self.context.service)
                    && current.run_id == caller.run_id
                    && current.root_session == caller.root_session
                    && current.instance_id == caller.instance_id
                    && current.agent_id == caller.agent_id
                    && current.session_id == caller.evidence_session
            ),
            "片段治理CURRENT已替换，不借其他实例或新根补证"
        );
        crate::skill_selection::check_source_in_registry(
            &self.store,
            &self.registry,
            &self.root_source,
        )?;
        crate::skill_selection::check_source_in_registry(
            &self.store,
            &self.registry,
            &self.member_source,
        )?;
        Ok(())
    }

    /// ProjectionStore最终发布回调可调用此方法；PeerStore不得反向获取投影锁。
    pub(crate) fn check(&self) -> Result<()> {
        ensure!(
            !self
                .context
                .service
                .model_usage_unconfirmed(&self.context.run_id),
            crate::tools::ModelUsageCommitUnconfirmed
        );
        self.check_external()?;
        self.context.check()?;
        self.context.service.check_pruning_owner(&self.owner)
    }

    /// 只有宿主能生成可领取的冻结票据；它仍需在Store内核对已耐久的原治理claim。
    /// 不提供setter或自由purpose参数，存储反序列化的票据也不能绕过exact原claim复核。
    #[allow(clippy::too_many_arguments)]
    fn prepare_claim(
        &self,
        provider: &dyn LlmProvider,
        request: &ChatRequest,
        attempt: &str,
        revision: u64,
        candidate_digest: &str,
        reserved: u64,
        model: &str,
    ) -> Result<PeerPruningClaim> {
        crate::context_pruning::reference(attempt)?;
        ensure!(
            candidate_digest.len() == 64
                && candidate_digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "片段治理缺少原候选摘要"
        );
        ensure!(reserved > 0 && revision > 0, "片段治理原领取额度或版本无效");
        ensure!(
            model
                .split_once('/')
                .is_some_and(|(profile, selected)| !profile.is_empty() && selected == request.model)
                && request.tools.is_empty()
                && request
                    .max_tokens
                    .is_some_and(|tokens| tokens > 0 && u64::from(tokens) <= reserved),
            "片段治理固定模型/输出限额或工具面与原领取不符"
        );
        let request_fingerprint = crate::context_pruning::digest(&(
            &request.messages,
            &request.tools,
            &request.model,
            &request.key_hint,
            request.temperature.to_bits(),
            request.max_tokens,
            &request.reasoning,
            provider.name(),
        ))?;
        let claim = PeerPruningClaim {
            id: attempt.into(),
            purpose: PeerMaintenancePurpose::ContextPruning,
            owner: self.owner.clone(),
            projection_session: self.projection_session.clone(),
            projection_revision: revision,
            candidate_digest: candidate_digest.into(),
            model: model.into(),
            reserved_tokens: reserved,
            request_fingerprint,
        };
        claim.validate()?;
        Ok(claim)
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    #[cfg(unix)]
    pub(crate) fn prepare_claim_for_test(
        &self,
        provider: &dyn LlmProvider,
        request: &ChatRequest,
        attempt: &str,
        revision: u64,
        candidate_digest: &str,
        reserved: u64,
        model: &str,
    ) -> Result<PeerPruningClaim> {
        self.prepare_claim(
            provider,
            request,
            attempt,
            revision,
            candidate_digest,
            reserved,
            model,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn chat_checked(
        &self,
        provider: &dyn LlmProvider,
        request: ChatRequest,
        attempt: &str,
        revision: u64,
        candidate_digest: &str,
        reserved: u64,
        model: &str,
        deadline: tokio::time::Instant,
        mut validate: impl FnMut() -> Result<()>,
    ) -> Result<PeerPruningReceipt> {
        let deadline = deadline.min(self.context.deadline);
        self.check()?;
        validate()?;
        ensure!(
            tokio::time::Instant::now() < deadline,
            "片段治理原截止已到；不发送"
        );
        let claim = self.prepare_claim(
            provider,
            &request,
            attempt,
            revision,
            candidate_digest,
            reserved,
            model,
        )?;
        // 此API要核对共同治理原claim后再占用peer额度，锁等待后及耐久rename前调用current。
        // current故意不调用validate：后者可读投影，不能在peer锁内反向取投影锁。
        self.context
            .service
            .reserve_pruning_model_checked(&claim, &|| {
                self.check_external()?;
                ensure!(
                    tokio::time::Instant::now() < deadline,
                    "peer预留锁等待超过原治理截止"
                );
                Ok(())
            })?;
        // peer锁已经释放，再核一次共同票据；锁等待不能把旧root/purpose版本带到真正发送边界。
        let common = crate::context_pruning::ProjectionStore::open(&self.store)?;
        common.validate_peer_claim(&claim)?;
        self.check()?;
        validate()?;
        let response = tokio::select! {
            biased;
            // 同时Ready时先接真实结果/记账错误；不得让取消把已返回的精确用量降格成失败。
            result = crate::provider::chat_single_attempt_checked(provider, request, deadline, 16 * 1024, || {
                common.validate_peer_claim(&claim)?; self.check()?; validate()
            }) => match result {
                Ok(response) => response,
                Err(error) if error.is::<crate::tools::ModelUsageCommitUnconfirmed>() => {
                    let _ = self.context.service.halt_model_usage_unconfirmed_bound(&self.context.run_id, &self.context.root_session); return Err(error);
                }
                Err(error) => return Err(error),
            },
            _ = crate::round_trace::wait_for_cancel(self.root_fence.cancellation()) => anyhow::bail!("平级根停止；片段治理两层原预留保留未知，不重发"),
            _ = crate::round_trace::wait_for_cancel(self.member_fence.cancellation()) => anyhow::bail!("平级成员停止；片段治理两层原预留保留未知，不重发"),
        };
        let mut receipt_accounting = KnownReceiptAccounting::new(&self.context);
        let accounted = (|| -> Result<PeerPruningUsage> {
            ensure!(
                response.prompt_tokens > 0
                    && response.completion_tokens > 0
                    && response
                        .prompt_tokens
                        .checked_add(response.completion_tokens)
                        .is_some_and(|tokens| tokens <= reserved),
                "片段治理provider用量未知、溢出或超过原精确预留；不伪造durable"
            );
            let usage = PeerPruningUsage {
                claim: claim.clone(),
                prompt: response.prompt_tokens,
                completion: response.completion_tokens,
            };
            // 只结算本次真实返回；失权不交付正文，但也不把已知provider费用抹掉。
            self.context.service.settle_pruning_model(&claim, &usage)?;
            Ok(usage)
        })()
        .map_err(|error| {
            let _ = self.context.service.halt_model_usage_unconfirmed_bound(
                &self.context.run_id,
                &self.context.root_session,
            );
            error.context(crate::tools::ModelUsageCommitUnconfirmed)
        })?;
        receipt_accounting.confirm();
        Ok(PeerPruningReceipt {
            response,
            usage: accounted,
        })
    }
}

/// 普通peer模型也先接同次真实回执，再处理同时到达的取消；保留旧预算/限额和指令静态入口。
/// 由peer/mod.rs替换原普通chat re-export；instruction_chat_checked方法不改签、不改claim流程。
pub(crate) async fn chat_checked(
    provider: &dyn LlmProvider,
    mut request: ChatRequest,
    mut validate: impl FnMut() -> Result<()>,
) -> Result<ChatResponse> {
    if current().is_none() {
        return super::context::chat_checked(provider, request, validate).await;
    }
    let context = current().context("平级模型CURRENT已在检查点失效，不回退普通provider调用")?;
    ensure!(
        !context.service.model_usage_unconfirmed(&context.run_id),
        crate::tools::ModelUsageCommitUnconfirmed
    );
    validate()?;
    let root_fence = ModelRequestFence::capture(&context.root_session);
    let member_fence = ModelRequestFence::capture(&context.session_id);
    root_fence.check()?;
    member_fence.check()?;
    context.check()?;
    request.max_tokens = Some(request.max_tokens.unwrap_or(2048).min(2048));
    let encoded = serde_json::to_vec(&(
        &request.messages,
        &request.tools,
        &request.model,
        &request.key_hint,
        request.temperature.to_bits(),
        request.max_tokens,
        &request.reasoning,
        provider.name(),
    ))?;
    ensure!(encoded.len() <= 128 * 1024, "平级单次模型输入超过128KiB");
    let fingerprint = {
        use sha2::Digest;
        format!("{:x}", sha2::Sha256::digest(&encoded))
    };
    let claim = context.service.reserve_model(
        &context.run_id,
        &context.instance_id,
        (encoded.len() as u64).saturating_add(2048),
        &request.model,
        &fingerprint,
    )?;
    context.check()?;
    validate()?;
    let result = tokio::select! {
        biased;
        response = crate::provider::chat_single_attempt_checked(provider, request, context.deadline, 512 * 1024, || {
            root_fence.check()?; member_fence.check()?; context.check()?; validate()
        }) => response,
        _ = crate::round_trace::wait_for_cancel(root_fence.cancellation()) => anyhow::bail!("平级根已停止；原预留保留，不重发"),
        _ = crate::round_trace::wait_for_cancel(member_fence.cancellation()) => anyhow::bail!("平级成员已停止；原预留保留，不重发"),
    };
    let response = match result {
        Ok(response) => response,
        Err(error) if error.is::<crate::tools::ModelUsageCommitUnconfirmed>() => {
            let _ = context
                .service
                .halt_model_usage_unconfirmed_bound(&context.run_id, &context.root_session);
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    let mut receipt_accounting = KnownReceiptAccounting::new(&context);
    context.service.settle_model_response(
        &claim,
        &context.root_session,
        response.prompt_tokens,
        response.completion_tokens,
    )?;
    receipt_accounting.confirm();
    // 费用已知不等于正文仍可交付；过期/失权不退款，不以第二模型补回执。
    context.check()?;
    root_fence.check()?;
    member_fence.check()?;
    validate()?;
    Ok(response)
}
#[cfg(all(test, unix))]
pub(crate) async fn chat(provider: &dyn LlmProvider, request: ChatRequest) -> Result<ChatResponse> {
    if current().is_none() {
        return super::context::chat(provider, request).await;
    }
    chat_checked(provider, request, || Ok(())).await
}

#[cfg(all(test, unix))]
#[path = "receipt_tests.rs"]
mod receipt_tests;
