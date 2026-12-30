//! Public graph protocol contracts use synthetic records without storage or model providers.
use exm_core::memory::graph::*;
use exm_core::memory::{MemoryEntry, MemoryKind};
use serde_json::{json, Value};
use std::collections::BTreeMap;

fn meta(id: &str) -> GraphMeta {
    GraphMeta {
        id: id.into(),
        revision: 2,
        domain: GraphDomain {
            group_id: None,
            agent_id: None,
            location: GraphLocation::Project {
                project_id: "synthetic-project".into(),
            },
        },
        recorded_at_ms: 42,
        status: GraphStatus::Active,
        protected: false,
    }
}

fn source(id: &str, body: &str) -> SourceDocument {
    SourceDocument {
        meta: meta(id),
        entry: MemoryEntry {
            id: id.into(),
            kind: MemoryKind::Fact,
            scope: "project".into(),
            session_id: None,
            project_id: Some("synthetic-project".into()),
            agent_id: None,
            group_id: None,
            title: "合成项目部署说明".into(),
            body: body.into(),
            tags: vec!["synthetic".into()],
            importance: 0.5,
            confidence: 0.8,
            pinned: false,
            source_ref: Some("synthetic-fixture".into()),
            learning_source_scope: None,
            created_at: "2026-12-29T00:00:00Z".into(),
            updated_at: "2026-12-29T00:00:00Z".into(),
            last_accessed_at: None,
            access_count: 0,
            version: 3,
            embedding: None,
            model_embeddings: BTreeMap::new(),
        },
        extraction: GraphExtractionState::Pending,
    }
}

fn evidence(source: &SourceDocument, quote: &str) -> GraphEvidence {
    let start = source.entry.body.find(quote).unwrap();
    GraphEvidence {
        source_id: source.meta.id.clone(),
        source_version: source.entry_version(),
        field: SourceField::Body,
        start_byte: start,
        end_byte: start + quote.len(),
        quote: quote.into(),
        confidence: 0.8,
        stance: EvidenceStance::Supports,
    }
}

fn example() -> GraphSnapshot {
    let first = source("source-a", "项目A使用数据库B；数据库B部署在设备C。");
    let second = source(
        "source-b",
        "独立佐证，项目A使用数据库B；数据库B部署在设备C。",
    );
    let entities = [
        ("project-a", "项目A", EntityKind::Project),
        ("database-b", "数据库B", EntityKind::Software),
        ("device-c", "设备C", EntityKind::Device),
    ]
    .into_iter()
    .map(|(id, label, kind)| {
        (
            id.into(),
            GraphEntity {
                meta: meta(id),
                kind,
                label: label.into(),
                aliases: vec![],
                identity: None,
                evidence: vec![evidence(&first, label), evidence(&second, label)],
            },
        )
    })
    .collect();
    let assertions = [
        (
            "uses-b",
            "project-a",
            "使用",
            "database-b",
            "项目A使用数据库B",
        ),
        (
            "on-c",
            "database-b",
            "部署在",
            "device-c",
            "数据库B部署在设备C",
        ),
    ]
    .into_iter()
    .map(|(id, subject, predicate, object, quote)| {
        (
            id.into(),
            GraphAssertion {
                meta: meta(id),
                subject: subject.into(),
                predicate: predicate.into(),
                object: AssertionObject::Entity {
                    entity_id: object.into(),
                },
                valid_time: Some(GraphValidTime {
                    from_ms: Some(5),
                    until_ms: Some(20),
                }),
                evidence: vec![evidence(&first, quote), evidence(&second, quote)],
            },
        )
    })
    .collect();
    let relation = GraphRelation {
        meta: meta("material-link"),
        kind: GraphRelationKind::Related,
        from: GraphNodeRef::Source(first.meta.id.clone()),
        to: GraphNodeRef::Source(second.meta.id.clone()),
        evidence: vec![evidence(&second, "项目A使用数据库B")],
    };
    GraphSnapshot {
        schema_version: GRAPH_SCHEMA_VERSION,
        revision: 2,
        change_id: Some("change-2".into()),
        applied_changes: ["change-1".into(), "change-2".into()].into(),
        migration: None,
        sources: [
            (first.meta.id.clone(), first),
            (second.meta.id.clone(), second),
        ]
        .into(),
        entities,
        assertions,
        relations: [(relation.meta.id.clone(), relation)].into(),
    }
}

