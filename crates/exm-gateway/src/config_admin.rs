//! gateway/config_admin —— 自 lib.rs 按资源域拆出（纯搬移，零行为变更）

use super::*;

pub(crate) async fn get_config(State(st): State<AppState>) -> impl IntoResponse {
    let cfg = st.core.config();
    // 主 Key 与 Key 池都为空才算未配置（池可用时运行时同样能出请求，掩码语义保持一致）
    let masked = if cfg.llm.api_key.is_empty() && cfg.llm.api_keys.is_empty() {
        String::new()
    } else {
        "***已配置***".to_string()
    };
    Json(json!({
        "llm": {
            "baseUrl": cfg.llm.base_url,
            "apiKey": masked,
            "model": cfg.llm.model,
        },
        "maxConcurrency": cfg.max_concurrency,
        "maxSessionTokens": cfg.max_session_tokens,
        "memory": {
            "enabled": cfg.memory_enabled,
            "recallLimit": cfg.memory_recall_limit,
            "halfLifeDays": cfg.memory_half_life_days,
            "semanticModel": cfg.memory_semantic_model,
            "mdMaxChars": cfg.memory_md_max_chars,
            "autoDecay": cfg.memory_auto_decay,
        },
        "compaction": cfg.compaction,
        "knowledge": { "injectTopK": cfg.knowledge_inject_top_k, "injectMaxChars": cfg.knowledge_inject_max_chars },
        "computer": {
            "enabled": cfg.computer.enabled,
            "approval": cfg.computer.approval,
            "maxEdge": cfg.computer.max_edge,
            "actionIntervalMs": cfg.computer.action_interval_ms,
        },
        "security": {
            "execApproval": cfg.security.exec_approval,
            "execAllowlist": cfg.security.exec_allowlist,
            "execUser": cfg.security.exec_user,
            "execHome": cfg.security.exec_home,
            "authKey": if cfg.security.auth_key.is_empty() { String::new() } else { "***已配置***".to_string() },
            "terminalTimeoutSecs": cfg.security.terminal_timeout_secs,
            "toolOutputSpillChars": cfg.security.tool_output_spill_chars,
            "approvalWaitSecs": cfg.security.approval_wait_secs,
            "keySetupDismissed": cfg.security.key_setup_dismissed,
            "toolCallBudget": cfg.security.tool_call_budget,
            "sanitizeRules": cfg.security.sanitize_rules,
            "chatMaxSteps": cfg.security.chat_max_steps,
            "contextBudgetRatio": cfg.security.context_budget_ratio,
        },
        "automation": {
            "heartbeatEnabled": cfg.automation.heartbeat_enabled,
            "heartbeatIntervalMinutes": cfg.automation.heartbeat_interval_minutes,
            "heartbeatPrompt": cfg.automation.heartbeat_prompt,
            "heartbeatAgent": cfg.automation.heartbeat_agent,
            "autoAdapt": cfg.automation.auto_adapt,
            "unitMaxSteps": cfg.automation.unit_max_steps,
            "autoAgentIntervalMinutes": cfg.automation.auto_agent_interval_minutes,
            "autoAgentMaxSteps": cfg.automation.auto_agent_max_steps,
            "autoAgentBackoffMax": cfg.automation.auto_agent_backoff_max,
            "metaIntervalMin": cfg.automation.meta_interval_min,
            "flowIdleDays": cfg.automation.flow_idle_days,
            "memoryDigestMinTurns": cfg.automation.memory_digest_min_turns,
            "timezone": cfg.automation.timezone,
            "goalContinueIntervalMinutes": cfg.automation.goal_continue_interval_minutes,
            "goalContinueMaxSteps": cfg.automation.goal_continue_max_steps,
            "goalContinueMaxRounds": cfg.automation.goal_continue_max_rounds,
            "goalContinueRoundTimeoutSecs": cfg.automation.goal_continue_round_timeout_secs,
        },
        "search": {
            "provider": cfg.search.provider,
            "endpoint": cfg.search.endpoint,
            "apiKey": if cfg.search.api_key.is_empty() { String::new() } else { "***已配置***".to_string() },
            "maxResults": cfg.search.max_results,
            "proactive": cfg.search.proactive,
            "backends": cfg.search.effective_backends().iter().map(|b| serde_json::json!({
                "provider": b.provider,
                "endpoint": b.endpoint,
                "apiKey": if b.api_key.is_empty() { String::new() } else { "***已配置***".to_string() },
                "weight": b.weight,
            })).collect::<Vec<_>>(),
            "contentFetchN": cfg.search.content_fetch_n,
        },
        "hooks": {
            "preTool": cfg.hooks.pre_tool,
            "postTool": cfg.hooks.post_tool,
            "onRunEnd": cfg.hooks.on_run_end,
        },
        "sandbox": {
            "mode": cfg.sandbox.mode,
            "allowNetwork": cfg.sandbox.allow_network,
            "useBwrap": cfg.sandbox.use_bwrap,
            "memoryMb": cfg.sandbox.memory_mb,
            "maxProcesses": cfg.sandbox.max_processes,
        },
        "browser": {
            "executable": cfg.browser.executable,
            "headless": cfg.browser.headless,
            "timeoutSecs": cfg.browser.timeout_secs,
            "maxChars": cfg.browser.max_chars,
            "searchEngine": cfg.browser.search_engine,
        },
        "tools": {
            "custom": cfg.tools.custom,
        },
        "trash": {
            "retentionDays": cfg.trash.retention_days,
            "maxBytes": cfg.trash.max_bytes,
        },
        "experiments": {
            "connectionFabric": cfg.experiments.connection_fabric,
            "deviceConnectivity": cfg.experiments.device_connectivity,
            "dynamicCompaction": cfg.experiments.dynamic_compaction,
            "contextPruning": cfg.experiments.context_pruning,
            "contextPruningLimits": cfg.experiments.context_pruning_limits,
            "instructionMemory": cfg.experiments.instruction_memory,
            "instructionMemoryLimits": cfg.experiments.instruction_memory_limits,
            "groupSharedContext": cfg.experiments.group_shared_context,
            "llmDrivenMemory": cfg.experiments.llm_driven_memory,
            "slidingContextWindow": cfg.experiments.sliding_context_window,
            "superAgent": cfg.experiments.super_agent,
            "autoAgent": cfg.experiments.auto_agent,
            "metaAgent": cfg.experiments.meta_agent,
            "autoMemoryDigest": cfg.experiments.auto_memory_digest,
        },
        "mock": st.core.is_mock(),
        // 五组补齐（此前 schema 有分组、设置页可渲染，但 get 不回显/put 不接收——保存被静默丢弃）
        "identity": {
            "identityRequired": cfg.identity.identity_required,
            "pairingTtlSecs": cfg.identity.pairing_ttl_secs,
            "pairingMaxFailures": cfg.identity.pairing_max_failures,
            "pairingLockoutSecs": cfg.identity.pairing_lockout_secs,
            "groupGateDefault": cfg.identity.group_gate_default,
        },
        "limits": {
            "enabled": cfg.limits.enabled,
            "windowSecs": cfg.limits.window_secs,
            "maxRequests": cfg.limits.max_requests,
            "quotaPeriod": cfg.limits.quota_period,
            "quotaTokens": cfg.limits.quota_tokens,
            "quotaRequests": cfg.limits.quota_requests,
            "quotaRunningPolicy": cfg.limits.quota_running_policy,
        },
        "triggers": {
            "fileWatch": {
                "enabled": cfg.triggers.file_watch.enabled,
                "debounceMs": cfg.triggers.file_watch.debounce_ms,
                "exclude": cfg.triggers.file_watch.exclude,
            },
            "eventWebhook": {
                "enabled": cfg.triggers.event_webhook.enabled,
                "secret": if cfg.triggers.event_webhook.secret.is_empty() { String::new() } else { "***已配置***".to_string() },
            },
        },
        "mcpServe": {
            "enabled": cfg.mcp_serve.enabled,
            "httpPath": cfg.mcp_serve.http_path,
            "allowedGroups": cfg.mcp_serve.allowed_groups,
            "allowedTools": cfg.mcp_serve.allowed_tools,
        },
        "notify": {
            "enabled": cfg.notify.enabled,
            "maxChars": cfg.notify.max_chars,
        },
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConfigBody {
    #[serde(default)]
    compaction: Option<PartialCompaction>,
    #[serde(default)]
    knowledge: Option<PartialKnowledge>,
    #[serde(default)]
    llm: Option<PartialLlm>,
    #[serde(default)]
    max_concurrency: Option<usize>,
    #[serde(default)]
    max_session_tokens: Option<u64>,
    #[serde(default)]
    memory: Option<PartialMemory>,
    /// 安全与审批
    #[serde(default)]
    security: Option<PartialSecurity>,
    /// Computer Use
    #[serde(default)]
    computer: Option<PartialComputer>,
    #[serde(default)]
    automation: Option<PartialAutomation>,
    /// 联网搜索后端（web_search 工具）
    #[serde(default)]
    search: Option<exm_core::config::SearchConfig>,
    /// 生命周期钩子（字段接受「逗号分隔字符串」或「字符串数组」两种形态）
    #[serde(default)]
    hooks: Option<PartialHooks>,
    /// 沙箱执行
    #[serde(default)]
    sandbox: Option<exm_core::config::SandboxConfig>,
    /// 浏览器自动化
    #[serde(default)]
    browser: Option<exm_core::config::BrowserConfig>,
    /// 工具面（声明式自定义工具；custom 接受数组或 JSON 字符串两种形态）
    #[serde(default)]
    tools: Option<PartialTools>,
    /// 回收站保留契约（保留期 + 容量上限）
    #[serde(default)]
    trash: Option<PartialTrash>,
    /// 实验性功能开关（动态压缩 / 组共享上下文）
    #[serde(default)]
    experiments: Option<PartialExperiments>,
    /// 通道身份（配对绑定与群聊唤醒门控）
    #[serde(default)]
    identity: Option<PartialIdentity>,
    /// 用量限制（限流与配额）
    #[serde(default)]
    limits: Option<PartialLimits>,
    /// 事件触发器（文件监听 / 事件 webhook）
    #[serde(default)]
    triggers: Option<PartialTriggers>,
    /// MCP 服务端（工具对外暴露）
    #[serde(default)]
    mcp_serve: Option<PartialMcpServe>,
    /// 结果推送
    #[serde(default)]
    notify: Option<PartialNotify>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialCompaction {
    trigger_ratio: Option<f32>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialKnowledge {
    inject_top_k: Option<usize>,
    inject_max_chars: Option<usize>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialSanitizeRules {
    fake_system_prompt: Option<bool>,
    hijack_directive: Option<bool>,
    fake_tool_result: Option<bool>,
    hidden_unicode: Option<bool>,
}

/// 通道身份（设置页）：部分更新语义——缺省字段沿用旧值
#[derive(Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialIdentity {
    #[serde(default)]
    identity_required: Option<bool>,
    #[serde(default)]
    pairing_ttl_secs: Option<u64>,
    #[serde(default)]
    pairing_max_failures: Option<u32>,
    #[serde(default)]
    pairing_lockout_secs: Option<u64>,
    #[serde(default)]
    group_gate_default: Option<bool>,
}

/// 用量限制（设置页）：部分更新语义——缺省字段沿用旧值
#[derive(Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialLimits {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    window_secs: Option<u64>,
    #[serde(default)]
    max_requests: Option<u32>,
    #[serde(default)]
    quota_period: Option<String>,
    #[serde(default)]
    quota_tokens: Option<u64>,
    #[serde(default)]
    quota_requests: Option<u32>,
    #[serde(default)]
    quota_running_policy: Option<String>,
}

/// 事件触发器（设置页）：部分更新语义——缺省字段沿用旧值
#[derive(Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialTriggers {
    #[serde(default)]
    file_watch: Option<PartialFileWatch>,
    #[serde(default)]
    event_webhook: Option<PartialEventWebhook>,
}

#[derive(Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialFileWatch {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    debounce_ms: Option<u64>,
    /// 排除前缀：逗号分隔字符串或字符串数组
    #[serde(default)]
    exclude: Option<serde_json::Value>,
}

#[derive(Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialEventWebhook {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    secret: Option<String>,
}

/// MCP 服务端（设置页）：部分更新语义——缺省字段沿用旧值
#[derive(Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialMcpServe {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    http_path: Option<String>,
    /// 允许的组：逗号分隔字符串或字符串数组
    #[serde(default)]
    allowed_groups: Option<serde_json::Value>,
    /// 允许的工具：逗号分隔字符串或字符串数组
    #[serde(default)]
    allowed_tools: Option<serde_json::Value>,
}

/// 结果推送（设置页）：部分更新语义——缺省字段沿用旧值
#[derive(Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialNotify {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    max_chars: Option<usize>,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialTools {
    #[serde(default)]
    custom: Option<serde_json::Value>,
}

