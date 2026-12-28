//! Resolves configured model profiles to provider and model pairs.

use super::*;
// ---------------------------------------------------------------- 模型档案运行池

/// 已选业务候选的压缩依据。模型名保留完整路径，未登记的模型不借用档案默认值。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CompactionCandidate {
    pub profile: String,
    pub model: String,
    pub context_window: Option<u64>,
    pub compaction_trigger: Option<crate::config::CompactionTrigger>,
}

/// 模型档案运行池：档案ID → (Provider, 模型名)。
/// 供按个体/组解析默认模型（提示格式："档案ID" 或 "档案ID/模型名"）；
/// 档案编辑经 apply_config 重建池，组/个体的提示则热读取。
/// 嵌入模型不属于池的条目——它由「记忆」页的语义检索设置从既有提供商中指定。
pub struct ModelPool {
    entries: std::collections::HashMap<String, (std::sync::Arc<dyn LlmProvider>, String)>,
    /// 档案模型清单（模型名 + 视觉/语音能力开关）：多模态路由的判定依据
    models: std::collections::HashMap<String, Vec<crate::config::ModelEntry>>,
    /// 档案失败回退链：id → 下一个档案 id
    fallbacks: std::collections::HashMap<String, String>,
    /// 全局生效档案 id（回退链的最终兜底）
    active_id: String,
}

impl Default for ModelPool {
    fn default() -> Self {
        Self::new()
    }
}

impl ModelPool {
    pub fn new() -> Self {
        ModelPool {
            entries: std::collections::HashMap::new(),
            models: std::collections::HashMap::new(),
            fallbacks: std::collections::HashMap::new(),
            active_id: String::new(),
        }
    }

    /// 登记档案的模型清单（能力开关随档案编辑经 apply_config 重建）
    pub fn set_models(&mut self, id: impl Into<String>, models: Vec<crate::config::ModelEntry>) {
        self.models.insert(id.into(), models);
    }

    fn model_entry(&self, pid: &str, model: &str) -> Option<&crate::config::ModelEntry> {
        self.models.get(pid)?.iter().find(|row| row.model == model)
    }

    /// 从产生候选的同一运行池读取窗口和策略，不能再从热更新后的配置或路由预览查找。
    pub(crate) fn compaction_candidate(
        &self,
        (profile, provider, model): &(String, std::sync::Arc<dyn LlmProvider>, String),
    ) -> anyhow::Result<CompactionCandidate> {
        let entry = if profile.is_empty() {
            // 兼容未配置档案的旧式全局模型，无法据此推断任何档案身份。
            None
        } else {
            anyhow::ensure!(
                self.entries
                    .get(profile)
                    .is_some_and(|(current, _)| std::sync::Arc::ptr_eq(provider, current)),
                "业务模型候选与当前运行池不一致"
            );
            self.model_entry(profile, model)
        };
        let window = entry.map_or(0, |row| row.context_window);
        let compaction_trigger = entry.and_then(|row| row.compaction_trigger);
        if let Some(trigger) = compaction_trigger {
            trigger
                .validate_for_window(window)
                .map_err(anyhow::Error::msg)?;
        }
        Ok(CompactionCandidate {
            profile: profile.clone(),
            model: model.clone(),
            context_window: (window > 0).then_some(window),
            compaction_trigger,
        })
    }

    /// 模型能力标记：档案清单里该模型名的 vision/audio 开关。
    /// None = 清单为空或模型不在清单里（能力未知，调用方保持直通行为）。
    pub fn capability(&self, pid: &str, model: &str, vision: bool) -> Option<bool> {
        self.model_entry(pid, model)
            .map(|m| if vision { m.vision } else { m.audio })
    }

    /// 模型上下文窗口（token 数）；档案/模型未登记或登记 0 = 未知 None
    pub fn context_window(&self, pid: &str, model: &str) -> Option<u64> {
        self.model_entry(pid, model)
            .and_then(|m| (m.context_window > 0).then_some(m.context_window))
    }

