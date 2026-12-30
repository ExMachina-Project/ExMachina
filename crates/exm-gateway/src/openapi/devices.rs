//! device-connectivity-v1：实验性、默认关闭；管理登录不授予设备执行权。
use super::{error_response, Endpoint};
use serde_json::{json, Value};
fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object","additionalProperties":false,"properties":properties,"required":required})
}
fn reference() -> Value {
    json!({"type":"string","minLength":1,"maxLength":256})
}
fn caps() -> Value {
    json!({"type":"array","maxItems":2,"uniqueItems":true,"items":{"type":"string","enum":["audio_output","image_capture"]}})
}
pub(super) fn schemas() -> Value {
    let subject =
        json!({"agentId":{"type":"string","minLength":1,"maxLength":128},"sessionId":reference()});
    let mut grant = subject.clone();
    grant["capabilities"] = caps();
    grant["confirmed"] = json!({"const":true});
    let mut confirm = subject.clone();
    confirm["confirmed"] = json!({"const":true});
    let mut audio = subject.clone();
    audio["asset"] = json!({"type":"string","minLength":1,"maxLength":512});
    json!({
        "DeviceTransport":{"type":"string","enum":["bluetooth","system_audio","wifi_http_jpeg","onvif_snapshot"]},
        "DeviceStatus":{"type":"string","enum":["unknown","discovered","unpaired","disconnected","connecting","connected","disconnecting","unsupported","unavailable","error"]},
        "DeviceDiscoverInput":object(json!({"confirmed":{"const":true},"request":object(json!({
            "transport":{"$ref":"#/components/schemas/DeviceTransport"},"scope":{"type":"string","minLength":1,"maxLength":256,"pattern":"\\S",
                "description":"明确指定范围，最多 256 个 UTF-8 字节，不含控制字符。"},
            "durationSecs":{"type":"integer","minimum":1,"maximum":300},"maxResults":{"type":"integer","minimum":0,"maximum":256,
                "description":"省略或为 0 时使用宿主上限。"}}),&["transport","scope","durationSecs"])}),&["request","confirmed"]),
        "DeviceGrantInput":object(grant,&["agentId","sessionId","capabilities","confirmed"]),
        "DeviceSubjectInput":object(subject,&["agentId","sessionId"]),
        "DeviceCameraConfirmationInput":object(confirm,&["agentId","sessionId","confirmed"]),
        "DeviceAudioInput":object(audio,&["agentId","sessionId","asset"]),
        "PhysicalDeviceGrant":object(json!({"id":reference(),"deviceId":reference(),"capabilities":caps(),"agentId":reference(),"sessionId":reference(),"grantedAt":{"type":"string"},"revokedAt":{"type":"string"}}),&["id","deviceId","capabilities","grantedAt"]),
        "PhysicalDevice":object(json!({"id":reference(),"name":reference(),"adapterId":{"type":"string","minLength":1,"maxLength":128},"transport":{"$ref":"#/components/schemas/DeviceTransport"},"kind":{"type":"string","enum":["speaker","camera","other"]},"capabilities":caps(),"grants":{"type":"array","maxItems":256,"items":{"$ref":"#/components/schemas/PhysicalDeviceGrant"}},"enabled":{"type":"boolean"}}),&["id","name","transport","kind","capabilities","grants","enabled"]),
        "DeviceSnapshot":object(json!({"record":{"$ref":"#/components/schemas/PhysicalDevice"},"runtime":object(json!({"status":{"$ref":"#/components/schemas/DeviceStatus"},"updatedAt":{"type":"string"},"requestId":reference(),"lastError":{"type":"object","required":["category","message"],"properties":{"category":{"type":"string"},"message":{"type":"string"}}}}),&["status","updatedAt"])}),&["record","runtime"]),
        "DeviceDirectory":object(json!({"experimental":{"const":true},"enabled":{"type":"boolean"},"admissionClosed":{"type":"boolean"},
            "devices":{"type":"array","maxItems":256,"items":{"$ref":"#/components/schemas/DeviceSnapshot"}},"candidates":{"type":"array","maxItems":256,"items":{"type":"object","required":["id","name","transport","kind","capabilities"],"properties":{"id":reference(),"name":reference(),"transport":{"$ref":"#/components/schemas/DeviceTransport"},"kind":{"type":"string"},"capabilities":caps()},"additionalProperties":false}},
            "adapters":{"type":"array","maxItems":64,"items":{"type":"object"}},"activeRequests":{"type":"array","maxItems":256,"items":{"type":"object"}}}),&["experimental","enabled","admissionClosed","devices","candidates","adapters","activeRequests"]),
        "DeviceReceipt":{"type":"object","required":["experimental","requestId","status"],"properties":{"experimental":{"const":true},"requestId":reference(),"status":{"const":"succeeded"},"result":{},"summary":{"type":"string"},"imageCount":{"type":"integer","minimum":0,"maximum":1},"stagedForSession":reference()}},
        "DeviceError":{"type":"object","required":["experimental","requestId","status","code","error","commitUnconfirmed","retryAutomatically","replayAllowed"],"properties":{"experimental":{"const":true},"requestId":reference(),"status":{"enum":["failed","unsupported"]},"code":{"type":"string"},"error":{"type":"string"},"commitUnconfirmed":{"type":"boolean"},"retryAutomatically":{"const":false},"replayAllowed":{"const":false}}}
    })
}
pub(super) fn describe(endpoint: Endpoint) -> Endpoint {
    match (endpoint.method,endpoint.path) {
        ("post","/api/nexus/devices/discover")=>endpoint.json_request("DeviceDiscoverInput",json!({"request":{"transport":"bluetooth","scope":"default","durationSecs":10,"maxResults":20},"confirmed":true})),
        ("post","/api/nexus/devices/:id/pair"|"/api/nexus/devices/:id/grants")=>endpoint.json_request("DeviceGrantInput",json!({"agentId":"assistant","sessionId":"original-session","capabilities":["audio_output"],"confirmed":true})),
        ("post","/api/nexus/devices/:id/camera-confirmation")=>endpoint.json_request("DeviceCameraConfirmationInput",json!({"agentId":"assistant","sessionId":"original-session","confirmed":true})),
        ("post","/api/nexus/devices/:id/actions/audio-play")=>endpoint.json_request("DeviceAudioInput",json!({"agentId":"assistant","sessionId":"original-session","asset":".exmachina/outbox/voice.mp3"})),
        ("post","/api/nexus/devices/:id/actions/camera-capture"|"/api/nexus/devices/:id/actions/:request/cancel")=>endpoint.json_request("DeviceSubjectInput",json!({"agentId":"assistant","sessionId":"original-session"})),
        _=>endpoint,
    }
}
pub(super) fn decorate_operation(path: &str, operation: &mut Value) {
    if !path.starts_with("/api/nexus/devices") {
        return;
    }
    operation["description"] = json!("device-connectivity-v1；实验性、默认关闭、非稳定API。必须配置并匹配管理密钥；X-Exm-Workspace绑定原项目。发现/配对须用户明确确认；管理身份不授予执行权。动作走原会话/Agent/工具白名单/grant/根预算交集，摄像头额外消费60秒一次性确认。无任意HTTP/shell/扫描/持续视频。输入≤16KiB；取消只是请求，不是停止确认；错误或未知结果不得自动重放。目录读取零硬件探测。媒体正文只进入原会话视觉链；不在普通事件返回媒体/端点/凭据。当前受控媒体落盘仅POSIX。" );
    operation["x-required-feature"] = json!("device-connectivity-v1");
    operation["x-experimental"] = json!(true);
    operation["x-configured-auth-required"] = json!(true);
    operation["parameters"] = json!([{"name":"X-Exm-Workspace","in":"header","required":true,"schema":{"type":"string"},"description":"百分号编码的冻结原项目绝对路径，不跟随侧栏"}]);
    operation["responses"]["200"]["content"] = json!({"application/json":{"schema":{"$ref":if path=="/api/nexus/devices" {"#/components/schemas/DeviceDirectory"} else {"#/components/schemas/DeviceReceipt"}}}});
    for (status, description) in [
        ("400", "参数或媒体无效"),
        ("401", "未配置或不匹配的管理密钥"),
        ("403", "实验关闭、grant/白名单/逐次确认不足"),
        ("404", "设备/原会话/项目不存在或归属不符"),
        ("409", "设备活动冲突或已取消；显式重读"),
        ("413", "请求、音频或图像资源超限"),
        ("501", "无适配器或平台不支持"),
        ("503", "离线、存储失败或提交/外部活动未知；禁止自动重放"),
    ] {
        let mut response = error_response(description);
        response["content"] =
            json!({"application/json":{"schema":{"$ref":"#/components/schemas/DeviceError"}}});
        operation["responses"][status] = response;
    }
}
