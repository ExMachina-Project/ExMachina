//! learning_candidates.rs —— 学习候选与来源证据（capability-parity 6.4，
//! spec: agent-learning-loop「经验候选与来源证据」）。
//!
//! 任务后沉淀的可复用经验先成为**候选**，不直接写长期技能/记忆：
//! - 候选必须绑定真实证据（工具回执 / 测试结果 / 文件路径 / 会话证据账本）；
//!   「模型自述成功」（无证据引用）默认拒绝进入候选；
//! - 敏感信息（密钥/令牌/私钥/密码形态）与私密数据默认拒绝；
//! - 范围（scope）与触发条件显式声明，重复候选（同 scope+触发词高度重合）被合并拒收；
//! - 人工确认后才可转正（promote 面由 6.5 的版本化写入承接，此处只管候选态）。
//!
//! 候选本身是 jsonl 追加账本（learning_candidates 集合）——状态机：
//! pending →（人工）approved / rejected；approved 的落地走 6.5。

use crate::store::Store;
use serde::{Deserialize, Serialize};
use std::path::Path;

pub(crate) const MAX_LEDGER_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
#[error("learning_commit_unconfirmed：{operation}；账本提交待核验，不自动重试")]
pub struct LearningCommitUnconfirmed {
    pub(crate) operation: &'static str,
}

/// 存储裁决已返回，但原通道已不能接收该回执；不等同于载体或账本提交未知。
#[derive(Debug, thiserror::Error)]
#[error("learning_delivery_unconfirmed：原会话回执交付边界已失效；裁决或载体可能已提交，须经原账本分别核验，禁止重复提交")]
pub struct LearningDeliveryUnconfirmed;

/// 同进程不同Store句柄/相对路径也共享裁决CAS；写入未知后不因重新构造book清零。
fn coordination(store: &Store) -> anyhow::Result<std::sync::Arc<parking_lot::Mutex<bool>>> {
    use std::{
        collections::BTreeMap,
        path::PathBuf,
        sync::{Arc, OnceLock},
    };
    static ROOTS: OnceLock<parking_lot::Mutex<BTreeMap<PathBuf, Arc<parking_lot::Mutex<bool>>>>> =
        OnceLock::new();
    let root = std::fs::canonicalize(store.root())?;
    Ok(ROOTS
        .get_or_init(Default::default)
        .lock()
        .entry(root)
        .or_default()
        .clone())
}

/// 原生Store读/校验/追加的内层锁及未知关闩；治理锁→账本锁，原生入口不反向进入治理锁。
pub(crate) fn records_coordination(
    store: &Store,
) -> anyhow::Result<std::sync::Arc<parking_lot::Mutex<bool>>> {
    use std::{
        collections::BTreeMap,
        path::PathBuf,
        sync::{Arc, OnceLock},
    };
    type Locks = BTreeMap<PathBuf, Arc<parking_lot::Mutex<bool>>>;
    static ROOTS: OnceLock<parking_lot::Mutex<Locks>> = OnceLock::new();
    let root = std::fs::canonicalize(store.root())?;
    Ok(ROOTS
        .get_or_init(Default::default)
        .lock()
        .entry(root)
        .or_default()
        .clone())
}

/// 候选证据类型：只有这些是「真实证据」——模型自述不在其列。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateEvidenceKind {
    /// 本会话工具调用回执（reference = 工具调用 callId，记录须 ok=true）
    ToolReceipt,
    /// 本会话测试命令的宿主耐久终态（reference = 原启动callId；不能用后台受理冒充完成）
    TestResult,
    /// 本会话写工具产出的工作区文件（相对路径，不出界，且本会话有成功写调用指向它）
    ArtifactFile,
    /// 会话证据账本条目（EvidenceKind::Test/Command 级别 ≥B）
    SessionEvidence,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LearningCandidate {
    pub id: String,
    /// 目标载体：skill / memory（转正时决定写到哪）
    pub target: String,
    /// 目标载体标识（技能 id；记忆候选为空）
    #[serde(default)]
    pub target_id: String,
    pub title: String,
    /// 经验正文（技能 instructions / 记忆内容）
    pub content: String,
    /// 适用范围：global / group / agent:<id>
    pub scope: String,
    /// 触发条件（触发词列表；命中即候选注入）
    pub triggers: Vec<String>,
    /// 置信度 0-1（来源证据强度，非模型自评）
    pub confidence: f64,
    /// 来源任务（会话 id + 目标摘要）
    pub source_session: String,
    pub source_goal: String,
    /// 提交时冻结；旧候选可治理/拒绝，但缺证据时不得猜测转正落点。
    #[serde(default)]
    pub source_binding: Option<crate::types::LearningSourceScope>,
    /// 绑定证据（kind + 引用 + 校验状态）
    pub evidence: Vec<BoundEvidence>,
    pub status: String,
    pub created_at: String,
    pub decided_at: Option<String>,
    pub decided_by: Option<String>,
    pub reject_reason: Option<String>,
    /// 转正结果（人工批准后才执行；serde default——存量账本无此字段，按「未转正」读）。
    /// 裁决（approved）与转正（写入技能/记忆）是两件事：转正失败不改变用户的裁决，
    /// 但失败必须留痕，不能让「已批准」看起来像「已生效」。
    #[serde(default)]
    pub promotion: Option<Promotion>,
}

/// 转正（把已批准候选写入技能目录 / 记忆存储）的结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Promotion {
    pub ok: bool,
    /// 长期载体可能已有写入，禁止把 ok=false 解释为可安全重试或人工重写。
    #[serde(default)]
    pub commit_unconfirmed: bool,
    /// 写入目标：技能 id 或记忆条目 id
    pub ref_id: String,
    /// 技能：写入后的版本号（撤销时回滚到 version-1）
    pub version: Option<u64>,
    pub at: String,
    /// 失败原因（ok=false 时）
    pub error: Option<String>,
}

impl Promotion {
    /// 新回执使用显式字段；兼容尚未携带字段但已有稳定未知错误码的旧回执，保守停写。
    pub fn is_commit_unconfirmed(&self) -> bool {
        !self.ok
            && (self.commit_unconfirmed
                || self.error.as_deref().is_some_and(|error| {
                    error.starts_with("memory_commit_unconfirmed")
                        || error.starts_with("learning_commit_unconfirmed")
                        || error.starts_with("skill_commit_unconfirmed")
                }))
    }
}

