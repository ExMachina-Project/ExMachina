//! 片段投影观察/控制协议；GET不运行治理，不把目录声明视为执行授权。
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
fn object(properties: &[(&str, Value)], required: &[&str]) -> Value {
    json!({"type":"object","additionalProperties":false,"properties":properties.iter().map(|(name,value)| (name.to_string(),value.clone())).collect::<serde_json::Map<_,_>>(),"required":required})
}
fn array(value: Value, max: Option<usize>) -> Value {
    let mut result = json!({"type":"array","items":value});
    if let Some(max) = max {
        result["maxItems"] = json!(max);
    }
    result
}
pub(super) fn schemas() -> Value {
    let string = json!({"type":"string"});
    let boolean = json!({"type":"boolean"});
    let hash = json!({"type":"string","pattern":"^[a-f0-9]{64}$"});
    let actions = ["keep", "exclude"]
        .map(|action| object(&[("action", json!({"const":action}))], &["action"]));
    let controls = ["pin", "unpin", "restore"].map(|action| {
        object(
            &[
                ("action", json!({"const":action})),
                ("fragmentId", reference()),
            ],
            &["action", "fragmentId"],
        )
    });
    json!({
        "PruneManagementError":object(&[("error",json!({"anyOf":[{"type":"string"},schema("CommandError")]})),
            ("code",string.clone()),("retryAutomatically",boolean.clone()),("committed",boolean.clone())],&["error"]),
        "PruneAction":{"oneOf":[actions[0],actions[1],object(&[("action",json!({"const":"summarize"})),("summary",json!({"type":"string","minLength":1,"maxLength":8192}))],&["action","summary"])]},
        "PruneDecision":object(&[("sourceVersion",hash.clone()),("reason",json!({"type":"string","minLength":1,"maxLength":1024})),("action",schema("PruneAction"))],&["sourceVersion","reason","action"]),
        "PruneFragmentState":object(&[("decision",nullable(schema("PruneDecision"))),("pinned",boolean.clone()),("restored",boolean.clone())],&["decision","pinned","restored"]),
        "PruneSource":object(&[("fragmentId",reference()),("sourceRef",reference()),("sourceVersion",hash.clone()),("role",string.clone()),("order",integer()),("chars",integer()),
            ("protection",array(string.clone(),None)),("supersededBy",nullable(reference())),("toolEnvelope",boolean.clone()),("taskRefs",array(string.clone(),None)),("protectionVersion",nullable(hash.clone()))],&["fragmentId","sourceRef","sourceVersion","role","order","chars","protection","supersededBy","toolEnvelope","taskRefs","protectionVersion"]),
        "PruneFragment":object(&[("source",schema("PruneSource")),("state",schema("PruneFragmentState")),("applied",boolean.clone()),("originalAvailable",boolean.clone())],&["source","state","applied","originalAvailable"]),
        "PruneChange":object(&[("fragmentId",reference()),("before",schema("PruneFragmentState")),("after",schema("PruneFragmentState"))],&["fragmentId","before","after"]),
        "PruneBatch":object(&[("id",reference()),("revision",integer()),("origin",string.clone()),("changes",array(schema("PruneChange"),Some(32))),
            ("beforeChars",nullable(integer())),("afterChars",nullable(integer()))],&["id","revision","origin","changes","beforeChars","afterChars"]),
        "PruneAttempt":object(&[("id",reference()),("rootExecution",reference()),("candidateDigest",hash),("model",string),("startedAtMs",integer()),("reservedTokens",integer()),("actualTokens",nullable(integer())),
            ("status",json!({"enum":["usage_unknown","receipt_unknown","returned","stale"]}))],&["id","rootExecution","candidateDigest","model","startedAtMs","reservedTokens","actualTokens","status"]),
        "PruneSnapshot":object(&[("sessionId",reference()),("revision",integer()),("enabled",boolean.clone()),("storageUnconfirmed",boolean.clone()),("fragments",array(schema("PruneFragment"),None)),
            ("history",array(schema("PruneBatch"),Some(256))),("attempts",array(schema("PruneAttempt"),Some(256)))],&["sessionId","revision","enabled","storageUnconfirmed","fragments","history","attempts"]),
        "PruneOriginal":object(&[("sessionId",reference()),("revision",integer()),("fragment",schema("PruneSource")),("originalAvailable",boolean),
            ("messages",array(json!({"type":"object","required":["role","content"],"properties":{"role":{"type":"string"},"content":{"type":"string"},"tool_calls":{"type":"array"},"tool_call_id":{"type":["string","null"]},"images":{"type":"array","items":{"type":"string"}}}}),None))],&["sessionId","revision","fragment","originalAvailable","messages"]),
        "PruneControl":{"oneOf":[controls[0],controls[1],controls[2],object(&[("action",json!({"const":"undo"})),("batchId",reference())],&["action","batchId"])]},
        "PruneControlInput":object(&[("expectedRevision",integer()),("command",schema("PruneControl"))],&["expectedRevision","command"])
    })
}
pub(super) fn describe(endpoint: Endpoint) -> Endpoint {
    if endpoint.path == "/api/sessions/:session/context-pruning/control" {
        endpoint.json_request("PruneControlInput",json!({"expectedRevision":0,"command":{"action":"pin","fragmentId":"h-original-fragment"}}))
    } else {
        endpoint
    }
}
pub(super) fn decorate_operation(path: &str, operation: &mut Value) {
    if !path.contains("/context-pruning") {
        return;
    }
    operation["description"] = json!("已配置且匹配的管理密钥及原会话冻结项目必需。GET仅查询已有状态，零治理/模型调用；展开原文须显式请求。控制绑定expectedRevision，不接受actor/session/path重定向，不自动重放。恢复/固定在超窗时仍保留意图并明确阻止下一请求。实验关闭后仅可查询原文和审计，不接纳控制或应用投影。当前耐久实现仅同一写进程内协调；不允许并发CLI/服务端写。缺失旧原文不能恢复。");
    if operation
        .get("parameters")
        .and_then(Value::as_array)
        .is_none()
    {
        operation["parameters"] = json!([]);
    }
    if let Some(parameters) = operation["parameters"].as_array_mut() {
        parameters.push(json!({"name":"X-Exm-Workspace","in":"header","required":true,"schema":{"type":"string"},"description":"原会话冻结绝对工作区，按encodeURIComponent编码；不是侧栏默认值。"}));
    }
    operation["x-required-feature"] = json!("context-pruning-v1");
    operation["x-configured-auth-required"] = json!(true);
    for (status, description) in [
        (
            "400",
            "无效片段、分支来源或控制参数，提取器字段/类型错误归一为JSON错误",
        ),
        ("404", "原会话不存在或不属于此项目连接"),
        ("403", "管理密钥未配置/不匹配，或原会话/项目权限不符"),
        ("409", "投影版本或原批次状态已变化，先显式重读"),
        ("413", "控制体超过16KiB"),
        ("503", "存储或审计提交回执未知；可能已提交，禁止自动重放"),
    ] {
        let mut response = error_response(description);
        response["content"]["application/json"]["schema"] = schema("PruneManagementError");
        operation["responses"][status] = response;
    }
    operation["responses"]["413"] = json!({"description":"控制体超过16KiB",
        "content":{"text/plain":{"schema":{"type":"string"}}}});
    operation["responses"]["200"]["content"] = json!({"application/json":{"schema":schema(if path.contains("/fragments/") {"PruneOriginal"} else {"PruneSnapshot"})}});
}
