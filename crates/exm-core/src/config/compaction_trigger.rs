//! 模型级例行压缩触发契约；不是窗口硬限制或摘要模型选择。

use serde::{Deserialize, Deserializer, Serialize};

/// 双端可精确往返的正整数上限，与 JavaScript Number.MAX_SAFE_INTEGER 一致。
pub const MAX_COMPACTION_TURNS: u64 = 9_007_199_254_740_991;

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum CompactionTrigger {
    Inherit,
    Context {
        ratio: f64,
    },
    Turns {
        every: u64,
    },
    /// 文件加载保留拒绝标记，避免整份配置解析失败后回落到无鉴权默认值。
    #[doc(hidden)]
    #[serde(skip)]
    Invalid,
}

#[derive(Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase", deny_unknown_fields)]
enum TriggerInput {
    Inherit {},
    Context { ratio: f64 },
    Turns { every: u64 },
}

impl CompactionTrigger {
    fn validate_value(self) -> Result<(), &'static str> {
        match self {
            Self::Invalid => Err("compactionTrigger 含无效字段或类型"),
            Self::Context { ratio } if !ratio.is_finite() || !(0.10..=0.95).contains(&ratio) => {
                Err("compactionTrigger.ratio 必须为 0.10–0.95 的有限数值")
            }
            Self::Turns { every } if every == 0 || every > MAX_COMPACTION_TURNS => {
                Err("compactionTrigger.every 必须为可精确表示的正整数")
            }
            _ => Ok(()),
        }
    }

    /// 加载、保存及候选解析共用同一校验；窗口未知时不得退回条数判据。
    pub fn validate_for_window(self, context_window: u64) -> Result<(), &'static str> {
        self.validate_value()?;
        if matches!(self, Self::Context { .. }) && context_window == 0 {
            return Err("按上下文压缩必须配置已知的正数模型窗口");
        }
        Ok(())
    }

    pub fn is_inherit(self) -> bool {
        matches!(self, Self::Inherit)
    }
}

impl<'de> Deserialize<'de> for CompactionTrigger {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // serde 的内部标签枚举也接受位置数组（例如 ["turns", 8]）。
        // 两端契约只允许具名对象；直接转交 MapAccess，保留重复键校验。
        struct TriggerObject;
        impl<'de> serde::de::Visitor<'de> for TriggerObject {
            type Value = TriggerInput;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("compactionTrigger 必须是对象")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                TriggerInput::deserialize(serde::de::value::MapAccessDeserializer::new(map))
            }
        }
        let value = match deserializer.deserialize_map(TriggerObject)? {
            TriggerInput::Inherit {} => Self::Inherit,
            TriggerInput::Context { ratio } => Self::Context { ratio },
            TriggerInput::Turns { every } => Self::Turns { every },
        };
        value.validate_value().map_err(serde::de::Error::custom)?;
        Ok(value)
    }
}

/// 缺字段由 serde(default) 处理；显式 null 不是继承或保留，必须拒绝。
pub fn deserialize_compaction_trigger<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<CompactionTrigger>, D::Error> {
    CompactionTrigger::deserialize(deserializer).map(Some)
}

/// 仅文件模型使用保守拒绝标记；HTTP 入参仍用上面的严格反序列化器。
pub(super) fn deserialize_stored_compaction_trigger<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<CompactionTrigger>, D::Error> {
    let value = Box::<serde_json::value::RawValue>::deserialize(deserializer)?;
    Ok(Some(
        serde_json::from_str(value.get()).unwrap_or(CompactionTrigger::Invalid),
    ))
}

/// 各行独立解码。某行字段重复或类型错误时仍保留其他档案、模型和鉴权，
/// 同时留下不能用于启动、迁移或保存的拒绝标记。直接解码原文以保留重复键。
fn stored_rows<'de, D: Deserializer<'de>, T: serde::de::DeserializeOwned>(
    deserializer: D,
    invalid: fn() -> T,
) -> Result<Option<Vec<T>>, D::Error> {
    use serde_json::value::RawValue;
    let value = Box::<RawValue>::deserialize(deserializer)?;
    if value.get() == "null" {
        return Ok(None);
    }
    let rows = match serde_json::from_str::<Vec<&RawValue>>(value.get()) {
        Ok(rows) => rows
            .into_iter()
            .map(|row| {
                if row.get().starts_with('{') {
                    serde_json::from_str(row.get()).unwrap_or_else(|_| invalid())
                } else {
                    invalid()
                }
            })
            .collect(),
        Err(_) => vec![invalid()],
    };
    Ok(Some(rows))
}

fn invalid_model() -> super::ModelEntry {
    super::ModelEntry {
        compaction_trigger: Some(CompactionTrigger::Invalid),
        ..Default::default()
    }
}

