//! MCP 的短持有注册表、会话/项目连接租约与配置失效。取消不会触碰其他会话。

use super::*;
use std::path::{Path, PathBuf};
use tokio::sync::{watch, Mutex as AsyncMutex};

const MAX_CONNECTIONS: usize = 64;

#[derive(Clone, PartialEq, Eq, Hash)]
struct ScopeKey {
    owner: Option<String>,
    workspace: PathBuf,
}

struct ConnectionEntry {
    config: McpServerConfig,
    policy: McpProcessPolicy,
    connection: AsyncMutex<Option<McpConnection>>,
    retired: watch::Sender<bool>,
}

impl ConnectionEntry {
    fn new(config: McpServerConfig, policy: McpProcessPolicy) -> Self {
        Self {
            config,
            policy,
            connection: AsyncMutex::new(None),
            retired: watch::channel(false).0,
        }
    }

    fn retire(&self) {
        self.retired.send_replace(true);
    }

    async fn run<T, F>(
        &self,
        owner: Option<&str>,
        operation: F,
    ) -> anyhow::Result<(T, Vec<ToolSpec>)>
    where
        T: Send,
        F: for<'a> FnOnce(&'a mut McpConnection) -> futures_util::future::BoxFuture<'a, T> + Send,
    {
        let cancel = owner.and_then(crate::round_trace::subscribe_cancel);
        let timeout = std::time::Duration::from_secs(if self.config.call_timeout_secs == 0 {
            60
        } else {
            self.config.call_timeout_secs
        });
        let mut slot = tokio::select! {
            biased;
            _ = wait_retired(self.retired.subscribe()) => anyhow::bail!("MCP 配置已改变或服务器已停用"),
            _ = crate::round_trace::wait_for_cancel(cancel.clone()) => anyhow::bail!("MCP 调用已取消"),
            slot = tokio::time::timeout(timeout, self.connection.lock()) => slot.map_err(|_| anyhow::anyhow!("等待 MCP 连接超时"))?,
        };
        // 执行期间把连接从池槽位取走。外层 future 被丢弃时局部所有者会清理进程树，
        // 而不是把半截 RPC 留在池里，伪装成仍可复用的连接。
        let mut connection = slot
            .take()
            .unwrap_or_else(|| McpConnection::new(self.config.clone(), self.policy.clone()));
        let outcome = tokio::select! {
            biased;
            _ = wait_retired(self.retired.subscribe()) => Err(anyhow::anyhow!("MCP 配置已改变或服务器已停用")),
            _ = crate::round_trace::wait_for_cancel(cancel.clone()) => Err(anyhow::anyhow!("MCP 调用已取消")),
            result = operation(&mut connection) => Ok(result),
        };
        if *self.retired.borrow()
            || cancel.as_ref().is_some_and(|cancel| *cancel.borrow())
            || outcome.is_err()
        {
            connection.disconnect().await?;
            return Err(outcome
                .err()
                .unwrap_or_else(|| anyhow::anyhow!("MCP 调用已取消或配置已失效")));
        }
        let tools = connection.tool_snapshot();
        *slot = Some(connection);
        Ok((outcome?, tools))
    }
}

async fn wait_retired(mut retired: watch::Receiver<bool>) {
    let _ = retired.wait_for(|retired| *retired).await;
}

struct Server {
    config: McpServerConfig,
    tools: Vec<ToolSpec>,
    connections: HashMap<ScopeKey, Arc<ConnectionEntry>>,
}

struct RegistryState {
    policy: McpProcessPolicy,
    servers: HashMap<String, Server>,
    closed: bool,
}

/// 清单全局缓存，执行连接按服务器 × 会话 × 已绑定项目隔离。
/// 注册表锁从不跨 await；每个连接在可取消的独立租约内串行使用。
pub struct McpRegistry {
    state: Mutex<RegistryState>,
}

pub(crate) struct McpSessionGuard {
    registry: Arc<McpRegistry>,
    owner: String,
}

