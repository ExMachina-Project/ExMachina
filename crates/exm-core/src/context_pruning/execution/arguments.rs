use super::*;

pub(super) enum ToolArgs<'a> {
    View(Option<&'a str>),
    Prune {
        revision: u64,
        proposals: Vec<Proposal>,
    },
}

impl<'a> ToolArgs<'a> {
    pub(super) fn parse(name: &str, args: &'a Value) -> Result<Self> {
        let object = args.as_object().context("片段工具参数必须为对象")?;
        match name {
            "context_view" => {
                ensure!(
                    object.keys().all(|key| key == "fragmentId"),
                    "不能指定session/path/其他来源"
                );
                let id = object
                    .get("fragmentId")
                    .map(|id| id.as_str().context("fragmentId类型错误"))
                    .transpose()?;
                if let Some(id) = id {
                    super::super::reference(id)?;
                }
                Ok(Self::View(id))
            }
            "context_prune" => {
                ensure!(
                    object
                        .keys()
                        .all(|key| matches!(key.as_str(), "expectedRevision" | "proposals")),
                    "不是受限片段提议，或含其他session/path"
                );
                let revision = object
                    .get("expectedRevision")
                    .and_then(Value::as_u64)
                    .context("缺少有效expectedRevision")?;
                let rows = object
                    .get("proposals")
                    .and_then(Value::as_array)
                    .context("缺少proposals数组")?;
                ensure!(
                    !rows.is_empty() && rows.len() <= super::super::model::MAX_BATCH,
                    "治理批次为空或过大"
                );
                let mut proposals = Vec::with_capacity(rows.len());
                let mut seen = std::collections::BTreeSet::new();
                for row in rows {
                    let proposal: Proposal = serde_json::from_value(row.clone())?;
                    proposal.validate_shape()?;
                    ensure!(
                        seen.insert(proposal.fragment_id.clone()),
                        "治理片段引用重复"
                    );
                    proposals.push(proposal);
                }
                Ok(Self::Prune {
                    revision,
                    proposals,
                })
            }
            _ => anyhow::bail!("不是受限片段工具"),
        }
    }
}

#[cfg(test)]
mod tests;