pub(super) fn deserialize_stored_models<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<super::ModelEntry>>, D::Error> {
    stored_rows(deserializer, invalid_model)
}

pub(super) fn deserialize_stored_profiles<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<super::LlmProfileFile>>, D::Error> {
    stored_rows(deserializer, || super::LlmProfileFile {
        models: Some(vec![invalid_model()]),
        ..Default::default()
    })
}

/// 显式策略必须在清理空行、去掉空白之前核验完整模型名，避免绑定到另一行。
pub fn validate_compaction_identity(model: &str) -> Result<(), &'static str> {
    if model.trim().is_empty() {
        return Err("压缩策略必须绑定非空的完整模型身份");
    }
    if model != model.trim() {
        return Err("压缩策略的模型身份不能包含首尾空白");
    }
    Ok(())
}

/// 完整模型名在一个档案内唯一；不同档案可有同名模型，不能跨档案继承。
pub fn validate_compaction_models(models: &[super::ModelEntry]) -> Result<(), &'static str> {
    let mut names = std::collections::HashSet::new();
    for model in models {
        if !names.insert(model.model.trim()) {
            return Err("模型目录含重复模型身份");
        }
        if let Some(trigger) = model.compaction_trigger {
            validate_compaction_identity(&model.model)?;
            trigger.validate_for_window(model.context_window)?;
        }
    }
    Ok(())
}

impl super::ExmConfig {
    pub fn validate_model_compaction(&self) -> anyhow::Result<()> {
        let mut profiles = std::collections::HashSet::new();
        for profile in &self.llm_profiles {
            anyhow::ensure!(profiles.insert(&profile.id), "模型目录含重复档案身份");
            validate_compaction_models(&profile.models).map_err(anyhow::Error::msg)?;
        }
        Ok(())
    }

