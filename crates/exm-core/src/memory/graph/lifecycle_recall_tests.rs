//! Graph correction and bounded recall remain valid after releasing all store handles.
use super::*;

#[test]
fn manual_merge_and_undo_reopen_with_monotonic_versions_and_preserved_history() {
    let dir = Temp::new();
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    commit(&graph, 0, example()).unwrap();
    let receipt = graph
        .merge_entities(
            1,
            &GraphRecordTarget {
                id: "database-b".into(),
                expected_revision: 1,
            },
            &GraphRecordTarget {
                id: "device-c".into(),
                expected_revision: 1,
            },
            &Owner,
            &Owner,
            11,
        )
        .unwrap();
    drop(graph);

    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    {
        let state = graph.inner.state.lock();
        assert_eq!(state.snapshot.revision, 2);
        assert_eq!(
            state.snapshot.entities["database-b"].meta.status,
            GraphStatus::Superseded
        );
        assert_eq!(state.snapshot.assertions["on-c"].subject, "device-c");
        assert_eq!(state.snapshot.assertions["uses-b"].meta.revision, 2);
    }
    assert!(graph
        .undo_last_graph_edit(1, &receipt.change_id, &Owner, &Owner, 12)
        .is_err());
    graph
        .undo_last_graph_edit(2, &receipt.change_id, &Owner, &Owner, 12)
        .unwrap();
    drop(graph);

    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    let state = graph.inner.state.lock();
    assert_eq!(state.snapshot.revision, 3);
    assert_eq!(
        state.snapshot.entities["database-b"].meta.status,
        GraphStatus::Active
    );
    assert_eq!(state.snapshot.entities["database-b"].meta.revision, 3);
    assert_eq!(state.snapshot.assertions["on-c"].subject, "database-b");
    assert_eq!(state.snapshot.assertions["on-c"].meta.revision, 3);
    assert_eq!(state.snapshot.assertions["uses-b"].meta.revision, 3);
    assert!(state.snapshot.sources.contains_key("source-a"));
    drop(state);
    assert!(graph
        .undo_last_graph_edit(3, &receipt.change_id, &Owner, &Owner, 13)
        .is_err());
}

#[test]
fn high_degree_recall_respects_each_limit_and_keeps_explanations_without_merging_names() {
    let dir = Temp::new();
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    let source = source("source-a", domain());
    let mut records = vec![
        GraphRecord::Source(source.clone()),
        GraphRecord::Entity(entity("project-a", "项目A", &source)),
    ];
    for index in 0..80 {
        let id = format!("database-{index:03}");
        records.push(GraphRecord::Entity(entity(&id, "数据库B", &source)));
        records.push(GraphRecord::Assertion(fact(
            &format!("uses-{index:03}"),
            "project-a",
            &id,
            &source,
        )));
    }
    commit(&graph, 0, records).unwrap();
    drop(graph);
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    for limits in [
        GraphQueryLimits {
            max_hops: 0,
            max_nodes: 100,
            max_edges: 200,
            max_text_bytes: 64_000,
        },
        GraphQueryLimits {
            max_hops: 2,
            max_nodes: 5,
            max_edges: 200,
            max_text_bytes: 64_000,
        },
        GraphQueryLimits {
            max_hops: 2,
            max_nodes: 100,
            max_edges: 3,
            max_text_bytes: 64_000,
        },
        GraphQueryLimits {
            max_hops: 2,
            max_nodes: 100,
            max_edges: 200,
            max_text_bytes: 1500,
        },
    ] {
        let mut query = query(GraphNodeRef::Entity("project-a".into()));
        query.limits = limits;
        let found = graph.query_agent(&context(), &query, &Owner).unwrap();
        assert!(found.entities.len() + found.sources.len() <= limits.max_nodes);
        assert!(found.assertions.len() + found.relations.len() <= limits.max_edges);
        assert!(serde_json::to_vec(&found).unwrap().len() <= limits.max_text_bytes);
        assert!(found
            .paths
            .iter()
            .all(|path| !path.reason.is_empty() && path.score.is_finite()));
        if limits.max_hops == 0 {
            assert!(found.assertions.is_empty());
        } else {
            assert!(found.truncated);
        }
        if limits.max_edges == 3 {
            assert_eq!(found.assertions.len(), 3);
            assert_eq!(found.entities.len(), 4);
        }
    }
    assert_eq!(graph.inner.state.lock().snapshot.entities.len(), 81);
}

#[test]
fn same_name_entities_with_conflicting_identities_cannot_be_merged() {
    let dir = Temp::new();
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    let mut source = source("source-a", domain());
    source.entry.body = "数据库B database-instance-first 数据库B database-instance-second".into();
    let mut first = entity("database-first", "数据库B", &source);
    first.identity = Some("database-instance-first".into());
    first.evidence = vec![evidence(&source, &source.entry.body)];
    let mut second = entity("database-second", "数据库B", &source);
    second.identity = Some("database-instance-second".into());
    second.evidence = vec![evidence(&source, &source.entry.body)];
    commit(
        &graph,
        0,
        vec![
            GraphRecord::Source(source),
            GraphRecord::Entity(first),
            GraphRecord::Entity(second),
        ],
    )
    .unwrap();
    assert!(graph
        .merge_entities(
            1,
            &GraphRecordTarget {
                id: "database-first".into(),
                expected_revision: 1
            },
            &GraphRecordTarget {
                id: "database-second".into(),
                expected_revision: 1
            },
            &Owner,
            &Owner,
            11,
        )
        .is_err());
    drop(graph);
    let graph = MemoryGraphStore::open(&dir.0).unwrap();
    let state = graph.inner.state.lock();
    assert_eq!(state.snapshot.revision, 1);
    assert_eq!(state.snapshot.entities.len(), 2);
    assert!(state
        .snapshot
        .entities
        .values()
        .all(|entity| entity.meta.status == GraphStatus::Active && entity.meta.revision == 1));
}