#[derive(Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PartialContextPruningLimits {
    max_candidates: Option<usize>,
    max_calls: Option<u32>,
    timeout_ms: Option<u64>,
    max_input_chars: Option<usize>,
    max_output_tokens: Option<u32>,
    cooldown_ms: Option<u64>,
}
impl PartialContextPruningLimits {
    fn merge(
        self,
        current: &exm_core::config::ContextPruningLimits,
    ) -> exm_core::config::ContextPruningLimits {
        exm_core::config::ContextPruningLimits {
            max_candidates: self.max_candidates.unwrap_or(current.max_candidates),
            max_calls: self.max_calls.unwrap_or(current.max_calls),
            timeout_ms: self.timeout_ms.unwrap_or(current.timeout_ms),
            max_input_chars: self.max_input_chars.unwrap_or(current.max_input_chars),
            max_output_tokens: self.max_output_tokens.unwrap_or(current.max_output_tokens),
            cooldown_ms: self.cooldown_ms.unwrap_or(current.cooldown_ms),
        }
    }
}

/// 实验性功能开关（设置页）：部分更新语义——缺省字段沿用旧值
#[derive(Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PartialInstructionMemoryLimits {
    #[serde(default, deserialize_with = "provided_value")]
    max_entries: Option<usize>,
    #[serde(default, deserialize_with = "provided_value")]
    max_entry_chars: Option<usize>,
    #[serde(default, deserialize_with = "provided_value")]
    max_total_chars: Option<usize>,
    #[serde(default, deserialize_with = "provided_value")]
    max_input_chars: Option<usize>,
    #[serde(default, deserialize_with = "provided_value")]
    max_calls: Option<u32>,
    #[serde(default, deserialize_with = "provided_value")]
    timeout_ms: Option<u64>,
    #[serde(default, deserialize_with = "provided_value")]
    max_output_tokens: Option<u32>,
}
impl PartialInstructionMemoryLimits {
    fn merge(
        self,
        current: &exm_core::config::InstructionMemoryLimits,
    ) -> exm_core::config::InstructionMemoryLimits {
        exm_core::config::InstructionMemoryLimits {
            max_entries: self.max_entries.unwrap_or(current.max_entries),
            max_entry_chars: self.max_entry_chars.unwrap_or(current.max_entry_chars),
            max_total_chars: self.max_total_chars.unwrap_or(current.max_total_chars),
            max_input_chars: self.max_input_chars.unwrap_or(current.max_input_chars),
            max_calls: self.max_calls.unwrap_or(current.max_calls),
            timeout_ms: self.timeout_ms.unwrap_or(current.timeout_ms),
            max_output_tokens: self.max_output_tokens.unwrap_or(current.max_output_tokens),
        }
    }
}