#[test]
fn multiple_sources_and_distinct_facts_roundtrip_with_versions_and_time() {
    let original = example();
    original.validate().unwrap();
    let value = serde_json::to_value(&original).unwrap();
    let restored: GraphSnapshot =
        serde_json::from_slice(&serde_json::to_vec(&original).unwrap()).unwrap();
    restored.validate().unwrap();
    assert_eq!(serde_json::to_value(&restored).unwrap(), value);
    assert_eq!(
        (
            restored.sources.len(),
            restored.entities.len(),
            restored.assertions.len()
        ),
        (2, 3, 2)
    );
    assert_eq!(restored.revision, 2);
    assert_eq!(restored.sources["source-a"].entry_version(), 3);
    let fact = &restored.assertions["uses-b"];
    assert_eq!(fact.meta.revision, 2);
    assert_eq!(fact.meta.recorded_at_ms, 42);
    assert_eq!(
        fact.evidence
            .iter()
            .map(|e| e.source_id.as_str())
            .collect::<Vec<_>>(),
        ["source-a", "source-b"]
    );
    assert_eq!(fact.evidence[0].source_version, 3);
    assert_eq!(fact.valid_time.as_ref().unwrap().from_ms, Some(5));
    assert_eq!(restored.assertions["on-c"].subject, "database-b");
    assert_eq!(restored.assertions["on-c"].predicate, "部署在");
    assert_eq!(
        value["relations"]["material-link"]["from"],
        json!({"kind":"source","id":"source-a"})
    );
}

#[test]
fn record_envelopes_statuses_and_relation_kinds_keep_explicit_tags() {
    let graph = example();
    for (id, tag) in [
        ("source-a", "source"),
        ("project-a", "entity"),
        ("uses-b", "assertion"),
        ("material-link", "relation"),
    ] {
        let record = graph.record(id).unwrap();
        let value = serde_json::to_value(&record).unwrap();
        assert_eq!(value["recordType"], tag);
        assert_eq!(value["record"]["meta"]["id"], id);
        let restored: GraphRecord = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), value);
    }
    for (status, tag) in [
        (GraphStatus::Active, "active"),
        (GraphStatus::Pending, "pending"),
        (GraphStatus::Inferred, "inferred"),
        (GraphStatus::Disputed, "disputed"),
        (GraphStatus::Superseded, "superseded"),
        (GraphStatus::Forgotten, "forgotten"),
    ] {
        let mut updated = graph.clone();
        updated.assertions.get_mut("uses-b").unwrap().meta.status = status;
        updated.validate().unwrap();
        let value = serde_json::to_value(updated).unwrap();
        assert_eq!(value["assertions"]["uses-b"]["meta"]["status"], tag);
        let restored: GraphSnapshot = serde_json::from_value(value).unwrap();
        assert_eq!(restored.assertions["uses-b"].meta.status, status);
    }
    for (kind, tag) in [
        (GraphRelationKind::DerivedFrom, "derived_from"),
        (GraphRelationKind::Contradicts, "contradicts"),
        (GraphRelationKind::Supersedes, "supersedes"),
        (GraphRelationKind::Supports, "supports"),
        (GraphRelationKind::Related, "related"),
    ] {
        let mut updated = graph.clone();
        updated.relations.get_mut("material-link").unwrap().kind = kind;
        updated.validate().unwrap();
        let value = serde_json::to_value(updated).unwrap();
        assert_eq!(value["relations"]["material-link"]["kind"], tag);
        let restored: GraphSnapshot = serde_json::from_value(value).unwrap();
        assert_eq!(restored.relations["material-link"].kind, kind);
    }
}

#[test]
fn extraction_states_preserve_source_version_and_unknown_usage() {
    for (state, tag) in [
        (GraphExtractionState::Pending, "pending"),
        (
            GraphExtractionState::Running {
                source_version: 3,
                attempt_id: "attempt-1".into(),
                model: "fixture/summary".into(),
                started_at_ms: 12,
            },
            "running",
        ),
        (
            GraphExtractionState::Complete {
                source_version: 3,
                model: "fixture/summary".into(),
                input_tokens: Some(10),
                output_tokens: Some(4),
            },
            "complete",
        ),
        (
            GraphExtractionState::Failed {
                source_version: 3,
                code: "unknown-usage".into(),
                model: Some("fixture/summary".into()),
                input_tokens: None,
                output_tokens: None,
            },
            "failed",
        ),
    ] {
        let mut graph = example();
        graph.sources.get_mut("source-a").unwrap().extraction = state;
        graph.validate().unwrap();
        let value = serde_json::to_value(&graph).unwrap();
        let extraction = &value["sources"]["source-a"]["extraction"];
        assert_eq!(extraction["state"], tag);
        if tag == "failed" {
            assert!(extraction["inputTokens"].is_null());
            assert!(extraction["outputTokens"].is_null());
        }
        let restored: GraphSnapshot = serde_json::from_value(value.clone()).unwrap();
        restored.validate().unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), value);
    }
}