impl Drop for McpSessionGuard {
    fn drop(&mut self) {
        self.registry.close_session(&self.owner);
    }
}

impl Default for McpRegistry {
    fn default() -> Self {
        Self {
            state: Mutex::new(RegistryState {
                policy: McpProcessPolicy::default(),
                servers: HashMap::new(),
                closed: false,
            }),
        }
    }
}

impl McpRegistry {
    pub fn shared() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn session_guard(self: &Arc<Self>, owner: &str) -> McpSessionGuard {
        McpSessionGuard {
            registry: self.clone(),
            owner: owner.into(),
        }
    }

    pub(crate) fn set_process_policy(
        &self,
        root: &Path,
        security: &crate::config::SecurityConfig,
        sandbox: &crate::config::SandboxConfig,
    ) {
        let policy = McpProcessPolicy {
            workspace: root.to_path_buf(),
            security: security.clone(),
            sandbox: sandbox.clone(),
            owner: "registry-discovery".into(),
        };
        let mut state = self.state.lock();
        if !state.policy.same_configuration(&policy) {
            for server in state.servers.values_mut() {
                for (_, entry) in server.connections.drain() {
                    entry.retire();
                }
            }
            state.policy = policy;
        }
    }

    /// 配置更新包括 env、ACL、超时。忙碌连接也立即失效，不能靠旧 Arc 恢复停用服务。
    pub fn configure(&self, servers: &[McpServerConfig]) {
        let mut state = self.state.lock();
        if state.closed {
            return;
        }
        let mut old = std::mem::take(&mut state.servers);
        for config in servers.iter().filter(|config| config.enabled) {
            let previous = old.remove(&config.id);
            let server = if previous
                .as_ref()
                .is_some_and(|server| server.config == *config)
            {
                previous.unwrap()
            } else {
                let mut tools = Vec::new();
                if let Some(previous) = previous {
                    if previous.config.command == config.command
                        && previous.config.args == config.args
                        && previous.config.env == config.env
                        && previous.config.transport == config.transport
                        && previous.config.url == config.url
                    {
                        tools = previous.tools;
                    }
                    for entry in previous.connections.into_values() {
                        entry.retire();
                    }
                }
                Server {
                    config: config.clone(),
                    tools,
                    connections: HashMap::new(),
                }
            };
            state.servers.insert(config.id.clone(), server);
        }
        for server in old.into_values() {
            for entry in server.connections.into_values() {
                entry.retire();
            }
        }
    }