/// 整本顺序核验；不能用同id最后一行悄悄换正文、来源、范围或重开已裁决候选。
pub(crate) fn fold_records(
    records: Vec<LearningCandidate>,
) -> anyhow::Result<Vec<LearningCandidate>> {
    let mut latest = std::collections::BTreeMap::<String, LearningCandidate>::new();
    for next in records {
        anyhow::ensure!(
            !next.id.trim().is_empty()
                && !next.source_session.trim().is_empty()
                && !next.created_at.trim().is_empty()
                && (0.0..=1.0).contains(&next.confidence),
            "候选账本身份或置信度无效"
        );
        anyhow::ensure!(
            !next.title.trim().is_empty()
                && !next.content.trim().is_empty()
                && next.content.chars().count() <= 30_000
                && !next.triggers.is_empty()
                && next
                    .triggers
                    .iter()
                    .all(|trigger| !trigger.trim().is_empty()),
            "候选账本正文或触发条件无效"
        );
        let agent_scope = next.scope.strip_prefix("agent:");
        anyhow::ensure!(
            matches!(next.scope.as_str(), "global" | "group")
                || agent_scope.is_some_and(|id| !id.trim().is_empty()
                    && id == id.trim()
                    && !id.chars().any(char::is_control)),
            "候选账本范围无效"
        );
        anyhow::ensure!(
            match next.target.as_str() {
                "skill" =>
                    !next.target_id.is_empty()
                        && next.target_id.len() <= 64
                        && next
                            .target_id
                            .chars()
                            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_'),
                "memory" => true, // 旧草稿可能带未使用的targetId；记忆落点只取实际转正回执。
                _ => false,
            },
            "候选账本目标身份无效"
        );
        anyhow::ensure!(
            !next.evidence.is_empty()
                && next
                    .evidence
                    .iter()
                    .all(|evidence| !evidence.reference.trim().is_empty()
                        && matches!(evidence.verification.as_str(), "verified" | "unverified"))
                && next
                    .evidence
                    .iter()
                    .any(|evidence| evidence.verification == "verified"),
            "候选账本缺少完整证据绑定"
        );
        if let Some(binding) = &next.source_binding {
            anyhow::ensure!(
                binding.version == 1
                    && binding.source_session == next.source_session
                    && !binding.source_created_at.trim().is_empty()
                    && binding.domain.len() == 64
                    && binding.domain.bytes().all(|byte| byte.is_ascii_hexdigit()),
                "候选账本来源绑定不符"
            );
            if let Some(agent) = &binding.agent {
                anyhow::ensure!(
                    agent.version == 1
                        && next.scope.strip_prefix("agent:") == Some(agent.identifier.as_str())
                        && agent.definition.len() == 64
                        && agent
                            .definition
                            .bytes()
                            .all(|byte| byte.is_ascii_hexdigit())
                        && (agent.registration.is_empty()
                            || uuid::Uuid::parse_str(&agent.registration).is_ok())
                        && agent
                            .group_created_at
                            .as_deref()
                            .is_none_or(|at| !at.trim().is_empty()),
                    "候选账本冻结个体范围不符"
                );
            }
        }
        if let Some(promotion) = &next.promotion {
            anyhow::ensure!(
                next.status == "approved" && !promotion.at.trim().is_empty(),
                "候选账本转正回执缺少批准或时间"
            );
            if promotion.ok {
                anyhow::ensure!(
                    !promotion.commit_unconfirmed
                        && !promotion.ref_id.trim().is_empty()
                        && promotion.error.is_none()
                        && (next.target != "skill" || promotion.ref_id == next.target_id)
                        && (next.source_binding.is_none()
                            || promotion.version.is_some_and(|version| version > 0)),
                    "候选账本成功回执缺少真实目标或版本"
                );
            } else {
                anyhow::ensure!(
                    promotion.ref_id.is_empty()
                        && promotion.version.is_none()
                        && promotion
                            .error
                            .as_deref()
                            .is_some_and(|error| !error.trim().is_empty()),
                    "候选账本失败回执含伪成功或缺少原因"
                );
            }
        }
        match latest.get(&next.id) {
            None => anyhow::ensure!(
                next.status == "pending"
                    && next.decided_at.is_none()
                    && next.decided_by.is_none()
                    && next.reject_reason.is_none()
                    && next.promotion.is_none(),
                "候选账本缺少初始待审记录；不猜测历史"
            ),
            Some(previous) => {
                let signature =
                    |candidate: &LearningCandidate| -> anyhow::Result<serde_json::Value> {
                        let mut value = serde_json::to_value(candidate)?;
                        let fields = value
                            .as_object_mut()
                            .ok_or_else(|| anyhow::anyhow!("候选账本结构无效"))?;
                        for field in [
                            "status",
                            "decidedAt",
                            "decidedBy",
                            "rejectReason",
                            "promotion",
                        ] {
                            fields.remove(field);
                        }
                        Ok(value)
                    };
                anyhow::ensure!(
                    signature(previous)? == signature(&next)?,
                    "候选账本同id内容、范围或来源发生变化；不裁决或转正"
                );
                if previous.status == "pending" {
                    anyhow::ensure!(
                        matches!(next.status.as_str(), "approved" | "rejected")
                            && next.promotion.is_none()
                            && next
                                .decided_at
                                .as_deref()
                                .is_some_and(|at| !at.trim().is_empty())
                            && next
                                .decided_by
                                .as_deref()
                                .is_some_and(|by| !by.trim().is_empty())
                            && (next.status != "approved" || next.reject_reason.is_none()),
                        "候选账本裁决状态转换无效"
                    );
                } else {
                    anyhow::ensure!(
                        previous.status == "approved"
                            && previous.promotion.is_none()
                            && next.status == "approved"
                            && next.promotion.is_some()
                            && next.decided_at == previous.decided_at
                            && next.decided_by == previous.decided_by
                            && next.reject_reason == previous.reject_reason,
                        "候选账本终态回放或转正回执覆盖；不重试"
                    );
                }
            }
        }
        latest.insert(next.id.clone(), next);
    }
    let mut list: Vec<_> = latest.into_values().collect();
    list.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(list)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoundEvidence {
    pub kind: CandidateEvidenceKind,
    /// 引用（工具调用 callId / 工作区相对路径 / 证据条目 id）
    pub reference: String,
    /// 登记时校验结果（"verified" / "unverified"）
    pub verification: String,
}

/// 敏感内容标记（默认拒绝进候选）：常见密钥/令牌形态。
/// 敏感内容判定：按**形态**匹配，不按用词。
///
/// 要挡的是「凭据值」与「个人标识符」被写进长期技能/记忆——而不是「密码」「token」
/// 这些概念本身。一个教模型「不要把密钥写进日志」的安全技能、一篇讲「控制 token
/// 预算」的说明，都是正当内容；按裸词匹配会把它们一律拒掉，且拒绝理由（"敏感信息"）
/// 对用户是误导。所以这里只认结构化的凭据/隐私形态：
///
/// - PEM 私钥块；
/// - 带已知前缀的访问令牌（`sk-…`、`AKIA…`、`ghp_…`、`xox?‑…`、`AIza…`）；
/// - 把值赋给凭据名（`password=hunter2`、`api_key: …`、`SECRET_TOKEN="…"`）——
///   值须是 ≥6 个连续的 ASCII 可见字符（真实凭据几乎都是；中文说明、占位符
///   `<your-token>`、`${ENV}` 之类不算）；
/// - `Authorization: Bearer <值>`、URL 内嵌账号密码；
/// - 个人隐私：邮箱、中国大陆手机号、18 位身份证号、16–19 位连续数字（银行卡形态）。
///
/// 这是启发式，挡不住刻意拆分/编码后的凭据——它是一道默认排除，不是防泄露的边界；
/// 真正的边界仍是人工确认与权限校验。
pub fn is_sensitive_content(text: &str) -> bool {
    // 无需二次判定的形态（Rust regex 不支持环视，数字边界用「非数字或首尾」表达）
    static SHAPES: std::sync::OnceLock<regex::RegexSet> = std::sync::OnceLock::new();
    let shapes = SHAPES.get_or_init(|| {
        regex::RegexSet::new([
            // PEM 私钥块
            r"-----BEGIN [A-Z ]*PRIVATE KEY-----",
            // 已知前缀的访问令牌
            r"\bsk-[A-Za-z0-9_\-]{16,}",
            r"\bAKIA[0-9A-Z]{16}\b",
            r"\bgh[pousr]_[A-Za-z0-9]{20,}",
            r"\bxox[abposr]-[A-Za-z0-9\-]{10,}",
            r"\bAIza[0-9A-Za-z_\-]{30,}",
            // Bearer 头（值须足够长：`Bearer <你的令牌>` 这类占位不算）
            r"(?i)bearer\s+[A-Za-z0-9_\-\.=]{16,}",
            // URL 内嵌账号密码
            r"[a-z][a-z0-9+.\-]*://[^/\s:@]+:[^/\s@]+@",
            // 个人隐私：邮箱 / 中国大陆手机号 / 18 位身份证号 / 16–19 位连续数字（银行卡形态）
            r"[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}",
            r"(^|[^\d])1[3-9]\d{9}([^\d]|$)",
            r"(^|[^\d])\d{17}[\dXx]([^\d]|$)",
            // 16–19 位数字（银行卡形态）：连续书写，或严格按 4 位一组、组间单个空格/短横线
            // （6222 0210 0110 2345 678）。不放宽到任意分组——否则「迭代 1500 2000 2500 3000 次」
            // 这类普通句子会被误拒，而本判定守着所有技能写入。
            r"(^|[^\d])(?:\d{4}[ \-]){3,4}\d{1,3}([^\d]|$)",
            // 连续书写的 16–19 位数字。已知误伤面：雪花 id / 分布式 id 也是 16–19 位，形态上
            // 与卡号无法区分——本判定是「默认排除」而非终审，宁可保守（人工确认可放行）。
            r"(^|[^\d])\d{16,19}([^\d]|$)",
        ])
        .expect("敏感内容正则应可编译")
    });
    if shapes.is_match(text) {
        return true;
    }
    // 赋值形态：凭据名 = 值 / 凭据名: 值。捕获「值」，再排除占位符与变量引用。
    static ASSIGN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let assign = ASSIGN.get_or_init(|| {
        regex::Regex::new(
            r#"(?i)(?:api[_\- ]?key|api[_\- ]?secret|secret|token|passw(?:or)?d|pwd|access[_\- ]?key|secret[_\- ]?key|client[_\- ]?secret|private[_\- ]?key)\s*[:=]\s*["']?([^\s"']{6,})"#,
        )
        .expect("赋值形态正则应可编译")
    });
    assign.captures_iter(text).any(|caps| {
        let value = caps.get(1).map(|m| m.as_str()).unwrap_or_default();
        !is_placeholder_value(value)
    })
}

/// 赋值形态里的「值」是否只是占位符 / 变量引用 / 说明文字——这些不是凭据。
fn is_placeholder_value(value: &str) -> bool {
    let v = value.trim_matches(|c| r#"'"),;."#.contains(c));
    // 变量引用 / 模板：${X}、$X、%X%、{{X}}、<X>
    if v.starts_with("${")
        || v.starts_with('$')
        || v.starts_with('%')
        || v.starts_with("{{")
        || (v.starts_with('<') && v.ends_with('>'))
        || (v.starts_with('[') && v.ends_with(']'))
    {
        return true;
    }
    // 占位词：your-…、xxx…、…、<…>、redacted
    let lower = v.to_lowercase();
    if lower.starts_with("your") || lower.starts_with("xxx") || lower == "..." || lower == "…" {
        return true;
    }
    // 含非 ASCII（中文说明等）：凭据值几乎都是 ASCII，含中文的是说明不是凭据
    !v.is_ascii()
}

impl CandidateEvidenceKind {
    pub fn key(self) -> &'static str {
        match self {
            CandidateEvidenceKind::ToolReceipt => "tool_receipt",
            CandidateEvidenceKind::TestResult => "test_result",
            CandidateEvidenceKind::ArtifactFile => "artifact_file",
            CandidateEvidenceKind::SessionEvidence => "session_evidence",
        }
    }
}

/// 候选草稿（模型/流程提议时的输入）。
pub struct CandidateDraft<'a> {
    /// skill / memory
    pub target: &'a str,
    /// 目标载体上的标识：skill = 技能 id（必填，转正时写到该 id；update 候选据此对应既有技能）；
    /// memory = 留空（转正时由记忆存储分配条目 id）
    pub target_id: Option<&'a str>,
    pub title: &'a str,
    pub content: &'a str,
    pub scope: &'a str,
    pub triggers: &'a [String],
    pub source_session: &'a str,
    pub source_goal: &'a str,
    /// 证据引用（kind + reference 对）
    pub evidence: &'a [(CandidateEvidenceKind, String)],
}

/// 校验结果：拒绝原因（None = 通过）。
pub struct Validation {
    pub ok: bool,
    pub reasons: Vec<String>,
}

/// 本会话的工具回执 = 已落盘消息里的记录 ∪ **本轮内存暂存**里的记录。
///
/// 两者必须合并：`push_tool` 只把回执放进 round_trace 暂存，到轮次收束（消息落盘）
/// 才进 `ChatMessage.tool_calls`；而模型提交候选通常发生在**同一轮内**（刚跑完测试
/// 紧接着沉淀）。只读已落盘消息会让本轮的真实回执全部核验失败——证据门在生产里
/// 形同关闭（单测若只往 store 里直接写消息，发现不了这一点）。
/// 暂存只读快照、不取走，不影响轮次收束。
fn session_tool_receipts(
    store: &Store,
    session_id: &str,
) -> anyhow::Result<Vec<crate::round_trace::ToolCallRecord>> {
    let mut out = Vec::new();
    for msg in store.context_source_messages(session_id)? {
        out.extend(msg.tool_calls);
    }
    // 上限取一个足够覆盖单轮的上界（单轮步数本身有 max_steps 约束，远小于此）
    out.extend(crate::round_trace::snapshot_tool_records_complete_bounded(
        session_id, 10_000,
    )?);
    let mut unique =
        std::collections::BTreeMap::<String, crate::round_trace::ToolCallRecord>::new();
    for receipt in out {
        anyhow::ensure!(
            !receipt.call_id.trim().is_empty(),
            "学习工具来源缺少回执身份"
        );
        if let Some(previous) = unique.get(&receipt.call_id) {
            anyhow::ensure!(
                serde_json::to_value(previous)? == serde_json::to_value(&receipt)?,
                "学习工具来源存在同id冲突回执；不选择局部成功记录"
            );
        } else {
            unique.insert(receipt.call_id.clone(), receipt);
        }
    }
    Ok(unique.into_values().collect())
}

