//! 记忆系统 —— 自我进化内核（docs/08）
//!
//! 存储（纯 Rust 文档存储，零 C 依赖）：
//!   `memory/entries/{id}.json`        记忆条目
//!   `memory/hash_index/{hash}.json`   内容哈希 → 条目 id（去重键）
//!   `memory/terms/bucket-XX.json`     倒排索引分桶：term → [(entry_id, weight)]
//!   `memory/links/{entryId}.jsonl`    旧材料关联（仅读兼容，图记录/墓碑优先；新写统一材料图）
//!   `memory/history/{entryId}.jsonl`  版本历史（capability-parity 6.5）：每行一个版本
//!                                     `{version, title, body, tags, kind, changedAt, change}`；学习条目保留来源
//!   `memory/agent_stats/{agentId}.json` 个体可靠性统计
//!
//! 基础记忆 `memory.md` 由条目渲染（可随时再生成），是 DB 的人读视图。

use crate::fsdb::FsDb;
use crate::types::*;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub(crate) type LearningVisibility<'a> = dyn Fn(&MemoryEntry) -> Result<bool> + 'a;

const ENTRIES: &str = "memory/entries";
const HASH_INDEX: &str = "memory/hash_index";
const TERMS: &str = "memory/terms";
const LINKS: &str = "memory/links";
const HISTORY: &str = "memory/history";
/// 遗忘墓碑：条目被遗忘时保留其归属与统计字段，仅供撤销遗忘（`restore`）使用，
/// 不参与任何读取路径。
const TOMBSTONES: &str = "memory/tombstones";
const STATS: &str = "memory/agent_stats";

// ---------------------------------------------------------------- 类型

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    /// 基础事实（环境、路径、约定）
    Fact,
    /// 决策与取舍
    Decision,
    /// 用户偏好（群体共享：对全体个体生效）
    Preference,
    /// 证据（A/B 级）
    Evidence,
    /// 会话摘要
    Digest,
    /// 教训（失败/受阻原因）
    Lesson,
}

