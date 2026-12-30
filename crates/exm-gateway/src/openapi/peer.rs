//! peer-agent-groups-v1：静态协议镜像；不把观察字段当作授权。
use super::{error_response, Endpoint};
use serde_json::{json, Value};

fn reference() -> Value {
    json!({"type":"string","pattern":"^[A-Za-z0-9_:-]{1,128}$"})
}
fn integer(minimum: u64) -> Value {
    json!({"type":"integer","minimum":minimum,"maximum":9_007_199_254_740_991u64})
}
fn nullable(schema: Value) -> Value {
    json!({"anyOf":[schema,{"type":"null"}]})
}
fn array(items: Value, max: usize) -> Value {
    json!({"type":"array","items":items,"maxItems":max})
}
fn object(fields: &[(&str, Value)], required: &[&str]) -> Value {
    json!({"type":"object","additionalProperties":false,"properties":fields.iter().map(|(name,value)|((*name).to_string(),value.clone())).collect::<serde_json::Map<_,_>>(),"required":required})
}
fn control(action: &str, fields: &[(&str, Value)]) -> Value {
    let mut properties = vec![("action", json!({"const":action}))];
    properties.extend_from_slice(fields);
    let required: Vec<_> = properties.iter().map(|(name, _)| *name).collect();
    object(&properties, &required)
}
pub(super) fn schemas() -> Value {
    let string = json!({"type":"string"});
    let digest = json!({"type":"string","pattern":"^[a-f0-9]{64}$"});
    let resolution = json!({"type":"string","enum":["confirmed_applied","confirmed_not_applied"]});
    let summary = object(
        &[
            ("id", reference()),
            ("sessionId", reference()),
            ("groupId", reference()),
            ("revision", integer(1)),
            (
                "status",
                json!({"enum":["active","completed","partial","blocked","cancelled","interrupted"]}),
            ),
            ("objective", string.clone()),
            ("reporter", reference()),
            ("reporterReason", string.clone()),
            ("startedAtMs", integer(1)),
            ("deadlineAtMs", integer(1)),
            (
                "modelCalls",
                json!({"type":"integer","minimum":0,"maximum":64}),
            ),
            (
                "knownTokens",
                json!({"type":"integer","minimum":0,"maximum":262144}),
            ),
            (
                "reservedTokens",
                json!({"type":"integer","minimum":0,"maximum":262144}),
            ),
            (
                "taskCount",
                json!({"type":"integer","minimum":1,"maximum":128}),
            ),
        ],
        &[
            "id",
            "sessionId",
            "groupId",
            "revision",
            "status",
            "objective",
            "reporter",
            "reporterReason",
            "startedAtMs",
            "deadlineAtMs",
            "modelCalls",
            "knownTokens",
            "reservedTokens",
            "taskCount",
        ],
    );
    let task = object(
        &[
            ("id", reference()),
            ("revision", integer(1)),
            ("objective", string.clone()),
            ("acceptance", array(string.clone(), 16)),
            ("dependencies", array(reference(), 32)),
            ("owner", nullable(reference())),
            ("proposedBy", nullable(reference())),
            ("suggestedOwner", nullable(reference())),
            (
                "status",
                json!({"enum":["proposed","ready","claimed","running","review","done","blocked","cancelled","interrupted"]}),
            ),
            (
                "transfers",
                json!({"type":"integer","minimum":0,"maximum":4}),
            ),
            (
                "transfer",
                nullable(object(
                    &[("to", reference()), ("proposedAtRevision", integer(1))],
                    &["to", "proposedAtRevision"],
                )),
            ),
            ("evidence", array(string.clone(), 32)),
            ("blockers", array(string.clone(), 16)),
            ("result", nullable(string.clone())),
            (
                "completionReason",
                nullable(
                    json!({"enum":["completed","in_progress","blocked","awaiting_decision","cancelled","timed_out","failed"]}),
                ),
            ),
            ("userAccepted", json!({"type":"boolean"})),
        ],
        &[
            "id",
            "revision",
            "objective",
            "acceptance",
            "dependencies",
            "owner",
            "proposedBy",
            "suggestedOwner",
            "status",
            "transfers",
            "transfer",
            "evidence",
            "blockers",
            "result",
            "completionReason",
            "userAccepted",
        ],
    );
    let mut run = summary.clone();
    let extras = [
        (
            "instances",
            array(json!({"$ref":"#/components/schemas/PeerInstance"}), 8),
        ),
        (
            "tasks",
            array(json!({"$ref":"#/components/schemas/PeerTask"}), 128),
        ),
        (
            "messages",
            array(json!({"$ref":"#/components/schemas/PeerMessage"}), 256),
        ),
        ("blockers", array(string.clone(), 256)),
        ("report", nullable(string.clone())),
        (
            "projectWrite",
            nullable(json!({"$ref":"#/components/schemas/PeerProjectWrite"})),
        ),
    ];
    for (name, schema) in extras {
        run["properties"][name] = schema;
        run["required"].as_array_mut().unwrap().push(json!(name));
    }
    json!({
        "GroupType":{"type":"string","enum":["hierarchical","peer"],"default":"hierarchical","description":"未知值拒绝；缺省仅兼容旧层级组，不自动转换。"},
        "PeerStartOptions":object(&[("instances",array(reference(),8)),("reporterIndex",integer(0))],&[]),
        "SessionChatInput":{"type":"object","required":["text"],"properties":{
            "text":{"type":"string","minLength":1},"images":array(string.clone(),32),"mode":{"type":"string","enum":["direct","full"]},
            "agent":string,"peer":{"$ref":"#/components/schemas/PeerStartOptions"}},
            "description":"peer仅用于原平级根；instances为空/省略使用完整默认roster，不静默截断，显式选择须2–8实例。reporterIndex是本次roster的0-based索引。peer根拒绝agent/mode/images和运行中steering；证据会话只读。"},
        "CreateGroupInput":{"type":"object","required":["name"],"properties":{
            "name":{"type":"string","minLength":1},"id":{"type":"string"},"description":{"type":"string"},"template":{"type":"string"},
            "groupType":{"$ref":"#/components/schemas/GroupType"},"primary":{"type":["string","null"]},
            "memberIds":array(reference(),64),"members":{"type":"array","maxItems":64,"items":{"type":"object"}},
            "prompts":{"type":"object","additionalProperties":{"type":"string"}}},
            "description":"peer须已配置且匹配的管理密钥，至少两不重复成员，不得primary/template。memberIds显式复制独立档案及提示词；与完整members/prompts二选一。不切换全局目标、不启动执行。"},
        "ConvertGroupInput":object(&[("expectedType",json!({"$ref":"#/components/schemas/GroupType"})),("groupType",json!({"$ref":"#/components/schemas/GroupType"})),("primary",nullable(reference()))],&["expectedType","groupType"]),
        "PeerRunSummary":summary,"PeerRun":run,"PeerTask":task,
        "PeerInstance":object(&[("id",reference()),("definitionId",reference()),("name",json!({"type":"string"})),("evidenceSession",reference()),("status",json!({"enum":["idle","running","stopped","interrupted"]})),("modelCalls",json!({"type":"integer","minimum":0,"maximum":24}))],&["id","definitionId","name","evidenceSession","status","modelCalls"]),
        "PeerMessage":object(&[("id",reference()),("fromInstance",reference()),("toInstance",reference()),("taskRef",reference()),("causalRef",nullable(reference())),("sequence",integer(1)),("text",json!({"type":"string"}))],&["id","fromInstance","toInstance","taskRef","causalRef","sequence","text"]),
        "PeerControlInput":object(&[("expectedRevision",integer(1)),("command",json!({"$ref":"#/components/schemas/PeerControl"}))],&["expectedRevision","command"]),
        "PeerRecoverInput":object(&[("expectedRevision",integer(1))],&["expectedRevision"]),
        "PeerControl":{"oneOf":[control("stop_run",&[]),control("stop_instance",&[("instanceId",reference())]),control("set_reporter",&[("instanceId",reference())]),
            control("accept_task",&[("taskId",reference()),("expectedTaskRevision",integer(1))]),control("dispute_task",&[("taskId",reference()),("expectedTaskRevision",integer(1)),("reason",json!({"type":"string","minLength":1,"maxLength":2048}))]),
            control("verify_project_write",&[("expectedEpoch",integer(1)),("actionDigest",digest.clone()),("writerQuiescent",json!({"const":true})),("resolution",resolution.clone()),("evidence",json!({"type":"string","minLength":1,"maxLength":4096}))])]},
        "PeerWriteVerification":object(&[("runId",reference()),("instanceId",reference()),("epoch",integer(1)),("actionDigest",digest.clone()),("resolution",resolution),
            ("evidence",json!({"type":"string"})),("actor",json!({"type":"string"})),("occurredAt",json!({"type":"string"}))],&["runId","instanceId","epoch","actionDigest","resolution","evidence","actor","occurredAt"]),
        "PeerProjectWrite":object(&[("epoch",integer(0)),("pendingInstance",nullable(reference())),("actionDigest",digest),
            ("actions",array(json!({"type":"object","description":"原根/原实例的ToolActionRecord，含宿主action/call/node归属；不包含可重放参数。"}),2000)),
            ("hasLiveHost",json!({"type":"boolean"})),("storageUnconfirmed",json!({"type":"boolean"})),("lastVerification",nullable(json!({"$ref":"#/components/schemas/PeerWriteVerification"})))],
            &["epoch","pendingInstance","actionDigest","actions","hasLiveHost","storageUnconfirmed","lastVerification"])
    })
}

