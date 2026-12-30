//! 会话临时指令协议。控制绑定原版本；读面不提取、不激活旧状态。
use super::{error_response, Endpoint};
use serde_json::{json, Value};
fn reference() -> Value {
    json!({"type":"string","pattern":"^[A-Za-z0-9_:-]{1,128}$"})
}
fn integer() -> Value {
    json!({"type":"integer","minimum":0,"maximum":9_007_199_254_740_991u64})
}
fn schema(name: &str) -> Value {
    json!({"$ref":format!("#/components/schemas/{name}")})
}
fn nullable(value: Value) -> Value {
    json!({"anyOf":[value,{"type":"null"}]})
}
fn array(value: Value, max: usize) -> Value {
    json!({"type":"array","items":value,"maxItems":max})
}
fn object(properties: &[(&str, Value)]) -> Value {
    json!({"type":"object","additionalProperties":false,"properties":properties.iter().map(|(key,value)| (key.to_string(),value.clone())).collect::<serde_json::Map<_,_>>(),
        "required":properties.iter().map(|(key,_)| *key).collect::<Vec<_>>()})
}
pub(super) fn schemas() -> Value {
    let string = json!({"type":"string","minLength":1});
    let boolean = json!({"type":"boolean"});
    let hash = json!({"type":"string","pattern":"^[a-f0-9]{64}$"});
    let mut controls: Vec<Value> = ["pin", "unpin", "revoke", "restore"]
        .iter()
        .map(|action| object(&[("action", json!({"const":action})), ("id", reference())]))
        .collect();
    controls.push(object(&[
        ("action", json!({"const":"revise"})),
        ("id", reference()),
        (
            "text",
            json!({"type":"string","minLength":1,"maxLength":1000}),
        ),
    ]));
    for action in ["begin_task", "end_task"] {
        controls.push(object(&[
            ("action", json!({"const":action})),
            ("taskRef", reference()),
        ]));
    }
    controls.push(object(&[
        ("action", json!({"const":"bind_task"})),
        ("id", reference()),
        ("taskRef", reference()),
    ]));
    controls.push(object(&[("action", json!({"const":"close_session"}))]));
    controls.push(object(&[
        ("action", json!({"const":"discard_input"})),
        ("messageId", reference()),
    ]));
    controls.push(object(&[
        ("action", json!({"const":"reconcile"})),
        ("inputHead", hash.clone()),
        ("keepIds", array(reference(), 64)),
        ("keepInputIds", array(reference(), 256)),
    ]));
    json!({
        "InstructionAuthority":object(&[("actor",string.clone()),("session",reference()),("project",string.clone()),("entry",json!({"enum":["cli","tui","http","web_ui","chat"]}))]),
        "InstructionSource":object(&[("messageId",reference()),("sourceVersion",hash.clone()),("start",integer()),("end",integer())]),
        "InstructionInput":object(&[("messageId",reference()),("sourceVersion",hash.clone()),("authority",schema("InstructionAuthority")),("text",json!({"type":"string","maxLength":32768})),
            ("taskRef",reference()),("generation",reference()),("order",integer()),("processed",boolean.clone()),("attempt",nullable(reference()))]),
        "InstructionScope":{"oneOf":[object(&[("kind",json!({"const":"session"}))]),object(&[("kind",json!({"const":"task"})),("taskRef",reference())])]},
        "SessionInstruction":object(&[("id",reference()),("sessionId",reference()),("actor",string.clone()),("scope",schema("InstructionScope")),("kind",json!({"enum":["goal","prohibition","acceptance","emphasis"]})),
            ("text",json!({"type":"string","minLength":1,"maxLength":1000})),("status",json!({"enum":["active","clarification","superseded","completed","revoked"]})),
            ("pinned",boolean.clone()),("revision",integer()),("sources",array(schema("InstructionSource"),32)),("supersedes",nullable(reference())),("evidence",array(string.clone(),512))]),
        "InstructionEvent":object(&[("id",reference()),("revision",integer()),("action",string.clone()),("actor",string.clone()),("ids",array(reference(),512)),("at",string.clone())]),
        "InstructionSnapshot":object(&[("protocolVersion",json!({"const":1})),("sessionId",reference()),("workspace",string),("revision",integer()),("enabled",boolean.clone()),("needsReconcile",boolean.clone()),
            ("closed",boolean),("taskRef",reference()),("inputHead",hash),("entries",array(schema("SessionInstruction"),256)),("pendingInputs",array(schema("InstructionInput"),256)),
            ("sources",array(schema("InstructionInput"),256)),("history",array(schema("InstructionEvent"),512)),("retryAutomatically",json!({"const":false}))]),
        "InstructionControl":{"oneOf":controls},
        "InstructionControlInput":object(&[("expectedRevision",integer()),("command",schema("InstructionControl"))])
    })
}
pub(super) fn describe(endpoint: Endpoint) -> Endpoint {
    if endpoint.path == "/api/sessions/:session/instructions/control" {
        endpoint.json_request(
            "InstructionControlInput",
            json!({"expectedRevision":1,"command":{"action":"pin","id":"i-original"}}),
        )
    } else {
        endpoint
    }
}
pub(super) fn decorate_operation(path: &str, operation: &mut Value) {
    if !path.contains("/instructions") {
        return;
    }
    operation["description"] = json!("已配置且匹配的管理密钥和原会话冻结项目必需。临时指令不升级执行授权、不写长期记忆。GET只读，零提取/模型调用；所有控制为expectedRevision CAS。开始审计后、协调锁等待后及最后发布前复核本次当前控制权，入站admin快照不是持续授权；预览不跳过。默认Unix/FsDb请求绑定宿主耐久来源代际，A→B→A不复活旧凭据，旧缺证明不读时补签。接纳屏障或原文已写后失权保留提交未知；已确认动作后失权仅拒绝交付旧正文，不倒改事实。提交或完成审计未知优先于普通交付失权。冲突、断线和未知必须显式核验，禁止自动重放。重新启用需inputHead及逐项保留核对，不回填关闭期间历史。当前耐久实现只承诺同一写进程内协调，CLI不能与另一写进程并写。");
    if operation
        .get("parameters")
        .and_then(Value::as_array)
        .is_none()
    {
        operation["parameters"] = json!([]);
    }
    if let Some(parameters) = operation["parameters"].as_array_mut() {
        parameters.push(json!({"name":"X-Exm-Workspace","in":"header","required":true,"schema":{"type":"string"},"description":"原会话冻结绝对工作区，按encodeURIComponent编码。"}));
    }
    operation["x-required-feature"] = json!("instruction-memory-v1");
    operation["x-configured-auth-required"] = json!(true);
    for (status, description) in [
        ("400", "参数、来源或指令范围无效"),
        ("403", "管理密钥未配置/不匹配，或控制权限不足"),
        ("404", "原会话/冻结项目不符，或是成员私域"),
        ("409", "指令版本或原输入头变化，请显式重读"),
        ("413", "控制体超过16KiB"),
        ("503", "存储或审计提交回执未知，可能已提交，禁止自动重放"),
    ] {
        operation["responses"][status] = error_response(description);
    }
    operation["responses"]["200"]["content"] =
        json!({"application/json":{"schema":schema("InstructionSnapshot")}});
}
