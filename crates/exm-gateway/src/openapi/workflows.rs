//! Existing queue/goal/spec/plan wire contracts, with examples from Core types.
use super::{error_response, Endpoint};
use exm_core::{plan::PlanItem, task_queue::*, types::ToolScope, workflow::*};
use serde_json::{json, Value};

fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object","additionalProperties":false,"properties":properties,"required":required})
}
fn reference(name: &str) -> Value {
    json!({"$ref":format!("#/components/schemas/{name}")})
}
fn array(item: Value) -> Value {
    json!({"type":"array","items":item})
}
fn nullable(value: Value) -> Value {
    json!({"anyOf":[value,{"type":"null"}]})
}

pub(super) fn schemas() -> Value {
    let text = json!({"type":"string"});
    let count = json!({"type":"integer","minimum":0});
    let revision = json!({"type":"integer","minimum":1});
    let boolean = json!({"type":"boolean"});
    let plan_mode = json!({"enum":["plan","execute"]});
    let mut schemas = json!({
        "GoalStatus":{"type":"string","enum":[GoalStatus::Active,GoalStatus::Paused,GoalStatus::Completed,GoalStatus::Blocked,GoalStatus::Cleared]},
        "GoalState":object(json!({"id":text,"revision":revision,"objective":text,"status":reference("GoalStatus"),
            "acceptance":array(text.clone()),"verification":array(text.clone()),"tokenBudget":count,"note":text,
            "audit":array(text.clone()),"autoContinue":boolean,"continueRoundsUsed":count,"createdAt":text,"updatedAt":text}),
            &["id","revision","objective","status","acceptance","verification","continueRoundsUsed","createdAt","updatedAt"]),
        "SpecState":object(json!({"id":text,"revision":revision,"goalId":text,"objective":text,"scope":array(text.clone()),
            "constraints":array(text.clone()),"acceptance":array(text.clone()),"verification":array(text.clone()),
            "source":text,"updatedAt":text,"redacted":boolean}),
            &["id","revision","objective","scope","constraints","acceptance","verification","source","updatedAt","redacted"]),
        "PlanItem":object(json!({"id":text,"tool":text,"target":text,"action":text,"args":{},"createdAt":text}),
            &["id","tool","target","action","args","createdAt"]),
        "PlanSnapshot":object(json!({"sessionId":text,"mode":plan_mode,"items":array(reference("PlanItem")),"count":count}),
            &["sessionId","mode","items","count"]),
        "WorkflowView":object(json!({"sessionId":text,"goal":nullable(reference("GoalState")),"spec":nullable(reference("SpecState")),
            "plan":object(json!({"mode":plan_mode,"items":array(reference("PlanItem")),"count":count}),&["mode","items","count"]),
            "todoPresent":boolean}),&["sessionId","goal","spec","plan","todoPresent"]),
        "QueuedTask":object(json!({"id":text,"seq":revision,"task":text,"runMode":{"enum":["queued","parallel"]},
            "status":{"enum":["queued","dispatching","running","done","failed","cancelled","blocked","pending_recovery"]},
            "spawnId":text,"source":text,"workspace":text,"revision":revision,"created_at":text,"finished_at":text,"note":text,"audit":array(text.clone())}),
            &["id","seq","task","runMode","status","revision","created_at"]),
        "QueueBatch":object(json!({"batchId":text,"taskIds":array(text.clone()),
            "status":{"enum":["authorized","running","done","stopped","blocked","pending_recovery"]},
            "authorizedAt":text,"authorizedBy":text,"toolScope":{"enum":[ToolScope::Chat,ToolScope::Tools,ToolScope::Computer]},
            "stopRequested":boolean,"reason":text}),
            &["batchId","taskIds","status","authorizedAt","authorizedBy","toolScope","stopRequested"]),
        "QueueSnapshot":object(json!({"items":array(reference("QueuedTask")),"batch":nullable(reference("QueueBatch")),
            "running":count,"queued":count}),&["items","batch","running","queued"]),
        "QueueBudget":{"oneOf":[object(json!({"enabled":{"const":false}}),&["enabled"]),
            object(json!({"enabled":{"const":true},"scope":{"enum":["Chat","Tools","Computer"]},"rootSession":text,
                "perTurn":count,"turnUsed":count,"perSession":count,"sessionUsed":count,"perWindow":count,"windowUsed":count,"windowSecs":count}),
                &["enabled","scope","rootSession","perTurn","turnUsed","perSession","sessionUsed","perWindow","windowUsed","windowSecs"])]},
        "HttpQueueSnapshot":object(json!({"sessionId":text,"items":array(reference("QueuedTask")),"batch":nullable(reference("QueueBatch")),
            "running":count,"queued":count,"budget":reference("QueueBudget")}),&["sessionId","items","batch","running","queued","budget"]),
        "QueueAddRequest":object(json!({"task":{"type":"string","minLength":1},"source":nullable(text.clone())}),&["task"]),
        "QueueEditRequest":object(json!({"task":{"type":"string","minLength":1},"revision":nullable(count.clone())}),&["task"]),
        "QueueMoveRequest":object(json!({"position":count}),&["position"]),
        "QueueAddReceipt":object(json!({"ok":{"const":true},"status":{"const":"queued"},"queueId":text,"seq":revision,"pending":{"const":true}}),
            &["ok","status","queueId","seq","pending"]),
        "QueueRunReceipt":object(json!({"ok":{"const":true},"status":{"const":"authorized"},"batch":reference("QueueBatch"),"pending":{"const":true}}),
            &["ok","status","batch","pending"]),
        "QueueStopReceipt":object(json!({"ok":{"const":true},"status":text,"batch":reference("QueueBatch"),"toolsExecuted":count}),
            &["ok","status","batch","toolsExecuted"]),
        "QueueEditReceipt":object(json!({"ok":{"const":true},"item":reference("QueuedTask")}),&["ok","item"]),
        "QueueMoveReceipt":object(json!({"ok":{"const":true},"items":array(reference("QueuedTask"))}),&["ok","items"]),
        "QueueRemoveReceipt":object(json!({"ok":{"const":true},"status":{"const":"removed"},"queueId":text}),&["ok","status","queueId"]),
        "QueueClearReceipt":object(json!({"ok":{"const":true},"status":{"const":"cleared"},"sessionId":text}),&["ok","status","sessionId"]),
        "PlanDecisionRequest":object(json!({"action":{"enum":["approve","reject","setMode"]},"plan":nullable(boolean.clone())}),&["action"]),
        "PlanDecisionReceipt":{"oneOf":[
            object(json!({"sessionId":text,"applied":array(object(json!({"itemId":text,"tool":text,"target":text,"ok":boolean}),&["itemId","tool","target","ok"])),
                "okCount":count,"failCount":count}),&["sessionId","applied","okCount","failCount"]),
            object(json!({"sessionId":text,"kept":count,"mode":plan_mode}),&["sessionId","kept","mode"]),
            object(json!({"sessionId":text,"mode":plan_mode}),&["sessionId","mode"]) ]}
    });
    let time = "2026-12-30T00:00:00Z";
    let goal = GoalState {
        id: "fixture-goal".into(),
        revision: 1,
        objective: "Inspect isolated fixture".into(),
        status: GoalStatus::Paused,
        acceptance: vec!["Read original bytes".into()],
        verification: Vec::new(),
        token_budget: Some(1000),
        note: Some("Await user".into()),
        audit: vec!["pause@1".into()],
        auto_continue: false,
        continue_rounds_used: 0,
        created_at: time.into(),
        updated_at: time.into(),
    };
    let spec = SpecState {
        id: "fixture-spec".into(),
        revision: 1,
        goal_id: Some(goal.id.clone()),
        objective: goal.objective.clone(),
        scope: vec!["temporary project".into()],
        constraints: vec!["Do not publish".into()],
        acceptance: goal.acceptance.clone(),
        verification: Vec::new(),
        source: "user".into(),
        updated_at: time.into(),
        redacted: false,
    };
    let item = PlanItem {
        id: "fixture-plan".into(),
        tool: "edit".into(),
        target: "fixture.txt".into(),
        action: "edit".into(),
        args: json!({"path":"fixture.txt"}),
        created_at: time.into(),
    };
    let queued = QueuedTask {
        id: "fixture-queue".into(),
        seq: 1,
        task: "Read isolated fixture".into(),
        run_mode: "queued".into(),
        status: "queued".into(),
        spawn_id: String::new(),
        source: "fixture".into(),
        workspace: None,
        revision: 1,
        created_at: time.into(),
        finished_at: None,
        note: None,
        audit: Vec::new(),
    };
    let batch = QueueBatch {
        batch_id: "fixture-batch".into(),
        task_ids: vec![queued.id.clone()],
        status: "authorized".into(),
        authorized_at: time.into(),
        authorized_by: "fixture-user".into(),
        tool_scope: ToolScope::Tools,
        stop_requested: false,
        reason: None,
    };
    schemas["GoalState"]["examples"] = json!([goal]);
    schemas["SpecState"]["examples"] = json!([spec]);
    schemas["PlanItem"]["examples"] = json!([item]);
    schemas["QueuedTask"]["examples"] = json!([queued]);
    schemas["QueueBatch"]["examples"] = json!([batch]);
    schemas["QueueSnapshot"]["examples"] = json!([QueueSnapshot {
        items: vec![queued],
        batch: Some(batch),
        running: 0,
        queued: 1
    }]);
    schemas["WorkflowView"]["examples"] = json!([{"sessionId":"fixture-session","goal":goal,"spec":spec,
        "plan":{"mode":"plan","items":[item],"count":1},"todoPresent":false}]);
    schemas
}