/// 校验完整证据账本的行结构、原会话与唯一id；不能把坏行旁边的A/B级行当作完整来源。
pub(crate) fn validate_evidence_ledger(
    session: &str,
    rows: Vec<serde_json::Value>,
) -> anyhow::Result<Vec<serde_json::Value>> {
    let mut ids = std::collections::BTreeSet::new();
    for row in &rows {
        let id = row
            .get("id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("学习证据缺少身份"))?;
        anyhow::ensure!(
            ids.insert(id)
                && row.get("sessionId").and_then(serde_json::Value::as_str) == Some(session),
            "学习证据归属或唯一性不符"
        );
        let evidence: crate::types::EvidenceItem = serde_json::from_value(row.clone())?;
        anyhow::ensure!(!evidence.reference.trim().is_empty(), "学习证据缺少原引用");
    }
    Ok(rows)
}

/// 只识别固定测试程序/子命令；这只是分类，不是执行完成证明。
fn looks_like_test_command(cmd: &str) -> bool {
    // 不执行shell解析；不支持的包裹器/链式/引用形态保守不认，避免echo、注释、
    // `... || true`或仅构建命令因包含关键词而成为test_result。
    if cmd.chars().any(|ch| {
        matches!(
            ch,
            '\n' | '\r' | ';' | '|' | '&' | '`' | '$' | '#' | '>' | '<' | '\\' | '\'' | '"'
        )
    }) {
        return false;
    }
    let words = cmd.split_whitespace().collect::<Vec<_>>();
    if words.iter().any(|arg| {
        matches!(
            *arg,
            "--no-run"
                | "--list"
                | "--help"
                | "-h"
                | "--version"
                | "-V"
                | "--collect-only"
                | "--listTests"
                | "--dry-run"
                | "--showConfig"
                | "--list-tests"
                | "--list-tests-only"
        )
    }) {
        return false;
    }
    match words.as_slice() {
        ["cargo", "test", rest @ ..] => {
            !rest.iter().any(|arg| matches!(*arg, "--no-run" | "--list"))
        }
        ["cargo", "nextest", "run", ..]
        | ["go", "test", ..]
        | ["dotnet", "test", ..]
        | ["mvn", "test", ..]
        | ["gradle", "test", ..]
        | ["make", "test", ..]
        | ["python" | "python3", "-m", "unittest", ..] => true,
        ["npm" | "pnpm" | "yarn", "test", ..] | ["npm" | "pnpm" | "yarn", "run", "test", ..] => {
            true
        }
        ["pytest" | "py.test" | "vitest" | "jest" | "phpunit" | "rspec", rest @ ..] => {
            !rest.iter().any(|arg| {
                matches!(
                    *arg,
                    "--collect-only" | "--listTests" | "--help" | "--version"
                )
            })
        }
        _ => false,
    }
}

/// 工作区内文件证据归属：只接受相对路径（拒绝绝对路径与 `..`），canonicalize
/// 后必须仍在工作区内且为常规文件。无工作区的会话不接受文件证据（无法判定归属）。
fn artifact_within_workspace(
    workspace: Option<&Path>,
    reference: &str,
) -> Option<std::path::PathBuf> {
    let root = workspace?;
    let rel = Path::new(reference.trim());
    if rel.is_absolute() || reference.trim().is_empty() {
        return None;
    }
    if rel
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    let root = root.canonicalize().ok()?;
    let full = root.join(rel).canonicalize().ok()?;
    if !full.starts_with(&root) || !full.is_file() {
        return None;
    }
    Some(full)
}

/// 本会话「真实产出的文件」：工作区内、常规文件，**且本会话有一条成功的写类工具调用
/// （filesystem / edit / patch）指向它**。
///
/// 文件证据是四类证据里证明力最弱的一类——它只能说明「有东西被写出来了」，说明不了
/// 任务成功。这里额外要求「由本会话的写工具产出」，
/// 是为了挡住最廉价的冒充：拿仓库里早就存在的文件、或没动过任何文件的会话里的旧文件
/// 充当成果。测试完成回执也只证明原命令的宿主终态，不代替用户验收或测试质量判断。
/// 路径按工作区相对坐标比较（写工具收到的 path 即模型给的相对路径；
/// 绝对路径写入会剥掉工作区前缀后再比）。
fn artifact_written_this_session(
    workspace: Option<&Path>,
    full: &Path,
    receipts: &[crate::round_trace::ToolCallRecord],
) -> bool {
    let Some(root) = workspace.and_then(|p| p.canonicalize().ok()) else {
        return false;
    };
    let writes = ["filesystem", "edit", "patch"];
    receipts.iter().any(|r| {
        if !r.ok || !writes.iter().any(|w| r.tool == *w) {
            return false;
        }
        if r.tool == "filesystem" {
            let op = r.args.get("op").and_then(|v| v.as_str()).unwrap_or("write");
            if op != "write" {
                return false;
            }
        }
        let Some(given) = r.args.get("path").and_then(|v| v.as_str()) else {
            return false;
        };
        // 写工具收到的 path 可能是工作区相对路径，也可能是绝对路径：统一解析到同一
        // 坐标系再比（不依赖进程 cwd）。
        let given_path = Path::new(given.trim());
        let resolved = if given_path.is_absolute() {
            given_path.canonicalize().ok()
        } else {
            root.join(given_path).canonicalize().ok()
        };
        resolved.is_some_and(|p| p == full)
    })
}

/// 校验证据引用是否真实（6.4 红线：只有真实文件/测试/回执支持的经验才可进入候选）。
/// 归属是核验的一部分——证据必须属于**本会话**，别的会话的回执/别处的文件不算数：
/// - tool_receipt：本会话消息里存在该 callId 的工具记录且 ok=true；
/// - test_result：确切terminal/run原调用 + 宿主启动绑定 + 原job耐久exit=0完成回执；
///   普通ok、关键词、输出尾部、poll/kill及模型提供的taskId均不是测试完成证明；
/// - artifact_file：会话工作区内的常规文件（相对路径，不出界）；
/// - session_evidence：本会话证据账本存在该条目且级别 ≥B。
pub fn verify_evidence(
    store: &Store,
    session_id: &str,
    workspace: Option<&Path>,
    evidence: &[(CandidateEvidenceKind, String)],
) -> Vec<BoundEvidence> {
    let receipts = session_tool_receipts(store, session_id);
    let session_rows = store.list_evidence_complete(session_id);
    evidence
        .iter()
        .map(|(kind, reference)| {
            let reference = reference.trim();
            // 坏行/截断/重复ID不是空历史，不能再靠局部内存回执把损坏来源变成verified。
            let verified = session_rows.is_ok()
                && receipts.as_ref().is_ok_and(|receipts| match kind {
                    CandidateEvidenceKind::ArtifactFile => {
                        artifact_within_workspace(workspace, reference).is_some_and(|full| {
                            artifact_written_this_session(workspace, &full, receipts)
                        })
                    }
                    CandidateEvidenceKind::ToolReceipt => {
                        receipts.iter().any(|r| r.call_id == reference && r.ok)
                    }
                    CandidateEvidenceKind::TestResult => receipts.iter().any(|r| {
                        r.call_id == reference
                            && r.ok
                            && r.tool == "terminal"
                            && r.args
                                .get("command")
                                .and_then(|v| v.as_str())
                                .map(looks_like_test_command)
                                .unwrap_or(false)
                            && workspace.is_some_and(|workspace| {
                                crate::tools::ToolGateway::confirmed_terminal_test_receipt(
                                    store, session_id, workspace, r,
                                )
                                .unwrap_or(false)
                            })
                    }),
                    CandidateEvidenceKind::SessionEvidence => {
                        session_rows.as_ref().is_ok_and(|rows| {
                            rows.iter().any(|row| {
                                row.get("id").and_then(|v| v.as_str()) == Some(reference)
                                    && matches!(
                                        row.get("level").and_then(|v| v.as_str()),
                                        Some("A") | Some("B")
                                    )
                            })
                        })
                    }
                });
            BoundEvidence {
                kind: *kind,
                reference: reference.to_string(),
                verification: if verified { "verified" } else { "unverified" }.into(),
            }
        })
        .collect()
}

/// 历史候选保留原证据/置信度，但批准及长期载体最终发布前须重新核验原测试终态。
/// 旧verified标签不是证明；缺失/淘汰/坏回执只阻止转正，不重跑测试或删除候选。
pub(crate) fn revalidate_test_evidence(
    store: &Store,
    candidate: &LearningCandidate,
) -> anyhow::Result<()> {
    let tests = candidate
        .evidence
        .iter()
        .filter(|evidence| {
            evidence.kind == CandidateEvidenceKind::TestResult
                && evidence.verification == "verified"
        })
        .map(|evidence| (evidence.kind, evidence.reference.clone()))
        .collect::<Vec<_>>();
    if tests.is_empty() {
        return Ok(());
    }
    let binding = candidate
        .source_binding
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("原测试候选缺少冻结来源，不补签旧证据"))?;
    anyhow::ensure!(
        binding.source_session == candidate.source_session
            && binding
                .source_generation
                .as_deref()
                .is_some_and(crate::round_trace::TerminalExecutionBinding::valid_generation),
        "原测试候选缺少真实来源代际，不补签旧证据"
    );
    let source = crate::skill_selection::check_source(store, binding)?;
    let workspace = source.workspace.as_deref().map(Path::new);
    anyhow::ensure!(
        verify_evidence(store, &candidate.source_session, workspace, &tests)
            .iter()
            .all(|evidence| evidence.verification == "verified"),
        "原测试终态/回执无法重新核验；不转正、不重跑、不覆盖原证据"
    );
    Ok(())
}

/// 候选准入校验（6.4 全部红线）。返回 (校验, 绑定证据)。
pub fn validate_candidate(
    store: &Store,
    workspace: Option<&Path>,
    draft: &CandidateDraft,
) -> (Validation, Vec<BoundEvidence>) {
    let mut reasons = Vec::new();
    if draft.title.trim().is_empty() || draft.content.trim().is_empty() {
        reasons.push("title/content 不能为空".into());
    }
    if draft.content.chars().count() > 30_000 {
        reasons.push("content 超过 30000 字符上限".into());
    }
    // 敏感内容默认拒（凭据值 / 个人标识符形态——按形态判定，不按用词）
    if is_sensitive_content(draft.content) || is_sensitive_content(draft.title) {
        reasons.push("内容含敏感信息形态（凭据值 / 私钥 / 个人隐私标识）——默认拒绝".into());
    }
    // 目标载体：只认 skill / memory（转正时决定写到哪；未知 target 无处可写）
    match draft.target.trim().to_lowercase().as_str() {
        "skill" => {
            // 技能候选必须指明写到哪个 id——否则转正时无从落位，update 候选也无法对应
            let id = draft.target_id.unwrap_or_default().trim();
            if id.is_empty() {
                reasons.push("技能候选缺少 id（target_id）——转正时无从落位".into());
            } else if id.len() > 64
                || !id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                reasons.push("技能 id 非法（仅字母/数字/-/_，≤64）".into());
            }
        }
        "memory" => {}
        other => reasons.push(format!("非法 target：{other}（skill / memory）")),
    }
    // 范围合法性
    let scope = draft.scope.trim();
    if scope.is_empty() {
        reasons.push("scope 不能为空（global / group / agent:<id>）".into());
    } else if scope != "global" && scope != "group" && !scope.starts_with("agent:") {
        reasons.push(format!(
            "非法 scope：{scope}（global / group / agent:<id>）"
        ));
    }
    // 触发词：至少一个非空（无触发条件的经验无法被相关性选择命中）
    if draft.triggers.iter().all(|t| t.trim().is_empty()) {
        reasons.push("至少一个非空触发词（无触发条件无法被相关性选择）".into());
    }
    // 证据：至少一条「真实证据」且经核验为 verified
    let bound = verify_evidence(store, draft.source_session, workspace, draft.evidence);
    if draft.evidence.is_empty() {
        reasons.push(
            "缺少真实证据（模型自述成功不构成证据）——需要工具回执/测试结果/文件产物/证据账目之一"
                .into(),
        );
    } else if bound.iter().all(|e| e.verification != "verified") {
        reasons.push("证据未通过核验（引用不存在或结果非成功）——只有真实文件/测试/回执支持的经验才可进入候选".into());
    }
    (
        Validation {
            ok: reasons.is_empty(),
            reasons,
        },
        bound,
    )
}

