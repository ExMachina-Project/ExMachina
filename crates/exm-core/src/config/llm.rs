//! config 域分文件：LLM 配置（ModelEntry/LlmProfile/LlmConfig）。

use super::{ClientIdentity, CompactionTrigger};
use serde::{Deserialize, Serialize};

/// 提供商下的模型条目：能力开关让平台知道该模型支持哪些多模态输入。
/// 模型未列入清单（或档案无清单）视为能力未知，保持直通行为。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModelEntry {
    /// 模型名（API 的 model 参数）
    pub model: String,
    /// 支持视觉（图片输入）
    #[serde(default)]
    pub vision: bool,
    /// 支持音频（语音输入）
    #[serde(default)]
    pub audio: bool,
    /// 上下文窗口（token 数；0/缺省 = 未知，预算软着陆跳过判定）
    #[serde(default)]
    pub context_window: u64,
    /// Declared suitability; empty means unknown, not support for every capability.
    #[serde(default)]
    pub purposes: Vec<crate::model_routing::ModelPurpose>,
    #[serde(default)]
    pub cost: crate::model_routing::ModelCost,
    #[serde(default)]
    pub usage_notes: String,
    /// Automatic model allocation is opt-in; existing catalogs do not add spending choices.
    #[serde(default)]
    pub auto_eligible: bool,
    /// 例行压缩条件；缺省继承旧策略，与模型窗口的硬保护相互独立。
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::compaction_trigger::deserialize_stored_compaction_trigger"
    )]
    pub compaction_trigger: Option<CompactionTrigger>,
}

/// 厂商模型档案：一条 OpenAI 兼容端点（OpenAI/DeepSeek/通义/Kimi/智谱/Ollama/vLLM …）。
/// 多档案可并存，`active_profile` 决定当前生效者；切换即热生效（apply_config 重建运行时）。
/// 档案描述「端点 + 密钥 + 模型清单」；指挥体 / 子个体不在此区分——编成本身已按角色分配模型。
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LlmProfile {
    pub id: String,
    /// 进程内不可复用的读取版本；仅Core签发，不从配置文件或请求正文恢复。
    /// 重启换代使旧编辑票据失效，加载旧配置不为此回写。
    #[serde(skip)]
    pub revision: String,
    pub name: String,
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    /// Multiple API keys: keep a sticky key per caller and rotate only on quota failures.
    #[serde(default)]
    pub api_keys: Vec<String>,
    /// API 协议：openai（默认）| responses | anthropic | azure | gemini。
    #[serde(default)]
    pub api_format: String,
    /// 按档案设置客户端标识，默认不增加请求头。
    #[serde(default, skip_serializing_if = "ClientIdentity::is_default")]
    pub client_identity: ClientIdentity,
    /// 该提供商的默认模型名（模型清单里勾「默认」的那一个）
    #[serde(default)]
    pub model: String,
    /// 模型清单（含视觉/语音能力开关）；空 = 未标记（能力未知，输入直通）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelEntry>,
    /// 失败回退：下一个档案 id（请求失败且未发出内容时切换；成环自动截断）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<String>,
}

impl LlmProfile {
    fn same_definition(&self, other: &Self) -> bool {
        let mut left = self.clone();
        let mut right = other.clone();
        left.revision.clear();
        right.revision.clear();
        left == right
    }
}

impl super::ExmConfig {
    /// 在配置owner锁内、首次副作用前准备版本。外部传入的revision始终无效。
    pub(crate) fn renew_llm_profile_revisions(&mut self, previous: Option<&Self>) {
        for profile in &mut self.llm_profiles {
            let old = previous
                .and_then(|config| config.llm_profiles.iter().find(|old| old.id == profile.id));
            profile.revision = match old {
                Some(old) if !old.revision.is_empty() && profile.same_definition(old) => {
                    old.revision.clone()
                }
                _ => uuid::Uuid::new_v4().to_string(),
            };
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct LlmConfig {
    pub base_url: String,
    pub api_key: String,
    /// 生效 Key 池（粘性负载均衡）；空 = 仅用 api_key 单键
    #[serde(default)]
    pub api_keys: Vec<String>,
    /// 配置协议；客户端原生请求模式可解析出 Responses / Messages。
    #[serde(default)]
    pub api_format: String,
    #[serde(default, skip_serializing_if = "ClientIdentity::is_default")]
    pub client_identity: ClientIdentity,
    pub model: String,
}