    /// 派生任务原本只授权全局通道。生效档案的完整调用配置相同才可
    /// 使用池内实例和已登记窗口，不沿档案的 fallback 扩大候选。
    pub(crate) fn spawn_candidate(
        &self,
        cfg: &crate::config::ExmConfig,
        global: std::sync::Arc<dyn LlmProvider>,
    ) -> (String, std::sync::Arc<dyn LlmProvider>, String) {
        let channel = &cfg.llm;
        let same = cfg
            .llm_profiles
            .iter()
            .find(|p| p.id == self.active_id)
            .is_some_and(|p| {
                p.id == cfg.active_profile
                    && !p.id.is_empty()
                    && p.model == channel.model
                    && p.base_url == channel.base_url
                    && p.api_format == channel.api_format
                    && p.client_identity == channel.client_identity
                    && p.api_key == channel.api_key
                    && p.api_keys == channel.api_keys
            });
        if same {
            if let Some((provider, model)) = self.entries.get(&self.active_id) {
                if model == &channel.model {
                    return (self.active_id.clone(), provider.clone(), model.clone());
                }
            }
        }
        (String::new(), global, channel.model.clone())
    }

    /// 全局生效档案 id（build_orchestrator 注入）
    pub fn set_active(&mut self, id: impl Into<String>) {
        self.active_id = id.into();
    }

    pub fn active_id(&self) -> String {
        self.active_id.clone()
    }

    /// 声明档案失败回退（指向下一档案 id；空串清除）
    pub fn set_fallback(&mut self, id: &str, next: &str) {
        if next.trim().is_empty() {
            self.fallbacks.remove(id);
        } else {
            self.fallbacks
                .insert(id.to_string(), next.trim().to_string());
        }
    }

    /// 从起始档案展开回退链（去重 + 成环截断，最长 16 跳）
    pub fn chain(&self, start: &str) -> Vec<String> {
        let mut out = vec![start.to_string()];
        let mut cur = start.to_string();
        for _ in 0..16 {
            let Some(next) = self.fallbacks.get(&cur).cloned() else {
                break;
            };
            if next == start || out.contains(&next) || next.is_empty() {
                break;
            }
            out.push(next.clone());
            cur = next;
        }
        out
    }

    /// 取档案的 (Provider, 模型名)
    pub fn entry(&self, id: &str) -> Option<(std::sync::Arc<dyn LlmProvider>, String)> {
        let (provider, model) = self.entries.get(id)?;
        Some((provider.clone(), model.clone()))
    }

    pub fn insert(
        &mut self,
        id: impl Into<String>,
        provider: std::sync::Arc<dyn LlmProvider>,
        model: impl Into<String>,
    ) {
        self.entries.insert(id.into(), (provider, model.into()));
    }

    /// 解析模型提示：返回 (Provider, 生效模型名)；档案不存在返回 None（调用方回退全局）
    pub fn resolve(&self, hint: &str) -> Option<(std::sync::Arc<dyn LlmProvider>, String)> {
        self.resolve_full(hint).map(|(_, p, m)| (p, m))
    }

    /// 解析模型提示：返回 (档案ID, Provider, 生效模型名)。
    /// 提示格式 "档案ID" 或 "档案ID/模型名"（后者在档案默认模型上临时覆盖）。
    pub fn resolve_full(
        &self,
        hint: &str,
    ) -> Option<(String, std::sync::Arc<dyn LlmProvider>, String)> {
        let (pid, explicit) = match hint.split_once('/') {
            Some((p, m)) if !m.trim().is_empty() => (p, Some(m.trim().to_string())),
            _ => (hint, None),
        };
        let pid = pid.trim().to_string();
        let entry: &(std::sync::Arc<dyn LlmProvider>, String) = self.entries.get(&pid)?;
        let provider: std::sync::Arc<dyn LlmProvider> = entry.0.clone();
        let model: String = explicit.unwrap_or_else(|| entry.1.clone());
        Some((pid, provider, model))
    }
}

// ---------------------------------------------------------------- 失败回退

/// 失败冷却时长（秒）：档案失败后回退链上被跳过的时间窗
pub const FAILOVER_COOLDOWN_SECS: u64 = 45;

pub struct FailoverState {
    until: parking_lot::Mutex<std::collections::HashMap<String, std::time::Instant>>,
}

impl Default for FailoverState {
    fn default() -> Self {
        FailoverState {
            until: parking_lot::Mutex::new(std::collections::HashMap::new()),
        }
    }
}

impl FailoverState {
    pub fn cooling(&self, id: &str) -> bool {
        let mut m = self.until.lock();
        match m.get(id) {
            Some(t) if *t > std::time::Instant::now() => true,
            Some(_) => {
                m.remove(id);
                false
            }
            None => false,
        }
    }

    /// 标记冷却（秒）
    pub fn cool(&self, id: &str, secs: u64) {
        self.until.lock().insert(
            id.to_string(),
            std::time::Instant::now() + std::time::Duration::from_secs(secs),
        );
    }

    /// 成功即解除冷却
    pub fn clear(&self, id: &str) {
        self.until.lock().remove(id);
    }
}