/// 重复校验仅限同来源会话、同scope；不能借去重错误探测另一私域的候选标题/id。
pub fn is_duplicate(existing: &[LearningCandidate], draft: &CandidateDraft) -> Option<String> {
    let new_triggers: std::collections::HashSet<String> = draft
        .triggers
        .iter()
        .map(|t| t.trim().to_lowercase())
        .collect();
    for cand in existing {
        if cand.source_session != draft.source_session {
            continue;
        }
        if cand.status == "rejected" {
            continue;
        }
        if cand.scope != draft.scope.trim() {
            continue;
        }
        let old: std::collections::HashSet<String> = cand
            .triggers
            .iter()
            .map(|t| t.trim().to_lowercase())
            .collect();
        if old.is_empty() || new_triggers.is_empty() {
            continue;
        }
        let overlap = old.intersection(&new_triggers).count();
        let ratio = overlap as f64 / old.len().min(new_triggers.len()).max(1) as f64;
        if ratio >= 0.6 {
            return Some(format!(
                "与候选 {}/「{}」触发词重合（{:.0}%）——同域经验应走候选迭代而非重复登记",
                cand.id,
                cand.title,
                ratio * 100.0
            ));
        }
    }
    None
}

/// 候选账本（store 之上的薄封装：追加 + 列出 + 裁决）。
pub struct CandidateBook<'a> {
    pub store: &'a Store,
}

impl<'a> CandidateBook<'a> {
    pub fn new(store: &'a Store) -> Self {
        Self { store }
    }

    /// 列出候选（可按状态过滤）。
    pub fn list(&self, status: Option<&str>) -> Vec<LearningCandidate> {
        self.try_list(status).unwrap_or_default()
    }

    pub fn try_list(&self, status: Option<&str>) -> anyhow::Result<Vec<LearningCandidate>> {
        let coordination = coordination(self.store)?;
        let closed = coordination.lock();
        if *closed {
            return Err(LearningCommitUnconfirmed {
                operation: "候选账本已关闩，不重放裁决或转正",
            }
            .into());
        }
        Ok(self
            .store
            .try_list_learning_candidates()?
            .into_iter()
            .filter(|c| status.map(|s| c.status == s).unwrap_or(true))
            .map(|mut candidate| {
                // 对外清单也保守呈现旧错误码；不重写账本或补发成功回执。
                if let Some(promotion) = &mut candidate.promotion {
                    promotion.commit_unconfirmed = promotion.is_commit_unconfirmed();
                }
                candidate
            })
            .collect())
    }

    /// 登记候选（全红线校验）。返回候选或拒绝原因。
    pub fn submit(
        &self,
        workspace: Option<&Path>,
        draft: &CandidateDraft,
    ) -> Result<LearningCandidate, Vec<String>> {
        self.submit_inner(workspace, draft, None)
    }

    pub(crate) fn submit_with_registry(
        &self,
        workspace: Option<&Path>,
        draft: &CandidateDraft,
        registry: &crate::registry::LocalRegistry,
    ) -> Result<LearningCandidate, Vec<String>> {
        self.submit_inner(workspace, draft, Some(registry))
    }

    fn submit_inner(
        &self,
        workspace: Option<&Path>,
        draft: &CandidateDraft,
        registry: Option<&crate::registry::LocalRegistry>,
    ) -> Result<LearningCandidate, Vec<String>> {
        let original = self
            .store
            .get_session(draft.source_session)
            .map_err(|_| vec!["候选来源会话无法完整读取；未提交".to_string()])?
            .ok_or_else(|| vec!["候选来源会话不存在；未提交".to_string()])?;
        let coordination = coordination(self.store)
            .map_err(|_| vec!["候选账本协调不可用；未提交新候选".to_string()])?;
        let mut closed = coordination.lock();
        if *closed {
            return Err(vec![
                "learning_commit_unconfirmed：候选账本提交待核验；不重放".into(),
            ]);
        }
        self.store
            .check_learning_session(&original)
            .map_err(|_| vec!["候选原会话已归档、退役或私域变化；未提交".to_string()])?;
        let mut binding = crate::skill_selection::freeze_source(self.store, &original)
            .map_err(|_| vec!["候选原来源范围无法冻结；未提交".to_string()])?;
        if let Some(id) = draft.scope.trim().strip_prefix("agent:") {
            let registry = registry
                .ok_or_else(|| vec!["个体候选缺少提交时的宿主登记证明；未提交".to_string()])?;
            binding.agent = Some(
                crate::skill_selection::freeze_agent(registry, &original, id)
                    .map_err(|_| vec!["个体候选的原来源登记无法冻结；未提交".to_string()])?,
            );
        }
        if let Some(workspace) = workspace {
            let matches = original
                .workspace
                .as_deref()
                .and_then(|path| crate::workspace::pinned(path).ok())
                .zip(workspace.canonicalize().ok())
                .is_some_and(|(expected, supplied)| expected == supplied);
            if !matches {
                return Err(vec!["候选文件证据项目不属于原来源会话；未提交".into()]);
            }
        }
        let (validation, bound) = validate_candidate(self.store, workspace, draft);
        let mut reasons = validation.reasons;
        if reasons.is_empty() {
            let existing = self
                .store
                .try_list_learning_candidates()
                .map_err(|_| vec!["候选账本无法完整读取；未提交新候选".to_string()])?
                .into_iter()
                .filter(|candidate| candidate.source_binding.as_ref() == Some(&binding))
                .collect::<Vec<_>>();
            if let Some(dup) = is_duplicate(&existing, draft) {
                reasons.push(dup);
            }
        }
        if !reasons.is_empty() {
            return Err(reasons);
        }
        // 置信度：verified 证据占比（来源证据强度，非模型自评）
        let verified = bound
            .iter()
            .filter(|e| e.verification == "verified")
            .count();
        let confidence = if bound.is_empty() {
            0.0
        } else {
            (verified as f64 / bound.len() as f64).min(1.0)
        };
        if let Some(registry) = registry {
            crate::skill_selection::check_source_in_registry(self.store, registry, &binding)
                .map_err(|_| vec!["候选核验期间原来源或个体登记已变化；未提交".to_string()])?;
        }
        let candidate = LearningCandidate {
            id: crate::types::new_id(),
            target: draft.target.trim().to_lowercase(),
            target_id: draft.target_id.unwrap_or_default().trim().to_string(),
            title: draft.title.trim().to_string(),
            content: draft.content.trim().to_string(),
            scope: draft.scope.trim().to_string(),
            triggers: draft
                .triggers
                .iter()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect(),
            confidence,
            source_session: draft.source_session.to_string(),
            source_goal: draft.source_goal.to_string(),
            source_binding: Some(binding),
            evidence: bound,
            status: "pending".into(),
            created_at: crate::types::now_iso(),
            decided_at: None,
            decided_by: None,
            reject_reason: None,
            promotion: None,
        };
        self.store
            .check_learning_session(&original)
            .map_err(|_| vec!["候选核验期间原会话私域已变化；未提交".to_string()])?;
        if let Some(registry) = registry {
            crate::skill_selection::check_source_in_registry(
                self.store,
                registry,
                candidate.source_binding.as_ref().expect("新候选具有来源"),
            )
            .map_err(|_| vec!["候选提交前原来源或个体登记已变化；未提交".to_string()])?;
        }
        if let Err(error) = self
            .store
            .append_learning_candidate_checked(&candidate, &|| {
                self.store.check_learning_session(&original)?;
                crate::skill_selection::check_source(
                    self.store,
                    candidate.source_binding.as_ref().expect("新候选具有来源"),
                )?;
                revalidate_test_evidence(self.store, &candidate)?;
                if let Some(registry) = registry {
                    crate::skill_selection::check_source_in_registry(
                        self.store,
                        registry,
                        candidate.source_binding.as_ref().expect("新候选具有来源"),
                    )?;
                }
                Ok(())
            })
        {
            if error.downcast_ref::<LearningCommitUnconfirmed>().is_some() {
                *closed = true;
                return Err(vec![
                    "learning_commit_unconfirmed：候选账本写入待核验；不自动重试".into(),
                ]);
            }
            return Err(vec!["候选提交前的来源或账本复核失败；未追加新记录".into()]);
        }
        Ok(candidate)
    }

    /// 人工裁决：approve / reject（带决定者）。已裁决的候选不可重复裁决。
    /// 记录转正结果（追加一行同 id 记录，读时取最新）。
    pub fn record_promotion(&self, id: &str, promotion: Promotion) -> Result<(), String> {
        let coordination =
            coordination(self.store).map_err(|_| "候选账本协调不可用".to_string())?;
        let mut closed = coordination.lock();
        if *closed {
            return Err("learning_commit_unconfirmed：候选账本提交待核验；不重放转正".into());
        }
        let mut all = self
            .store
            .try_list_learning_candidates()
            .map_err(|_| "候选账本无法完整读取；未覆盖转正证据".to_string())?;
        let Some(cand) = all.iter_mut().find(|c| c.id == id) else {
            return Err(format!("候选不存在: {id}"));
        };
        if cand.status != "approved" || cand.promotion.is_some() {
            return Err("候选未批准或已留存转正回执；不覆盖证据或重复转正".into());
        }
        cand.promotion = Some(promotion);
        if self.store.update_learning_candidate(cand).is_err() {
            *closed = true;
            return Err(
                "learning_commit_unconfirmed：转正回执写入待核验；长期载体可能已变化，不重放"
                    .into(),
            );
        }
        Ok(())
    }

