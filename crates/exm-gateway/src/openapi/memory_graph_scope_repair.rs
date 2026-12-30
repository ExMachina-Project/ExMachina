//! 专用旧项目归属修复；计划不是授权票据，普通图编辑仍无搬域权。
use super::{error_response, Endpoint};
use serde_json::{json, Value};

fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object","additionalProperties":false,"properties":properties,"required":required})
}
fn reference(name: &str) -> Value {
    json!({"$ref":format!("#/components/schemas/{name}")})
}
fn record_id() -> Value {
    json!({"type":"string","pattern":"^[A-Za-z0-9_.:-]{1,128}$(?![\\s\\S])"})
}
fn project_id() -> Value {
    json!({"type":"string","minLength":1,"maxLength":256,"pattern":"^[^\\u0000-\\u001f\\u007f-\\u009f]+$(?![\\s\\S])"})
}
fn revision() -> Value {
    json!({"type":"integer","minimum":1,"maximum":9_007_199_254_740_990u64})
}
fn targets() -> Value {
    json!({"type":"array","minItems":1,"maxItems":256,"items":reference("GraphScopeRepairTarget")})
}

pub(super) fn schemas() -> Value {
    let receipt = object(
        json!({"changeId":record_id(),"revision":{"type":"integer","minimum":1,"maximum":9_007_199_254_740_991u64},"recordsChanged":{"type":"integer","minimum":1,"maximum":256}}),
        &["changeId", "revision", "recordsChanged"],
    );
    json!({
        "GraphScopeRepairTarget":object(json!({"id":record_id(),"expectedRevision":revision()}), &["id","expectedRevision"]),
        "GraphScopeRepairSourceVersion":object(json!({"id":record_id(),"expectedVersion":revision()}), &["id","expectedVersion"]),
        "GraphScopeRepairPlan":object(json!({"expectedRevision":revision(),"projectId":project_id(),"targets":targets(),
            "sourceVersions":{"type":"array","minItems":1,"maxItems":256,"items":reference("GraphScopeRepairSourceVersion")},
            "fingerprint":{"type":"string","pattern":"^[0-9a-f]{64}$(?![\\s\\S])"}}),
            &["expectedRevision","projectId","targets","sourceVersions","fingerprint"]),
        "GraphScopeRepairPlanRequest":object(json!({"expectedRevision":revision(),"targets":targets()}), &["expectedRevision","targets"]),
        "GraphScopeRepairConfirmRequest":object(json!({"plan":reference("GraphScopeRepairPlan"),"confirmed":{"const":true}}), &["plan","confirmed"]),
        "GraphScopeRepairPlanResult":object(json!({"target":project_id(),"projectId":project_id(),"plan":reference("GraphScopeRepairPlan"),
            "committed":{"const":false},"replayAllowed":{"const":false}}), &["target","projectId","plan","committed","replayAllowed"]),
        "GraphScopeRepairConfirmResult":object(json!({"target":project_id(),"projectId":project_id(),"receipt":receipt,
            "committed":{"const":true},"replayAllowed":{"const":false}}), &["target","projectId","receipt","committed","replayAllowed"])
    })
}

pub(super) fn describe(endpoint: Endpoint) -> Endpoint {
    match (endpoint.method, endpoint.path) {
        ("post", "/api/memory/graph/scope-repair/plan") => endpoint.json_request("GraphScopeRepairPlanRequest",
            json!({"expectedRevision":1,"targets":[{"id":"legacy-source","expectedRevision":1}]})),
        ("post", "/api/memory/graph/scope-repair/confirm") => endpoint.json_request("GraphScopeRepairConfirmRequest", json!({
            "plan":{"expectedRevision":1,"projectId":"explicit-approved-project","targets":[{"id":"legacy-source","expectedRevision":1}],
                "sourceVersions":[{"id":"legacy-source","expectedVersion":1}],"fingerprint":"a".repeat(64)},"confirmed":true})),
        _ => endpoint,
    }
}

pub(super) fn decorate_operation(path: &str, operation: &mut Value) {
    let result = match path {
        "/api/memory/graph/scope-repair/plan" => "GraphScopeRepairPlanResult",
        "/api/memory/graph/scope-repair/confirm" => "GraphScopeRepairConfirmResult",
        _ => return,
    };
    operation["x-required-feature"] = json!("memory-graph-scope-repair-v1");
    operation["x-configured-auth-required"] = json!(true);
    operation["description"] = json!("须已配置管理密钥、显式target及X-Exm-Workspace批准项目。目标项目键由受信入口固定，不能从cwd、侧栏或管理登录推导；完整1..256条双向引用闭包、逐来源版本及计划摘要须用户明确批准。计划只读，不自动补目标；确认保留正文、其他归属轴、学习冻结及全部旧版本。只有旧project缺项目身份可修复，普通upsert不获得搬域权。不调用模型、外发或迁移全库。跨历史/来源/去重键/图的提交不是事务，首次耐久屏障后任何未知均关闭同根准入，保留证据，不清屏障、不自动恢复或重放。请求最大256KiB。完整提交后失权另报scope_repair_delivery_unconfirmed，不返回旧回执，不倒改存储或补签重放。" );
    operation["parameters"] = json!([
        {"name":"target","in":"query","required":true,"schema":project_id(),"description":"明确组ID或single:<id>，不切换实例默认对象"},
        {"name":"X-Exm-Workspace","in":"header","required":true,"schema":{"type":"string","minLength":1,"maxLength":12288},
            "description":"百分号编码后的明确批准项目绝对路径；计划projectId须匹配该根的项目键"}
    ]);
    operation["responses"]["200"]["content"] =
        json!({"application/json":{"schema":reference(result)}});
    for (status, description) in [
        ("400", "计划或确认输入无效，未扩大批准映射"),
        ("403", "缺当前管理身份或独立目标项目/来源授权"),
        ("404", "目标、原来源或批准范围不可见"),
        ("409", "图/来源/目标版本或计划摘要变化；仅显式重读"),
        ("413", "请求或引用闭包超限"),
        (
            "503",
            "归属修复或完成审计待核验；保留屏障和真实证据，不重放",
        ),
    ] {
        operation["responses"][status] = error_response(description);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn 专用修复计划schema保留全部版本映射_不混入正文或自动执行票据() {
        use exm_core::memory::graph::{
            GraphRecordTarget, GraphScopeRepairPlan, GraphScopeRepairSourceVersion,
        };
        let plan = GraphScopeRepairPlan {
            expected_revision: 3,
            project_id: "explicit-project".into(),
            targets: vec![GraphRecordTarget {
                id: "source-a".into(),
                expected_revision: 2,
            }],
            source_versions: vec![GraphScopeRepairSourceVersion {
                id: "source-a".into(),
                expected_version: 1,
            }],
            fingerprint: "b".repeat(64),
        };
        let value = serde_json::to_value(plan).unwrap();
        let schema = schemas();
        let plan_schema = &schema["GraphScopeRepairPlan"];
        let actual: std::collections::BTreeSet<_> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let expected: std::collections::BTreeSet<_> = plan_schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect();
        assert_eq!(actual, expected);
        assert_eq!(plan_schema["additionalProperties"], false);
        assert_eq!(plan_schema["properties"]["targets"]["maxItems"], 256);
        assert_eq!(
            schema["GraphScopeRepairConfirmRequest"]["properties"]["confirmed"]["const"],
            true
        );
        assert!(plan_schema["properties"].get("body").is_none());
        assert!(plan_schema["properties"].get("authority").is_none());
    }
}
