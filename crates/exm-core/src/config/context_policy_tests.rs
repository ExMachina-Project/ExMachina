use super::*;
use serde_json::{json, Value};

fn validate(value: Value) -> anyhow::Result<()> {
    serde_json::from_value::<ExperimentsConfig>(value)?.validate_context_policy()
}

#[test]
fn instruction_limits_enforce_every_boundary_even_when_disabled() {
    for enabled in [false, true] {
        for (key, min, max) in [
            ("maxEntries", 1u64, 64u64),
            ("maxEntryChars", 1, 1000),
            ("maxTotalChars", 1, 8000),
            ("maxInputChars", 256, 16384),
            ("maxCalls", 1, 2),
            ("timeoutMs", 1, 10000),
            ("maxOutputTokens", 64, 2048),
        ] {
            for (value, valid) in [
                (json!(min), true),
                (json!(max), true),
                (json!(min - 1), false),
                (json!(max + 1), false),
                (json!(u64::MAX), false),
                (json!(-1), false),
                (json!(0.5), false),
                (json!("1"), false),
                (Value::Null, false),
            ] {
                let mut args = json!({
                    "instructionMemory":enabled,
                    "instructionMemoryLimits":{"maxEntryChars":1}
                });
                args["instructionMemoryLimits"][key] = value;
                assert_eq!(validate(args.clone()).is_ok(), valid, "{args}");
            }
        }
        for limits in [
            json!({"maxEntryChars":2,"maxTotalChars":1}),
            json!({"unexpected":1}),
            json!([]),
            Value::Null,
        ] {
            let args = json!({
                "instructionMemory":enabled,
                "instructionMemoryLimits":limits
            });
            assert!(validate(args.clone()).is_err(), "{args}");
        }
    }
}

#[test]
fn instruction_defaults_and_partial_limits_preserve_other_experiments() {
    for value in [json!({}), json!({"instructionMemory":false})] {
        let config: ExperimentsConfig = serde_json::from_value(value).unwrap();
        assert!(!config.instruction_memory);
        config.validate_context_policy().unwrap();
        assert_eq!(
            serde_json::to_value(config.instruction_memory_limits).unwrap(),
            serde_json::to_value(InstructionMemoryLimits::default()).unwrap()
        );
    }
    let value = json!({
        "instructionMemory":true,
        "instructionMemoryLimits":{"maxCalls":1},
        "dynamicCompaction":true,
        "groupSharedContext":true
    });
    let config: ExperimentsConfig = serde_json::from_value(value).unwrap();
    config.validate_context_policy().unwrap();
    assert!(config.instruction_memory && config.dynamic_compaction && config.group_shared_context);
    assert_eq!(config.instruction_memory_limits.max_calls, 1);
    assert_eq!(config.instruction_memory_limits.max_entries, 64);
    let roundtrip: ExperimentsConfig =
        serde_json::from_value(serde_json::to_value(&config).unwrap()).unwrap();
    assert_eq!(
        serde_json::to_value(roundtrip).unwrap(),
        serde_json::to_value(config).unwrap()
    );
}