pub(super) fn describe(endpoint: Endpoint) -> Endpoint {
    match (endpoint.method,endpoint.path) {
        ("post","/api/groups") => endpoint.json_request("CreateGroupInput",json!({"name":"Peer reviewers","groupType":"peer","memberIds":["reviewer","tester"]})),
        ("put","/api/groups/:id/type") => endpoint.json_request("ConvertGroupInput",json!({"expectedType":"hierarchical","groupType":"peer"})),
        ("post","/api/sessions/:id/chat") => endpoint.json_request("SessionChatInput",json!({"text":"Review the approved project","peer":{"instances":["reviewer","reviewer"],"reporterIndex":1}})),
        ("post","/api/sessions/:session/peer-runs/:run/control") => endpoint.json_request("PeerControlInput",json!({"expectedRevision":1,"command":{"action":"stop_run"}})),
        ("post","/api/sessions/:session/peer-runs/:run/recover") => endpoint.json_request("PeerRecoverInput",json!({"expectedRevision":1})),
        _ => endpoint,
    }
}

pub(super) fn decorate_operation(method: &str, path: &str, operation: &mut Value) {
    if path.contains("/peer-runs") {
        operation["description"] = json!("peer-agent-groups-v1；已配置且匹配的管理密钥及原会话冻结项目必需。入口共用CommandService的可信身份/作用域/耐久审计/领域CAS；目录可见不等于执行授权。控制绑定显式run与revision，无隐式最新任务。请求体≤16KiB；冲突或提交未知绝不自动重放。核验只解除旧项目写屏障，不改工具证据、任务验收或预算。当前耐久后端仅POSIX、单写进程内协调。");
        operation["parameters"] = json!([{"name":"X-Exm-Workspace","in":"header","required":true,"schema":{"type":"string"},"description":"原会话冻结的绝对工作区，按encodeURIComponent编码；不是侧栏当前目录。"}]);
        operation["x-required-feature"] = json!("peer-agent-groups-v1");
        operation["x-configured-auth-required"] = json!(true);
        for (status, description) in [
            ("400", "参数/状态非法，未自动重放"),
            ("403", "缺少配置的管理密钥或可信用户身份"),
            ("404", "原会话/项目/根归属不符"),
            ("409", "原根/事项/项目版本或动作摘要冲突；先显式重读"),
            ("413", "请求体超过16KiB"),
            ("503", "存储或审计回执未知；可能已提交，禁止自动重放"),
        ] {
            operation["responses"][status] = error_response(description);
        }
        if method == "get" && path.ends_with("/peer-runs") {
            operation["responses"]["200"]["content"] = json!({"application/json":{"schema":array(json!({"$ref":"#/components/schemas/PeerRunSummary"}),256)}});
        } else {
            operation["responses"]["200"]["content"] =
                json!({"application/json":{"schema":{"$ref":"#/components/schemas/PeerRun"}}});
        }
    }
    if path == "/api/groups/:id/type" {
        operation["description"] = json!("须配置且匹配管理密钥；运行中、内置组、旧会话损坏/冻结失败及提交未知均拒绝。expectedType做CAS，旧会话保留快照；转回hierarchical须明确primary。PUT组编辑不能暗改类型，省略类型不重置。");
        operation["x-required-feature"] = json!("peer-agent-groups-v1");
        operation["responses"]["403"] = error_response("管理密钥未配置或不匹配");
        operation["responses"]["409"] = error_response("转换冲突或提交未知；重新读取，不自动重放");
    }
    if path == "/api/groups" && method == "post" {
        operation["responses"]["201"] =
            json!({"description":"显式peer组创建成功；未启动模型/工具，也未切换全局目标"});
        operation["responses"]["403"] = error_response("创建peer组需要已配置且匹配的管理密钥");
    }
    if path == "/api/sessions/:id/chat" && method == "post" {
        operation["responses"]["202"] = json!({"description":"受理异步任务，不等于执行成功；peer运行拒绝steering，过程读取事件和任务板"});
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn peer_contract_keeps_scope_cas_and_no_replay_visible() {
        let doc = super::super::generate();
        for path in [
            "/api/sessions/{session}/peer-runs",
            "/api/sessions/{session}/peer-runs/{run}",
        ] {
            assert_eq!(
                doc["paths"][path]["get"]["x-configured-auth-required"],
                true
            );
            assert_eq!(doc["paths"][path]["get"]["parameters"][0]["required"], true);
        }
        assert_eq!(
            doc["components"]["schemas"]["PeerControlInput"]["additionalProperties"],
            false
        );
        assert!(doc["components"]["schemas"]["PeerControl"]["oneOf"]
            .as_array()
            .unwrap()
            .iter()
            .any(|schema| schema["properties"]["action"]["const"] == "verify_project_write"));
        assert!(
            doc["paths"]["/api/sessions/{session}/peer-runs/{run}/control"]["post"]["responses"]
                ["503"]
                .is_object()
        );
    }
}
