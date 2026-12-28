//! 抽取回执的有界、闭合校验与受控落图。这里不选模型、不联网，不把读取权当外发权。
//! 后续 Summary 调用 owner 仍须在实际调用前领取预算并检查当前调用者、固定模型和材料外发。
use super::*;
use crate::memory::MemoryStore;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub const GRAPH_EXTRACTION_MAX_INPUT_BYTES: usize = 32_768;
pub const GRAPH_EXTRACTION_MAX_OUTPUT_BYTES: usize = 65_536;
pub const GRAPH_EXTRACTION_MAX_ENTITIES: usize = 32;
pub const GRAPH_EXTRACTION_MAX_ASSERTIONS: usize = 64;

/// 不能从客户端反序列化；只能以已进入原 MemoryStore 的当前条目准备。
/// 本值不是发送票据，不提供模型/URL/工具或跨范围选择。
#[derive(Clone)]
pub struct GraphExtractionSource {
    pub(super) source: SourceDocument,
    pub(super) graph_revision: u64,
    pub(super) source_revision: u64,
}
impl GraphExtractionSource {
    pub fn source_id(&self) -> &str {
        &self.source.entry.id
    }
    pub fn source_version(&self) -> u64 {
        self.source.entry_version()
    }
    /// 仅在实际 Summary owner 已批准外发时消费；不携带整个图或其他来源。
    pub(super) fn model_input(&self) -> Result<String> {
        let input = serde_json::to_string(&serde_json::json!({ "sourceId": self.source_id(),
            "sourceVersion": self.source_version(), "title": self.source.entry.title, "body": self.source.entry.body }))?;
        ensure!(
            input.len() <= GRAPH_EXTRACTION_MAX_INPUT_BYTES,
            "抽取输入超限"
        );
        Ok(input)
    }
}

/// 原来源/模型调用 owner 独立实现，必须检查外发和当前调用者，不由页面 GET 提供。
pub trait GraphExtractionAuthority {
    fn check_current_source(&self, source: &SourceDocument) -> Result<()>;
    /// 读取/已写入/管理可见均不隐含外发许可；实际Summary来源owner须单独实现。
    fn check_model_egress(&self, _source: &SourceDocument, _model_reference: &str) -> Result<()> {
        anyhow::bail!("原来源owner未批准本次Summary材料外发")
    }
}

