//! SQLite 副本使用新的全局消息主键。只转换已通过选定快照核验的历史片段，
//! 轮内原文仍由独立的完整副本和版本证明，不能按相同正文猜测身份。
use super::*;
use crate::types::ChatMessage;
use anyhow::Context;

struct CopiedFragment {
    id: String,
    original_version: String,
    version: String,
}

impl ProjectionRestore {
    pub(crate) fn remap_copied_messages(
        &mut self,
        original: &[ChatMessage],
        copies: &[ChatMessage],
    ) -> Result<()> {
        ensure!(
            self.archive.is_none() && original.len() == copies.len(),
            "投影检查点不是同一分支前缀"
        );
        let state = &mut self.state;
        let mut mapping = BTreeMap::new();
        let mut targets = BTreeSet::new();
        for (source, copy) in original.iter().zip(copies) {
            ensure!(
                copy.session_id == state.session
                    && source.session_id != state.session
                    && targets.insert(&copy.id),
                "分支投影原文归属或身份冲突"
            );
            let id = format!("h-{}", digest(&source.id)?);
            let mapped = CopiedFragment {
                id: format!("h-{}", digest(&copy.id)?),
                original_version: history_source_version(source)?,
                version: history_source_version(copy)?,
            };
            ensure!(mapping.insert(id, mapped).is_none(), "投影原文身份重复");
        }
        let remap = |id: &mut String, decision: Option<&mut Decision>| -> Result<()> {
            if id.starts_with("h-") {
                let target = mapping.get(id).context("分支投影缺少对应的历史片段")?;
                if let Some(decision) = decision {
                    ensure!(
                        decision.source_version == target.original_version,
                        "分支投影的原文版本已变化"
                    );
                    decision.source_version = target.version.clone();
                }
                *id = target.id.clone();
            } else if id.starts_with("w-") {
                let wire = state.wire_sources.get(id).context("分支投影缺少轮内片段")?;
                ensure!(
                    decision.is_none_or(|d| d.source_version == wire.source_version),
                    "轮内决策版本不符"
                );
            } else {
                ensure!(id.starts_with("legacy-"), "无法确认分支片段来源");
            }
            Ok(())
        };
        for (mut id, mut decision) in std::mem::take(&mut state.decisions) {
            remap(&mut id, Some(&mut decision))?;
            ensure!(
                state.decisions.insert(id, decision).is_none(),
                "分支决策身份冲突"
            );
        }
        for set in [&mut state.pins, &mut state.restored] {
            for mut id in std::mem::take(set) {
                remap(&mut id, None)?;
                ensure!(set.insert(id), "分支人工保护身份冲突");
            }
        }
        for batch in &mut state.history {
            for change in &mut batch.changes {
                let mut before = change.fragment_id.clone();
                remap(&mut before, change.before.decision.as_mut())?;
                remap(&mut change.fragment_id, change.after.decision.as_mut())?;
            }
        }
        for info in state.wire_sources.values_mut() {
            if let Some(id) = &mut info.superseded_by {
                if let Some(target) = mapping.get(id) {
                    *id = target.id.clone();
                } else {
                    ensure!(!id.starts_with("h-"), "分支缺少替代片段");
                }
            }
        }
        ProjectionStore::validate_save(state)
    }
}