    /// 计数、发布与预算路径尚未接线时，不能接受覆盖却悄悄按旧策略运行。
    pub fn require_model_compaction_runtime(&self) -> anyhow::Result<()> {
        self.validate_model_compaction()?;
        anyhow::ensure!(
            !self
                .llm_profiles
                .iter()
                .flat_map(|profile| &profile.models)
                .any(|model| {
                    model
                        .compaction_trigger
                        .is_some_and(|trigger| !trigger.is_inherit())
                }),
            "compaction_trigger_unavailable：逐模型触发运行时尚未就绪，未启用覆盖"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ExmConfig, LlmProfile, ModelEntry, CONFIG_VERSION};
    use serde_json::json;

    struct TempRoot(std::path::PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("exm-model-compaction-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn compaction_trigger_legacy_model_omits_override_after_roundtrip() {
        let entry: ModelEntry = serde_json::from_value(json!({
            "model": "team/chat", "vision": true, "contextWindow": 10_000
        }))
        .unwrap();
        assert_eq!(entry.compaction_trigger, None);
        let value = serde_json::to_value(&entry).unwrap();
        assert!(value.get("compactionTrigger").is_none());
        assert_eq!(value["model"], "team/chat");
        assert_eq!(value["vision"], true);
    }

    #[test]
    fn compaction_trigger_all_modes_preserve_their_only_parameter() {
        for value in [
            json!({"mode":"inherit"}),
            json!({"mode":"context","ratio":0.65}),
            json!({"mode":"turns","every":8}),
        ] {
            let trigger: CompactionTrigger = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(trigger).unwrap(), value);
            let entry: ModelEntry = serde_json::from_value(json!({
                "model":"team/chat", "contextWindow":10_000, "compactionTrigger":value
            }))
            .unwrap();
            assert_eq!(entry.compaction_trigger, Some(trigger));
            assert_eq!(
                serde_json::to_value(entry).unwrap()["compactionTrigger"],
                value
            );
        }
    }

    #[test]
    fn compaction_trigger_legacy_config_read_requires_no_rewrite() {
        let root = TempRoot::new();
        let directory = root.path().join(".exmachina");
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("config.json");
        let original = serde_json::to_vec_pretty(&json!({
            "configVersion":CONFIG_VERSION,
            "activeProfile":"fixture",
            "llmProfiles":[{"id":"fixture","model":"team/chat","models":[{"model":"team/chat"}]}]
        }))
        .unwrap();
        std::fs::write(&path, &original).unwrap();
        for config in [
            ExmConfig::load_readonly(root.path()),
            ExmConfig::load(root.path()),
        ] {
            assert_eq!(config.llm_profiles[0].models[0].compaction_trigger, None);
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
    }

    #[test]
    fn compaction_trigger_rejects_null_mixed_unknown_and_unrepresentable_values() {
        for value in [
            json!(null),
            json!({}),
            json!(["inherit"]),
            json!(["context", 0.65]),
            json!(["turns", 8]),
            json!({"mode":"other"}),
            json!({"mode":"inherit","ratio":0.6}),
            json!({"mode":"context","ratio":0.6,"every":8}),
            json!({"mode":"context","ratio":0.09}),
            json!({"mode":"context","ratio":0.951}),
            json!({"mode":"context","ratio":"0.6"}),
            json!({"mode":"turns","every":0}),
            json!({"mode":"turns","every":-1}),
            json!({"mode":"turns","every":1.5}),
            json!({"mode":"turns","every":MAX_COMPACTION_TURNS + 1}),
            json!({"mode":"turns","every":u64::MAX}),
            json!({"mode":"turns","every":8,"ratio":0.6}),
        ] {
            assert!(serde_json::from_value::<CompactionTrigger>(value.clone()).is_err());
            let stored = serde_json::from_value::<ModelEntry>(json!({
                "model":"team/chat", "compactionTrigger":value
            }))
            .unwrap();
            assert!(validate_compaction_models(&[stored]).is_err());
        }
        for raw in [
            r#"{"mode":"turns","every":18446744073709551616}"#,
            r#"{"mode":"context","ratio":1e400}"#,
            r#"{"mode":"turns","every":8,"every":9}"#,
            r#"{"mode":"inherit","mode":"turns","every":8}"#,
        ] {
            assert!(serde_json::from_str::<CompactionTrigger>(raw).is_err());
        }
    }

    #[test]
    fn compaction_trigger_boundaries_and_unknown_window_are_explicit() {
        for ratio in [0.10, 0.95] {
            let trigger: CompactionTrigger =
                serde_json::from_value(json!({"mode":"context","ratio":ratio})).unwrap();
            assert!(trigger.validate_for_window(10_000).is_ok());
            assert!(trigger.validate_for_window(0).is_err());
        }
        for every in [1, MAX_COMPACTION_TURNS] {
            let trigger: CompactionTrigger =
                serde_json::from_value(json!({"mode":"turns","every":every})).unwrap();
            assert!(trigger.validate_for_window(0).is_ok());
        }
        assert!(CompactionTrigger::Inherit.validate_for_window(0).is_ok());
        for ratio in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(CompactionTrigger::Context { ratio }
                .validate_for_window(10_000)
                .is_err());
        }
    }

    #[test]
    fn compaction_trigger_invalid_file_preserves_auth_and_refuses_migration_or_save() {
        for models in [
            json!([{"model":"team/chat","compactionTrigger":null}]),
            json!([{"model":"team/chat","contextWindow":0,"compactionTrigger":{"mode":"context","ratio":0.65}}]),
            json!([{"model":"team/chat","contextWindow":"invalid","compactionTrigger":{"mode":"context","ratio":0.65}}]),
            json!([{"model":"team/chat"},{"model":" team/chat "}]),
            json!({"not":"an array"}),
        ] {
            let root = TempRoot::new();
            let directory = root.path().join(".exmachina");
            std::fs::create_dir(&directory).unwrap();
            let path = directory.join("config.json");
            let original = serde_json::to_vec_pretty(&json!({
                "configVersion":3, "maxConcurrency":7,
                "security":{"authKey":"synthetic-config-auth"},
                "llmProfiles":[{"id":"fixture","models":models}]
            }))
            .unwrap();
            std::fs::write(&path, &original).unwrap();
            for config in [
                ExmConfig::load_readonly(root.path()),
                ExmConfig::load(root.path()),
            ] {
                assert_eq!(config.max_concurrency, 7);
                if std::env::var("EXM_AUTH_KEY")
                    .ok()
                    .is_none_or(|key| key.trim().is_empty())
                {
                    assert_eq!(config.security.auth_key, "synthetic-config-auth");
                }
                assert!(config.validate_model_compaction().is_err());
                assert!(config.save().is_err());
                assert_eq!(std::fs::read(&path).unwrap(), original);
            }
        }
    }

    #[test]
    fn compaction_trigger_raw_file_rejects_duplicate_fields_and_overflow_without_losing_auth() {
        for models in [
            r#"[{"model":"team/chat","compactionTrigger":{"mode":"context","ratio":1e400}}]"#,
            r#"[{"model":"team/chat","compactionTrigger":{"mode":"turns","every":18446744073709551616}}]"#,
            r#"[{"model":"team/chat","compactionTrigger":{"mode":"turns","every":0,"every":8}}]"#,
            r#"[{"model":"team/chat","compactionTrigger":{"mode":"context","mode":"inherit"}}]"#,
            r#"[{"model":"team/chat","compactionTrigger":null,"compactionTrigger":{"mode":"inherit"}}]"#,
            r#"[{"model":"team/chat","model":"other/chat","compactionTrigger":{"mode":"inherit"}}]"#,
            r#"[{"model":"team/chat","contextWindow":1e400,"compactionTrigger":{"mode":"context","ratio":0.65}}]"#,
        ] {
            let root = TempRoot::new();
            let directory = root.path().join(".exmachina");
            std::fs::create_dir(&directory).unwrap();
            let path = directory.join("config.json");
            let original = format!(
                r#"{{"configVersion":3,"maxConcurrency":7,"security":{{"authKey":"synthetic-config-auth"}},"llmProfiles":[{{"id":"fixture","models":{models}}}]}}"#
            );
            std::fs::write(&path, &original).unwrap();
            // 先核对文件解码，不能因环境鉴权覆盖而掩盖整文件回落。
            let decoded: super::super::ConfigFile = serde_json::from_str(&original).unwrap();
            assert_eq!(
                decoded.security.unwrap().auth_key.as_deref(),
                Some("synthetic-config-auth")
            );
            for config in [
                ExmConfig::load_readonly(root.path()),
                ExmConfig::load(root.path()),
            ] {
                assert_eq!(config.max_concurrency, 7);
                assert!(config.validate_model_compaction().is_err(), "{models}");
                assert!(config.require_model_compaction_runtime().is_err());
                assert!(config.save().is_err());
                assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
            }
        }
    }

    #[test]
    fn compaction_trigger_invalid_rows_preserve_other_profiles_and_block_rewrite() {
        let root = TempRoot::new();
        let directory = root.path().join(".exmachina");
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("config.json");
        let original = r#"{
            "configVersion":3, "maxConcurrency":7,
            "security":{"authKey":"synthetic-config-auth"},
            "llmProfiles":[
                {"id":"first","models":[{"model":"team/chat"},{"model":"broken","model":"same"}]},
                {"id":"second","models":[],"models":[{"model":"team/chat"}]},
                {"id":"third","models":[{"model":"team/chat","vision":true}]}
            ]
        }"#;
        std::fs::write(&path, original).unwrap();
        let decoded: super::super::ConfigFile = serde_json::from_str(original).unwrap();
        assert_eq!(
            decoded.security.unwrap().auth_key.as_deref(),
            Some("synthetic-config-auth")
        );
        let config = ExmConfig::load(root.path());
        assert_eq!(config.max_concurrency, 7);
        assert_eq!(config.llm_profiles.len(), 3);
        let first = &config.llm_profiles[0].models;
        assert_eq!(first[0].model, "team/chat");
        assert_eq!(
            first[1].compaction_trigger,
            Some(CompactionTrigger::Invalid)
        );
        assert!(validate_compaction_models(&config.llm_profiles[1].models).is_err());
        assert!(config.llm_profiles[2].models[0].vision);
        assert!(config.save().is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn compaction_trigger_duplicate_identity_is_local_to_a_profile() {
        let models = |name: &str| {
            vec![ModelEntry {
                model: name.into(),
                compaction_trigger: Some(CompactionTrigger::Turns { every: 8 }),
                ..Default::default()
            }]
        };
        let root = TempRoot::new();
        let mut config = ExmConfig::load_readonly(root.path());
        config.llm_profiles = ["one", "two"]
            .into_iter()
            .map(|id| LlmProfile {
                id: id.into(),
                models: models("team/chat"),
                ..Default::default()
            })
            .collect();
        assert!(config.validate_model_compaction().is_ok());
        assert!(config.require_model_compaction_runtime().is_err());
        config.llm_profiles[0].models.extend(models(" team/chat "));
        assert!(config.validate_model_compaction().is_err());
    }

    #[test]
    fn compaction_trigger_unavailable_runtime_rejects_before_any_store_is_created() {
        let root = TempRoot::new();
        let mut config = ExmConfig::load_readonly(root.path());
        config.llm_profiles[0].models.push(ModelEntry {
            model: "team/chat".into(),
            compaction_trigger: Some(CompactionTrigger::Turns { every: 8 }),
            ..Default::default()
        });
        let data = config.data_dir.clone();
        let file = config.config_path.clone();
        assert!(!data.exists() && !file.exists());
        assert!(config
            .save()
            .unwrap_err()
            .to_string()
            .contains("compaction_trigger_unavailable"));
        let error = match crate::Core::with_config(config) {
            Ok(_) => panic!("unavailable trigger was accepted"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("compaction_trigger_unavailable"));
        assert!(!data.exists() && !file.exists());
    }
}