    /// 仅供已尝试长期载体转正的协调者调用：回执未能确认时不能重开原生入口补票。
    /// 固定治理锁→原生账本锁；不回滚载体，也不把本进程关闭标志宣称为磁盘事务。
    pub(crate) fn close_after_promotion_receipt_failure(&self) -> anyhow::Result<()> {
        let governance = coordination(self.store)?;
        let records = records_coordination(self.store)?;
        let mut governance_closed = governance.lock();
        let mut records_closed = records.lock();
        *governance_closed = true;
        *records_closed = true;
        Ok(())
    }

    pub fn decide(
        &self,
        id: &str,
        approve: bool,
        decided_by: &str,
        reason: Option<&str>,
    ) -> Result<LearningCandidate, String> {
        self.decide_checked(id, approve, decided_by, reason, &|_| Ok(()))
    }

    pub(crate) fn decide_checked(
        &self,
        id: &str,
        approve: bool,
        decided_by: &str,
        reason: Option<&str>,
        check: &dyn Fn(&LearningCandidate) -> anyhow::Result<()>,
    ) -> Result<LearningCandidate, String> {
        if decided_by.trim().is_empty() {
            return Err("裁决缺少可核验操作者；未写入账本".into());
        }
        let coordination =
            coordination(self.store).map_err(|_| "候选账本协调不可用".to_string())?;
        let mut closed = coordination.lock();
        if *closed {
            return Err("learning_commit_unconfirmed：候选账本提交待核验；不重放裁决".into());
        }
        let mut all = self
            .store
            .try_list_learning_candidates()
            .map_err(|_| "候选账本无法完整读取；未形成裁决".to_string())?;
        let Some(cand) = all.iter_mut().find(|c| c.id == id) else {
            return Err(format!("候选不存在: {id}"));
        };
        check(cand).map_err(|error| error.to_string())?;
        if cand.status != "pending" {
            return Err(format!("候选已裁决（{}）——不可重复裁决", cand.status));
        }
        if approve {
            revalidate_test_evidence(self.store, cand).map_err(|error| error.to_string())?;
        }
        cand.status = if approve {
            "approved".into()
        } else {
            "rejected".into()
        };
        cand.decided_at = Some(crate::types::now_iso());
        cand.decided_by = Some(decided_by.to_string());
        if !approve {
            cand.reject_reason = reason.map(str::to_string);
        }
        // 在任何长期载体副作用之前耐久保存一次决定；批准状态本身不是转正成功。
        check(cand).map_err(|error| error.to_string())?;
        if let Err(error) = self.store.update_learning_candidate_checked(cand, &|| {
            check(cand)?;
            if approve {
                revalidate_test_evidence(self.store, cand)?;
            }
            Ok(())
        }) {
            if error.downcast_ref::<LearningCommitUnconfirmed>().is_some() {
                *closed = true;
                return Err(
                    "learning_commit_unconfirmed：候选裁决提交待核验；未继续转正，不自动重试"
                        .into(),
                );
            }
            return Err("候选裁决前的授权或账本复核失败；未追加决定，也未继续转正".into());
        }
        Ok(cand.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    mod terminal_evidence {
        include!("learning_candidates/terminal_evidence_tests.rs");
    }
    use crate::round_trace::ToolCallRecord;
    use std::path::PathBuf;

    /// 真实夹具：一个带工作区的会话 + 一条落盘了工具回执的消息。
    /// 旧格式回执：`call-ok-test`（只有ok，不证明cargo test完成）、`call-ok-ls`（普通受理）、
    /// `call-fail-test`（cargo test 失败）；工作区里有 `src/lib.rs`。
    struct Fixture {
        _dir: PathBuf,
        store: Store,
        session: String,
        workspace: PathBuf,
    }

    fn receipt(id: &str, tool: &str, command: &str, ok: bool) -> ToolCallRecord {
        ToolCallRecord {
            call_id: id.into(),
            agent_id: "orchestrator".into(),
            tool: tool.into(),
            args: serde_json::json!({ "command": command }),
            ok,
            duration_ms: 5,
            summary: String::new(),
        }
    }

    fn write_receipt(id: &str, path: &str, ok: bool) -> ToolCallRecord {
        ToolCallRecord {
            call_id: id.into(),
            agent_id: "orchestrator".into(),
            tool: "filesystem".into(),
            args: serde_json::json!({ "op": "write", "path": path, "content": "x" }),
            ok,
            duration_ms: 5,
            summary: String::new(),
        }
    }

    fn read_receipt(id: &str, path: &str) -> ToolCallRecord {
        ToolCallRecord {
            call_id: id.into(),
            agent_id: "orchestrator".into(),
            tool: "read".into(),
            args: serde_json::json!({ "path": path }),
            ok: true,
            duration_ms: 5,
            summary: String::new(),
        }
    }

    fn fixture(tag: &str, with_workspace: bool) -> Fixture {
        fixture_with(tag, with_workspace, true)
    }

    fn fixture_with(tag: &str, with_workspace: bool, with_receipts: bool) -> Fixture {
        let dir = std::env::temp_dir().join(format!("exm-lc-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("entities")).unwrap();
        let workspace = dir.join("ws");
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        std::fs::write(workspace.join("src/lib.rs"), "pub fn x() {}\n").unwrap();
        std::fs::create_dir_all(workspace.join("docs")).unwrap();
        std::fs::write(workspace.join("docs/old.md"), "old\n").unwrap();
        let store = Store::open(&dir).unwrap();
        let session = store
            .create_session_in(
                "lc",
                "exmachina",
                with_workspace.then(|| workspace.to_string_lossy().into_owned()),
            )
            .unwrap()
            .id;
        if with_receipts {
            store
                .add_message_full(
                    &session,
                    crate::types::MessageRole::Orchestrator,
                    Some("exmachina"),
                    vec![],
                    None,
                    vec![
                        receipt("call-ok-test", "terminal", "cargo test -p exm-core", true),
                        receipt("call-ok-ls", "terminal", "ls -la", true),
                        receipt("call-fail-test", "terminal", "cargo test", false),
                        write_receipt("call-wrote-lib", "src/lib.rs", true),
                        write_receipt("call-failed-write", "src/other.rs", false),
                        read_receipt("call-read-old", "docs/old.md"),
                    ],
                    vec![],
                )
                .unwrap();
        }
        Fixture {
            _dir: dir,
            store,
            session,
            workspace,
        }
    }

    fn draft<'a>(
        fx: &'a Fixture,
        content: &'a str,
        scope: &'a str,
        triggers: &'a [String],
        evidence: &'a [(CandidateEvidenceKind, String)],
    ) -> CandidateDraft<'a> {
        CandidateDraft {
            target: "skill",
            target_id: Some("release-test"),
            title: "发布前跑全量测试",
            content,
            scope,
            triggers,
            source_session: &fx.session,
            source_goal: "修编译错误",
            evidence,
        }
    }

    fn pending(fx: &Fixture) -> LearningCandidate {
        CandidateBook::new(&fx.store)
            .submit(
                Some(&fx.workspace),
                &draft(
                    fx,
                    "发布前完整检查。",
                    "global",
                    &["发布".into()],
                    &[(CandidateEvidenceKind::ToolReceipt, "call-ok-ls".into())],
                ),
            )
            .unwrap()
    }

    #[test]
    fn 同id不能替换候选私域和内容_完整账本也拒绝终态回放() {
        for change in ["content", "source", "scope", "binding", "replay"] {
            let fx = fixture("immutable-candidate-record", true);
            let original = pending(&fx);
            let mut altered = original.clone();
            match change {
                "content" => altered.content = "another unapproved body".into(),
                "source" => altered.source_session = "another-private-source".into(),
                "scope" => altered.scope = "group".into(),
                "binding" => altered.source_binding.as_mut().unwrap().domain = "b".repeat(64),
                _ => {}
            }
            assert!(
                fx.store.update_learning_candidate(&altered).is_err(),
                "原生写入先拒绝{change}"
            );
            assert_eq!(fx.store.try_list_learning_candidates().unwrap().len(), 1);
            // 仅隔离故障夹具绕过原生写入口，证明重开读取也不会按最后一行覆盖原证据。
            crate::fsdb::FsDb::open(&fx._dir)
                .unwrap()
                .append_line_durable("learning_candidates", "all", &altered)
                .unwrap();
            let reopened = Store::open(&fx._dir).unwrap();
            assert!(
                reopened.try_list_learning_candidates().is_err(),
                "{change}必须使账本关闭准入"
            );
            assert!(CandidateBook::new(&reopened)
                .decide(&original.id, true, "owner", None)
                .is_err());
        }
    }

    #[test]
    fn 学习证据完整读取_坏行半行重复身份跨会话超限均不能由成功工具回执掩盖() {
        use std::io::Write;
        for fault in ["bad-row", "partial", "duplicate", "foreign", "oversized"] {
            let fx = fixture("complete-evidence-ledger", true);
            fx.store
                .add_evidence(
                    &fx.session,
                    &[crate::types::EvidenceItem {
                        level: crate::types::EvidenceLevel::A,
                        kind: crate::types::EvidenceKind::Test,
                        reference: "call-ok-test".into(),
                        note: String::new(),
                    }],
                    None,
                )
                .unwrap();
            let original = fx.store.list_evidence_complete(&fx.session).unwrap();
            let reference = original[0]["id"].as_str().unwrap().to_string();
            let evidence = vec![
                (CandidateEvidenceKind::SessionEvidence, reference),
                (CandidateEvidenceKind::ToolReceipt, "call-ok-test".into()),
            ];
            assert!(
                verify_evidence(&fx.store, &fx.session, Some(&fx.workspace), &evidence)
                    .iter()
                    .all(|row| row.verification == "verified")
            );
            let path = fx
                ._dir
                .join("evidence")
                .join(format!("{}.jsonl", fx.session));
            let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
            match fault {
                "bad-row" => file.write_all(b"not-json\n").unwrap(),
                "partial" => file.write_all(b"{\"id\":").unwrap(),
                "duplicate" => writeln!(file, "{}", original[0]).unwrap(),
                "foreign" => {
                    let mut foreign = original[0].clone();
                    foreign["id"] = serde_json::json!("foreign-evidence");
                    foreign["sessionId"] = serde_json::json!("another-private-session");
                    writeln!(file, "{foreign}").unwrap();
                }
                _ => file.write_all(&vec![b' '; 4 * 1024 * 1024]).unwrap(),
            }
            drop(file);
            assert!(
                fx.store.list_evidence_complete(&fx.session).is_err(),
                "{fault}"
            );
            assert!(
                verify_evidence(&fx.store, &fx.session, Some(&fx.workspace), &evidence)
                    .iter()
                    .all(|row| row.verification == "unverified"),
                "{fault}"
            );
            assert!(
                CandidateBook::new(&fx.store)
                    .submit(
                        Some(&fx.workspace),
                        &draft(
                            &fx,
                            "完整证据才可学习。",
                            "group",
                            &["完整读取".into()],
                            &evidence
                        )
                    )
                    .is_err(),
                "{fault}"
            );
        }
    }

    #[test]
    fn 工具回执合并仅允许完全一致的副本_同id失败与成功冲突不取成功() {
        let fx = fixture("conflicting-tool-receipts", true);
        let evidence = vec![(CandidateEvidenceKind::ToolReceipt, "call-ok-test".into())];
        let original = receipt("call-ok-test", "terminal", "cargo test -p exm-core", true);
        crate::round_trace::begin(&fx.session);
        crate::round_trace::push_tool(&fx.session, original.clone());
        assert_eq!(
            verify_evidence(&fx.store, &fx.session, Some(&fx.workspace), &evidence)[0].verification,
            "verified"
        );
        let mut conflicting = original;
        conflicting.ok = false;
        crate::round_trace::push_tool(&fx.session, conflicting);
        assert_eq!(
            verify_evidence(&fx.store, &fx.session, Some(&fx.workspace), &evidence)[0].verification,
            "unverified"
        );
        crate::round_trace::end(&fx.session);
    }

    #[test]
    fn 同会话id改绑私域后去重不探测旧候选_新候选保留新范围() {
        let fx = fixture("rebound-candidate-dedupe", true);
        let first = pending(&fx);
        fx.store
            .set_session_memory_partition(&fx.session, Some("new-private-partition"))
            .unwrap();
        let second = CandidateBook::new(&fx.store)
            .submit(
                Some(&fx.workspace),
                &draft(
                    &fx,
                    "新私域内的独立经验。",
                    "global",
                    &["发布".into()],
                    &[(CandidateEvidenceKind::ToolReceipt, "call-ok-test".into())],
                ),
            )
            .unwrap();
        assert_ne!(first.id, second.id);
        assert_ne!(first.source_binding, second.source_binding);
        assert!(crate::skill_selection::check_source(
            &fx.store,
            first.source_binding.as_ref().unwrap()
        )
        .is_err());
        assert!(crate::skill_selection::check_source(
            &fx.store,
            second.source_binding.as_ref().unwrap()
        )
        .is_ok());
    }

    #[test]
    fn 同根不同store并发裁决只有一个获准_并发批准拒绝不覆盖() {
        for decisions in [[true, true], [true, false]] {
            let fx = fixture("decision-cas", true);
            let candidate = pending(&fx);
            let other = Store::open(fx._dir.join(".")).unwrap();
            let ready = std::sync::Barrier::new(3);
            let results = std::thread::scope(|scope| {
                let first = scope.spawn(|| {
                    ready.wait();
                    CandidateBook::new(&fx.store).decide(
                        &candidate.id,
                        decisions[0],
                        "first-owner",
                        None,
                    )
                });
                let second = scope.spawn(|| {
                    ready.wait();
                    CandidateBook::new(&other).decide(
                        &candidate.id,
                        decisions[1],
                        "second-owner",
                        None,
                    )
                });
                ready.wait();
                [first.join().unwrap(), second.join().unwrap()]
            });
            assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
            let stored = CandidateBook::new(&other)
                .try_list(None)
                .unwrap()
                .pop()
                .unwrap();
            let winner = results.into_iter().find_map(Result::ok).unwrap();
            assert_eq!(stored.status, winner.status);
            assert_eq!(stored.decided_by, winner.decided_by);
            assert!(CandidateBook::new(&fx.store)
                .decide(&candidate.id, true, "late-owner", None)
                .is_err());
        }
    }

    #[test]
    fn 原生_store并发追加也须在同根锁内校验状态_不写出双裁决() {
        let fx = fixture("native-record-cas", true);
        let original = pending(&fx);
        let other = Store::open(fx._dir.join(".")).unwrap();
        let mut approved = original.clone();
        approved.status = "approved".into();
        approved.decided_at = Some(crate::types::now_iso());
        approved.decided_by = Some("first-owner".into());
        let mut rejected = approved.clone();
        rejected.status = "rejected".into();
        rejected.decided_by = Some("second-owner".into());
        let ready = std::sync::Barrier::new(3);
        let results = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                ready.wait();
                fx.store.update_learning_candidate(&approved)
            });
            let second = scope.spawn(|| {
                ready.wait();
                other.update_learning_candidate(&rejected)
            });
            ready.wait();
            [first.join().unwrap(), second.join().unwrap()]
        });
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        let stored = other.try_list_learning_candidates().unwrap().pop().unwrap();
        assert!(matches!(stored.status.as_str(), "approved" | "rejected"));
        assert!(
            fx.store.update_learning_candidate(&original).is_err(),
            "原生入口不能把终态重新开成pending"
        );
    }

    #[test]
    fn 并发提交同域重复候选在同根锁内再判重() {
        let fx = fixture("submission-cas", true);
        let other = Store::open(&fx._dir).unwrap();
        let ready = std::sync::Barrier::new(3);
        let triggers = ["发布".into()];
        let evidence = [(CandidateEvidenceKind::ToolReceipt, "call-ok-ls".into())];
        let draft = draft(&fx, "发布前完整检查。", "global", &triggers, &evidence);
        let results = std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                ready.wait();
                CandidateBook::new(&fx.store).submit(Some(&fx.workspace), &draft)
            });
            let second = scope.spawn(|| {
                ready.wait();
                CandidateBook::new(&other).submit(Some(&fx.workspace), &draft)
            });
            ready.wait();
            [first.join().unwrap(), second.join().unwrap()]
        });
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            CandidateBook::new(&fx.store).try_list(None).unwrap().len(),
            1
        );
    }

    #[test]
    fn 去重仅核原来源会话_不把其他私域候选标题或id带回提交者() {
        let fx = fixture("duplicate-private-boundary", true);
        let first = pending(&fx);
        let other = fx
            .store
            .create_session_in(
                "other private source",
                "other-group",
                Some(fx.workspace.display().to_string()),
            )
            .unwrap();
        fx.store
            .add_message_full(
                &other.id,
                crate::types::MessageRole::Orchestrator,
                None,
                vec![],
                None,
                vec![receipt("other-receipt", "terminal", "ls", true)],
                vec![],
            )
            .unwrap();
        let triggers = ["发布".into()];
        let evidence = [(CandidateEvidenceKind::ToolReceipt, "other-receipt".into())];
        let other_draft = CandidateDraft {
            source_session: &other.id,
            ..draft(&fx, "另一来源自己的经验。", "global", &triggers, &evidence)
        };
        assert!(is_duplicate(std::slice::from_ref(&first), &other_draft).is_none());
        let submitted = CandidateBook::new(&fx.store)
            .submit(Some(&fx.workspace), &other_draft)
            .unwrap();
        assert_eq!(submitted.source_session, other.id);
        let reason = CandidateBook::new(&fx.store)
            .submit(Some(&fx.workspace), &other_draft)
            .unwrap_err()
            .join("；");
        assert!(reason.contains(&submitted.id));
        assert!(!reason.contains(&first.id));
    }

    #[test]
    fn 候选不从损坏原文或失效来源核发证据_也不接受另一个项目作为文件证据根() {
        for change in ["corrupt", "duplicate", "archive", "retire", "workspace"] {
            let fx = fixture("candidate-source-boundary", true);
            let path = fx
                ._dir
                .join("messages")
                .join(format!("{}.jsonl", fx.session));
            match change {
                "corrupt" => {
                    use std::io::Write;
                    let mut file = std::fs::OpenOptions::new()
                        .append(true)
                        .open(&path)
                        .unwrap();
                    file.write_all(b"not-json\n").unwrap();
                    file.sync_all().unwrap();
                }
                "duplicate" => {
                    let message = fx
                        .store
                        .context_source_messages(&fx.session)
                        .unwrap()
                        .remove(0);
                    crate::fsdb::FsDb::open(&fx._dir)
                        .unwrap()
                        .append_line_durable("messages", &fx.session, &message)
                        .unwrap();
                }
                "archive" => fx.store.set_session_archived(&fx.session, true).unwrap(),
                "retire" => {
                    let db = crate::fsdb::FsDb::open(&fx._dir).unwrap();
                    crate::media_delivery::sources::retire(&db, &fx.session).unwrap();
                }
                _ => {}
            }
            let other_project = fx._dir.join("not-the-frozen-project");
            std::fs::create_dir_all(&other_project).unwrap();
            let workspace = if change == "workspace" {
                other_project.as_path()
            } else {
                fx.workspace.as_path()
            };
            let triggers = ["发布".into()];
            let evidence = [(CandidateEvidenceKind::ToolReceipt, "call-ok-ls".into())];
            let result = CandidateBook::new(&fx.store).submit(
                Some(workspace),
                &draft(
                    &fx,
                    "完整可核验的来源才可沉淀。",
                    "global",
                    &triggers,
                    &evidence,
                ),
            );
            assert!(result.is_err(), "{change}不能被内存回执或另一个根掩盖");
            assert!(CandidateBook::new(&fx.store)
                .try_list(None)
                .unwrap()
                .is_empty());
        }
    }

    #[test]
    fn 转正回执不可覆盖或用于未批准候选_提交未知重开book也不重放() {
        let fx = fixture("promotion-cas", true);
        let candidate = pending(&fx);
        let book = CandidateBook::new(&fx.store);
        let receipt = || Promotion {
            ok: true,
            commit_unconfirmed: false,
            ref_id: "release-test".into(),
            version: Some(1),
            at: crate::types::now_iso(),
            error: None,
        };
        assert!(book.record_promotion(&candidate.id, receipt()).is_err());
        book.decide(&candidate.id, true, "owner", None).unwrap();
        book.record_promotion(&candidate.id, receipt()).unwrap();
        let mut replacement = receipt();
        replacement.version = Some(2);
        assert!(book.record_promotion(&candidate.id, replacement).is_err());
        assert_eq!(
            book.try_list(None).unwrap()[0]
                .promotion
                .as_ref()
                .unwrap()
                .version,
            Some(1)
        );

        let fx = fixture("unconfirmed-decision", true);
        let candidate = pending(&fx);
        let path = fx._dir.join("learning_candidates/all.jsonl");
        let original = path.with_extension("confirmed");
        let calls = std::cell::Cell::new(0);
        let result = CandidateBook::new(&fx.store).decide_checked(
            &candidate.id,
            true,
            "owner",
            None,
            &|_| {
                let call = calls.get();
                calls.set(call + 1);
                // 必须命中原生完整读取/状态核验之后、实际耐久追加之前，不把读取失败当作写入未知。
                if call == 2 {
                    std::fs::rename(&path, &original)?;
                    std::fs::create_dir(&path)?;
                }
                Ok(())
            },
        );
        assert_eq!(calls.get(), 3);
        assert!(result.unwrap_err().contains("learning_commit_unconfirmed"));
        // 仅隔离夹具恢复原文件以证明内存关闩不会因磁盘重新可读或换Store消失。
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&original, &path).unwrap();
        let reopened = Store::open(&fx._dir).unwrap();
        assert!(CandidateBook::new(&reopened).try_list(None).is_err());
        assert!(CandidateBook::new(&reopened)
            .decide(&candidate.id, true, "owner", None)
            .is_err());
        assert!(
            reopened.try_list_learning_candidates().is_err(),
            "原生读面也不能绕开未知关闩"
        );
        let raw = std::fs::read_to_string(path).unwrap();
        assert_eq!(raw.lines().count(), 1);
        assert_eq!(
            serde_json::from_str::<LearningCandidate>(raw.trim())
                .unwrap()
                .status,
            "pending"
        );
    }

    #[test]
    fn 原生锁内最终撤权属于未写入_不伪造未知或污染其他裁决() {
        let fx = fixture("native-final-authority", true);
        let candidate = pending(&fx);
        let book = CandidateBook::new(&fx.store);
        let calls = std::cell::Cell::new(0);
        let error = book
            .decide_checked(&candidate.id, true, "owner", None, &|_| {
                let call = calls.get();
                calls.set(call + 1);
                anyhow::ensure!(call < 2, "原生锁等待后授权已撤回");
                Ok(())
            })
            .unwrap_err();
        assert_eq!(calls.get(), 3);
        assert!(!error.contains("learning_commit_unconfirmed"));
        assert_eq!(book.try_list(None).unwrap()[0].status, "pending");
        assert_eq!(
            book.decide(&candidate.id, false, "owner", Some("用户拒绝"))
                .unwrap()
                .status,
            "rejected"
        );
    }

    #[test]
    fn 原生候选账本最终检查后偏移变化不追加_关闭准入且不截断外部证据() {
        let fx = fixture("native-candidate-offset", true);
        let candidate = pending(&fx);
        let mut approved = candidate.clone();
        approved.status = "approved".into();
        approved.decided_at = Some(crate::types::now_iso());
        approved.decided_by = Some("owner".into());
        let path = fx._dir.join("learning_candidates/all.jsonl");
        let before = std::fs::read(&path).unwrap();
        let raw = crate::fsdb::FsDb::open(&fx._dir).unwrap();
        let error = fx
            .store
            .update_learning_candidate_checked(&approved, &|| {
                // 仅隔离故障夹具在原生写入锁内改变底层字节；普通入口不能绕开协调锁。
                raw.append_line_durable(
                    "learning_candidates",
                    "all",
                    &serde_json::json!({"external":"unexpected-offset"}),
                )?;
                Ok(())
            })
            .unwrap_err();
        assert!(error.downcast_ref::<LearningCommitUnconfirmed>().is_some());
        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.starts_with(&before));
        assert_eq!(
            std::str::from_utf8(&bytes).unwrap().lines().count(),
            2,
            "拒绝偏移变化后追加第三行，不截断或覆盖夹具外部证据"
        );
        // 恢复隔离夹具的合法原文也不能清除未知关闩。
        std::fs::write(&path, before).unwrap();
        let reopened = Store::open(fx._dir.join(".")).unwrap();
        assert!(reopened.try_list_learning_candidates().is_err());
        assert!(reopened.update_learning_candidate(&approved).is_err());
    }

    #[test]
    fn 原生账本不接受空成功目标缺版本或混合失败回执_合法回执仍只能追加一次() {
        let fx = fixture("promotion-shape", true);
        let candidate = pending(&fx);
        let book = CandidateBook::new(&fx.store);
        let decided = book.decide(&candidate.id, true, "owner", None).unwrap();
        let complete = Promotion {
            ok: true,
            commit_unconfirmed: false,
            ref_id: candidate.target_id.clone(),
            version: Some(1),
            at: crate::types::now_iso(),
            error: None,
        };
        for fault in [
            "empty-target",
            "wrong-target",
            "no-version",
            "no-time",
            "success-error",
            "success-unconfirmed",
            "failure-success",
        ] {
            let mut receipt = complete.clone();
            match fault {
                "empty-target" => receipt.ref_id.clear(),
                "wrong-target" => receipt.ref_id = "another-skill".into(),
                "no-version" => receipt.version = None,
                "no-time" => receipt.at.clear(),
                "success-error" => receipt.error = Some("unconfirmed".into()),
                "success-unconfirmed" => receipt.commit_unconfirmed = true,
                _ => {
                    receipt.ok = false;
                    receipt.error = Some("unconfirmed".into());
                }
            }
            let mut invalid = decided.clone();
            invalid.promotion = Some(receipt);
            assert!(
                fx.store.update_learning_candidate(&invalid).is_err(),
                "{fault}"
            );
            assert!(fx.store.try_list_learning_candidates().unwrap()[0]
                .promotion
                .is_none());
        }
        book.record_promotion(&candidate.id, complete.clone())
            .unwrap();
        assert!(book.record_promotion(&candidate.id, complete).is_err());
    }

    #[test]
    fn 未知提交回执字段往返且兼容旧错误码_清单不将未知呈现为可安全重试() {
        for code in [
            "memory_commit_unconfirmed",
            "skill_commit_unconfirmed",
            "learning_commit_unconfirmed",
        ] {
            let fx = fixture("promotion-unconfirmed-field", true);
            let candidate = pending(&fx);
            let book = CandidateBook::new(&fx.store);
            book.decide(&candidate.id, true, "owner", None).unwrap();
            let old_json = serde_json::json!({"ok":false,"refId":"","version":null,"at":"fixture-time",
                "error":format!("{code}：需要核验，不重放")});
            let receipt: Promotion = serde_json::from_value(old_json).unwrap();
            assert!(
                !receipt.commit_unconfirmed && receipt.is_commit_unconfirmed(),
                "旧字段缺席保持解码兼容，但不能解释为确定失败"
            );
            book.record_promotion(&candidate.id, receipt).unwrap();
            let listed = book
                .try_list(Some("approved"))
                .unwrap()
                .pop()
                .unwrap()
                .promotion
                .unwrap();
            assert!(listed.commit_unconfirmed);
            let json = serde_json::to_value(&listed).unwrap();
            assert_eq!(json["commitUnconfirmed"], true);
            assert!(serde_json::from_value::<Promotion>(json)
                .unwrap()
                .is_commit_unconfirmed());
            assert!(
                book.record_promotion(&candidate.id, listed).is_err(),
                "字段兼容不开放补票或重放"
            );
        }
    }

    #[test]
    fn 模型自述无证据_默认拒() {
        let fx = fixture("no-ev", true);
        let triggers = vec!["发布".to_string()];
        let d = draft(&fx, "发布前跑 cargo test", "global", &triggers, &[]);
        let book = CandidateBook::new(&fx.store);
        let err = book.submit(Some(&fx.workspace), &d).unwrap_err();
        assert!(
            err.iter().any(|r| r.contains("真实证据")),
            "无证据候选被拒：{err:?}"
        );
        assert!(book.list(None).is_empty(), "拒收不落账");
    }

    #[test]
    fn 伪证据引用_核验不过() {
        let fx = fixture("fake-ev", true);
        let triggers = vec!["发布".to_string()];
        // 不存在的 callId
        let ev = vec![(CandidateEvidenceKind::ToolReceipt, "call-nope".into())];
        let d = draft(&fx, "发布前跑 cargo test", "global", &triggers, &ev);
        let book = CandidateBook::new(&fx.store);
        let err = book.submit(Some(&fx.workspace), &d).unwrap_err();
        assert!(
            err.iter().any(|r| r.contains("核验")),
            "伪证据被拒：{err:?}"
        );
        // 失败的测试回执不算测试证据
        let ev = vec![(CandidateEvidenceKind::TestResult, "call-fail-test".into())];
        let d = draft(&fx, "发布前跑 cargo test", "global", &triggers, &ev);
        let err = book.submit(Some(&fx.workspace), &d).unwrap_err();
        assert!(
            err.iter().any(|r| r.contains("核验")),
            "失败回执被拒：{err:?}"
        );
    }

    #[test]
    fn 非测试命令不能冒充测试回执() {
        let fx = fixture("not-test", true);
        let triggers = vec!["发布".to_string()];
        // `ls -la` 成功，但它不是测试——不能作为 test_result 证据
        let ev = vec![(CandidateEvidenceKind::TestResult, "call-ok-ls".into())];
        let d = draft(&fx, "发布前跑 cargo test", "global", &triggers, &ev);
        let book = CandidateBook::new(&fx.store);
        let err = book.submit(Some(&fx.workspace), &d).unwrap_err();
        assert!(err.iter().any(|r| r.contains("核验")), "{err:?}");
        // 但它是真实的工具回执：作为 tool_receipt 可过
        let ev = vec![(CandidateEvidenceKind::ToolReceipt, "call-ok-ls".into())];
        let d = draft(&fx, "发布前跑 cargo test", "global", &triggers, &ev);
        let cand = book.submit(Some(&fx.workspace), &d).unwrap();
        assert_eq!(cand.evidence[0].verification, "verified");
    }

    #[test]
    fn 文件证据_必须在工作区内且不出界() {
        let fx = fixture("artifact", true);
        let triggers = vec!["发布".to_string()];
        let book = CandidateBook::new(&fx.store);
        // 工作区内相对路径：过
        let ev = vec![(CandidateEvidenceKind::ArtifactFile, "src/lib.rs".into())];
        let d = draft(&fx, "发布前跑 cargo test", "global", &triggers, &ev);
        assert!(book.submit(Some(&fx.workspace), &d).is_ok());
        // 绝对路径（即便是工作区内的绝对路径）：拒——证据按工作区相对坐标引用
        let ev = vec![(
            CandidateEvidenceKind::ArtifactFile,
            fx.workspace
                .join("src/lib.rs")
                .to_string_lossy()
                .into_owned(),
        )];
        let d2 = CandidateDraft {
            triggers: &triggers,
            evidence: &ev,
            ..draft(&fx, "发布前跑 cargo test", "group", &triggers, &[])
        };
        let err = book.submit(Some(&fx.workspace), &d2).unwrap_err();
        assert!(
            err.iter().any(|r| r.contains("核验")),
            "绝对路径被拒：{err:?}"
        );
        // `..` 穿越：拒
        let ev = vec![(CandidateEvidenceKind::ArtifactFile, "../entities/x".into())];
        let d3 = CandidateDraft {
            triggers: &triggers,
            evidence: &ev,
            ..draft(&fx, "发布前跑 cargo test", "agent:a", &triggers, &[])
        };
        let err = book.submit(Some(&fx.workspace), &d3).unwrap_err();
        assert!(
            err.iter().any(|r| r.contains("核验")),
            "穿越路径被拒：{err:?}"
        );
    }

    /// 文件证据必须是**本会话写工具产出**的：仓库里早就存在、本会话只读过的文件不算成果。
    #[test]
    fn 文件证据_必须由本会话写工具产出() {
        let fx = fixture("artifact-own", true);
        let triggers = vec!["发布".to_string()];
        let book = CandidateBook::new(&fx.store);
        let submit = |reference: &str, scope: &str| {
            let ev = vec![(CandidateEvidenceKind::ArtifactFile, reference.to_string())];
            let d = CandidateDraft {
                content: "发布前跑 cargo test",
                triggers: &triggers,
                evidence: &ev,
                ..draft(&fx, "占位", scope, &triggers, &[])
            };
            book.submit(Some(&fx.workspace), &d)
        };
        // 早就存在、本会话只读过：拒
        let err = submit("docs/old.md", "global").unwrap_err();
        assert!(
            err.iter().any(|r| r.contains("核验")),
            "旧文件被拒：{err:?}"
        );
        // 写调用失败（文件不存在）：拒
        let err = submit("src/other.rs", "group").unwrap_err();
        assert!(
            err.iter().any(|r| r.contains("核验")),
            "失败写的文件被拒：{err:?}"
        );
        // 本会话成功写过：过
        assert!(submit("src/lib.rs", "group").is_ok());
        assert!(
            submit("src/lib.rs", "agent:a").is_err(),
            "原生book没有登记证明，不能冻结个体范围"
        );
    }

    #[test]
    fn 无工作区会话_不接受文件证据() {
        let fx = fixture("no-ws", false);
        let triggers = vec!["发布".to_string()];
        // 工作区目录在磁盘上存在，但会话没有绑定它——归属无法判定，不接受
        let ev = vec![(CandidateEvidenceKind::ArtifactFile, "src/lib.rs".into())];
        let d = draft(&fx, "发布前跑 cargo test", "global", &triggers, &ev);
        let err = CandidateBook::new(&fx.store).submit(None, &d).unwrap_err();
        assert!(err.iter().any(|r| r.contains("核验")), "{err:?}");
    }

    #[test]
    fn 回执证据只认本会话() {
        let fx = fixture("own-a", true);
        // other 会话自己没有产生任何工具回执
        let other = fixture_with("own-b", true, false);
        let triggers = vec!["发布".to_string()];
        // fx 会话的 callId 拿去给 other 会话当证据：拒
        let ev = vec![(CandidateEvidenceKind::ToolReceipt, "call-ok-ls".into())];
        let d = CandidateDraft {
            source_session: &other.session,
            evidence: &ev,
            ..draft(&fx, "发布前跑 cargo test", "global", &triggers, &[])
        };
        let err = CandidateBook::new(&other.store)
            .submit(Some(&other.workspace), &d)
            .unwrap_err();
        assert!(
            err.iter().any(|r| r.contains("核验")),
            "跨会话回执被拒：{err:?}"
        );
    }

    #[test]
    fn 旧ok回执不补造测试完成证明_普通工具回执仍可进候选且重复拒() {
        let fx = fixture("real-ev", true);
        let triggers = vec!["发布".to_string()];
        let ev = vec![(CandidateEvidenceKind::TestResult, "call-ok-test".into())];
        let d = draft(&fx, "发布前跑 cargo test", "global", &triggers, &ev);
        let book = CandidateBook::new(&fx.store);
        assert!(
            book.submit(Some(&fx.workspace), &d).is_err(),
            "旧ok没有真实退出/回执/原job绑定"
        );
        let ev = vec![(CandidateEvidenceKind::ToolReceipt, "call-ok-test".into())];
        let d = draft(&fx, "发布前跑 cargo test", "global", &triggers, &ev);
        let cand = book.submit(Some(&fx.workspace), &d).unwrap();
        assert_eq!(cand.status, "pending");
        assert_eq!(cand.confidence, 1.0, "全部证据 verified");
        assert_eq!(cand.evidence[0].verification, "verified");
        // 重复登记：同 scope 同触发词 → 拒
        let err = book.submit(Some(&fx.workspace), &d).unwrap_err();
        assert!(
            err.iter().any(|r| r.contains("重合")),
            "重复候选被拒：{err:?}"
        );
    }

    #[test]
    fn 敏感内容_默认拒() {
        let fx = fixture("sens", true);
        let triggers = vec!["部署".to_string()];
        let ev = vec![(CandidateEvidenceKind::ToolReceipt, "call-ok-ls".into())];
        let d = draft(
            &fx,
            "部署时用 API_KEY=sk-1234567890 直连",
            "global",
            &triggers,
            &ev,
        );
        let book = CandidateBook::new(&fx.store);
        let err = book.submit(Some(&fx.workspace), &d).unwrap_err();
        assert!(
            err.iter().any(|r| r.contains("敏感")),
            "敏感内容被拒：{err:?}"
        );
    }

    /// 敏感内容判定表（按形态，不按用词）。每一行都是独立断言，失败时能直接看出
    /// 是哪一类形态判错。
    #[test]
    fn 敏感内容_凭据与隐私形态被拒() {
        let rejected = [
            // 赋值形态（各种分隔与引号）
            ("API_KEY=sk-1234567890", "等号赋值"),
            ("password: hunter2", "冒号赋值"),
            ("export SECRET_TOKEN='abc123def456'", "带引号的赋值"),
            ("db_pwd = p@ssw0rd!", "下划线名 + 空格"),
            ("client-secret: 9f8e7d6c5b4a", "连字符名"),
            // 已知前缀的令牌
            ("key: sk-abcdefghijklmnopqrstuvwxyz", "sk- 前缀"),
            ("AKIAIOSFODNN7EXAMPLE", "AWS access key id"),
            ("ghp_abcdefghijklmnopqrstuvwxyz0123", "GitHub PAT"),
            ("xoxb-123456789012-abcdefghij", "Slack token"),
            // PEM / Bearer / URL 内嵌
            ("-----BEGIN RSA PRIVATE KEY-----\nMIIE", "PEM 私钥块"),
            ("-----BEGIN OPENSSH PRIVATE KEY-----", "OpenSSH 私钥块"),
            (
                "Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6",
                "Bearer 头",
            ),
            (
                "git clone https://alice:S3cretPw@github.com/x/y.git",
                "URL 内嵌密码",
            ),
            // 个人隐私
            ("联系 zhang.san@example.com 确认", "邮箱"),
            ("回电 13812345678 即可", "手机号"),
            ("身份证 110101199003074258", "身份证号"),
            ("卡号 6222 0210 0110 2345 678", "银行卡形态（4 位一组）"),
            ("卡号 6222021001102345", "银行卡形态（连续 16 位）"),
        ];
        for (text, why) in rejected {
            assert!(is_sensitive_content(text), "应判为敏感（{why}）：{text}");
        }
    }

    /// 反向判定表：这些是**正当内容**，不得因出现「token / secret / password」等概念被误拒。
    /// 此前按裸词匹配时，下面每一条都会被拒——而该判定守着所有技能写入。
    #[test]
    fn 敏感内容_正当内容不误拒() {
        let allowed = [
            (
                "控制 token 预算：单次请求不超过 8k，超出先压缩上下文。",
                "谈 token 预算",
            ),
            ("用 tokenizer 分词后再统计。", "tokenizer 子串"),
            ("max_tokens 与 max_completion_tokens 二选一。", "参数名"),
            (
                "不要把 secret 写进日志；密钥只从环境变量读取。",
                "安全规范本身",
            ),
            (
                "密码重置流程：先校验邮箱，再发送一次性链接。",
                "密码重置流程",
            ),
            (
                "password reset: verify email first, then send a one-time link.",
                "英文密码重置流程",
            ),
            (
                "api_key 从 `${OPENAI_API_KEY}` 读取，不要硬编码。",
                "变量引用",
            ),
            (
                "在请求头填 Authorization: Bearer <your-token>。",
                "尖括号占位",
            ),
            ("token = 你的访问令牌", "中文说明作值"),
            ("密码至少 8 位，包含字母和数字。", "口令强度要求"),
            ("版本号 1.21.300，构建于 2026-11-23。", "普通数字"),
            ("任务 #12345678 已完成", "8 位数字（非手机号形态）"),
            ("遇到 401 时刷新令牌后重试。", "HTTP 状态码"),
            ("流程见 https://example.com/docs", "普通 URL"),
            ("联系维护者确认发布窗口。", "无任何敏感形态"),
            // 卡号规则放宽（允许空格/短横线分组）后的误伤面：带空格的数字串必须仍安全
            ("迭代 1500 2000 2500 3000 次", "空格分隔的四个数"),
            (
                "时间戳 1700000000 1700000001 1700000002",
                "空格分隔的时间戳",
            ),
            ("2024-01-15 2024-02-20 2024-03-25", "日期列表"),
            ("坐标 116.397 39.908 121.473 31.230", "坐标"),
            ("端口 8080 8443 9000 9090 3000 5000", "端口清单"),
        ];
        for (text, why) in allowed {
            assert!(!is_sensitive_content(text), "不应判为敏感（{why}）：{text}");
        }
    }

    #[test]
    fn 非法范围与空触发_拒() {
        let fx = fixture("scope", true);
        let ev = vec![(CandidateEvidenceKind::ToolReceipt, "call-ok-ls".into())];
        let empty: Vec<String> = vec![];
        let d = draft(&fx, "内容", "everywhere", &empty, &ev);
        let book = CandidateBook::new(&fx.store);
        let err = book.submit(Some(&fx.workspace), &d).unwrap_err();
        assert!(err.iter().any(|r| r.contains("scope")), "{err:?}");
        assert!(err.iter().any(|r| r.contains("触发词")), "{err:?}");
    }

    #[test]
    fn 人工裁决_一次定局() {
        let fx = fixture("decide", true);
        let triggers = vec!["构建".to_string()];
        let ev = vec![(CandidateEvidenceKind::ToolReceipt, "call-ok-ls".into())];
        let d = draft(&fx, "构建走 release 通道", "group", &triggers, &ev);
        let book = CandidateBook::new(&fx.store);
        let cand = book.submit(Some(&fx.workspace), &d).unwrap();
        let rejected = book
            .decide(&cand.id, false, "user-1", Some("太局部，不值得沉淀"))
            .unwrap();
        assert_eq!(rejected.status, "rejected");
        assert_eq!(
            rejected.reject_reason.as_deref(),
            Some("太局部，不值得沉淀")
        );
        let err = book.decide(&cand.id, true, "user-1", None).unwrap_err();
        assert!(err.contains("不可重复"), "{err}");
        // 被拒候选不参与重复判定：同触发词可重新提交
        let cand2 = book.submit(Some(&fx.workspace), &d).unwrap();
        let approved = book.decide(&cand2.id, true, "user-1", None).unwrap();
        assert_eq!(approved.status, "approved");
        assert_eq!(approved.decided_by.as_deref(), Some("user-1"));
    }
}
