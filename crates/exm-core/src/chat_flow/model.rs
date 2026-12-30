use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

pub const CHAT_FLOW_SCHEMA_VERSION: u16 = 1;
pub const MAX_CHAT_FLOW_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_CHAT_MESSAGE_BYTES: usize = 32 * 1024;
pub const MAX_CHAT_PARTICIPANTS: usize = 256;

/// Host-authenticated identity, scoped to one gateway and authentication realm.
/// Display names and model output must never be used to construct it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChatActor {
    pub gateway_id: String,
    pub realm: String,
    pub subject: String,
}

impl ChatActor {
    pub fn validate(&self) -> Result<()> {
        key(&self.gateway_id, 256)?;
        key(&self.realm, 256)?;
        key(&self.subject, 256)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ChatOrigin {
    Local {
        gateway_id: String,
    },
    External {
        gateway_id: String,
        channel_id: String,
        chat_key: String,
        /// The exact inbound anchor, including legacy project-bound sessions.
        anchor_session: String,
    },
}

impl ChatOrigin {
    pub fn gateway_id(&self) -> &str {
        match self {
            Self::Local { gateway_id } | Self::External { gateway_id, .. } => gateway_id,
        }
    }

    pub fn validate(&self) -> Result<()> {
        key(self.gateway_id(), 256)?;
        if let Self::External {
            channel_id,
            chat_key,
            anchor_session,
            ..
        } = self
        {
            key(channel_id, 256)?;
            key(chat_key, 1024)?;
            key(anchor_session, 256)?;
        }
        Ok(())
    }

    pub fn contains_actor(&self, actor: &ChatActor) -> bool {
        actor.gateway_id == self.gateway_id()
            && match self {
                Self::Local { .. } => true,
                Self::External { channel_id, .. } => actor.realm == *channel_id,
            }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChatPermissions {
    pub read: bool,
    pub post: bool,
    pub control: bool,
}

impl ChatPermissions {
    pub const OWNER: Self = Self {
        read: true,
        post: true,
        control: true,
    };

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.read || (!self.post && !self.control),
            "聊天写入或控制权需要读取权"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChatParticipant {
    pub actor: ChatActor,
    pub permissions: ChatPermissions,
    /// Only an explicit read acknowledgement advances this durable cursor.
    pub read_upto: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChatMessage {
    pub id: String,
    pub sequence: u64,
    pub actor: ChatActor,
    pub source_message_id: String,
    pub text: String,
    pub created_at: String,
}

/// The record intentionally has no workspace or execution-session settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChatFlowRecord {
    pub schema_version: u16,
    pub id: String,
    pub revision: u64,
    /// Reset generations remain separate from optimistic-concurrency revisions.
    pub generation: u64,
    pub origin: ChatOrigin,
    pub title: String,
    pub participants: Vec<ChatParticipant>,
    pub messages: Vec<ChatMessage>,
    pub created_at: String,
}

impl ChatFlowRecord {
    pub(crate) fn new(
        id: String,
        generation: u64,
        origin: ChatOrigin,
        owner: ChatActor,
        title: String,
    ) -> Result<Self> {
        let record = Self {
            schema_version: CHAT_FLOW_SCHEMA_VERSION,
            id,
            revision: 1,
            generation,
            origin,
            title,
            participants: vec![ChatParticipant {
                actor: owner,
                permissions: ChatPermissions::OWNER,
                read_upto: 0,
            }],
            messages: Vec::new(),
            created_at: crate::types::now_iso(),
        };
        record.validate()?;
        Ok(record)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.schema_version == CHAT_FLOW_SCHEMA_VERSION,
            "未知聊天流格式"
        );
        chat_id(&self.id)?;
        ensure!(
            self.revision > 0 && self.generation > 0,
            "聊天版本或代际无效"
        );
        self.origin.validate()?;
        text(&self.title, 1024)?;
        timestamp(&self.created_at)?;
        ensure!(
            !self.participants.is_empty() && self.participants.len() <= MAX_CHAT_PARTICIPANTS,
            "聊天参与者数量无效"
        );
        let last = self.messages.len() as u64;
        let mut actors = std::collections::BTreeSet::new();
        for participant in &self.participants {
            participant.actor.validate()?;
            participant.permissions.validate()?;
            ensure!(
                self.origin.contains_actor(&participant.actor)
                    && participant.read_upto <= last
                    && actors.insert(&participant.actor),
                "聊天参与者身份重复、跨网关或未读位置越界"
            );
        }
        ensure!(
            self.participants.iter().any(|p| p.permissions.control),
            "聊天必须保留授权管理者"
        );
        let mut messages = std::collections::BTreeSet::new();
        let mut sources = std::collections::BTreeSet::new();
        for (index, message) in self.messages.iter().enumerate() {
            chat_id(&message.id)?;
            message.actor.validate()?;
            key(&message.source_message_id, 1024)?;
            text(&message.text, MAX_CHAT_MESSAGE_BYTES)?;
            timestamp(&message.created_at)?;
            ensure!(
                message.sequence == index as u64 + 1
                    && self.origin.contains_actor(&message.actor)
                    && actors.contains(&message.actor)
                    && messages.insert(&message.id)
                    && sources.insert((&message.actor, &message.source_message_id)),
                "聊天消息序号、身份或来源重复"
            );
        }
        ensure!(
            serde_json::to_vec(self)?.len() <= MAX_CHAT_FLOW_BYTES,
            "聊天记录超限"
        );
        Ok(())
    }

    pub fn participant(&self, actor: &ChatActor) -> Option<&ChatParticipant> {
        self.participants.iter().find(|p| &p.actor == actor)
    }

    pub fn unread_count(&self, actor: &ChatActor) -> Result<u64> {
        let participant = self
            .participant(actor)
            .filter(|p| p.permissions.read)
            .ok_or_else(|| anyhow::anyhow!("原聊天不可见"))?;
        Ok(self.messages.len() as u64 - participant.read_upto)
    }
}

pub(crate) fn chat_id(id: &str) -> Result<()> {
    ensure!(
        uuid::Uuid::parse_str(id).is_ok_and(|value| value.to_string() == id),
        "聊天记录ID无效"
    );
    Ok(())
}

pub(crate) fn key(value: &str, max_bytes: usize) -> Result<()> {
    ensure!(
        !value.trim().is_empty()
            && value.len() <= max_bytes
            && !value.chars().any(char::is_control),
        "聊天身份字段为空、超限或含控制字符"
    );
    Ok(())
}

pub(crate) fn text(value: &str, max_bytes: usize) -> Result<()> {
    ensure!(
        !value.trim().is_empty() && value.len() <= max_bytes && !value.contains('\0'),
        "聊天文本为空、超限或含NUL"
    );
    Ok(())
}

fn timestamp(value: &str) -> Result<()> {
    ensure!(
        chrono::DateTime::parse_from_rfc3339(value).is_ok(),
        "聊天时间无效"
    );
    Ok(())
}
