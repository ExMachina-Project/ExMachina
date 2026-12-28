//! 人工图纠错：显式目标/CAS、原范围与来源 owner 校验，多记录原子发布；不改旧来源正文。
use super::*;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GraphRecordTarget {
    pub id: String,
    pub expected_revision: u64,
}

impl MemoryGraphStore {
    /// 不按名称调用；两个明确ID/版本、完整相同权限域和非冲突稳定标识才可合并。
    /// 原实体保留superseded记录，所有入/出断言同一变更集重接，旧历史不删除。
    pub fn merge_entities(
        &self,
        expected_revision: u64,
        from: &GraphRecordTarget,
        into: &GraphRecordTarget,
        owner: &dyn GraphMutationAuthority,
        sources: &dyn GraphSourceAuthority,
        now_ms: u64,
    ) -> Result<GraphCommitReceipt> {
        ensure!(from.id != into.id, "不能合并同一实体");
        let snapshot = self.edit_snapshot(expected_revision)?;
        let victim = snapshot
            .entities
            .get(&from.id)
            .context("合并实体不存在或不可访问")?;
        let survivor = snapshot
            .entities
            .get(&into.id)
            .context("目标实体不存在或不可访问")?;
        if victim.meta.revision != from.expected_revision
            || survivor.meta.revision != into.expected_revision
        {
            return Err(GraphConflict.into());
        }
        ensure!(
            victim.meta.domain == survivor.meta.domain && victim.kind == survivor.kind,
            "不能跨权限域或实体类型合并"
        );
        ensure!(
            victim.meta.status != GraphStatus::Forgotten
                && survivor.meta.status != GraphStatus::Forgotten
                && victim.meta.status != GraphStatus::Superseded
                && survivor.meta.status != GraphStatus::Superseded,
            "实体已遗忘或已合并"
        );
        ensure!(
            victim
                .identity
                .as_ref()
                .zip(survivor.identity.as_ref())
                .is_none_or(|(a, b)| a == b),
            "稳定标识冲突，须先明确纠错，不能按同名合并"
        );
        let mut kept = survivor.clone();
        let mut old = victim.clone();
        kept.identity = kept.identity.or_else(|| victim.identity.clone());
        let mut aliases: BTreeSet<_> = kept
            .aliases
            .iter()
            .cloned()
            .chain(victim.aliases.iter().cloned())
            .collect();
        if victim.label != kept.label {
            aliases.insert(victim.label.clone());
        }
        aliases.remove(&kept.label);
        ensure!(aliases.len() <= 16, "合并后的别名超限，须先显式整理");
        kept.aliases = aliases.into_iter().collect();
        for evidence in &victim.evidence {
            if !kept.evidence.contains(evidence) {
                kept.evidence.push(evidence.clone());
            }
        }
        ensure!(
            kept.evidence.len() <= MAX_EVIDENCE_PER_RECORD,
            "合并证据超限，不能静默丢掉来源"
        );
        old.meta.status = GraphStatus::Superseded;
        let mut values = vec![GraphRecord::Entity(kept), GraphRecord::Entity(old)];
        for assertion in snapshot.assertions.values() {
            let replaces_subject = assertion.subject == from.id;
            let replaces_object = matches!(&assertion.object, AssertionObject::Entity { entity_id } if entity_id == &from.id);
            if !replaces_subject && !replaces_object {
                continue;
            }
            let mut next = assertion.clone();
            if replaces_subject {
                next.subject = into.id.clone();
            }
            if replaces_object {
                next.object = AssertionObject::Entity {
                    entity_id: into.id.clone(),
                };
            }
            values.push(GraphRecord::Assertion(next));
        }
        self.commit_manual_values(
            &snapshot,
            values,
            owner,
            sources,
            "人工合并实体及其全部断言引用",
            now_ms,
        )
    }