pub(super) fn describe(endpoint: Endpoint) -> Endpoint {
    match (endpoint.method, endpoint.path) {
        ("get", "/api/sessions/:id/workflow") => endpoint.json_response(
            "WorkflowView",
            json!({"sessionId":"fixture-session","goal":null,"spec":null,
            "plan":{"mode":"execute","items":[],"count":0},"todoPresent":false}),
        ),
        ("get", "/api/sessions/:id/plan") => endpoint.json_response(
            "PlanSnapshot",
            json!({"sessionId":"fixture-session","mode":"execute","items":[],"count":0}),
        ),
        ("post", "/api/sessions/:id/plan") => {
            endpoint.json_request("PlanDecisionRequest", json!({"action":"reject"}))
        }
        ("post", "/api/sessions/:id/queue") => endpoint.json_request(
            "QueueAddRequest",
            json!({"task":"Read isolated fixture","source":"webui"}),
        ),
        ("patch", "/api/sessions/:id/queue/:qid") => endpoint.json_request(
            "QueueEditRequest",
            json!({"task":"Read corrected fixture","revision":1}),
        ),
        ("post", "/api/sessions/:id/queue/:qid/move") => {
            endpoint.json_request("QueueMoveRequest", json!({"position":1}))
        }
        _ => endpoint,
    }
}