impl MemoryKind {
    pub fn key(self) -> &'static str {
        match self {
            MemoryKind::Fact => "fact",
            MemoryKind::Decision => "decision",
            MemoryKind::Preference => "preference",
            MemoryKind::Evidence => "evidence",
            MemoryKind::Digest => "digest",
            MemoryKind::Lesson => "lesson",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "fact" => MemoryKind::Fact,
            "decision" => MemoryKind::Decision,
            "preference" => MemoryKind::Preference,
            "evidence" => MemoryKind::Evidence,
            "digest" => MemoryKind::Digest,
            "lesson" => MemoryKind::Lesson,
            _ => return None,
        })
    }
    fn boost(self) -> f64 {
        match self {
            MemoryKind::Preference => 0.60,
            MemoryKind::Decision => 0.45,
            MemoryKind::Lesson => 0.35,
            MemoryKind::Fact => 0.30,
            MemoryKind::Evidence => 0.15,
            MemoryKind::Digest => 0.05,
        }
    }
    pub fn all() -> [MemoryKind; 6] {
        [
            MemoryKind::Fact,
            MemoryKind::Decision,
            MemoryKind::Preference,
            MemoryKind::Evidence,
            MemoryKind::Digest,
            MemoryKind::Lesson,
        ]
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryEntry {
    pub id: String,
    pub kind: MemoryKind,
    /// global | project | session
    pub scope: String,
    /// 明确的项目身份；旧 project 记录缺失时不能按当前目录补齐。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// 组归属（docs/09 §6）：None = 全局可见；Some(gid) = 仅该组可见（旧数据视为全局）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub importance: f64,
    pub confidence: f64,
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<String>,
    /// 学习转正保留原来源私域与宿主登记代际；旧学习条目缺失此字段时只供治理。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learning_source_scope: Option<crate::types::LearningSourceScope>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_accessed_at: Option<String>,
    #[serde(default)]
    pub access_count: u32,
    /// 内容版本号（capability-parity 6.5）：新建 = 1，每次内容更新 +1，回滚/撤销遗忘
    /// 也产生新版本（单调递增，不倒退）。`0` 只出现在本字段引入之前写入的旧条目上
    /// （serde default）——对外一律按 v1 陈述。注入与召回结果用它标注「哪一版生效」。
    #[serde(default)]
    pub version: u64,
    /// 语义向量（混合记忆检索；None = 未嵌入，仅参与词项召回）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding: Option<Vec<f32>>,
    /// Model-qualified vectors coexist when agents use different embedding models.
    /// Unqualified legacy vectors remain available only to legacy callers.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub model_embeddings: std::collections::BTreeMap<String, Vec<f32>>,
}

impl MemoryEntry {
    pub(crate) fn is_learning(&self) -> bool {
        self.learning_source_scope.is_some() || is_learning_source_ref(self.source_ref.as_deref())
    }

    /// 对外陈述的版本号：旧条目（字段引入前写入，default 0）视为 v1。
    pub fn version_label(&self) -> u64 {
        self.version.max(1)
    }

    pub(crate) fn validate_history_binding_row(&self, row: &MemoryHistoryRow) -> Result<()> {
        if self.is_learning()
            || row.learning_source_scope.is_some()
            || is_learning_source_ref(row.source_ref.as_deref())
        {
            anyhow::ensure!(
                row.source_ref == self.source_ref
                    && row.learning_source_scope == self.learning_source_scope,
                "记忆历史候选引用或冻结来源与当前条目不一致"
            );
        }
        Ok(())
    }

    pub(crate) fn validate_history_rows(&self, rows: &[MemoryHistoryRow]) -> Result<()> {
        anyhow::ensure!(
            !self.is_learning() || !rows.is_empty(),
            "学习记忆缺少可核验的来源历史"
        );
        let mut previous: Option<u64> = None;
        let mut previous_change = None;
        for (index, row) in rows.iter().enumerate() {
            anyhow::ensure!(
                matches!(
                    row.change.as_str(),
                    "created" | "updated" | "rolled_back" | "forgotten" | "restored"
                ),
                "记忆历史变更类型无效"
            );
            anyhow::ensure!(
                !row.title.trim().is_empty()
                    && row.title.chars().count() <= MemoryStore::TITLE_CAP_CHARS
                    && !row.body.trim().is_empty()
                    && row.body.chars().count() <= MemoryStore::BODY_CAP_CHARS
                    && !row.changed_at.trim().is_empty(),
                "记忆历史内容或时间字段无效"
            );
            if index == 0 && row.version == 1 {
                anyhow::ensure!(row.change == "created", "初始记忆版本必须有 created 记录");
            }
            if previous_change == Some("forgotten") {
                anyhow::ensure!(row.change == "restored", "遗忘终态后只能由撤销遗忘续接");
            }
            if row.change == "restored" {
                anyhow::ensure!(
                    previous_change == Some("forgotten"),
                    "恢复版本缺少前置遗忘终态"
                );
            }
            anyhow::ensure!(
                row.version > 0 && row.version <= self.version_label(),
                "记忆历史引用未来或无效版本"
            );
            if let Some(version) = previous {
                anyhow::ensure!(
                    version.checked_add(1) == Some(row.version),
                    "记忆历史版本链存在缺口或倒序"
                );
            }
            self.validate_history_binding_row(row)?;
            previous = Some(row.version);
            previous_change = Some(row.change.as_str());
        }
        if self.version > 0 || self.is_learning() || !rows.is_empty() {
            let current = rows.last().context("记忆历史缺少当前已提交版本")?;
            anyhow::ensure!(
                current.version == self.version_label()
                    && current.title == self.title
                    && current.body == self.body
                    && current.tags == self.tags
                    && current.kind == self.kind,
                "记忆历史末版与当前条目内容或版本不一致"
            );
        }
        Ok(())
    }

    fn vector_for(&self, model: Option<&str>) -> Option<&[f32]> {
        match model {
            Some(model) => self.model_embeddings.get(model).map(Vec::as_slice),
            None => self.embedding.as_deref(),
        }
    }
}

pub(super) fn is_learning_source_ref(source_ref: Option<&str>) -> bool {
    source_ref.is_some_and(|source| {
        source
            .trim()
            .to_ascii_lowercase()
            .starts_with("learning-candidate:")
    })
}

/// 一条版本历史（`memory/history/{id}.jsonl` 的一行）。`change` 说明这一版是怎么来的：
/// `created`（新建）| `updated`（内容编辑）| `rolled_back`（回滚：以旧版本内容写新版本）|
/// `restored`（撤销遗忘：以被遗忘时的内容重建）| `forgotten`（遗忘——此行是条目的最后状态，
/// 条目本身已移除，历史保留以便撤销与审计）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MemoryHistoryRow {
    pub version: u64,
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub tags: Vec<String>,
    /// 每个内容版本保留候选引用，回滚不能把学习正文与其来源身份拆开。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<String>,
    /// 每个历史版本均携带原学习私域；不以当前会话或侧栏补填旧版范围。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub learning_source_scope: Option<crate::types::LearningSourceScope>,
    pub kind: MemoryKind,
    pub changed_at: String,
    pub change: String,
}

impl MemoryHistoryRow {
    /// 这一行是否对应一个「可被回滚到」的内容版本（遗忘行不是内容版本，是终态标记）。
    pub fn is_content_version(&self) -> bool {
        self.change != "forgotten"
    }
}

/// 同锁读取当前条目、墓碑及完整历史，管理入口不得用多次独立读取拼接版本状态。
pub struct MemoryHistorySnapshot {
    pub versions: Vec<MemoryHistoryRow>,
    pub current: Option<MemoryEntry>,
    pub forgotten: Option<MemoryEntry>,
}