    /// 拆分只搬用户明确选中的断言；新实体必须带原文定位，不能按名称全局替换。
    #[allow(
        clippy::too_many_arguments,
        reason = "Public mutation APIs keep revision, payload, independent authorities and time explicit."
    )]
    pub fn split_entity(
        &self,
        expected_revision: u64,
        from: &GraphRecordTarget,
        new_entity: GraphEntity,
        assertions: &[GraphRecordTarget],
        owner: &dyn GraphMutationAuthority,
        sources: &dyn GraphSourceAuthority,
        now_ms: u64,
    ) -> Result<GraphCommitReceipt> {
        ensure!(
            !assertions.is_empty() && assertions.len() <= MAX_CHANGE_RECORDS - 2,
            "拆分断言数量无效"
        );
        let snapshot = self.edit_snapshot(expected_revision)?;
        let original = snapshot
            .entities
            .get(&from.id)
            .context("拆分实体不存在或不可访问")?;
        if original.meta.revision != from.expected_revision {
            return Err(GraphConflict.into());
        }
        ensure!(
            original.meta.status != GraphStatus::Forgotten,
            "拆分原实体已遗忘"
        );
        ensure!(
            snapshot.record(&new_entity.meta.id).is_none()
                && original.meta.domain == new_entity.meta.domain
                && new_entity.meta.status == GraphStatus::Active
                && original.kind == new_entity.kind,
            "新实体身份/作用域/类型无效"
        );
        let mut values = vec![
            GraphRecord::Entity(original.clone()),
            GraphRecord::Entity(new_entity.clone()),
        ];
        let mut selected = BTreeSet::new();
        for target in assertions {
            ensure!(selected.insert(&target.id), "拆分选择重复");
            let assertion = snapshot
                .assertions
                .get(&target.id)
                .context("拆分断言不存在或不可访问")?;
            if assertion.meta.revision != target.expected_revision {
                return Err(GraphConflict.into());
            }
            ensure!(
                assertion.meta.domain == original.meta.domain,
                "拆分断言权限域不符"
            );
            let mut next = assertion.clone();
            let mut changed = false;
            if next.subject == from.id {
                next.subject = new_entity.meta.id.clone();
                changed = true;
            }
            if matches!(&next.object, AssertionObject::Entity { entity_id } if entity_id == &from.id)
            {
                next.object = AssertionObject::Entity {
                    entity_id: new_entity.meta.id.clone(),
                };
                changed = true;
            }
            ensure!(changed, "所选断言不引用原实体");
            values.push(GraphRecord::Assertion(next));
        }
        self.commit_manual_values(
            &snapshot,
            values,
            owner,
            sources,
            "人工拆分实体及明确选择的断言",
            now_ms,
        )
    }

    /// 直接事实/关系遗忘保留墓碑和受保护标记，自动抽取不能覆盖。来源遗忘仍归
    /// MemoryStore原版本服务，本入口绝不维持第二套可独立编辑的来源正文。
    pub fn set_record_status(
        &self,
        expected_revision: u64,
        target: &GraphRecordTarget,
        status: GraphStatus,
        owner: &dyn GraphMutationAuthority,
        sources: &dyn GraphSourceAuthority,
        now_ms: u64,
    ) -> Result<GraphCommitReceipt> {
        ensure!(
            matches!(
                status,
                GraphStatus::Active
                    | GraphStatus::Inferred
                    | GraphStatus::Disputed
                    | GraphStatus::Forgotten
            ),
            "人工状态不支持"
        );
        let snapshot = self.edit_snapshot(expected_revision)?;
        let mut record = snapshot
            .record(&target.id)
            .context("图记录不存在或不可访问")?;
        ensure!(
            !matches!(record, GraphRecord::Source(_)),
            "来源须走原记忆治理"
        );
        if record.meta().revision != target.expected_revision {
            return Err(GraphConflict.into());
        }
        if status == GraphStatus::Active {
            if let GraphRecord::Relation(relation) = &record {
                if relation.kind == GraphRelationKind::Supersedes {
                    ensure!(self.can_activate_supersedes(&snapshot, relation, sources, now_ms)?,
                        "缺少当前有效的明确替代及适用时间依据，须保留待处理或冲突，不能恢复为active");
                }
            }
        }
        record.meta_mut().status = status;
        self.commit_manual_values(
            &snapshot,
            vec![record],
            owner,
            sources,
            "人工修订事实/实体/关系状态",
            now_ms,
        )
    }

    pub(super) fn edit_snapshot(&self, expected_revision: u64) -> Result<GraphSnapshot> {
        let state = self.inner.state.lock();
        Self::ensure_readable(&state)?;
        if state.snapshot.revision != expected_revision {
            return Err(GraphConflict.into());
        }
        Ok(state.snapshot.clone())
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "Public mutation APIs keep revision, payload, independent authorities and time explicit."
    )]
    pub fn revise_entity(
        &self,
        expected_revision: u64,
        target: &GraphRecordTarget,
        label: &str,
        aliases: &[String],
        owner: &dyn GraphMutationAuthority,
        sources: &dyn GraphSourceAuthority,
        now_ms: u64,
    ) -> Result<GraphCommitReceipt> {
        let snapshot = self.edit_snapshot(expected_revision)?;
        let mut entity = snapshot
            .entities
            .get(&target.id)
            .context("实体不存在或不可访问")?
            .clone();
        if entity.meta.revision != target.expected_revision {
            return Err(GraphConflict.into());
        }
        super::model::text(label, 200)?;
        ensure!(aliases.len() <= 16, "别名过多");
        for alias in aliases {
            super::model::text(alias, 200)?;
        }
        entity.label = label.into();
        entity.aliases = aliases.to_vec();
        self.commit_manual_values(
            &snapshot,
            vec![GraphRecord::Entity(entity)],
            owner,
            sources,
            "人工修订实体显示信息",
            now_ms,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "Public mutation APIs keep revision, payload, independent authorities and time explicit."
    )]
    pub fn revise_assertion(
        &self,
        expected_revision: u64,
        target: &GraphRecordTarget,
        predicate: &str,
        object: AssertionObject,
        valid_time: Option<GraphValidTime>,
        evidence: Vec<GraphEvidence>,
        owner: &dyn GraphMutationAuthority,
        sources: &dyn GraphSourceAuthority,
        now_ms: u64,
    ) -> Result<GraphCommitReceipt> {
        let snapshot = self.edit_snapshot(expected_revision)?;
        let mut assertion = snapshot
            .assertions
            .get(&target.id)
            .context("断言不存在或不可访问")?
            .clone();
        if assertion.meta.revision != target.expected_revision {
            return Err(GraphConflict.into());
        }
        assertion.predicate = predicate.into();
        assertion.object = object;
        assertion.valid_time = valid_time;
        assertion.evidence = evidence;
        let mut values = Vec::new();
        let mut endpoints = BTreeSet::from([assertion.subject.clone()]);
        if let AssertionObject::Entity { entity_id } = &assertion.object {
            endpoints.insert(entity_id.clone());
        }
        for id in endpoints {
            let mut entity = snapshot
                .entities
                .get(&id)
                .context("断言实体不存在或不可访问")?
                .clone();
            if matches!(
                entity.meta.status,
                GraphStatus::Forgotten | GraphStatus::Superseded
            ) {
                continue;
            }
            let mut additions = Vec::new();
            for evidence in &assertion.evidence {
                if !entity.is_located_by(evidence) || entity.evidence.contains(evidence) {
                    continue;
                }
                let source = snapshot
                    .sources
                    .get(&evidence.source_id)
                    .context("端点支持来源不存在")?;
                if source.meta.status != GraphStatus::Active
                    || evidence.source_version != source.entry_version()
                    || !sources.is_current(source)?
                {
                    continue;
                }
                evidence.validate(&snapshot.sources)?;
                additions.push(evidence.clone());
            }
            if additions.is_empty() {
                continue;
            }
            ensure!(
                entity.evidence.len() + additions.len() <= MAX_EVIDENCE_PER_RECORD,
                "端点支持超限，不能静默丢弃来源"
            );
            entity.evidence.extend(additions);
            values.push(GraphRecord::Entity(entity));
        }
        values.push(GraphRecord::Assertion(assertion));
        self.commit_manual_values(
            &snapshot,
            values,
            owner,
            sources,
            "人工修订断言及有原文依据的端点支持闭包",
            now_ms,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "Public mutation APIs keep revision, payload, independent authorities and time explicit."
    )]
    pub fn add_typed_relation(
        &self,
        expected_revision: u64,
        kind: GraphRelationKind,
        from: &GraphNodeRef,
        to: &GraphNodeRef,
        evidence: Vec<GraphEvidence>,
        owner: &dyn GraphMutationAuthority,
        sources: &dyn GraphSourceAuthority,
        now_ms: u64,
    ) -> Result<GraphCommitReceipt> {
        let snapshot = self.edit_snapshot(expected_revision)?;
        let endpoint_domain = |reference: &GraphNodeRef| -> Result<GraphDomain> {
            Ok(match reference {
                GraphNodeRef::Source(id) => snapshot.sources.get(id).map(|v| &v.meta),
                GraphNodeRef::Entity(id) => snapshot.entities.get(id).map(|v| &v.meta),
                GraphNodeRef::Assertion(id) => snapshot.assertions.get(id).map(|v| &v.meta),
            }
            .context("关系端点不存在或不可访问")?
            .domain
            .clone())
        };
        let from_domain = endpoint_domain(from)?;
        let to_domain = endpoint_domain(to)?;
        let domain = if from_domain.can_reference(&to_domain) {
            from_domain
        } else if to_domain.can_reference(&from_domain) {
            to_domain
        } else {
            anyhow::bail!("关系端点权限域不兼容")
        };
        let mut relation = GraphRelation {
            meta: GraphMeta {
                id: uuid::Uuid::new_v4().to_string(),
                revision: 1,
                domain,
                recorded_at_ms: now_ms,
                status: GraphStatus::Active,
                protected: true,
            },
            kind,
            from: from.clone(),
            to: to.clone(),
            evidence,
        };
        if kind == GraphRelationKind::Supersedes
            && !self.can_activate_supersedes(&snapshot, &relation, sources, now_ms)?
        {
            relation.meta.status = GraphStatus::Pending;
        }
        self.commit_manual_values(
            &snapshot,
            vec![GraphRecord::Relation(relation)],
            owner,
            sources,
            "人工建立有证据的类型关系",
            now_ms,
        )
    }

    fn can_activate_supersedes(
        &self,
        snapshot: &GraphSnapshot,
        relation: &GraphRelation,
        sources: &dyn GraphSourceAuthority,
        now_ms: u64,
    ) -> Result<bool> {
        if !snapshot.has_supersedes_basis(&relation.from, &relation.to, &relation.evidence)
            || relation
                .evidence
                .iter()
                .any(|e| e.stance == EvidenceStance::Refutes)
        {
            return Ok(false);
        }
        for endpoint in [&relation.from, &relation.to] {
            match endpoint {
                GraphNodeRef::Assertion(id) => {
                    let assertion = &snapshot.assertions[id];
                    if assertion.meta.status != GraphStatus::Active {
                        return Ok(false);
                    }
                    if endpoint == &relation.from
                        && assertion
                            .valid_time
                            .as_ref()
                            .is_none_or(|time| !time.contains(now_ms))
                    {
                        return Ok(false);
                    }
                    for entity_id in
                        std::iter::once(&assertion.subject).chain(match &assertion.object {
                            AssertionObject::Entity { entity_id } => Some(entity_id),
                            AssertionObject::Literal { .. } => None,
                        })
                    {
                        let entity = &snapshot.entities[entity_id];
                        if entity.meta.status != GraphStatus::Active {
                            return Ok(false);
                        }
                        let mut supported = false;
                        for evidence in entity
                            .evidence
                            .iter()
                            .chain(assertion.evidence.iter())
                            .filter(|e| entity.is_located_by(e))
                        {
                            let source = snapshot
                                .sources
                                .get(&evidence.source_id)
                                .context("替代端点来源不存在")?;
                            if source.meta.status == GraphStatus::Active
                                && evidence.source_version == source.entry_version()
                                && sources.is_current(source)?
                            {
                                evidence.validate(&snapshot.sources)?;
                                supported = true;
                                break;
                            }
                        }
                        if !supported {
                            return Ok(false);
                        }
                    }
                    let mut supported = false;
                    for evidence in &assertion.evidence {
                        let source = snapshot
                            .sources
                            .get(&evidence.source_id)
                            .context("替代断言来源不存在")?;
                        if source.meta.status != GraphStatus::Active
                            || evidence.source_version != source.entry_version()
                            || !sources.is_current(source)?
                        {
                            continue;
                        }
                        evidence.validate(&snapshot.sources)?;
                        if evidence.stance == EvidenceStance::Refutes {
                            return Ok(false);
                        }
                        supported = true;
                    }
                    if !supported {
                        return Ok(false);
                    }
                }
                GraphNodeRef::Source(id) => {
                    let source = &snapshot.sources[id];
                    if source.meta.status != GraphStatus::Active || !sources.is_current(source)? {
                        return Ok(false);
                    }
                }
                GraphNodeRef::Entity(_) => return Ok(false),
            }
        }
        for evidence in &relation.evidence {
            let source = snapshot
                .sources
                .get(&evidence.source_id)
                .context("替代关系来源不存在")?;
            if source.meta.status != GraphStatus::Active
                || evidence.source_version != source.entry_version()
                || !sources.is_current(source)?
            {
                return Ok(false);
            }
            evidence.validate(&snapshot.sources)?;
        }
        Ok(true)
    }

    pub(super) fn commit_manual_values(
        &self,
        snapshot: &GraphSnapshot,
        mut values: Vec<GraphRecord>,
        owner: &dyn GraphMutationAuthority,
        sources: &dyn GraphSourceAuthority,
        reason: &str,
        now_ms: u64,
    ) -> Result<GraphCommitReceipt> {
        ensure!(
            now_ms > 0 && values.len() <= MAX_CHANGE_RECORDS,
            "人工变更超过原子批次上限"
        );
        // undo也是恢复入口，不能凭历史active状态绕过新建/状态恢复的替代门禁。
        let mut candidate = snapshot.clone();
        for value in &values {
            match value {
                GraphRecord::Entity(entity) => {
                    candidate
                        .entities
                        .insert(entity.meta.id.clone(), entity.clone());
                }
                GraphRecord::Assertion(assertion) => {
                    candidate
                        .assertions
                        .insert(assertion.meta.id.clone(), assertion.clone());
                }
                GraphRecord::Relation(relation) => {
                    candidate
                        .relations
                        .insert(relation.meta.id.clone(), relation.clone());
                }
                GraphRecord::Source(_) => anyhow::bail!("人工图纠错不能改写来源"),
            }
        }
        for value in &values {
            if let GraphRecord::Relation(relation) = value {
                if relation.kind == GraphRelationKind::Supersedes
                    && relation.meta.status == GraphStatus::Active
                {
                    ensure!(
                        self.can_activate_supersedes(&candidate, relation, sources, now_ms)?,
                        "当前材料不能证明明确替代及其适用时间，不能恢复旧裁决"
                    );
                }
            }
        }
        let mut changes = Vec::new();
        for value in &mut values {
            let previous = snapshot.record(&value.meta().id);
            let expected_revision = previous.as_ref().map_or(0, |v| v.meta().revision);
            let restricting = value.meta().status == GraphStatus::Forgotten;
            if !restricting {
                let mut current_support = false;
                let relation_record = matches!(&*value, GraphRecord::Relation(_));
                for evidence in value.evidence() {
                    let source = snapshot
                        .sources
                        .get(&evidence.source_id)
                        .context("人工变更来源不存在")?;
                    // 原记录可保留历史定位；新增支持和显式恢复仍须当前原文，不能借
                    // 维护多来源闭包将S1的遗忘变成S2修订也被一并拒绝。
                    let current = source.meta.status == GraphStatus::Active
                        && evidence.source_version == source.entry_version()
                        && sources.is_current(source)?;
                    if previous
                        .as_ref()
                        .is_none_or(|old| !old.evidence().contains(evidence))
                    {
                        ensure!(current, "来源失效，须先核对当前材料，不能恢复旧事实");
                    }
                    if current {
                        evidence.validate(&snapshot.sources)?;
                    }
                    current_support |=
                        current && (evidence.stance == EvidenceStance::Supports || relation_record);
                }
                ensure!(current_support, "无当前有效来源支持，不能恢复或修订旧事实");
            }
            let meta = value.meta_mut();
            meta.revision = expected_revision.checked_add(1).context("图记录版本耗尽")?;
            meta.recorded_at_ms = now_ms;
            meta.protected = true;
            // 在持久写入之前校验每个原/新完整对象，不用合并命令的入口权限代替其余引用。
            owner.check_change(previous.as_ref(), value)?;
            changes.push(GraphChange {
                expected_revision,
                value: value.clone(),
            });
        }
        self.commit(
            GraphChangeSet {
                id: uuid::Uuid::new_v4().to_string(),
                expected_revision: snapshot.revision,
                recorded_at_ms: now_ms,
                reason: reason.into(),
                changes,
                migration: None,
            },
            owner,
        )
    }
}

#[cfg(all(test, unix))]
#[path = "consistency_tests.rs"]
mod consistency_tests;
