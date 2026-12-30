//! Optional, replaceable tool catalog and executor.

use crate::{
    engine::{AgentToolExecutor, ToolExecutionKind},
    ToolCall, ToolSpec,
};
use async_trait::async_trait;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    sync::{Arc, RwLock},
};

#[async_trait]
pub trait AgentTool: Send + Sync {
    fn spec(&self) -> ToolSpec;

    fn execution_kind(&self) -> ToolExecutionKind {
        ToolExecutionKind::Mutating
    }

    async fn execute(&self, arguments: Value) -> anyhow::Result<Value>;
}

#[derive(Debug, thiserror::Error)]
pub enum ToolRegistryError {
    #[error("invalid tool name: {0}")]
    InvalidName(String),
    #[error("tool registry lock was poisoned")]
    LockPoisoned,
}

struct RegisteredTool {
    spec: ToolSpec,
    handler: Arc<dyn AgentTool>,
}

#[derive(Default)]
pub struct ToolRegistry {
    tools: RwLock<BTreeMap<String, RegisteredTool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register or replace a tool by name. Replacement is explicit and lets a
    /// product swap implementations without changing the engine.
    pub fn register(
        &self,
        tool: Arc<dyn AgentTool>,
    ) -> Result<Option<Arc<dyn AgentTool>>, ToolRegistryError> {
        let spec = tool.spec();
        let name = spec.name.clone();
        if name.is_empty()
            || name.len() > 128
            || !name.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':')
            })
        {
            return Err(ToolRegistryError::InvalidName(name));
        }
        let mut tools = self
            .tools
            .write()
            .map_err(|_| ToolRegistryError::LockPoisoned)?;
        Ok(tools
            .insert(
                name,
                RegisteredTool {
                    spec,
                    handler: tool,
                },
            )
            .map(|registered| registered.handler))
    }

    pub fn remove(&self, name: &str) -> Result<Option<Arc<dyn AgentTool>>, ToolRegistryError> {
        Ok(self
            .tools
            .write()
            .map_err(|_| ToolRegistryError::LockPoisoned)?
            .remove(name)
            .map(|registered| registered.handler))
    }

    pub fn specs(
        &self,
        enabled: Option<&HashSet<String>>,
    ) -> Result<Vec<ToolSpec>, ToolRegistryError> {
        let tools = self
            .tools
            .read()
            .map_err(|_| ToolRegistryError::LockPoisoned)?;
        Ok(tools
            .iter()
            .filter(|(name, _)| enabled.is_none_or(|enabled| enabled.contains(*name)))
            .map(|(_, tool)| tool.spec.clone())
            .collect())
    }

    pub fn executor(&self, enabled: HashSet<String>) -> RegistryExecutor<'_> {
        RegistryExecutor {
            registry: self,
            enabled,
        }
    }

    pub fn executor_all(&self) -> Result<RegistryExecutor<'_>, ToolRegistryError> {
        let enabled = self
            .tools
            .read()
            .map_err(|_| ToolRegistryError::LockPoisoned)?
            .keys()
            .cloned()
            .collect();
        Ok(self.executor(enabled))
    }

    pub fn contains(&self, name: &str) -> Result<bool, ToolRegistryError> {
        Ok(self
            .tools
            .read()
            .map_err(|_| ToolRegistryError::LockPoisoned)?
            .contains_key(name))
    }

    pub fn execution_kind(
        &self,
        name: &str,
    ) -> Result<Option<ToolExecutionKind>, ToolRegistryError> {
        Ok(self
            .tools
            .read()
            .map_err(|_| ToolRegistryError::LockPoisoned)?
            .get(name)
            .map(|tool| tool.handler.execution_kind()))
    }

    fn get(&self, name: &str, enabled: &HashSet<String>) -> anyhow::Result<Arc<dyn AgentTool>> {
        anyhow::ensure!(enabled.contains(name), "tool is disabled for this run");
        self.tools
            .read()
            .map_err(|_| anyhow::anyhow!(ToolRegistryError::LockPoisoned))?
            .get(name)
            .map(|registered| registered.handler.clone())
            .ok_or_else(|| anyhow::anyhow!("unknown tool: {name}"))
    }
}

pub struct RegistryExecutor<'a> {
    registry: &'a ToolRegistry,
    enabled: HashSet<String>,
}

#[async_trait]
impl AgentToolExecutor for RegistryExecutor<'_> {
    fn execution_kind(&self, tool_name: &str) -> ToolExecutionKind {
        self.registry
            .get(tool_name, &self.enabled)
            .map(|tool| tool.execution_kind())
            .unwrap_or(ToolExecutionKind::Mutating)
    }

    async fn execute(&self, call: ToolCall) -> anyhow::Result<Value> {
        let tool = self.registry.get(&call.name, &self.enabled)?;
        tool.execute(call.arguments).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct TestTool(&'static str, &'static str);

    #[async_trait]
    impl AgentTool for TestTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.0.into(),
                description: "fixture".into(),
                parameters: json!({"type":"object"}),
            }
        }

        fn execution_kind(&self) -> ToolExecutionKind {
            ToolExecutionKind::ReadOnly
        }

        async fn execute(&self, _arguments: Value) -> anyhow::Result<Value> {
            Ok(json!({"implementation":self.1}))
        }
    }

    #[tokio::test]
    async fn tool_implementations_can_be_replaced_and_disabled_per_run() {
        let registry = ToolRegistry::new();
        registry
            .register(Arc::new(TestTool("inspect", "first")))
            .unwrap();
        registry
            .register(Arc::new(TestTool("inspect", "replacement")))
            .unwrap();
        assert_eq!(registry.specs(None).unwrap().len(), 1);
        let executor = registry.executor(HashSet::from(["inspect".into()]));
        let result = executor
            .execute(ToolCall {
                id: "call".into(),
                name: "inspect".into(),
                arguments: json!({}),
            })
            .await
            .unwrap();
        assert_eq!(result["implementation"], "replacement");
        assert_eq!(
            executor.execution_kind("inspect"),
            ToolExecutionKind::ReadOnly
        );
        assert!(registry
            .executor(HashSet::new())
            .execute(ToolCall {
                id: "call".into(),
                name: "inspect".into(),
                arguments: json!({})
            })
            .await
            .is_err());
    }
}