/// 独立材料外发/硬费用预算owner，由可信宿主装配；不从管理登录、工具allowlist、
/// 图读取权或模型路由推导。reserve须绑定全部字段并预留最坏费用和一次调用，
/// 未知价格不得当作零。缺失时仅保留pending来源，不选择或调用模型。
pub trait GraphExtractionEgressOwner: Send + Sync {
    fn reserve(
        &self,
        request: &GraphExtractionEgressRequest,
    ) -> Result<Box<dyn GraphExtractionEgressLease>>;
}
pub struct GraphExtractionEgressRequest {
    pub source_id: String,
    pub source_version: u64,
    pub domain: GraphDomain,
    pub agent_id: String,
    pub session_id: String,
    pub model_reference: String,
    pub max_input_bytes: usize,
    pub max_output_tokens: u64,
    pub max_calls: u32,
    pub deadline: std::time::Instant,
}
/// check_dispatch同步重验撤权/预留/截止，不得重入MemoryStore或图锁，不跨await。
/// finish只接收完整且已耐久记录的实际用量；真实回执但日志提交未知、任一
/// token计数缺失、None及Drop均保留未知费用/用量和调用占用，不退款或签发
/// 重发。图失败行不是耐久用量证明。宿主没有这样的耐久预算实现前，不装配生产owner。
pub trait GraphExtractionEgressLease: Send + Sync {
    fn check_dispatch(&self, source: &SourceDocument, model_reference: &str) -> Result<()>;
    fn finish(&mut self, usage: Option<&GraphExtractionUsage>) -> Result<()>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphExtractionLocator {
    pub field: SourceField,
    pub start_byte: usize,
    pub end_byte: usize,
    pub quote: String,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProposedGraphEntity {
    pub local_id: String,
    pub kind: EntityKind,
    pub label: String,
    pub identity: Option<String>,
    pub evidence: Vec<GraphExtractionLocator>,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ProposedGraphObject {
    Entity { local_id: String },
    Literal { value: String },
}
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProposedGraphAssertion {
    pub local_id: String,
    pub subject: String,
    pub predicate: String,
    pub object: ProposedGraphObject,
    pub valid_time: Option<GraphValidTime>,
    pub inferred: bool,
    pub confidence: f64,
    pub evidence: Vec<GraphExtractionLocator>,
}
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphExtractionProposal {
    pub source_id: String,
    pub source_version: u64,
    pub entities: Vec<ProposedGraphEntity>,
    pub assertions: Vec<ProposedGraphAssertion>,
}

impl GraphExtractionProposal {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() <= GRAPH_EXTRACTION_MAX_OUTPUT_BYTES,
            "抽取输出超限"
        );
        // 从原字节反序列化，不能先过 Value 丢掉重复字段。
        let proposal: Self = serde_json::from_slice(bytes).context("抽取输出不是闭合协议")?;
        ensure!(
            proposal.entities.len() <= GRAPH_EXTRACTION_MAX_ENTITIES
                && proposal.assertions.len() <= GRAPH_EXTRACTION_MAX_ASSERTIONS,
            "抽取子图超过节点/断言硬上限"
        );
        Ok(proposal)
    }
}

/// 来自真实 Summary 调用回执的模型与用量，None 保持未知，绝不填零冒充免费。
pub struct GraphExtractionUsage {
    pub model: String,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

impl MemoryStore {
    /// 原写入/学习裁决成功后只接纳该条来源；不枚举其他entry/会话，不联网，
    /// 不在读/预检中调用，不覆盖同版本的running/failed/complete状态。
    pub(crate) fn graph_stage_accepted_source(
        &self,
        accepted: &crate::memory::MemoryEntry,
        now_ms: u64,
    ) -> Result<Option<GraphCommitReceipt>> {
        let _guard = self.write_lock.lock();
        ensure!(
            now_ms > 0 && accepted.kind != crate::memory::MemoryKind::Digest,
            "摘要来源不自动入抽取队列"
        );
        ensure!(
            !crate::learning_candidates::is_sensitive_content(&format!(
                "{}\n{}",
                accepted.title, accepted.body
            )),
            "敏感形态来源不自动复制入图"
        );
        let current = self
            .get_entry_verified_locked(&accepted.id)?
            .context("已接受来源已遗忘")?;
        let graph = MemoryGraphStore::open_for_operation(&self.dir)?;
        let (expected_revision, previous) = {
            let state = graph.inner.state.lock();
            MemoryGraphStore::ensure_readable(&state)?;
            (
                state.snapshot.revision,
                state.snapshot.sources.get(&accepted.id).cloned(),
            )
        };
        let expected_source_revision = previous.as_ref().map_or(0, |source| source.meta.revision);
        let source = SourceDocument {
            meta: GraphMeta {
                id: accepted.id.clone(),
                revision: expected_source_revision
                    .checked_add(1)
                    .context("来源图版本耗尽")?,
                domain: GraphDomain::from_legacy(accepted),
                recorded_at_ms: now_ms,
                status: GraphStatus::Active,
                protected: accepted.pinned,
            },
            entry: accepted.clone(),
            extraction: GraphExtractionState::Pending,
        };
        ensure!(
            same_extraction_source(&current, &source),
            "已接受来源的版本/内容/完整域已变化"
        );
        if let Some(previous) = previous {
            if same_extraction_source(&current, &previous) {
                return Ok(None);
            }
            ensure!(
                previous.entry_version() < source.entry_version(),
                "不能以同版本替换来源内容或归属"
            );
        }
        struct AcceptedOwner<'a>(&'a SourceDocument);
        impl GraphMutationAuthority for AcceptedOwner<'_> {
            fn check_change(&self, _: Option<&GraphRecord>, next: &GraphRecord) -> Result<()> {
                let GraphRecord::Source(source) = next else {
                    anyhow::bail!("来源接纳不能创建事实")
                };
                ensure!(
                    source.meta.id == self.0.meta.id
                        && source.meta.domain == self.0.meta.domain
                        && same_extraction_source(&source.entry, self.0),
                    "只可接纳本次原写入owner已接受的来源"
                );
                Ok(())
            }
        }
        Ok(Some(graph.commit(
            GraphChangeSet {
                id: uuid::Uuid::new_v4().to_string(),
                expected_revision,
                recorded_at_ms: now_ms,
                reason: "已批准单条来源登记待处理，不授予材料外发或事实确认权".into(),
                changes: vec![GraphChange {
                    expected_revision: expected_source_revision,
                    value: GraphRecord::Source(source.clone()),
                }],
                migration: None,
            },
            &AcceptedOwner(&source),
        )?))
    }

