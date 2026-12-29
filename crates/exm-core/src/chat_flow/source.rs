use super::{model, ChatActor, ChatFlowRecord, ChatOrigin};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ExternalSource {
    schema_version: u16,
    pub(super) chat_id: String,
    pub(super) generation: u64,
    pub(super) origin: ChatOrigin,
    pub(super) creator: ChatActor,
}

impl ExternalSource {
    pub(super) fn from_record(record: &ChatFlowRecord) -> Option<Self> {
        matches!(record.origin, ChatOrigin::External { .. }).then(|| Self {
            schema_version: 1,
            chat_id: record.id.clone(),
            generation: record.generation,
            origin: record.origin.clone(),
            creator: record.participants[0].actor.clone(),
        })
    }

    pub(super) fn validate(&self) -> Result<()> {
        ensure!(self.schema_version == 1, "未知聊天来源索引格式");
        model::chat_id(&self.chat_id)?;
        Self::key(&self.origin, self.generation)?;
        self.creator.validate()?;
        ensure!(
            self.origin.contains_actor(&self.creator),
            "聊天来源创建者身份不符"
        );
        Ok(())
    }

    /// Length-delimited serialization preserves full account/chat identities.
    /// The anchor is immutable data, so changing it cannot allocate a second chat.
    pub(super) fn key(origin: &ChatOrigin, generation: u64) -> Result<String> {
        origin.validate()?;
        ensure!(generation > 0, "聊天代际无效");
        let ChatOrigin::External {
            gateway_id,
            channel_id,
            chat_key,
            ..
        } = origin
        else {
            anyhow::bail!("本地聊天使用独立 UUID 定位");
        };
        let bytes = serde_json::to_vec(&(1u16, gateway_id, channel_id, chat_key, generation))?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }

    pub(super) fn matches(&self, record: &ChatFlowRecord) -> bool {
        self.chat_id == record.id
            && self.generation == record.generation
            && self.origin == record.origin
            && record
                .participants
                .first()
                .is_some_and(|p| p.actor == self.creator)
    }
}