#[test]
fn valid_time_is_half_open_and_unknown_time_stays_unknown() {
    let mut graph = example();
    let fact = graph.assertions.get_mut("uses-b").unwrap();
    let time = fact.valid_time.as_ref().unwrap();
    assert!(!time.contains(4));
    assert!(time.contains(5));
    assert!(time.contains(19));
    assert!(!time.contains(20));
    fact.valid_time = None;
    let value = serde_json::to_value(&graph).unwrap();
    assert!(value["assertions"]["uses-b"]["validTime"].is_null());
    let restored: GraphSnapshot = serde_json::from_value(value).unwrap();
    assert!(restored.assertions["uses-b"].valid_time.is_none());
    for time in [
        GraphValidTime {
            from_ms: None,
            until_ms: Some(20),
        },
        GraphValidTime {
            from_ms: Some(5),
            until_ms: None,
        },
        GraphValidTime {
            from_ms: None,
            until_ms: None,
        },
    ] {
        graph.assertions.get_mut("uses-b").unwrap().valid_time = Some(time);
        graph.validate().unwrap();
    }
    for end in [4, 5] {
        graph.assertions.get_mut("uses-b").unwrap().valid_time = Some(GraphValidTime {
            from_ms: Some(5),
            until_ms: Some(end),
        });
        assert!(graph.validate().is_err());
    }
}

#[test]
fn unknown_fields_and_tags_are_rejected_at_each_graph_protocol_layer() {
    let original = serde_json::to_value(example()).unwrap();
    for pointer in [
        "",
        "/sources/source-a",
        "/sources/source-a/meta",
        "/sources/source-a/meta/domain",
        "/sources/source-a/meta/domain/location",
        "/sources/source-a/extraction",
        "/entities/project-a",
        "/assertions/uses-b",
        "/assertions/uses-b/object",
        "/assertions/uses-b/validTime",
        "/assertions/uses-b/evidence/0",
        "/relations/material-link",
        "/relations/material-link/from",
    ] {
        let mut value = original.clone();
        value
            .pointer_mut(pointer)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("unexpected".into(), json!(true));
        assert!(
            serde_json::from_value::<GraphSnapshot>(value).is_err(),
            "{pointer}"
        );
    }
    for pointer in [
        "/sources/source-a/meta/status",
        "/sources/source-a/meta/domain/location/kind",
        "/sources/source-a/extraction/state",
        "/entities/project-a/kind",
        "/assertions/uses-b/object/kind",
        "/assertions/uses-b/evidence/0/field",
        "/assertions/uses-b/evidence/0/stance",
        "/relations/material-link/kind",
        "/relations/material-link/from/kind",
    ] {
        for invalid in [json!("future"), Value::Null, json!(false)] {
            let mut value = original.clone();
            *value.pointer_mut(pointer).unwrap() = invalid;
            assert!(
                serde_json::from_value::<GraphSnapshot>(value).is_err(),
                "{pointer}"
            );
        }
    }
    assert!(
        serde_json::from_value::<GraphLocation>(json!({"kind":"global","unexpected":true}))
            .is_err()
    );
    assert!(serde_json::from_value::<GraphLocation>(json!({"kind":"global"})).is_ok());
    let mut record = serde_json::to_value(example().record("uses-b").unwrap()).unwrap();
    record["unexpected"] = json!(true);
    assert!(serde_json::from_value::<GraphRecord>(record).is_err());
}

