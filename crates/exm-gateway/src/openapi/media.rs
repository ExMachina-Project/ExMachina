//! media-delivery-v1 与只读 execution-backend-jobs-v1；声明不是执行授权。
use super::{error_response, Endpoint};
use serde_json::{json, Value};
fn text(max: usize) -> Value {
    json!({"type":"string","minLength":1,"maxLength":max})
}
fn bounded_text(max: usize) -> Value {
    // ECMAScript $ alone also matches before a final newline. Require the
    // absolute end so the schema cannot accept what Core rejects as a control.
    json!({"type":"string","maxLength":max,"pattern":"^[^\\u0000-\\u001f\\u007f-\\u009f]*$(?![\\s\\S])","x-max-utf8-bytes":max})
}
fn plain_text(max: usize) -> Value {
    let mut schema = bounded_text(max);
    schema["minLength"] = json!(1);
    schema
}
fn media_ref() -> Value {
    json!({"type":"string","pattern":"^[A-Za-z0-9_.:-]{1,128}$(?![\\s\\S])"})
}
fn backend_id(max: usize) -> Value {
    json!({"type":"string","minLength":1,"maxLength":max,"pattern":"^[A-Za-z0-9_-]+$(?![\\s\\S])"})
}
fn execution_id() -> Value {
    json!({"type":"string","minLength":1,"maxLength":256,"x-max-utf8-bytes":256,
        "pattern":"^[^\\u0000-\\u0020\\u007f-\\u009f\\u00a0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000]+$(?![\\s\\S])"})
}
fn hash() -> Value {
    json!({"type":"string","pattern":"^[0-9a-f]{64}$(?![\\s\\S])"})
}
fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object","additionalProperties":false,"properties":properties,"required":required})
}
fn reference(name: &str) -> Value {
    json!({"$ref":format!("#/components/schemas/{name}")})
}
fn nullable(schema: Value) -> Value {
    json!({"anyOf":[schema,{"type":"null"}]})
}
fn command(op: &str, mut properties: Value, fields: &[&str]) -> Value {
    properties["op"] = json!({"const":op});
    let mut required = vec!["op"];
    required.extend(fields);
    object(properties, &required)
}
pub(super) fn schemas() -> Value {
    let action =
        json!({"type":"string","enum":["send","publish","comment","reply","modify_public_state"]});
    let decision = json!({"type":"string","enum":["approve","waive_for_this_task","reject"]});
    let proposal = object(
        json!({"requestId":media_ref(),"taskId":media_ref(),"path":plain_text(512),"connectorId":media_ref(),
        "accountRef":media_ref(),"targetRef":media_ref(),"action":action,"caption":bounded_text(8192)}),
        &[
            "requestId",
            "taskId",
            "path",
            "connectorId",
            "accountRef",
            "targetRef",
            "action",
            "caption",
        ],
    );
    let artifact = object(
        json!({"schemaVersion":{"const":1},"id":hash(),"sourceSession":media_ref(),"taskId":nullable(media_ref()),"projectRoot":{"type":"string","pattern":"^/[^\\u0000-\\u001f\\u007f-\\u009f]{0,4095}$(?![\\s\\S])","x-max-utf8-bytes":4096},"path":plain_text(512),
        "kind":{"enum":["image","audio","video","document","file"]},"mimeType":plain_text(256),"bytes":{"type":"integer","minimum":1,"maximum":67108864},
        "sha256":hash(),"validation":plain_text(256),"previewCapability":plain_text(128),"durationMs":nullable(json!({"type":"integer","minimum":1}))}),
        &[
            "schemaVersion",
            "id",
            "sourceSession",
            "taskId",
            "projectRoot",
            "path",
            "kind",
            "mimeType",
            "bytes",
            "sha256",
            "validation",
            "previewCapability",
            "durationMs",
        ],
    );
    let receipt = object(
        json!({"deliveryId":media_ref(),"requestId":media_ref(),"requestFingerprint":hash(),"connectorId":media_ref(),"accountRef":media_ref(),
        "targetRef":media_ref(),"action":action,"artifactSha256":hash(),"remoteId":media_ref(),"activityComplete":{"const":true}}),
        &[
            "deliveryId",
            "requestId",
            "requestFingerprint",
            "connectorId",
            "accountRef",
            "targetRef",
            "action",
            "artifactSha256",
            "remoteId",
            "activityComplete",
        ],
    );
    let mut record = object(
        json!({"id":media_ref(),"revision":{"type":"integer","minimum":1},"sourceSession":media_ref(),"projectRoot":plain_text(4096),"taskId":media_ref(),
        "taskGeneration":{"type":"integer","minimum":1},"requestId":media_ref(),"artifact":reference("MediaArtifact"),"connectorId":media_ref(),
        "connectorRevision":{"type":"integer","minimum":0},"connectorFingerprint":{"anyOf":[hash(),{"const":""}]},"accountRef":media_ref(),"targetRef":media_ref(),"action":action,
        "caption":bounded_text(8192),"fingerprint":hash(),"decision":nullable(object(json!({"actor":plain_text(256),"decision":decision,"taskId":media_ref(),"fingerprint":hash(),"at":plain_text(128)}),&["actor","decision","taskId","fingerprint","at"])),
        "state":{"enum":["awaiting_user_confirmation","approved","rejected","blocked","dispatching","published","needs_verification","revoked"]},
        "attempts":{"type":"integer","minimum":0,"maximum":1},"remoteId":nullable(media_ref()),"receipt":nullable(reference("MediaConnectorReceipt")),"obstacle":nullable(plain_text(256)),"updatedAt":plain_text(128)}),
        &[
            "id",
            "revision",
            "sourceSession",
            "projectRoot",
            "taskId",
            "taskGeneration",
            "requestId",
            "artifact",
            "connectorId",
            "connectorRevision",
            "connectorFingerprint",
            "accountRef",
            "targetRef",
            "action",
            "caption",
            "fingerprint",
            "decision",
            "state",
            "attempts",
            "remoteId",
            "receipt",
            "obstacle",
            "updatedAt",
        ],
    );
    record["allOf"] = json!([
        {"if":{"properties":{"state":{"enum":["dispatching","needs_verification","published"]}},"required":["state"]},
            "then":{"properties":{"connectorRevision":{"type":"integer","minimum":1},"attempts":{"const":1}}},
            "else":{"properties":{"attempts":{"const":0}}}},
        {"if":{"properties":{"connectorRevision":{"const":0}},"required":["connectorRevision"]},
            "then":{"properties":{"connectorFingerprint":{"const":""}}},"else":{"properties":{"connectorFingerprint":hash()}}}
    ]);
    json!({
        "MediaAction":action,"MediaArtifact":artifact,"MediaConnectorReceipt":receipt,"MediaDeliveryRecord":record,
        "MediaManagementRequest":object(json!({"schemaVersion":{"const":1},"command":{"oneOf":[
            command("list",json!({}),&[]),command("preview",json!({"path":text(512)}),&["path"]),
            command("propose",json!({"request":proposal}),&["request"]),
            command("decide",json!({"id":text(128),"revision":{"type":"integer","minimum":1},"fingerprint":hash(),"decision":decision}),&["id","revision","fingerprint","decision"]),
            command("dispatch",json!({"id":text(128),"revision":{"type":"integer","minimum":1}}),&["id","revision"]),command("verify",json!({"id":text(128)}),&["id"])
        ]}}),&["schemaVersion","command"]),
        "MediaInventory":object(json!({"schemaVersion":{"const":1},"status":object(json!({"schemaVersion":{"const":1},"admissionClosed":{"type":"boolean"},"readable":{"type":"boolean"},"exclusiveOwner":{"type":"boolean"},"taskId":nullable(media_ref()),"taskStopped":{"type":"boolean"},"retryAutomatically":{"const":false}}),&["schemaVersion","admissionClosed","readable","exclusiveOwner","taskId","taskStopped","retryAutomatically"]),
            "artifacts":{"type":"array","maxItems":256,"items":{"oneOf":[object(json!({"status":{"const":"registered_not_revalidated"},"artifact":reference("MediaArtifact"),"observed":{"const":false},"played":{"const":false},"published":{"const":false}}),&["status","artifact","observed","played","published"]),object(json!({"status":{"const":"unverified"},"path":text(512),"reason":text(256)}),&["status","path","reason"]) ]}},
            "deliveries":{"type":"array","maxItems":256,"items":reference("MediaDeliveryRecord")},
            "connectors":{"type":"array","maxItems":64,"items":object(json!({"id":media_ref(),"projectRoot":plain_text(4096),"sessions":{"type":"array","minItems":1,"maxItems":1,"items":media_ref()},"bindingFingerprint":hash(),"displayName":plain_text(256),"actions":{"type":"array","uniqueItems":true,"minItems":1,"maxItems":5,"items":action},"targets":{"type":"array","maxItems":256,"items":object(json!({"accountRef":media_ref(),"targetRef":media_ref()}),&["accountRef","targetRef"])},"status":{"enum":["ready","missing_dependency","login_expired","captcha","permission_denied","automation_prohibited","rate_limited"]}}),&["id","projectRoot","sessions","bindingFingerprint","displayName","actions","targets","status"])}}),&["schemaVersion","status","artifacts","deliveries","connectors"]),
        "MediaManagementResult":{"oneOf":[reference("MediaInventory"),object(json!({"schemaVersion":{"const":1},"record":reference("MediaDeliveryRecord"),"userAccepted":{"const":false},"retryAutomatically":{"const":false}}),&["schemaVersion","record","userAccepted","retryAutomatically"]),object(json!({"schemaVersion":{"const":1},"artifact":reference("MediaArtifact"),"observed":{"const":false},"played":{"const":false},"published":{"const":false}}),&["schemaVersion","artifact","observed","played","published"])]},
        "MediaError":object(json!({"code":text(128),"requestId":nullable(text(128)),"commitUnconfirmed":{"type":"boolean"},
            "deliveryUnconfirmed":{"type":"boolean"},"actionMayHaveCompleted":{"type":"boolean"},"replayAllowed":{"const":false},
            "retryAutomatically":{"const":false},"error":text(2048)}),&["code","requestId","commitUnconfirmed","deliveryUnconfirmed","actionMayHaveCompleted","replayAllowed","retryAutomatically","error"]),
        "BackendJobSnapshot":{"type":"object","additionalProperties":false,"required":["schemaVersion","jobId","operationId","state","operation","startedAtMs","deadlineMs","cancelRequested","attempts","reaped","evidence","summary"],"properties":{
            "schemaVersion":{"const":1},"jobId":backend_id(160),"operationId":backend_id(128),"state":{"enum":["starting","running","succeeded","failed","timedOut","cancelled","unknown"]},"operation":{"enum":["read","write"]},
            "startedAtMs":{"type":"integer","minimum":1},"deadlineMs":{"type":"integer","minimum":1},"cancelRequested":{"type":"boolean"},"attempts":{"const":1},"reaped":{"type":"boolean"},
            "endReason":{"enum":["completed","exit_failure","deadline_exceeded","cancel_requested","start_failed","protocol_mismatch","backend_disconnected","cancel_failed","reap_failed","persistence_unconfirmed","invalid_evidence"]},
            "evidence":{"type":"object","additionalProperties":false,"required":["backendId","rootExecutionId","executionId","evidenceSessionId","sessionId","artifacts","logs"],"properties":{
                "backendId":backend_id(128),"rootExecutionId":execution_id(),"executionId":execution_id(),"evidenceSessionId":execution_id(),"parentExecutionId":execution_id(),"sessionId":execution_id(),"projectId":execution_id(),"projectRoot":plain_text(4096),
                "artifacts":{"type":"array","maxItems":128,"items":plain_text(4096)},
                "logs":{"type":"array","maxItems":256,"x-max-total-utf8-bytes":65536,"items":{"type":"string","maxLength":65536,"x-max-utf8-bytes":65536}}}},
            "summary":{"type":"string","maxLength":1000,"x-max-utf8-bytes":4000},"error":{"type":"string","maxLength":2000,"x-max-utf8-bytes":8000},"recoverableAction":{"type":"string","minLength":1,"maxLength":512,"x-max-utf8-bytes":2048}}},
        "BackendJobDirectory":object(json!({"schemaVersion":{"const":1},"jobs":{"type":"array","maxItems":256,"items":reference("BackendJobSnapshot")},"replayed":{"const":false}}),&["schemaVersion","jobs","replayed"])
    })
}
pub(super) fn describe(endpoint: Endpoint) -> Endpoint {
    if endpoint.method == "post" && endpoint.path == "/api/sessions/:id/media" {
        endpoint.json_request(
            "MediaManagementRequest",
            json!({"schemaVersion":1,"command":{"op":"list"}}),
        )
    } else {
        endpoint
    }
}
pub(super) fn decorate_operation(path: &str, method: &str, operation: &mut Value) {
    if matches!(path, "/api/asset" | "/api/asset/download") {
        operation["x-original-session-required"] = json!(true);
        operation["description"] = json!("兼容资产读取须明确原sessionId；只读该会话耐久入站附件或按完整摘要核验的媒体登记。没有原会话、来源、冻结项目或私域移交时拒绝，不使用全局工作区。图片完整解码，SVG/文档不执行内联内容；内联≤8MiB、下载≤64MiB。新产物请使用原会话媒体面板，不从事件路径自动拼接URL。旧查询参数密钥仅限这两个GET端点，不授予外发权。");
        operation["parameters"] = json!([
            {"name":"path","in":"query","required":true,"schema":text(512)},
            {"name":"sessionId","in":"query","required":true,"schema":text(128)},
            {"name":"X-Exm-Workspace","in":"header","required":false,"schema":text(4096),"description":"提供时须匹配原会话冻结项目，不改变归属"}
        ]);
        operation["security"] = json!([{"authKey":[]},{"bearerAuth":[]},{"legacyAssetKey":[]}]);
        operation["responses"]["200"]["content"] =
            json!({"application/octet-stream":{"schema":{"type":"string","format":"binary"}}});
        for (status, description) in [
            ("400", "缺原会话或媒体/路径无效"),
            ("401", "实例鉴权失败"),
            ("403", "私域材料不可移交"),
            ("404", "原会话或登记不存在"),
            ("409", "字节或来源摘要变化"),
            ("413", "超过内联或媒体上限"),
            ("501", "格式解码依赖缺失"),
            ("503", "耐久来源不可完整读取"),
        ] {
            operation["responses"][status] = error_response(description);
        }
        return;
    }
    let media = path == "/api/sessions/:id/media" || path == "/api/sessions/:id/media/asset";
    if !media && path != "/api/sessions/:id/backend-jobs" {
        return;
    }
    operation["x-required-feature"] = json!(if media {
        "media-delivery-v1"
    } else {
        "execution-backend-jobs-v1"
    });
    operation["x-configured-auth-required"] = json!(true);
    operation["description"] = json!("仅限已配置管理密钥的请求头身份和百分号编码X-Exm-Workspace冻结原项目。目录/预览不调用模型或平台。确认按原会话、本次任务、完整请求指纹和revision做CAS，不代替执行/材料外发/预算owner。生产媒体连接器尚未装配；不自动改用宿主或其他平台。未知结果、Drop、重启、撤权及停止均不重发；核验不重开准入，不恢复旧确认。输入≤16KiB、媒体≤64MiB；PNG/JPEG完整解码，其他格式按validation字段说明结构验证或渲染缺口。后端作业只读，不重连、不重放。" );
    if !operation["parameters"].is_array() {
        operation["parameters"] = json!([]);
    }
    let parameters = operation["parameters"]
        .as_array_mut()
        .expect("initialized operation parameters");
    parameters.push(
        json!({"name":"X-Exm-Workspace","in":"header","required":true,"schema":{"type":"string"}}),
    );
    if path.ends_with("/asset") {
        parameters.push(json!({"name":"path","in":"query","required":true,"schema":{"type":"string","maxLength":512}}));
        operation["responses"]["200"]["content"] =
            json!({"application/octet-stream":{"schema":{"type":"string","format":"binary"}}});
    } else {
        let schema = if !media {
            "BackendJobDirectory"
        } else if method == "get" {
            "MediaInventory"
        } else {
            "MediaManagementResult"
        };
        operation["responses"]["200"]["content"] =
            json!({"application/json":{"schema":reference(schema)}});
    }
    for (status, description) in [
        ("400", "参数、版本或媒体无效"),
        ("401", "管理密钥未配置或不匹配"),
        ("403", "无可信用户管理权限"),
        ("404", "不属于冻结原会话/项目"),
        ("408", "发送前原请求已截止，未调用连接器"),
        ("409", "任务、确认、内容或版本冲突"),
        ("413", "资源上限"),
        ("501", "平台或完整解码/渲染依赖缺失"),
        ("503", "需要用户处理、存储或外部结果未知；禁止自动重发"),
    ] {
        let mut error = error_response(description);
        error["content"] = json!({"application/json":{"schema":reference("MediaError")}});
        operation["responses"][status] = error;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields_match(schema: &Value, value: &Value) {
        let expected: std::collections::BTreeSet<_> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|field| field.as_str().unwrap())
            .collect();
        let actual: std::collections::BTreeSet<_> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(expected, actual);
        assert_eq!(schema["additionalProperties"], false);
    }

    #[test]
    fn 媒体schema与冻结连接器和完整完成回执字段一致() {
        use exm_core::media_delivery::*;
        let schemas = schemas();
        let descriptor = MediaConnectorDescriptor {
            id: "fixture".into(),
            project_root: "/isolated/project".into(),
            sessions: ["original".into()].into_iter().collect(),
            binding_fingerprint: "a".repeat(64),
            display_name: "offline fixture".into(),
            actions: [MediaAction::Publish].into_iter().collect(),
            targets: vec![MediaConnectorTarget {
                account_ref: "account".into(),
                target_ref: "target".into(),
            }],
            status: "ready".into(),
        };
        let connector_schema = &schemas["MediaInventory"]["properties"]["connectors"]["items"];
        fields_match(connector_schema, &serde_json::to_value(descriptor).unwrap());
        assert_eq!(connector_schema["properties"]["sessions"]["minItems"], 1);
        assert_eq!(
            connector_schema["properties"]["sessions"]["maxItems"], 1,
            "目录不能泄漏其他原会话绑定"
        );
        let receipt = MediaConnectorReceipt {
            delivery_id: "delivery".into(),
            request_id: "request".into(),
            request_fingerprint: "b".repeat(64),
            connector_id: "fixture".into(),
            account_ref: "account".into(),
            target_ref: "target".into(),
            action: MediaAction::Publish,
            artifact_sha256: "c".repeat(64),
            remote_id: "remote".into(),
            activity_complete: true,
        };
        fields_match(
            &schemas["MediaConnectorReceipt"],
            &serde_json::to_value(receipt).unwrap(),
        );
        assert_eq!(
            schemas["MediaConnectorReceipt"]["properties"]["activityComplete"]["const"],
            true
        );
        assert_eq!(
            schemas["MediaError"]["properties"]["retryAutomatically"]["const"],
            false
        );
        assert_eq!(
            schemas["MediaError"]["properties"]["replayAllowed"]["const"],
            false
        );
        assert_eq!(
            schemas["MediaError"]["properties"]["deliveryUnconfirmed"]["type"],
            "boolean"
        );
    }

    #[test]
    fn 媒体字节边界与后端归属和日志上限不漂移() {
        let schemas = schemas();
        let proposal = &schemas["MediaManagementRequest"]["properties"]["command"]["oneOf"][2]
            ["properties"]["request"];
        for caption in [
            &proposal["properties"]["caption"],
            &schemas["MediaDeliveryRecord"]["properties"]["caption"],
        ] {
            assert_eq!(caption["maxLength"], 8192);
            assert_eq!(caption["x-max-utf8-bytes"], 8192);
            assert!(caption.get("minLength").is_none(), "空说明保持合法");
            let pattern = caption["pattern"].as_str().unwrap();
            assert!(pattern.contains("\\u007f-\\u009f"));
            assert!(
                pattern.ends_with("$(?![\\s\\S])"),
                "末尾换行不能利用ECMAScript的$锚点放行"
            );
        }
        assert_eq!(
            schemas["MediaDeliveryRecord"]["allOf"][0]["then"]["properties"]["connectorRevision"]
                ["minimum"],
            1
        );
        let job = &schemas["BackendJobSnapshot"];
        assert_eq!(job["additionalProperties"], false);
        assert_eq!(job["properties"]["jobId"]["maxLength"], 160);
        assert_eq!(job["properties"]["attempts"]["const"], 1);
        assert_eq!(job["properties"]["summary"]["maxLength"], 1000);
        assert_eq!(job["properties"]["error"]["maxLength"], 2000);
        let evidence = &job["properties"]["evidence"];
        assert_eq!(evidence["additionalProperties"], false);
        for name in [
            "rootExecutionId",
            "executionId",
            "evidenceSessionId",
            "parentExecutionId",
            "sessionId",
            "projectId",
        ] {
            assert_eq!(evidence["properties"][name]["maxLength"], 256, "{name}");
            assert_eq!(
                evidence["properties"][name]["x-max-utf8-bytes"], 256,
                "{name}"
            );
        }
        assert_eq!(evidence["properties"]["artifacts"]["maxItems"], 128);
        assert_eq!(evidence["properties"]["logs"]["maxItems"], 256);
        assert_eq!(
            evidence["properties"]["logs"]["x-max-total-utf8-bytes"],
            65536
        );
        assert!(
            evidence["properties"]["logs"]["items"]
                .get("pattern")
                .is_none(),
            "多行日志不套用单行字段的控制字符约束"
        );
    }

    #[test]
    fn 媒体和后端只读路由均声明认证_原项目_未知响应和能力位() {
        let doc = super::super::generate();
        for (path, methods, feature) in [
            (
                "/api/sessions/{id}/media",
                vec!["get", "post"],
                "media-delivery-v1",
            ),
            (
                "/api/sessions/{id}/media/asset",
                vec!["get"],
                "media-delivery-v1",
            ),
            (
                "/api/sessions/{id}/backend-jobs",
                vec!["get"],
                "execution-backend-jobs-v1",
            ),
        ] {
            for method in methods {
                let operation = &doc["paths"][path][method];
                assert_eq!(operation["x-required-feature"], feature);
                assert_eq!(operation["x-configured-auth-required"], true);
                assert!(operation["parameters"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|parameter| parameter["name"] == "X-Exm-Workspace"
                        && parameter["required"] == true));
                assert_eq!(
                    operation["responses"]["503"]["content"]["application/json"]["schema"]["$ref"],
                    "#/components/schemas/MediaError"
                );
            }
        }
        for path in ["/api/asset", "/api/asset/download"] {
            let operation = &doc["paths"][path]["get"];
            assert_eq!(operation["x-original-session-required"], true);
            assert!(
                operation["parameters"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|parameter| parameter["name"] == "sessionId"
                        && parameter["required"] == true)
            );
            assert!(operation["security"]
                .as_array()
                .unwrap()
                .iter()
                .any(|security| security.get("legacyAssetKey").is_some()));
        }
    }
}
