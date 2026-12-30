//! Replaceable prompt inputs. The engine itself does not inject mandatory
//! product-specific system text or tool instructions.

use crate::ToolSpec;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PromptFragment {
    pub id: String,
    pub content: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub order: i32,
}

fn default_enabled() -> bool {
    true
}

/// Prompt material is owned and configured by the product embedding the core.
/// An empty override is meaningful and can intentionally remove a default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct PromptConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub mode_prompts: BTreeMap<String, String>,
    #[serde(default)]
    pub fragments: Vec<PromptFragment>,
    #[serde(default)]
    pub tool_descriptions: BTreeMap<String, String>,
}

impl PromptConfig {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.fragments.len() > 128 {
            return Err("prompt configuration has too many fragments");
        }
        let mut ids = std::collections::HashSet::new();
        if self.fragments.iter().any(|fragment| {
            fragment.id.is_empty() || fragment.id.len() > 128 || !ids.insert(fragment.id.as_str())
        }) {
            return Err("prompt fragment IDs must be unique and non-empty");
        }
        let bytes = serde_json::to_vec(self).map_err(|_| "invalid prompt configuration")?;
        if bytes.len() > 512 * 1024 {
            return Err("prompt configuration exceeds 512 KiB");
        }
        Ok(())
    }

    pub fn system_prompt(&self, mode: &str, product_default: &str) -> String {
        let base = self
            .mode_prompts
            .get(mode)
            .or(self.system_prompt.as_ref())
            .map(String::as_str)
            .unwrap_or(product_default);
        let mut fragments: Vec<_> = self
            .fragments
            .iter()
            .filter(|fragment| fragment.enabled)
            .collect();
        fragments.sort_by(|left, right| {
            left.order
                .cmp(&right.order)
                .then_with(|| left.id.cmp(&right.id))
        });
        let mut result = base.to_owned();
        for fragment in fragments {
            if !fragment.content.is_empty() {
                result.push_str("\n\n");
                result.push_str(&fragment.content);
            }
        }
        result
    }

    pub fn apply_tool_descriptions(&self, tools: &mut [ToolSpec]) {
        for tool in tools {
            if let Some(description) = self.tool_descriptions.get(&tool.name) {
                tool.description.clone_from(description);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mode_prompt_and_fragments_are_fully_replaceable() {
        let mut config = PromptConfig {
            system_prompt: Some("base override".into()),
            ..Default::default()
        };
        config.mode_prompts.insert("code".into(), String::new());
        config.fragments.push(PromptFragment {
            id: "late".into(),
            content: "later".into(),
            enabled: true,
            order: 2,
        });
        config.fragments.push(PromptFragment {
            id: "off".into(),
            content: "disabled".into(),
            enabled: false,
            order: 0,
        });
        config.fragments.push(PromptFragment {
            id: "early".into(),
            content: "earlier".into(),
            enabled: true,
            order: 1,
        });
        assert_eq!(
            config.system_prompt("code", "default"),
            "\n\nearlier\n\nlater"
        );
    }

    #[test]
    fn tool_descriptions_are_product_configurable() {
        let mut config = PromptConfig::default();
        config
            .tool_descriptions
            .insert("read".into(), "Custom read prompt".into());
        let mut tools = [ToolSpec {
            name: "read".into(),
            description: "default".into(),
            parameters: json!({"type":"object"}),
        }];
        config.apply_tool_descriptions(&mut tools);
        assert_eq!(tools[0].description, "Custom read prompt");
    }
}