/// 实验性功能开关缺省字段沿用旧值，包括嵌套维护限额。
#[derive(Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialExperiments {
    context_pruning: Option<bool>,
    context_pruning_limits: Option<PartialContextPruningLimits>,
    #[serde(default, deserialize_with = "provided_value")]
    instruction_memory: Option<bool>,
    #[serde(default, deserialize_with = "provided_instruction_limits")]
    instruction_memory_limits: Option<PartialInstructionMemoryLimits>,
    #[serde(default, deserialize_with = "provided_connection_fabric_patch")]
    connection_fabric: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "provided_connection_fabric_patch")]
    device_connectivity: Option<serde_json::Value>,
    #[serde(default)]
    dynamic_compaction: Option<bool>,
    #[serde(default)]
    group_shared_context: Option<bool>,
    #[serde(default)]
    llm_driven_memory: Option<bool>,
    #[serde(default)]
    sliding_context_window: Option<bool>,
    #[serde(default)]
    super_agent: Option<bool>,
    #[serde(default)]
    auto_agent: Option<bool>,
    #[serde(default)]
    meta_agent: Option<bool>,
    #[serde(default)]
    auto_memory_digest: Option<bool>,
}

fn provided_value<'de, D: serde::Deserializer<'de>, T: serde::Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

fn provided_instruction_limits<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<PartialInstructionMemoryLimits>, D::Error> {
    let raw = Box::<serde_json::value::RawValue>::deserialize(deserializer)?;
    if !raw.get().starts_with('{') {
        return Err(serde::de::Error::custom(
            "instructionMemoryLimits 必须为对象",
        ));
    }
    serde_json::from_str(raw.get())
        .map(Some)
        .map_err(serde::de::Error::custom)
}

// 结构化实验配置区分省略与显式null；null不是“保持当前值”。
fn provided_connection_fabric_patch<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<serde_json::Value>, D::Error> {
    serde_json::Value::deserialize(deserializer).map(Some)
}