pub(super) fn decorate_operation(method: &str, path: &str, operation: &mut Value) {
    let schema = match (method, path) {
        ("get", "/api/sessions/:id/queue") => "HttpQueueSnapshot",
        ("post", "/api/sessions/:id/queue") => "QueueAddReceipt",
        ("post", "/api/sessions/:id/queue/run") => "QueueRunReceipt",
        ("post", "/api/sessions/:id/queue/stop") => "QueueStopReceipt",
        ("patch", "/api/sessions/:id/queue/:qid") => "QueueEditReceipt",
        ("delete", "/api/sessions/:id/queue/:qid") => "QueueRemoveReceipt",
        ("post", "/api/sessions/:id/queue/:qid/move") => "QueueMoveReceipt",
        ("delete", "/api/sessions/:id/queue") => "QueueClearReceipt",
        ("post", "/api/sessions/:id/plan") => "PlanDecisionReceipt",
        ("get", "/api/sessions/:id/plan" | "/api/sessions/:id/workflow") => return,
        _ => return,
    };
    operation["responses"]["200"]["content"] =
        json!({"application/json":{"schema":reference(schema)}});
    if method == "post"
        && matches!(
            path,
            "/api/sessions/:id/queue" | "/api/sessions/:id/queue/run"
        )
    {
        let responses = operation["responses"].as_object_mut().unwrap();
        let success = responses.remove("200").unwrap();
        responses.insert("202".into(), success);
    }
    operation["responses"]["400"] = error_response("参数、版本或当前状态不允许该操作");
    operation["responses"]["404"] = error_response("原会话或目标条目不可用");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workflow_examples_keep_actual_mixed_wire_names_and_omission_rules() {
        let schemas = schemas();
        for name in [
            "GoalState",
            "SpecState",
            "PlanItem",
            "QueuedTask",
            "QueueBatch",
            "QueueSnapshot",
            "WorkflowView",
        ] {
            for value in schemas[name]["examples"].as_array().unwrap() {
                for field in value.as_object().unwrap().keys() {
                    assert!(
                        schemas[name]["properties"].get(field).is_some(),
                        "{name} omitted {field}"
                    );
                }
                for required in schemas[name]["required"].as_array().unwrap() {
                    assert!(
                        value.get(required.as_str().unwrap()).is_some(),
                        "{name} requires {required}"
                    );
                }
            }
        }
        let item = &schemas["QueuedTask"]["examples"][0];
        assert!(item.get("created_at").is_some());
        assert!(item.get("createdAt").is_none());
        assert!(item.get("spawnId").is_none());
        assert!(schemas["GoalState"]["examples"][0]
            .get("autoContinue")
            .is_none());
    }

    #[test]
    fn queue_acceptance_is_202_and_read_views_use_their_actual_schemas() {
        let doc = super::super::generate();
        for path in ["/api/sessions/{id}/queue", "/api/sessions/{id}/queue/run"] {
            assert!(doc["paths"][path]["post"]["responses"]["202"].is_object());
            assert!(doc["paths"][path]["post"]["responses"].get("200").is_none());
        }
        assert_eq!(
            doc["paths"]["/api/sessions/{id}/workflow"]["get"]["responses"]["200"]["content"]
                ["application/json"]["schema"]["$ref"],
            "#/components/schemas/WorkflowView"
        );
        assert!(doc["paths"].get("/api/sessions/{id}/goal").is_none());
    }
}
