use super::*;
use crate::{tools::ToolGateway, types::ToolName};

fn proposal() -> Value {
    json!({
        "fragmentId":"w-local-observation", "sourceVersion":"a".repeat(64),
        "reason":"retained source", "action":{"action":"keep"}
    })
}

fn prune() -> Value {
    json!({"expectedRevision":0,"proposals":[proposal()]})
}

#[test]
fn accepts_only_bounded_view_and_candidate_shapes() {
    assert!(matches!(
        ToolArgs::parse("context_view", &json!({})).unwrap(),
        ToolArgs::View(None)
    ));
    assert!(matches!(
        ToolArgs::parse("context_view", &json!({"fragmentId":"h-local"})).unwrap(),
        ToolArgs::View(Some("h-local"))
    ));
    for action in [
        json!({"action":"keep"}),
        json!({"action":"exclude"}),
        json!({"action":"summarize","summary":"local summary"}),
    ] {
        let mut args = prune();
        args["proposals"][0]["action"] = action;
        let ToolArgs::Prune {
            revision,
            proposals,
        } = ToolArgs::parse("context_prune", &args).unwrap()
        else {
            panic!("expected candidate request");
        };
        assert_eq!(revision, 0);
        assert_eq!(proposals.len(), 1);
    }
    let rows = (0..32)
        .map(|index| {
            let mut row = proposal();
            row["fragmentId"] = format!("h-local-{index}").into();
            row
        })
        .collect::<Vec<_>>();
    assert!(ToolArgs::parse(
        "context_prune",
        &json!({"expectedRevision":u64::MAX,"proposals":rows})
    )
    .is_ok());
}

#[test]
fn rejects_foreign_sources_and_manual_controls_before_storage_access() {
    for name in ["context_view", "context_prune"] {
        for (key, value) in [
            ("session", json!("foreign")),
            ("sessionId", json!("foreign")),
            ("path", json!("../private")),
            ("project", json!("foreign")),
            ("instance", json!("foreign")),
            ("agent", json!("foreign")),
            ("command", json!({"action":"pin","fragmentId":"h-local"})),
            ("action", json!("restore")),
        ] {
            let mut args = if name == "context_view" {
                json!({})
            } else {
                prune()
            };
            args[key] = value;
            assert!(ToolArgs::parse(name, &args).is_err(), "{name}/{key}");
        }
        for args in [Value::Null, json!([]), json!("h-local")] {
            assert!(ToolArgs::parse(name, &args).is_err(), "{name}/{args}");
        }
    }
    for id in [Value::Null, json!(3), json!(""), json!("../private")] {
        assert!(ToolArgs::parse("context_view", &json!({"fragmentId":id})).is_err());
    }
    assert!(ToolArgs::parse("context_compact", &json!({})).is_err());
    assert!(ToolArgs::parse("context_restore", &json!({})).is_err());
}

#[test]
fn rejects_invalid_revisions_overlong_or_duplicate_proposals_and_forged_actions() {
    for revision in [Value::Null, json!(-1), json!(0.5), json!("0")] {
        let mut args = prune();
        args["expectedRevision"] = revision;
        assert!(ToolArgs::parse("context_prune", &args).is_err());
    }
    for rows in [
        Value::Null,
        json!({}),
        json!([]),
        json!(vec![proposal(); 33]),
        json!(vec![proposal(); 2]),
    ] {
        assert!(ToolArgs::parse(
            "context_prune",
            &json!({"expectedRevision":0,"proposals":rows})
        )
        .is_err());
    }
    for (key, value) in [
        ("sessionId", json!("foreign")),
        ("fragmentId", json!("../private")),
        ("sourceVersion", json!("unknown")),
        ("reason", json!("   ")),
        ("reason", json!("x".repeat(1025))),
        ("action", json!({"action":"pin"})),
        ("action", json!({"action":"restore"})),
        ("action", json!({"action":"exclude","path":"../private"})),
        ("action", json!({"action":"summarize","summary":"   "})),
        (
            "action",
            json!({"action":"summarize","summary":"x".repeat(8193)}),
        ),
    ] {
        let mut args = prune();
        args["proposals"][0][key] = value;
        assert!(ToolArgs::parse("context_prune", &args).is_err(), "{args}");
    }
    assert!(ToolArgs::parse("context_prune", &json!({"proposals":[proposal()]})).is_err());
    assert!(ToolArgs::parse("context_prune", &json!({"expectedRevision":0})).is_err());
}

#[test]
fn shared_action_deserialization_rejects_extra_fields_for_every_variant() {
    for action in [
        json!({"action":"keep"}),
        json!({"action":"exclude"}),
        json!({"action":"summarize","summary":"local summary"}),
    ] {
        let parsed: super::super::super::ProjectionAction =
            serde_json::from_value(action.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), action);
        for (key, value) in [
            ("path", json!("../private")),
            ("sessionId", json!("foreign")),
            ("command", json!("pin")),
            ("unknown", Value::Null),
        ] {
            let mut invalid = action.clone();
            invalid[key] = value;
            assert!(
                serde_json::from_value::<super::super::super::ProjectionAction>(invalid.clone())
                    .is_err()
            );
            let mut row = proposal();
            row["action"] = invalid.clone();
            assert!(serde_json::from_value::<Proposal>(row).is_err());
            let decision = json!({
                "sourceVersion":"a".repeat(64),
                "reason":"local candidate",
                "action":invalid
            });
            assert!(
                serde_json::from_value::<super::super::super::model::Decision>(decision).is_err()
            );
        }
    }
}

#[test]
fn schema_and_registered_names_expose_the_same_experiment_boundary() {
    let allow = [
        ToolName::ContextCompact,
        ToolName::ContextView,
        ToolName::ContextPrune,
    ];
    for dynamic in [false, true] {
        for sliding in [false, true] {
            for pruning in [false, true] {
                let specs = ToolGateway::tool_specs_gated(
                    &allow, false, false, false, false, false, false, false,
                );
                let specs =
                    ToolGateway::tool_specs_experiments(specs, dynamic, sliding, false, pruning);
                for (tool, expected) in [
                    (ToolName::ContextCompact, dynamic && !sliding && !pruning),
                    (ToolName::ContextView, pruning),
                    (ToolName::ContextPrune, pruning),
                ] {
                    assert_eq!(ToolName::parse(tool.key()), Some(tool));
                    assert_eq!(specs.iter().any(|spec| spec.name == tool.key()), expected);
                }
                for spec in specs {
                    assert_eq!(spec.parameters["additionalProperties"], false);
                    let properties = spec.parameters["properties"].as_object().unwrap();
                    for key in ["session", "sessionId", "path", "project", "command"] {
                        assert!(!properties.contains_key(key));
                    }
                }
            }
        }
    }
}

#[test]
fn valid_candidate_shape_never_grants_an_execution_view_or_writes_projection_state() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::open(root.path()).unwrap();
    for (name, args) in [("context_view", json!({})), ("context_prune", prune())] {
        let error = super::super::tool(&store, "agent", "session", name, &args).unwrap_err();
        assert!(error.to_string().contains("当前执行尚无获准片段视图"));
    }
    for collection in [
        "context_projections",
        "context_fragment_sources",
        "context_governance_roots",
    ] {
        assert!(!root.path().join(collection).exists());
    }
}