/// 回收站保留契约（部分更新：缺省沿用旧值；0 视为未提供回默认）
#[derive(Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialTrash {
    #[serde(default)]
    retention_days: Option<u64>,
    #[serde(default)]
    max_bytes: Option<u64>,
}

/// 自定义工具清单归一：JSON 数组（程序化）或 JSON 字符串（设置页文本框）；解析失败返回 None（沿用旧值）
pub(crate) fn to_custom_tools(v: serde_json::Value) -> Option<Vec<exm_core::config::CustomTool>> {
    let parsed: Option<Vec<exm_core::config::CustomTool>> = match v {
        serde_json::Value::Array(_) => serde_json::from_value(v).ok(),
        serde_json::Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                Some(Vec::new())
            } else {
                serde_json::from_str(t).ok()
            }
        }
        _ => None,
    };
    parsed.map(|list| {
        list.into_iter()
            .filter(|c| c.valid() && !c.target.trim().is_empty())
            .collect()
    })
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialHooks {
    #[serde(default)]
    pre_tool: Option<serde_json::Value>,
    #[serde(default)]
    post_tool: Option<serde_json::Value>,
    #[serde(default)]
    on_run_end: Option<serde_json::Value>,
}

/// 钩子字段归一：接受字符串（逗号分隔）或数组；None = 沿用旧值
pub(crate) fn to_hook_list(v: Option<serde_json::Value>) -> Option<Vec<String>> {
    match v? {
        serde_json::Value::String(s) => Some(
            s.split(',')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect(),
        ),
        serde_json::Value::Array(a) => Some(
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect(),
        ),
        _ => None,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialSecurity {
    #[serde(default)]
    sanitize_rules: Option<PartialSanitizeRules>,
    #[serde(default)]
    exec_approval: Option<String>,
    /// 命令前缀白名单：接受「逗号分隔字符串」或「字符串数组」两种形态（schema 下发 string，设置页文本框直存）
    #[serde(default)]
    exec_allowlist: Option<serde_json::Value>,
    #[serde(default)]
    auth_key: Option<String>,
    #[serde(default)]
    terminal_timeout_secs: Option<u32>,
    #[serde(default)]
    tool_output_spill_chars: Option<usize>,
    #[serde(default)]
    approval_wait_secs: Option<u64>,
    chat_max_steps: Option<usize>,
    context_budget_ratio: Option<f64>,
    /// 消毒规则开关（inbound-sanitization）：缺省沿用现值
    #[serde(default)]
    sanitize_fake_system_prompt: Option<bool>,
    #[serde(default)]
    sanitize_hijack_directive: Option<bool>,
    #[serde(default)]
    sanitize_fake_tool_result: Option<bool>,
    #[serde(default)]
    sanitize_hidden_unicode: Option<bool>,
    /// 执行身份约束（Linux）：缺省沿用现值
    #[serde(default)]
    exec_user: Option<String>,
    #[serde(default)]
    exec_home: Option<String>,
    /// 工具调用预算三值（agent-budget-audit）：缺省沿用现值
    #[serde(default)]
    tool_call_budget: Option<exm_core::config::ToolCallBudget>,
}

/// Computer Use（设置页）：部分更新语义——缺省字段沿用旧值
#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialComputer {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    approval: Option<bool>,
    #[serde(default)]
    max_edge: Option<u32>,
    #[serde(default)]
    action_interval_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialAutomation {
    #[serde(default)]
    heartbeat_enabled: Option<bool>,
    #[serde(default)]
    heartbeat_interval_minutes: Option<u32>,
    #[serde(default)]
    heartbeat_prompt: Option<String>,
    #[serde(default)]
    heartbeat_agent: Option<String>,
    #[serde(default)]
    auto_adapt: Option<bool>,
    #[serde(default)]
    unit_max_steps: Option<usize>,
    #[serde(default)]
    auto_agent_interval_minutes: Option<u32>,
    #[serde(default)]
    auto_agent_max_steps: Option<usize>,
    #[serde(default)]
    auto_agent_backoff_max: Option<u32>,
    #[serde(default)]
    meta_interval_min: Option<u32>,
    #[serde(default)]
    flow_idle_days: Option<u32>,
    #[serde(default)]
    memory_digest_min_turns: Option<usize>,
    #[serde(default)]
    timezone: Option<String>,
    #[serde(default)]
    goal_continue_interval_minutes: Option<u32>,
    #[serde(default)]
    goal_continue_max_steps: Option<usize>,
    #[serde(default)]
    goal_continue_max_rounds: Option<usize>,
    #[serde(default)]
    goal_continue_round_timeout_secs: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialMemory {
    #[serde(default)]
    auto_decay: Option<bool>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    recall_limit: Option<usize>,
    #[serde(default)]
    half_life_days: Option<f64>,
    #[serde(default)]
    semantic_model: Option<String>,
    /// memory.md 字数上限（超限触发 AI 自主压缩；0 = 恢复默认 5000）
    #[serde(default)]
    md_max_chars: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PartialLlm {
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

pub(crate) async fn put_config(
    State(st): State<AppState>,
    Json(body): Json<ConfigBody>,
) -> impl IntoResponse {
    let current = st.core.config();
    put_config_from_snapshot(st, body, current).await
}

/// 合并与提交共享原入站快照；不在锁竞争后用新配置为旧授权重新签名。
async fn put_config_from_snapshot(
    st: AppState,
    body: ConfigBody,
    current: Arc<ExmConfig>,
) -> axum::response::Response {
    let partial = body.llm.unwrap_or(PartialLlm {
        base_url: None,
        api_key: None,
        model: None,
    });
    let api_key = match partial.api_key.as_deref() {
        Some("***已配置***") | None => current.llm.api_key.clone(),
        Some(v) if v.trim().is_empty() => current.llm.api_key.clone(),
        Some(v) => v.to_string(),
    };
    let mem = body.memory.unwrap_or(PartialMemory {
        auto_decay: None,
        enabled: None,
        recall_limit: None,
        half_life_days: None,
        semantic_model: None,
        md_max_chars: None,
    });
    let sec = body.security.unwrap_or(PartialSecurity {
        sanitize_rules: None,
        exec_approval: None,
        exec_allowlist: None,
        auth_key: None,
        terminal_timeout_secs: None,
        tool_output_spill_chars: None,
        approval_wait_secs: None,
        chat_max_steps: None,
        context_budget_ratio: None,
        sanitize_fake_system_prompt: None,
        sanitize_hijack_directive: None,
        sanitize_fake_tool_result: None,
        sanitize_hidden_unicode: None,
        exec_user: None,
        exec_home: None,
        tool_call_budget: None,
    });
    let computer = body.computer.clone().unwrap_or(PartialComputer {
        enabled: None,
        approval: None,
        max_edge: None,
        action_interval_ms: None,
    });
    let auto = body.automation.unwrap_or(PartialAutomation {
        heartbeat_enabled: None,
        heartbeat_interval_minutes: None,
        heartbeat_prompt: None,
        heartbeat_agent: None,
        auto_adapt: None,
        unit_max_steps: None,
        auto_agent_interval_minutes: None,
        auto_agent_max_steps: None,
        auto_agent_backoff_max: None,
        meta_interval_min: None,
        flow_idle_days: None,
        memory_digest_min_turns: None,
        timezone: None,
        goal_continue_interval_minutes: None,
        goal_continue_max_steps: None,
        goal_continue_max_rounds: None,
        goal_continue_round_timeout_secs: None,
    });
    let sec_search = body.search.clone();
    let sec_hooks = body.hooks.clone();
    // 搜索 API Key 三态语义（与 auth_key 一致）：掩码/缺省 = 沿用旧值；显式空串 = 清除；明文 = 新值
    // 多后端（search-aggregation）：backends 透传（缺省 = 沿用旧值）；旧平铺字段仍可写入（backends 为空时生效）
    let search = match sec_search {
        None => current.search.clone(),
        Some(s) => {
            let backends = if s.backends.is_empty() {
                current.search.backends.clone()
            } else {
                s.backends
                    .into_iter()
                    .map(|mut b| {
                        b.api_key = match b.api_key.trim() {
                            "" => String::new(),
                            "***已配置***" => String::new(), // 后端级掩码无法回查旧值：置空待用户重填
                            other => other.to_string(),
                        };
                        b.provider = b.provider.trim().to_string();
                        b.endpoint = b.endpoint.trim().to_string();
                        b
                    })
                    .collect()
            };
            exm_core::config::SearchConfig {
                backends,
                provider: s.provider.trim().to_string(),
                endpoint: s.endpoint.trim().to_string(),
                api_key: match s.api_key.trim() {
                    "" => String::new(),
                    "***已配置***" => current.search.api_key.clone(),
                    other => other.to_string(),
                },
                max_results: s.max_results.clamp(1, 20),
                content_fetch_n: s.content_fetch_n.clamp(0, 5),
                proactive: s.proactive,
            }
        }
    };
    let hooks = match sec_hooks {
        None => current.hooks.clone(),
        Some(h) => {
            let mut next = current.hooks.clone();
            if let Some(v) = to_hook_list(h.pre_tool) {
                next.pre_tool = v;
            }
            if let Some(v) = to_hook_list(h.post_tool) {
                next.post_tool = v;
            }
            if let Some(v) = to_hook_list(h.on_run_end) {
                next.on_run_end = v;
            }
            next
        }
    };
    let sandbox = body
        .sandbox
        .clone()
        .unwrap_or_else(|| current.sandbox.clone());
    let browser = body
        .browser
        .clone()
        .unwrap_or_else(|| current.browser.clone());
    // 自定义工具：数组或 JSON 字符串；非法 JSON 保留旧清单（设置页文本框手滑不至于清空工具面）
    let tools = match &body.tools {
        None => current.tools.clone(),
        Some(pt) => match pt.custom.clone() {
            Some(v) => match to_custom_tools(v) {
                Some(list) => exm_core::config::ToolsConfig { custom: list },
                None => current.tools.clone(),
            },
            None => current.tools.clone(),
        },
    };
    let compaction = body.compaction.unwrap_or_default();
    let knowledge = body.knowledge.unwrap_or_default();
    let sanitize = sec.sanitize_rules.unwrap_or_default();
    let mut next = ExmConfig {
        compaction: exm_core::config::CompactionConfig {
            trigger_ratio: compaction
                .trigger_ratio
                .filter(|v| (0.0..=0.95).contains(v))
                .unwrap_or(current.compaction.trigger_ratio),
        },
        knowledge_inject_top_k: knowledge
            .inject_top_k
            .unwrap_or(current.knowledge_inject_top_k)
            .min(10),
        knowledge_inject_max_chars: knowledge
            .inject_max_chars
            .unwrap_or(current.knowledge_inject_max_chars)
            .clamp(100, 2000),
        memory_auto_decay: mem.auto_decay.unwrap_or(current.memory_auto_decay),
        llm: LlmConfig {
            base_url: partial
                .base_url
                .unwrap_or_else(|| current.llm.base_url.clone()),
            api_key,
            api_keys: current.llm.api_keys.clone(),
            api_format: current.llm.api_format.clone(),
            client_identity: current.llm.client_identity.clone(),
            model: partial.model.unwrap_or_else(|| current.llm.model.clone()),
        },
        max_concurrency: body.max_concurrency.unwrap_or(current.max_concurrency),
        max_session_tokens: body
            .max_session_tokens
            .unwrap_or(current.max_session_tokens),
        memory_md_max_chars: mem.md_max_chars.unwrap_or(current.memory_md_max_chars),
        memory_enabled: mem.enabled.unwrap_or(current.memory_enabled),
        memory_recall_limit: mem.recall_limit.unwrap_or(current.memory_recall_limit),
        memory_half_life_days: mem.half_life_days.unwrap_or(current.memory_half_life_days),
        memory_semantic_model: mem
            .semantic_model
            .unwrap_or_else(|| current.memory_semantic_model.clone()),
        use_mock: false,
        security: exm_core::config::SecurityConfig {
            exec_approval: sec
                .exec_approval
                .unwrap_or_else(|| current.security.exec_approval.clone()),
            // 白名单：逗号分隔字符串 / 字符串数组双形态归一（设置页 schema kind=string）
            exec_allowlist: to_hook_list(sec.exec_allowlist)
                .unwrap_or_else(|| current.security.exec_allowlist.clone()),
            // 掩码/缺省 = 沿用旧密钥；显式空串 = 清除（回到免鉴权）
            auth_key: match sec.auth_key.as_deref() {
                Some("***已配置***") => current.security.auth_key.clone(),
                Some(k) => k.trim().to_string(),
                None => current.security.auth_key.clone(),
            },
            terminal_timeout_secs: sec
                .terminal_timeout_secs
                .unwrap_or(current.security.terminal_timeout_secs),
            tool_output_spill_chars: sec
                .tool_output_spill_chars
                .unwrap_or(current.security.tool_output_spill_chars),
            approval_wait_secs: sec
                .approval_wait_secs
                .unwrap_or(current.security.approval_wait_secs),
            chat_max_steps: sec
                .chat_max_steps
                .filter(|v| *v > 0)
                .unwrap_or(current.security.chat_max_steps),
            context_budget_ratio: sec
                .context_budget_ratio
                .filter(|v| (0.5..=1.0).contains(v))
                .unwrap_or(current.security.context_budget_ratio),
            // 首启引导提醒：不由设置页改写（专属端点 auth/dismiss 控制）
            key_setup_dismissed: current.security.key_setup_dismissed,
            // 消毒规则开关：单项可关（设置页安全区）；请求未带 = 沿用现值
            sanitize_rules: exm_core::config::SanitizeRuleConfig {
                fake_system_prompt: sec
                    .sanitize_fake_system_prompt
                    .or(sanitize.fake_system_prompt)
                    .unwrap_or(current.security.sanitize_rules.fake_system_prompt),
                hijack_directive: sec
                    .sanitize_hijack_directive
                    .or(sanitize.hijack_directive)
                    .unwrap_or(current.security.sanitize_rules.hijack_directive),
                fake_tool_result: sec
                    .sanitize_fake_tool_result
                    .or(sanitize.fake_tool_result)
                    .unwrap_or(current.security.sanitize_rules.fake_tool_result),
                hidden_unicode: sec
                    .sanitize_hidden_unicode
                    .or(sanitize.hidden_unicode)
                    .unwrap_or(current.security.sanitize_rules.hidden_unicode),
            },
            // 执行身份约束（Linux）：请求未带 = 沿用现值
            exec_user: sec
                .exec_user
                .clone()
                .unwrap_or_else(|| current.security.exec_user.clone()),
            exec_home: sec
                .exec_home
                .clone()
                .unwrap_or_else(|| current.security.exec_home.clone()),
            // 工具调用预算三值（agent-budget-audit）：缺省沿用现值
            tool_call_budget: sec
                .tool_call_budget
                .unwrap_or(current.security.tool_call_budget),
        },
        computer: exm_core::config::ComputerUseConfig {
            enabled: computer.enabled.unwrap_or(current.computer.enabled),
            approval: computer.approval.unwrap_or(current.computer.approval),
            max_edge: computer.max_edge.unwrap_or(current.computer.max_edge),
            action_interval_ms: computer
                .action_interval_ms
                .unwrap_or(current.computer.action_interval_ms),
        },
        automation: exm_core::config::AutomationConfig {
            heartbeat_enabled: auto
                .heartbeat_enabled
                .unwrap_or(current.automation.heartbeat_enabled),
            heartbeat_interval_minutes: auto
                .heartbeat_interval_minutes
                .unwrap_or(current.automation.heartbeat_interval_minutes),
            heartbeat_prompt: auto
                .heartbeat_prompt
                .unwrap_or_else(|| current.automation.heartbeat_prompt.clone()),
            // 个体目标：显式空串 = 清除（回到全局巡检）；缺省 = 沿用旧值
            heartbeat_agent: match auto.heartbeat_agent {
                Some(s) => {
                    let t = s.trim().to_string();
                    if t.is_empty() {
                        None
                    } else {
                        Some(t)
                    }
                }
                None => current.automation.heartbeat_agent.clone(),
            },
            auto_adapt: auto.auto_adapt.unwrap_or(current.automation.auto_adapt),
            unit_max_steps: auto
                .unit_max_steps
                .unwrap_or(current.automation.unit_max_steps),
            auto_agent_interval_minutes: auto
                .auto_agent_interval_minutes
                .unwrap_or(current.automation.auto_agent_interval_minutes),
            auto_agent_max_steps: auto
                .auto_agent_max_steps
                .unwrap_or(current.automation.auto_agent_max_steps),
            auto_agent_backoff_max: auto
                .auto_agent_backoff_max
                .unwrap_or(current.automation.auto_agent_backoff_max),
            meta_interval_min: auto
                .meta_interval_min
                .unwrap_or(current.automation.meta_interval_min),
            // 闲置流会话归档（session-management）：0 = 关；缺省沿用现值
            flow_idle_days: auto
                .flow_idle_days
                .unwrap_or(current.automation.flow_idle_days),
            memory_digest_min_turns: auto
                .memory_digest_min_turns
                .unwrap_or(current.automation.memory_digest_min_turns),
            // cron 时区：显式空串 = 回落 UTC；缺省 = 沿用现值
            timezone: auto
                .timezone
                .clone()
                .unwrap_or_else(|| current.automation.timezone.clone()),
            goal_continue_interval_minutes: auto
                .goal_continue_interval_minutes
                .unwrap_or(current.automation.goal_continue_interval_minutes),
            goal_continue_max_steps: auto
                .goal_continue_max_steps
                .unwrap_or(current.automation.goal_continue_max_steps),
            goal_continue_max_rounds: auto
                .goal_continue_max_rounds
                .unwrap_or(current.automation.goal_continue_max_rounds),
            goal_continue_round_timeout_secs: auto
                .goal_continue_round_timeout_secs
                .unwrap_or(current.automation.goal_continue_round_timeout_secs),
        },
        search,
        hooks,
        sandbox,
        browser,
        tools,
        trash: {
            let t = body.trash.clone().unwrap_or_default();
            exm_core::config::TrashConfig {
                // 0 = 恢复默认（与设置页「留空回默认」口径一致）
                retention_days: t
                    .retention_days
                    .filter(|v| *v > 0)
                    .unwrap_or(current.trash.retention_days),
                max_bytes: t
                    .max_bytes
                    .filter(|v| *v > 0)
                    .unwrap_or(current.trash.max_bytes),
            }
        },
        experiments: {
            let e = body.experiments.clone().unwrap_or_default();
            let mut experiments = current.experiments.clone();
            experiments.connection_fabric =
                match e.connection_fabric {
                    Some(patch) => match current.experiments.connection_fabric.patched(&patch) {
                        Ok(config) => config,
                        Err(_) => return (
                            StatusCode::BAD_REQUEST,
                            Json(
                                json!({ "error": "connectionFabric 配置字段、类型或资源上限无效" }),
                            ),
                        )
                            .into_response(),
                    },
                    None => current.experiments.connection_fabric.clone(),
                };
            experiments.dynamic_compaction = e
                .dynamic_compaction
                .unwrap_or(current.experiments.dynamic_compaction);
            experiments.context_pruning = e
                .context_pruning
                .unwrap_or(current.experiments.context_pruning);
            experiments.context_pruning_limits = e
                .context_pruning_limits
                .unwrap_or_default()
                .merge(&current.experiments.context_pruning_limits);
            experiments.instruction_memory = e
                .instruction_memory
                .unwrap_or(current.experiments.instruction_memory);
            experiments.instruction_memory_limits = e
                .instruction_memory_limits
                .unwrap_or_default()
                .merge(&current.experiments.instruction_memory_limits);
            experiments.group_shared_context = e
                .group_shared_context
                .unwrap_or(current.experiments.group_shared_context);
            experiments.llm_driven_memory = e
                .llm_driven_memory
                .unwrap_or(current.experiments.llm_driven_memory);
            experiments.sliding_context_window = e
                .sliding_context_window
                .unwrap_or(current.experiments.sliding_context_window);
            experiments.super_agent = e.super_agent.unwrap_or(current.experiments.super_agent);
            experiments.auto_agent = e.auto_agent.unwrap_or(current.experiments.auto_agent);
            experiments.meta_agent = e.meta_agent.unwrap_or(current.experiments.meta_agent);
            experiments.auto_memory_digest = e
                .auto_memory_digest
                .unwrap_or(current.experiments.auto_memory_digest);
            experiments.device_connectivity = match e.device_connectivity {
                    Some(patch) => match current.experiments.device_connectivity.patched(&patch) {
                        Ok(config) => config,
                        Err(_) => return (StatusCode::BAD_REQUEST, Json(json!({"code":"device_config_invalid",
                            "error":"deviceConnectivity 配置字段、类型或资源上限无效；原配置未修改"}))).into_response(),
                    },
                    None => current.experiments.device_connectivity.clone(),
                };
            experiments
        },
        // 五组补链（此前 put 不接收：设置页保存被静默丢弃）
        identity: {
            let i = body.identity.clone().unwrap_or_default();
            exm_core::config::IdentityConfig {
                identity_required: i
                    .identity_required
                    .unwrap_or(current.identity.identity_required),
                pairing_ttl_secs: i
                    .pairing_ttl_secs
                    .filter(|v| *v > 0)
                    .unwrap_or(current.identity.pairing_ttl_secs),
                pairing_max_failures: i
                    .pairing_max_failures
                    .unwrap_or(current.identity.pairing_max_failures),
                pairing_lockout_secs: i
                    .pairing_lockout_secs
                    .filter(|v| *v > 0)
                    .unwrap_or(current.identity.pairing_lockout_secs),
                group_gate_default: i
                    .group_gate_default
                    .unwrap_or(current.identity.group_gate_default),
            }
        },
        limits: {
            let l = body.limits.clone().unwrap_or_default();
            exm_core::config::LimitsConfig {
                enabled: l.enabled.unwrap_or(current.limits.enabled),
                window_secs: l
                    .window_secs
                    .filter(|v| *v > 0)
                    .unwrap_or(current.limits.window_secs),
                max_requests: l.max_requests.unwrap_or(current.limits.max_requests),
                quota_period: l
                    .quota_period
                    .filter(|p| ["daily", "weekly", "monthly"].contains(&p.as_str()))
                    .unwrap_or_else(|| current.limits.quota_period.clone()),
                quota_tokens: l.quota_tokens.unwrap_or(current.limits.quota_tokens),
                quota_requests: l.quota_requests.unwrap_or(current.limits.quota_requests),
                quota_running_policy: l
                    .quota_running_policy
                    .filter(|p| ["finish", "interrupt"].contains(&p.as_str()))
                    .unwrap_or_else(|| current.limits.quota_running_policy.clone()),
            }
        },
        triggers: {
            let t = body.triggers.clone().unwrap_or_default();
            exm_core::config::TriggersConfig {
                file_watch: match t.file_watch {
                    Some(fw) => {
                        let cur = current.triggers.file_watch.clone();
                        exm_core::config::FileWatchConfig {
                            enabled: fw.enabled.unwrap_or(cur.enabled),
                            debounce_ms: fw
                                .debounce_ms
                                .filter(|v| *v > 0)
                                .unwrap_or(cur.debounce_ms),
                            exclude: to_hook_list(fw.exclude).unwrap_or(cur.exclude),
                        }
                    }
                    None => current.triggers.file_watch.clone(),
                },
                event_webhook: match t.event_webhook {
                    Some(ew) => {
                        let cur = current.triggers.event_webhook.clone();
                        exm_core::config::EventWebhookConfig {
                            enabled: ew.enabled.unwrap_or(cur.enabled),
                            // 掩码 = 沿用旧密钥；显式空串 = 清除
                            secret: match ew.secret.as_deref() {
                                Some("***已配置***") => cur.secret,
                                Some(s) => s.trim().to_string(),
                                None => cur.secret,
                            },
                        }
                    }
                    None => current.triggers.event_webhook.clone(),
                },
            }
        },
        mcp_serve: {
            let m = body.mcp_serve.clone().unwrap_or_default();
            let cur = current.mcp_serve.clone();
            exm_core::config::McpServeConfig {
                enabled: m.enabled.unwrap_or(cur.enabled),
                http_path: {
                    let p = m.http_path.unwrap_or_else(|| cur.http_path.clone());
                    let p = p.trim().to_string();
                    if p.is_empty() {
                        "/mcp".to_string()
                    } else {
                        p
                    }
                },
                allowed_groups: to_hook_list(m.allowed_groups).unwrap_or(cur.allowed_groups),
                allowed_sessions: cur.allowed_sessions,
                allowed_tools: to_hook_list(m.allowed_tools).unwrap_or(cur.allowed_tools),
            }
        },
        notify: {
            let n = body.notify.clone().unwrap_or_default();
            exm_core::config::NotifyConfig {
                enabled: n.enabled.unwrap_or(current.notify.enabled),
                max_chars: n
                    .max_chars
                    .filter(|v| *v > 0)
                    .unwrap_or(current.notify.max_chars),
            }
        },
        ..(*current).clone()
    };
    // 测试替身状态由运行期/环境决定，配置载荷不改变它（设置页的 llm 修改只在"真实通道"语义内生效）
    next.use_mock = st.core.is_mock() || exm_core::config::mock_enabled_from_env();
    // 在修改运行期密钥池或档案前拒绝冲突，不能出现保存失败但旧有效配置已被局部改写。
    if let Err(error) = next.experiments.validate_context_policy() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"code":"context_policy_invalid","error":error.to_string()})),
        )
            .into_response();
    }
    // 设置页对 llm 的修改同步回生效档案（避免档案切换时被旧值回退）。
    // Key 池污染修复：运行时池可能是「activate 时池空补主 Key」的产物（Key 轮换需要
    // 非空池），整体回写会把主 Key 复制进档案池（曾致 pb9a743 档案主 Key == 池[0]）。
    // 回写时剔除「与主 Key 同串且来自运行时补位」的键：档案池本身为空时只回写主 Key
    // 与空池，运行时补位键不落档案。
    if let Some(slot) = next
        .llm_profiles
        .iter_mut()
        .find(|p| p.id == next.active_profile)
    {
        let profile_pool_was_empty = slot.api_keys.iter().all(|k| k.trim().is_empty());
        let mut runtime_pool = next.llm.api_keys.clone();
        if profile_pool_was_empty && runtime_pool.len() == 1 && runtime_pool[0] == next.llm.api_key
        {
            // 运行时池只是主 Key 补位：档案池保持空（激活/加载时会再补位，不丢功能）
            runtime_pool.clear();
        }
        slot.base_url = next.llm.base_url.clone();
        slot.api_key = next.llm.api_key.clone();
        slot.api_keys = runtime_pool;
        slot.model = next.llm.model.clone();
    }

    match st.core.apply_config_async_if_current(&current, next).await {
        Ok(_) => Json(json!({ "ok": true, "mock": st.core.is_mock() })).into_response(),
        Err(error) if error.downcast_ref::<exm_core::device::DeviceError>().is_some_and(|error|
            error.category == exm_core::device::DeviceErrorCategory::CommitUnconfirmed) => {
            let request = error.downcast_ref::<exm_core::device::DeviceError>().and_then(|error| error.request_id.clone());
            (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"ok":false,"code":"device_commit_unconfirmed",
                "requestId":request,"commitUnconfirmed":true,"replayAllowed":false,"retryAutomatically":false,
                "error":"设备配置或连接回收待核验；不重放、不以重新保存冒充关闭成功，请按离线恢复流程核验"}))).into_response()
        }
        Err(error) if error.is::<exm_core::ConfigRevisionConflict>() => (
            StatusCode::CONFLICT,
            Json(json!({"ok":false,"code":"config_revision_conflict","commitUnconfirmed":false,
                "retryAutomatically":false,"replayAllowed":false,
                "error":"配置或设备授权已被另一个管理动作更新；本次未保存，保留草稿，显式重读后重新确认"})),
        ).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

// ---------------------------------------------------------------- 记忆系统

pub(crate) async fn get_config_schema() -> impl IntoResponse {
    Json(exm_core::config_schema::config_schema())
}

/// 消毒命中统计（inbound-sanitization 设置页可见性）：模式 → 计数（进程级）
pub(crate) async fn get_sanitize_stats() -> impl IntoResponse {
    let stats = crate::sanitize::finding_snapshot()
        .into_iter()
        .map(|(pattern, count)| serde_json::json!({ "pattern": pattern, "count": count }))
        .collect::<Vec<_>>();
    Json(serde_json::json!({ "stats": stats }))
}

#[cfg(test)]
#[path = "config_admin_device_tests.rs"]
mod device_config_tests;