#[test]
fn current_evidence_requires_exact_utf8_bytes_and_existing_source_version() {
    let graph = example();
    let good = &graph.assertions["uses-b"].evidence[1];
    assert!(good.start_byte > "独立佐证".chars().count());
    good.validate(&graph.sources).unwrap();
    for fault in [
        "split-start",
        "split-end",
        "wrong-quote",
        "future",
        "zero",
        "missing",
        "empty-range",
        "confidence",
    ] {
        let mut invalid = good.clone();
        match fault {
            "split-start" => invalid.start_byte += 1,
            "split-end" => invalid.end_byte -= 1,
            "wrong-quote" => invalid.quote = "项目A使用数据库D".into(),
            "future" => invalid.source_version = 4,
            "zero" => invalid.source_version = 0,
            "missing" => invalid.source_id = "missing-source".into(),
            "empty-range" => invalid.end_byte = invalid.start_byte,
            "confidence" => invalid.confidence = 1.01,
            _ => unreachable!(),
        }
        assert!(invalid.validate(&graph.sources).is_err(), "{fault}");
    }
    // Historical offsets remain representable. Current-source authorization belongs to query owners.
    let mut historical = good.clone();
    historical.source_version = 2;
    historical.quote = "旧正文中的定位".into();
    historical.validate(&graph.sources).unwrap();
}

#[test]
fn graph_revision_record_identity_and_source_lifecycle_cannot_be_forged() {
    for fault in [
        "schema",
        "change-count",
        "current-change",
        "record-id",
        "duplicate-id",
        "record-revision",
        "record-time",
        "source-id",
        "source-status",
        "source-project",
        "extraction-version",
    ] {
        let mut graph = example();
        match fault {
            "schema" => graph.schema_version += 1,
            "change-count" => graph.revision += 1,
            "current-change" => graph.change_id = Some("unregistered-change".into()),
            "record-id" => graph.entities.get_mut("project-a").unwrap().meta.id = "other".into(),
            "duplicate-id" => {
                let mut entity = graph.entities.remove("project-a").unwrap();
                entity.meta.id = "source-a".into();
                graph.entities.insert("source-a".into(), entity);
            }
            "record-revision" => graph.assertions.get_mut("uses-b").unwrap().meta.revision = 0,
            "record-time" => {
                graph
                    .assertions
                    .get_mut("uses-b")
                    .unwrap()
                    .meta
                    .recorded_at_ms = 0
            }
            "source-id" => graph.sources.get_mut("source-a").unwrap().entry.id = "other".into(),
            "source-status" => {
                graph.sources.get_mut("source-a").unwrap().meta.status = GraphStatus::Inferred
            }
            "source-project" => {
                graph.sources.get_mut("source-a").unwrap().entry.project_id =
                    Some("different-project".into())
            }
            "extraction-version" => {
                graph.sources.get_mut("source-a").unwrap().extraction =
                    GraphExtractionState::Complete {
                        source_version: 2,
                        model: "fixture/summary".into(),
                        input_tokens: None,
                        output_tokens: None,
                    }
            }
            _ => unreachable!(),
        }
        assert!(graph.validate().is_err(), "{fault}");
    }
    GraphSnapshot::default().validate().unwrap();
}

#[test]
fn typed_endpoints_reject_missing_cross_domain_and_material_to_fact_relations() {
    for fault in [
        "subject",
        "object",
        "relation-source",
        "cross-domain",
        "self",
        "material-to-fact",
    ] {
        let mut graph = example();
        match fault {
            "subject" => graph.assertions.get_mut("uses-b").unwrap().subject = "absent".into(),
            "object" => {
                graph.assertions.get_mut("uses-b").unwrap().object = AssertionObject::Entity {
                    entity_id: "absent".into(),
                }
            }
            "relation-source" => {
                graph.relations.get_mut("material-link").unwrap().to =
                    GraphNodeRef::Source("absent".into())
            }
            "cross-domain" => {
                graph
                    .assertions
                    .get_mut("uses-b")
                    .unwrap()
                    .meta
                    .domain
                    .location = GraphLocation::Project {
                    project_id: "other-project".into(),
                }
            }
            "self" => {
                graph.relations.get_mut("material-link").unwrap().to =
                    GraphNodeRef::Source("source-a".into())
            }
            "material-to-fact" => {
                graph.relations.get_mut("material-link").unwrap().to =
                    GraphNodeRef::Assertion("uses-b".into())
            }
            _ => unreachable!(),
        }
        assert!(graph.validate().is_err(), "{fault}");
    }
    let mut graph = example();
    graph.assertions.get_mut("uses-b").unwrap().object = AssertionObject::Literal {
        value: "合成字面值".into(),
    };
    graph.validate().unwrap();
    let value = serde_json::to_value(&graph).unwrap();
    assert_eq!(
        value["assertions"]["uses-b"]["object"],
        json!({"kind":"literal","value":"合成字面值"})
    );
}