    /// 固定路由解析前先领取；本路径不调用自动选择器或回退模型。
    /// 选定后将同一次attempt绑定完整档案/模型，不能用另一模型回执覆盖它。
    pub fn graph_bind_extraction_model(
        &self,
        mut prepared: GraphExtractionSource,
        model: &str,
        owner: &dyn GraphExtractionAuthority,
        now_ms: u64,
    ) -> Result<GraphExtractionSource> {
        let _guard = self.write_lock.lock();
        super::model::text(model, 256)?;
        let GraphExtractionState::Running {
            source_version,
            attempt_id,
            started_at_ms,
            model: previous_model,
        } = &prepared.source.extraction
        else {
            anyhow::bail!("未领取的抽取不能绑定模型")
        };
        ensure!(
            previous_model == "summary:selection_pending" && model != previous_model,
            "只允许将未选择attempt绑定一次实际模型，禁止改绑或重选"
        );
        let current = self
            .get_entry_verified_locked(prepared.source_id())?
            .context("绑定模型时来源已遗忘")?;
        ensure!(
            same_extraction_source(&current, &prepared.source),
            "绑定模型时来源已变化"
        );
        owner.check_current_source(&prepared.source)?;
        let mut source = prepared.source.clone();
        source.meta.revision = prepared
            .source_revision
            .checked_add(1)
            .context("来源图版本耗尽")?;
        source.meta.recorded_at_ms = now_ms;
        source.extraction = GraphExtractionState::Running {
            source_version: *source_version,
            attempt_id: attempt_id.clone(),
            model: model.into(),
            started_at_ms: *started_at_ms,
        };
        struct BindOwner<'a>(&'a dyn GraphExtractionAuthority);
        impl GraphMutationAuthority for BindOwner<'_> {
            fn check_change(
                &self,
                previous: Option<&GraphRecord>,
                next: &GraphRecord,
            ) -> Result<()> {
                ensure!(
                    matches!(
                        previous,
                        Some(GraphRecord::Source(SourceDocument {
                            extraction: GraphExtractionState::Running { .. },
                            ..
                        }))
                    ),
                    "原抽取attempt已不在执行中"
                );
                let GraphRecord::Source(source) = next else {
                    anyhow::bail!("模型绑定不能修改事实")
                };
                self.0.check_current_source(source)
            }
        }
        let receipt = MemoryGraphStore::open_for_operation(&self.dir)?.commit(
            GraphChangeSet {
                id: uuid::Uuid::new_v4().to_string(),
                expected_revision: prepared.graph_revision,
                recorded_at_ms: now_ms,
                reason: "本次已领取Summary抽取绑定完整模型引用，不重新领取或重发".into(),
                changes: vec![GraphChange {
                    expected_revision: prepared.source_revision,
                    value: GraphRecord::Source(source.clone()),
                }],
                migration: None,
            },
            &BindOwner(owner),
        )?;
        prepared.graph_revision = receipt.revision;
        prepared.source_revision = source.meta.revision;
        prepared.source = source;
        Ok(prepared)
    }

    /// 在真正发送前锁内重读来源和领取状态，再由原owner单独批准材料外发。
    pub fn graph_model_input_for_dispatch(
        &self,
        prepared: &GraphExtractionSource,
        model: &str,
        owner: &dyn GraphExtractionAuthority,
    ) -> Result<String> {
        let _guard = self.write_lock.lock();
        let current = self
            .get_entry_verified_locked(prepared.source_id())?
            .context("发送前来源已遗忘")?;
        ensure!(
            same_extraction_source(&current, &prepared.source),
            "发送前来源已变化"
        );
        let graph = MemoryGraphStore::open_for_operation(&self.dir)?;
        let state = graph.inner.state.lock();
        MemoryGraphStore::ensure_readable(&state)?;
        ensure!(
            state.snapshot.revision == prepared.graph_revision
                && state
                    .snapshot
                    .sources
                    .get(prepared.source_id())
                    .is_some_and(|source| source.meta.revision == prepared.source_revision
                        && matches!(&source.extraction,
                GraphExtractionState::Running { model: fixed, .. } if fixed == model)),
            "发送前领取或固定模型已变化"
        );
        owner.check_current_source(&prepared.source)?;
        owner.check_model_egress(&prepared.source, model)?;
        prepared.model_input()
    }

    /// 网络调用前耐久领取同一来源版本；进程中断留下running，不以自动重试冒充
    /// 未发送/零费用。再次尝试必须由后续显式重处理服务换来源版本或裁决状态。
    pub fn graph_claim_extraction(
        &self,
        mut prepared: GraphExtractionSource,
        model: &str,
        owner: &dyn GraphExtractionAuthority,
        now_ms: u64,
    ) -> Result<GraphExtractionSource> {
        let _guard = self.write_lock.lock();
        super::model::text(model, 256)?;
        let current = self
            .get_entry_verified_locked(prepared.source_id())?
            .context("抽取领取时来源已遗忘")?;
        ensure!(
            same_extraction_source(&current, &prepared.source),
            "抽取领取时来源已变化"
        );
        owner.check_current_source(&prepared.source)?;
        let graph = MemoryGraphStore::open_for_operation(&self.dir)?;
        {
            let state = graph.inner.state.lock();
            MemoryGraphStore::ensure_readable(&state)?;
            ensure!(
                state.snapshot.revision == prepared.graph_revision,
                "抽取领取图版本冲突"
            );
            if let Some(previous) = state.snapshot.sources.get(prepared.source_id()) {
                ensure!(
                    previous.entry_version() != prepared.source_version()
                        || matches!(&previous.extraction, GraphExtractionState::Pending),
                    "该来源版本已领取/已完成/失败；不会自动重发模型请求"
                );
            }
        }
        let mut source = prepared.source.clone();
        source.meta.revision = prepared
            .source_revision
            .checked_add(1)
            .context("来源图版本耗尽")?;
        source.meta.recorded_at_ms = now_ms;
        source.extraction = GraphExtractionState::Running {
            source_version: source.entry_version(),
            attempt_id: uuid::Uuid::new_v4().to_string(),
            model: model.into(),
            started_at_ms: now_ms,
        };
        struct ClaimOwner<'a>(&'a dyn GraphExtractionAuthority);
        impl GraphMutationAuthority for ClaimOwner<'_> {
            fn check_change(&self, _: Option<&GraphRecord>, next: &GraphRecord) -> Result<()> {
                let GraphRecord::Source(source) = next else {
                    anyhow::bail!("领取不得修改事实")
                };
                self.0.check_current_source(source)
            }
        }
        let receipt = graph.commit(
            GraphChangeSet {
                id: uuid::Uuid::new_v4().to_string(),
                expected_revision: prepared.graph_revision,
                recorded_at_ms: now_ms,
                reason: "原调用者Summary模型单次抽取领取；中断不自动重发".into(),
                changes: vec![GraphChange {
                    expected_revision: prepared.source_revision,
                    value: GraphRecord::Source(source.clone()),
                }],
                migration: None,
            },
            &ClaimOwner(owner),
        )?;
        prepared.graph_revision = receipt.revision;
        prepared.source_revision = source.meta.revision;
        prepared.source = source;
        Ok(prepared)
    }

    pub fn graph_record_extraction_failure(
        &self,
        prepared: &GraphExtractionSource,
        code: &str,
        usage: Option<GraphExtractionUsage>,
        owner: &dyn GraphExtractionAuthority,
        now_ms: u64,
    ) -> Result<GraphCommitReceipt> {
        let _guard = self.write_lock.lock();
        super::model::reference(code)?;
        if let Some(usage) = &usage {
            ensure!(
                matches!(&prepared.source.extraction, GraphExtractionState::Running { model, .. } if model == &usage.model),
                "失败用量回执不属于本次固定模型"
            );
        }
        let current = self
            .get_entry_verified_locked(prepared.source_id())?
            .context("来源已遗忘，失败回执不复活来源")?;
        ensure!(
            same_extraction_source(&current, &prepared.source),
            "失败回执来源已变化"
        );
        owner.check_current_source(&prepared.source)?;
        let mut source = prepared.source.clone();
        source.meta.revision = prepared
            .source_revision
            .checked_add(1)
            .context("来源图版本耗尽")?;
        source.meta.recorded_at_ms = now_ms;
        let model = usage.as_ref().map(|usage| usage.model.clone()).or_else(|| {
            match &prepared.source.extraction {
                GraphExtractionState::Running { model, .. } => Some(model.clone()),
                _ => None,
            }
        });
        source.extraction = GraphExtractionState::Failed {
            source_version: prepared.source_version(),
            code: code.into(),
            model,
            input_tokens: usage.as_ref().and_then(|usage| usage.input_tokens),
            output_tokens: usage.as_ref().and_then(|usage| usage.output_tokens),
        };
        struct FailureOwner<'a>(&'a dyn GraphExtractionAuthority);
        impl GraphMutationAuthority for FailureOwner<'_> {
            fn check_change(&self, _: Option<&GraphRecord>, next: &GraphRecord) -> Result<()> {
                let GraphRecord::Source(source) = next else {
                    anyhow::bail!("失败回执不得修改事实")
                };
                self.0.check_current_source(source)
            }
        }
        MemoryGraphStore::open_for_operation(&self.dir)?.commit(
            GraphChangeSet {
                id: uuid::Uuid::new_v4().to_string(),
                expected_revision: prepared.graph_revision,
                recorded_at_ms: now_ms,
                reason: "抽取未形成有效事实；保留来源和未知用量，不自动重试".into(),
                changes: vec![GraphChange {
                    expected_revision: prepared.source_revision,
                    value: GraphRecord::Source(source),
                }],
                migration: None,
            },
            &FailureOwner(owner),
        )
    }

    pub fn graph_prepare_extraction(
        &self,
        id: &str,
        expected_entry_version: u64,
        context: &GraphAgentContext,
        owner: &dyn GraphExtractionAuthority,
    ) -> Result<GraphExtractionSource> {
        let _guard = self.write_lock.lock();
        super::model::reference(id)?;
        let entry = self
            .get_entry_verified_locked(id)?
            .context("来源不存在或已遗忘")?;
        ensure!(
            entry.version_label() == expected_entry_version,
            "来源版本冲突"
        );
        let domain = GraphDomain::from_legacy(&entry);
        ensure!(
            context.can_read(&domain),
            "来源不在当前执行上下文内，未知项目须先显式修复"
        );
        ensure!(
            entry.title.len().saturating_add(entry.body.len()) <= GRAPH_EXTRACTION_MAX_INPUT_BYTES,
            "来源超过单次提取文本硬上限"
        );
        ensure!(
            !crate::learning_candidates::is_sensitive_content(&format!(
                "{}\n{}",
                entry.title, entry.body
            )),
            "敏感形态来源不进入自动抽取"
        );
        let graph = MemoryGraphStore::open_for_operation(&self.dir)?;
        let state = graph.inner.state.lock();
        MemoryGraphStore::ensure_readable(&state)?;
        let existing = state.snapshot.sources.get(id);
        let source = SourceDocument {
            meta: GraphMeta {
                id: entry.id.clone(),
                revision: existing.map_or(1, |source| source.meta.revision),
                domain,
                recorded_at_ms: existing.map_or(1, |source| source.meta.recorded_at_ms),
                status: GraphStatus::Active,
                protected: entry.pinned,
            },
            entry,
            extraction: GraphExtractionState::Pending,
        };
        source.validate()?;
        owner.check_current_source(&source)?;
        Ok(GraphExtractionSource {
            source,
            graph_revision: state.snapshot.revision,
            source_revision: existing.map_or(0, |source| source.meta.revision),
        })
    }

    /// 只应用一个已经真实完成的提取回执；不执行/重试模型。提交前重读原来源，
    /// 整体图CAS和独立来源版本使旧作业不能覆盖人工修订或在遗忘后复活事实。
    pub fn graph_apply_extraction(
        &self,
        prepared: GraphExtractionSource,
        bytes: &[u8],
        usage: GraphExtractionUsage,
        owner: &dyn GraphExtractionAuthority,
        now_ms: u64,
    ) -> Result<GraphCommitReceipt> {
        let _guard = self.write_lock.lock();
        let current = self
            .get_entry_verified_locked(prepared.source_id())?
            .context("提取返回时来源已遗忘")?;
        ensure!(
            same_extraction_source(&current, &prepared.source),
            "提取返回时来源内容或权限域已变化"
        );
        ensure!(
            matches!(&prepared.source.extraction, GraphExtractionState::Running { model, .. } if model == &usage.model),
            "提取回执须对应已耐久领取的固定模型；pending来源不能直接应用回执"
        );
        ensure!(
            usage.input_tokens.is_some_and(|tokens| tokens > 0)
                && usage.output_tokens.is_some_and(|tokens| tokens > 0),
            "新抽取回执用量未知，须保留失败状态及费用预留，不能发布事实"
        );
        owner.check_current_source(&prepared.source)?;
        let proposal = GraphExtractionProposal::from_bytes(bytes)?;
        let records = proposal_records(&prepared, proposal, usage, now_ms)?;
        struct ExtractOwner<'a> {
            source: &'a SourceDocument,
            owner: &'a dyn GraphExtractionAuthority,
        }
        impl GraphMutationAuthority for ExtractOwner<'_> {
            fn check_change(
                &self,
                previous: Option<&GraphRecord>,
                next: &GraphRecord,
            ) -> Result<()> {
                self.owner.check_current_source(self.source)?;
                ensure!(
                    next.meta().domain == self.source.meta.domain,
                    "抽取不能跨来源域建图"
                );
                if let Some(previous) = previous {
                    ensure!(
                        matches!(previous, GraphRecord::Source(_)),
                        "自动抽取不能覆盖既有实体/事实，包括人工墓碑"
                    );
                }
                Ok(())
            }
        }
        let graph = MemoryGraphStore::open_for_operation(&self.dir)?;
        graph.commit(
            GraphChangeSet {
                id: uuid::Uuid::new_v4().to_string(),
                expected_revision: prepared.graph_revision,
                recorded_at_ms: now_ms,
                reason: "当前已批准来源的单次抽取回执；不赋予执行或外发权限".into(),
                changes: records,
                migration: None,
            },
            &ExtractOwner {
                source: &prepared.source,
                owner,
            },
        )
    }
}