#[derive(Debug, Clone)]
pub struct MemoryDraft {
    pub kind: MemoryKind,
    pub scope: String,
    pub project_id: Option<String>,
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub group_id: Option<String>,
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub importance: f64,
    pub confidence: f64,
    pub source_ref: Option<String>,
    pub learning_source_scope: Option<crate::types::LearningSourceScope>,
}

impl MemoryDraft {
    pub fn new(kind: MemoryKind, title: impl Into<String>, body: impl Into<String>) -> Self {
        MemoryDraft {
            kind,
            scope: "project".into(),
            project_id: None,
            session_id: None,
            agent_id: None,
            group_id: None,
            title: title.into(),
            body: body.into(),
            tags: vec![],
            importance: 0.5,
            confidence: 0.7,
            source_ref: None,
            learning_source_scope: None,
        }
    }
    pub fn importance(mut self, v: f64) -> Self {
        self.importance = v.clamp(0.0, 1.0);
        self
    }
    pub fn tags(mut self, tags: &[&str]) -> Self {
        self.tags = tags.iter().map(|s| s.to_string()).collect();
        self
    }
    pub fn session(mut self, id: &str) -> Self {
        self.session_id = Some(id.to_string());
        self
    }
    pub fn agent(mut self, id: &str) -> Self {
        self.agent_id = Some(id.to_string());
        self
    }
    pub fn group(mut self, gid: &str) -> Self {
        self.group_id = Some(gid.to_string());
        self
    }
    pub fn project(mut self, id: &str) -> Self {
        self.scope = "project".into();
        self.project_id = Some(id.to_string());
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecallHit {
    pub entry: MemoryEntry,
    pub score: f64,
    pub reasons: Vec<String>,
    /// 调试视图（8.4）：本条命中的查询词项明细（词 → 该词权重贡献）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_terms: Option<std::collections::BTreeMap<String, f64>>,
    /// 调试视图（8.4）：语义相似分数值（0~1 余弦，无嵌入/无查询向量时 None）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_score: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentStat {
    pub agent_id: String,
    pub runs: u32,
    pub done: u32,
    pub blocked: u32,
    pub failed: u32,
    pub avg_confidence: f64,
    pub updated_at: String,
}

/// 可插拔嵌入器：默认词法实现；后续接入向量模型时替换即可（打分函数是唯一改动点）
pub trait Embedder: Send + Sync {
    fn embed(&self, text: &str) -> Vec<f32>;
    fn similarity(&self, a: &[f32], b: &[f32]) -> f64;
}

pub struct LexicalEmbedder;

impl Embedder for LexicalEmbedder {
    fn embed(&self, text: &str) -> Vec<f32> {
        let mut v = vec![0.0f32; 64];
        for t in tokens(text) {
            let h = t
                .bytes()
                .fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
            v[(h % 64) as usize] += 1.0;
        }
        v
    }
    fn similarity(&self, a: &[f32], b: &[f32]) -> f64 {
        let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
        let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
        let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
        if na == 0.0 || nb == 0.0 {
            0.0
        } else {
            (dot / (na * nb)) as f64
        }
    }
}

// ---------------------------------------------------------------- 记忆库

pub struct MemoryStore {
    db: FsDb,
    dir: PathBuf,
    /// 写入串行锁：remember 的「查哈希 → 命中提升 / 未命中新建」是跨多文件的读-改-写，
    /// 并发写同内容会双双未命中而各建一条（哈希去重契约被破坏），并发命中提升也会互相覆盖丢增量。
    /// 同规范化目录共用此锁。召回统计也在锁内重读，防止旧副本覆盖更正或复活遗忘；
    /// 图查询/纠错按 memory → graph 顺序锁定，逐次核对当前来源。
    write_lock: std::sync::Arc<parking_lot::Mutex<()>>,
    /// 提交未知保留同根进程内关闩；不因普通句柄释放或重建清除。
    admission_closed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    #[cfg(test)]
    fail_content_at: parking_lot::Mutex<Option<commit::MemoryCommitBarrier>>,
}

type TermBucket = std::collections::HashMap<String, Vec<(String, f64)>>;

/// 记忆分层过滤（docs/08）：个体 = 归属某智能体的私有记忆；群体 = 无归属共享
#[derive(Clone, Copy)]
enum AgentLayer<'a> {
    /// 群体 + 所有个体（管理视角）
    All,
    /// 仅群体（指挥体规划）
    SharedOnly,
    /// 某个体可见范围：其私有 + 群体
    Agent(&'a str),
}

// ---------------------------------------------------------------- 域分文件

mod commit;
mod crud;
pub use commit::MemoryCommitUnconfirmed;
/// 有来源、权限域和版本提交的事实图；不把旧条目 link 当作实体事实。
pub mod graph;
mod recall;
mod render;

use render::*;

#[cfg(test)]
mod commit_tests;
#[cfg(test)]
mod tests;