#[test]
fn invalid_stored_context_policy_is_retained_and_refuses_startup_and_save() {
    for version in [0, 3, CONFIG_VERSION] {
        let mut cases = vec![
            json!({"instructionMemory":"false"}),
            json!({"instructionMemoryLimits":null}),
            json!({"instructionMemoryLimits":{"maxCalls":"1"}}),
            json!({"instructionMemoryLimits":{"unexpected":1}}),
            json!({"instructionMemoryLimits":{"maxCalls":0}}),
            json!({"contextPruningLimits":{"maxCalls":"1"}}),
            json!({"contextPruning":true,"dynamicCompaction":true}),
        ]
        .into_iter()
        .map(|value| value.to_string())
        .collect::<Vec<_>>();
        cases.extend([
            r#"{"instructionMemory":false,"instructionMemory":true}"#.into(),
            r#"{"instructionMemoryLimits":{"maxCalls":1,"maxCalls":2}}"#.into(),
            r#"{"instructionMemoryLimits":{"maxCalls":18446744073709551616}}"#.into(),
            r#"{"instructionMemoryLimits":{"maxCalls":1e400}}"#.into(),
            r#"{"contextPruningLimits":{"maxCalls":1,"maxCalls":2}}"#.into(),
            "[]".into(),
        ]);
        for experiments in cases {
            let root = tempfile::tempdir().unwrap();
            let directory = ExmConfig::state_dir(root.path());
            std::fs::create_dir_all(&directory).unwrap();
            let path = directory.join("config.json");
            let original = format!(r#"{{"configVersion":{version},
                "activeProfile":"retained-profile",
                "llmProfiles":[{{"id":"retained-profile","model":"retained-model","apiKey":"synthetic-key"}}],
                "experiments":{experiments}}}"#).into_bytes();
            std::fs::write(&path, &original).unwrap();
            for migrate in [false, true] {
                let mut config = if migrate {
                    ExmConfig::load(root.path())
                } else {
                    ExmConfig::load_readonly(root.path())
                };
                assert!(
                    config.experiments.validate_context_policy().is_err(),
                    "version={version}, migrate={migrate}, {experiments}"
                );
                assert_eq!(config.active_profile, "retained-profile");
                assert!(config.llm_profiles.iter().any(|profile| {
                    profile.id == "retained-profile" && profile.model == "retained-model"
                }));
                config.data_dir = root.path().join("must-not-initialize");
                assert!(config.save().is_err());
                assert!(crate::Core::with_config(config).is_err());
                assert!(!root.path().join("must-not-initialize").exists());
                assert_eq!(std::fs::read(&path).unwrap(), original);
            }
        }
    }
}

#[test]
fn legacy_instruction_config_loading_never_enables_or_initializes_the_experiment() {
    let root = tempfile::tempdir().unwrap();
    let directory = ExmConfig::state_dir(root.path());
    let config = ExmConfig::load_readonly(root.path());
    assert!(!config.experiments.instruction_memory);
    assert!(!directory.exists());
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("config.json");
    for experiments in [json!({}), json!({"dynamicCompaction":true})] {
        let original = serde_json::to_vec(&json!({
            "configVersion":CONFIG_VERSION, "experiments":experiments
        }))
        .unwrap();
        std::fs::write(&path, &original).unwrap();
        for config in [
            ExmConfig::load_readonly(root.path()),
            ExmConfig::load(root.path()),
        ] {
            config.experiments.validate_context_policy().unwrap();
            assert!(!config.experiments.instruction_memory);
            assert_eq!(
                config.experiments.dynamic_compaction,
                experiments["dynamicCompaction"].as_bool().unwrap_or(false)
            );
            assert!(serde_json::to_value(&config.experiments)
                .unwrap()
                .get("storedInputInvalid")
                .is_none());
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
    }
}

#[test]
fn instruction_settings_schema_matches_the_shared_limits_and_defaults() {
    let schema = crate::config_schema::config_schema();
    let group = schema["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|group| group["key"] == "experiments")
        .unwrap();
    let fields = group["fields"].as_array().unwrap();
    let switch = fields
        .iter()
        .find(|field| field["key"] == "experiments.instructionMemory")
        .unwrap();
    assert_eq!(switch["kind"], "boolean");
    assert_eq!(switch["default"], "false");
    let defaults = serde_json::to_value(InstructionMemoryLimits::default()).unwrap();
    for (name, default) in defaults.as_object().unwrap() {
        let key = format!("experiments.instructionMemoryLimits.{name}");
        let field = fields.iter().find(|field| field["key"] == key).unwrap();
        assert_eq!(field["kind"], "number");
        assert_eq!(field["default"], default.to_string());
        assert_eq!(
            field["showIf"],
            json!({"field":"experiments.instructionMemory","equals":true})
        );
        for boundary in ["min", "max"] {
            let mut args = json!({"instructionMemoryLimits":{"maxEntryChars":1}});
            args["instructionMemoryLimits"][name] = field[boundary].clone();
            assert!(validate(args).is_ok(), "{key}/{boundary}");
        }
    }
}