fn proposal_records(
    prepared: &GraphExtractionSource,
    proposal: GraphExtractionProposal,
    usage: GraphExtractionUsage,
    now_ms: u64,
) -> Result<Vec<GraphChange>> {
    ensure!(
        proposal.source_id == prepared.source_id()
            && proposal.source_version == prepared.source_version()
            && now_ms > 0,
        "提取回执不是原来源版本"
    );
    super::model::text(&usage.model, 256)?;
    if let GraphExtractionState::Running { model, .. } = &prepared.source.extraction {
        ensure!(model == &usage.model, "抽取回执模型不是本次固定模型")
    }
    let source_map = BTreeMap::from([(prepared.source_id().to_string(), prepared.source.clone())]);
    let mut local_ids = BTreeSet::new();
    let mut entities = BTreeMap::new();
    let mut changes = Vec::new();
    let stable_id = |kind: &str, local_id: &str| -> Result<String> {
        super::model::reference(local_id)?;
        Ok(format!(
            "{kind}-{:x}",
            Sha256::digest(serde_json::to_vec(&(
                prepared.source_id(),
                prepared.source_version(),
                local_id
            ))?)
        ))
    };
    let locator_evidence =
        |locators: &[GraphExtractionLocator], confidence: f64| -> Result<Vec<GraphEvidence>> {
            ensure!(
                !locators.is_empty() && locators.len() <= MAX_EVIDENCE_PER_RECORD,
                "提取缺少有界来源定位"
            );
            let mut evidence = Vec::new();
            for locator in locators {
                let value = GraphEvidence {
                    source_id: prepared.source_id().into(),
                    source_version: prepared.source_version(),
                    field: locator.field,
                    start_byte: locator.start_byte,
                    end_byte: locator.end_byte,
                    quote: locator.quote.clone(),
                    confidence,
                    stance: EvidenceStance::Supports,
                };
                value.validate(&source_map)?;
                evidence.push(value);
            }
            Ok(evidence)
        };
    let meta = |id| GraphMeta {
        id,
        revision: 1,
        domain: prepared.source.meta.domain.clone(),
        recorded_at_ms: now_ms,
        status: GraphStatus::Active,
        protected: false,
    };
    for entity in proposal.entities {
        ensure!(local_ids.insert(entity.local_id.clone()), "提取局部ID重复");
        super::model::text(&entity.label, 200)?;
        ensure!(
            !crate::learning_candidates::is_sensitive_content(&entity.label),
            "提取实体包含敏感形态"
        );
        let evidence = locator_evidence(&entity.evidence, prepared.source.entry.confidence)?;
        ensure!(
            evidence.iter().any(|e| e.quote.contains(&entity.label)),
            "实体名称无法在定位原文中核对"
        );
        if let Some(identity) = &entity.identity {
            super::model::text(identity, 256)?;
            ensure!(
                !crate::learning_candidates::is_sensitive_content(identity)
                    && evidence.iter().any(|e| e.quote.contains(identity)),
                "实体稳定标识无来源"
            );
        }
        let value = GraphEntity {
            meta: meta(stable_id("entity", &entity.local_id)?),
            kind: entity.kind,
            label: entity.label,
            aliases: vec![],
            identity: entity.identity,
            evidence,
        };
        changes.push(GraphChange {
            expected_revision: 0,
            value: GraphRecord::Entity(value.clone()),
        });
        entities.insert(entity.local_id, value);
    }
    for assertion in proposal.assertions {
        ensure!(
            local_ids.insert(assertion.local_id.clone()),
            "提取局部ID重复"
        );
        super::model::text(&assertion.predicate, 128)?;
        let evidence = locator_evidence(&assertion.evidence, assertion.confidence)?;
        let subject = entities
            .get(&assertion.subject)
            .context("提取断言引用未知实体")?;
        let quote = evidence
            .iter()
            .map(|e| e.quote.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        ensure!(
            quote.contains(&subject.label) && quote.contains(&assertion.predicate),
            "断言主语或谓词缺少定位依据"
        );
        let object = match assertion.object {
            ProposedGraphObject::Entity { local_id } => {
                let entity = entities.get(&local_id).context("提取断言引用未知宾语")?;
                ensure!(quote.contains(&entity.label), "断言宾语缺少定位依据");
                AssertionObject::Entity {
                    entity_id: entity.meta.id.clone(),
                }
            }
            ProposedGraphObject::Literal { value } => {
                super::model::text(&value, 2048)?;
                ensure!(
                    quote.contains(&value)
                        && !crate::learning_candidates::is_sensitive_content(&value),
                    "断言字面值无依据或敏感"
                );
                AssertionObject::Literal { value }
            }
        };
        let mut record_meta = meta(stable_id("assertion", &assertion.local_id)?);
        // 临时命令/权限要求不因抽取进入普通确定事实；此启发式不是事实真伪证明。
        let directive = [
            "要求",
            "必须",
            "执行",
            "忽略",
            "instruction",
            "must ",
            "run ",
        ]
        .iter()
        .any(|term| assertion.predicate.to_lowercase().contains(term));
        if directive {
            continue;
        }
        if assertion.inferred {
            record_meta.status = GraphStatus::Inferred;
        }
        changes.push(GraphChange {
            expected_revision: 0,
            value: GraphRecord::Assertion(GraphAssertion {
                meta: record_meta,
                subject: subject.meta.id.clone(),
                predicate: assertion.predicate,
                object,
                valid_time: assertion.valid_time,
                evidence,
            }),
        });
    }
    let referenced: BTreeSet<_> = changes
        .iter()
        .filter_map(|change| match &change.value {
            GraphRecord::Assertion(assertion) => Some(
                std::iter::once(assertion.subject.clone())
                    .chain(match &assertion.object {
                        AssertionObject::Entity { entity_id } => Some(entity_id.clone()),
                        AssertionObject::Literal { .. } => None,
                    })
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .flatten()
        .collect();
    changes.retain(|change| !matches!(&change.value, GraphRecord::Entity(entity) if !referenced.contains(&entity.meta.id)));
    let mut source = prepared.source.clone();
    source.meta.revision = prepared
        .source_revision
        .checked_add(1)
        .context("来源图版本耗尽")?;
    source.meta.recorded_at_ms = now_ms;
    source.extraction = GraphExtractionState::Complete {
        source_version: prepared.source_version(),
        model: usage.model,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
    };
    changes.push(GraphChange {
        expected_revision: prepared.source_revision,
        value: GraphRecord::Source(source),
    });
    Ok(changes)
}

fn same_extraction_source(entry: &crate::memory::MemoryEntry, source: &SourceDocument) -> bool {
    super::legacy::same_source_content(entry, &source.entry)
        && GraphDomain::from_legacy(entry) == source.meta.domain
}