    fn entry(
        &self,
        id: &str,
        owner: Option<&str>,
        workspace: Option<&Path>,
    ) -> anyhow::Result<(ScopeKey, Arc<ConnectionEntry>)> {
        let mut state = self.state.lock();
        anyhow::ensure!(!state.closed, "MCP 注册表已关闭");
        let mut policy = state.policy.clone();
        if let Some(workspace) = workspace {
            policy.workspace = workspace.to_path_buf();
        }
        policy.workspace = crate::workspace::pinned(
            policy
                .workspace
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("MCP 项目路径必须是 UTF-8"))?,
        )?;
        let key = ScopeKey {
            owner: owner.map(String::from),
            workspace: policy.workspace.clone(),
        };
        policy.owner = owner
            .map(|owner| format!("session:{owner}"))
            .unwrap_or_else(|| "discovery".into());
        if let Some(entry) = state
            .servers
            .get(id)
            .and_then(|server| server.connections.get(&key))
        {
            return Ok((key, entry.clone()));
        }
        if owner.is_some() {
            for server in state.servers.values_mut() {
                server.connections.retain(|other, entry| {
                    if other.owner == key.owner && other.workspace != key.workspace {
                        entry.retire();
                        false
                    } else {
                        true
                    }
                });
            }
        }
        let total: usize = state
            .servers
            .values()
            .map(|server| server.connections.len())
            .sum();
        anyhow::ensure!(
            total < MAX_CONNECTIONS,
            "MCP 连接数达到 64 项上限，请关闭不再使用的会话"
        );
        let server = state
            .servers
            .get_mut(id)
            .ok_or_else(|| anyhow::anyhow!("MCP 服务器已停用或不存在"))?;
        let entry = Arc::new(ConnectionEntry::new(server.config.clone(), policy));
        server.connections.insert(key.clone(), entry.clone());
        Ok((key, entry))
    }

    fn sync_snapshot(
        &self,
        id: &str,
        key: &ScopeKey,
        entry: &Arc<ConnectionEntry>,
        tools: Vec<ToolSpec>,
    ) {
        let mut state = self.state.lock();
        if let Some(server) = state.servers.get_mut(id) {
            if server
                .connections
                .get(key)
                .is_some_and(|current| Arc::ptr_eq(current, entry))
                && !*entry.retired.borrow()
            {
                server.tools = tools;
            }
        }
    }

    pub async fn refresh_all(&self) -> Vec<(String, anyhow::Result<usize>)> {
        let mut ids: Vec<_> = self.state.lock().servers.keys().cloned().collect();
        ids.sort();
        let mut results = Vec::new();
        for id in ids {
            let result = match self.entry(&id, None, None) {
                Ok((key, entry)) => {
                    let redactor = crate::tools::ToolRedactor::from_args(
                        &serde_json::json!({"env":entry.config.env}),
                    );
                    match entry
                        .run(None, |connection| Box::pin(connection.refresh_tools()))
                        .await
                    {
                        Ok((result, tools)) => {
                            self.sync_snapshot(&id, &key, &entry, tools);
                            result.map_err(|error| {
                                anyhow::anyhow!("{}", redactor.text(&error.to_string()))
                            })
                        }
                        Err(error) => Err(anyhow::anyhow!("{}", redactor.text(&error.to_string()))),
                    }
                }
                Err(error) => Err(error),
            };
            results.push((id, result));
        }
        results
    }

    pub fn tool_snapshot_for(&self, agent: &str) -> Vec<ToolSpec> {
        self.state
            .lock()
            .servers
            .values()
            .filter(|server| {
                server.config.allowed_agents.is_empty()
                    || server
                        .config
                        .allowed_agents
                        .iter()
                        .any(|allowed| allowed == agent)
            })
            .flat_map(|server| server.tools.clone())
            .collect()
    }

    pub fn declared_tool_names(&self) -> Vec<String> {
        self.state
            .lock()
            .servers
            .values()
            .flat_map(|server| server.tools.iter().map(|tool| tool.name.clone()))
            .collect()
    }

    pub async fn call(
        &self,
        name: &str,
        agent: &str,
        args: &serde_json::Value,
    ) -> Option<McpToolResult> {
        self.call_in_scope(name, agent, args, None, None).await
    }

    pub(crate) async fn call_scoped(
        &self,
        name: &str,
        agent: &str,
        args: &serde_json::Value,
        owner: &str,
        workspace: &Path,
    ) -> Option<McpToolResult> {
        self.call_in_scope(name, agent, args, Some(owner), Some(workspace))
            .await
    }

    async fn call_in_scope(
        &self,
        name: &str,
        agent: &str,
        args: &serde_json::Value,
        owner: Option<&str>,
        workspace: Option<&Path>,
    ) -> Option<McpToolResult> {
        let (id, tool) = name.strip_prefix("mcp:")?.split_once(':')?;
        let authorized = {
            let state = self.state.lock();
            let server = state.servers.get(id)?;
            server.config.allowed_agents.is_empty()
                || server
                    .config
                    .allowed_agents
                    .iter()
                    .any(|allowed| allowed == agent)
        };
        if !authorized {
            return Some(failure(format!("MCP 服务器 {id} 未对个体 {agent} 开放")));
        }
        let result = async {
            let (key, entry) = self.entry(id, owner, workspace)?;
            // 在拿到精确配置后再验证一次，避免 ACL 在查表和取租约之间已被收窄。
            anyhow::ensure!(
                entry.config.allowed_agents.is_empty()
                    || entry
                        .config
                        .allowed_agents
                        .iter()
                        .any(|allowed| allowed == agent),
                "MCP 当前授权已改变"
            );
            let (tool, args) = (tool.to_string(), args.clone());
            let redactor =
                crate::tools::ToolRedactor::from_args(&serde_json::json!({"env":entry.config.env}));
            let invoked = entry
                .run(owner, move |connection| {
                    Box::pin(async move { connection.call_tool(&tool, &args).await })
                })
                .await;
            let (mut result, tools) = match invoked {
                Ok(result) => result,
                Err(error) => return Ok(failure(redactor.text(&error.to_string()))),
            };
            result.text = redactor.text(&result.text);
            self.sync_snapshot(id, &key, &entry, tools);
            Ok::<_, anyhow::Error>(result)
        }
        .await;
        Some(result.unwrap_or_else(|error| failure(error.to_string())))
    }

    pub(crate) fn close_session(&self, owner: &str) {
        for server in self.state.lock().servers.values_mut() {
            server.connections.retain(|key, entry| {
                if key.owner.as_deref() == Some(owner) {
                    entry.retire();
                    false
                } else {
                    true
                }
            });
        }
    }

    pub async fn shutdown(&self) -> anyhow::Result<()> {
        let entries: Vec<_> = {
            let mut state = self.state.lock();
            state.closed = true;
            state
                .servers
                .drain()
                .flat_map(|(_, server)| server.connections.into_values())
                .collect()
        };
        for entry in &entries {
            entry.retire();
        }
        let results = tokio::time::timeout(
            std::time::Duration::from_secs(7),
            futures_util::future::join_all(entries.into_iter().map(|entry| async move {
                if let Some(mut connection) = entry.connection.lock().await.take() {
                    connection.disconnect().await?;
                }
                Ok::<_, anyhow::Error>(())
            })),
        )
        .await
        .map_err(|_| anyhow::anyhow!("MCP 进程清理超时，未确认回收"))?;
        for result in results {
            result?;
        }
        Ok(())
    }

    pub fn servers_brief(&self) -> Vec<serde_json::Value> {
        self.state.lock().servers.values().map(|server| {
            let config = &server.config;
            serde_json::json!({
                "id":config.id, "transport":config.transport, "url":config.url, "command":config.command,
                "enabled":config.enabled, "allowedAgents":config.allowed_agents,
                "tools":server.tools.iter().map(|tool| serde_json::json!({"name":tool.name, "description":tool.description})).collect::<Vec<_>>(),
                "resourcesReadable":server.tools.iter().any(|tool| tool.name.ends_with(":__resource__")),
                "promptsAvailable":server.tools.iter().any(|tool| tool.name.ends_with(":__prompt__")),
            })
        }).collect()
    }
}

fn failure(text: String) -> McpToolResult {
    McpToolResult {
        ok: false,
        text,
        images: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_limit_is_checked_without_starting_processes_and_closed_sessions_release_slots() {
        let registry = McpRegistry::default();
        registry.configure(&[McpServerConfig {
            id: "bounded".into(),
            transport: "stdio".into(),
            command: None,
            args: Vec::new(),
            env: HashMap::new(),
            url: None,
            allowed_agents: Vec::new(),
            enabled: true,
            call_timeout_secs: 1,
        }]);
        for index in 0..MAX_CONNECTIONS {
            assert!(registry
                .entry("bounded", Some(&format!("owner-{index}")), None)
                .is_ok());
        }
        assert!(registry.entry("bounded", Some("overflow"), None).is_err());
        registry.close_session("owner-0");
        assert!(registry.entry("bounded", Some("overflow"), None).is_ok());
        assert!(registry
            .state
            .lock()
            .servers
            .values()
            .flat_map(|server| server.connections.values())
            .all(|entry| entry.connection.try_lock().unwrap().is_none()));
    }
}
