//! 智能连结的来源与用途共用原管理接口。密钥只在保存请求中出现。
use super::Endpoint;
use serde_json::{json, Value};

pub(super) fn schemas() -> Value {
    let link = json!({
        "id":{"type":"string","pattern":"^[A-Za-z0-9_-]{1,48}$"},
        "name":{"type":"string","minLength":1},
        "kind":{"enum":["codex","claude","opencode","exmachina","custom"]},
        "enabled":{"type":"boolean"},
        "endpoint":{"type":"string","description":"远端 ExMachina 网关地址"},
        "command":{"type":"string","description":"原生 CLI 留空或填写内置名称、同名可执行文件的绝对路径。旧自定义命令行仅供外派。"},
        "cliModel":{"type":"string","maxLength":256,"description":"空串沿用 CLI 默认模型，自定义提供商必须指定模型。"},
        "cliProfile":{"type":"string","maxLength":64,"description":"仅用于 Codex 默认提供商。"},
        "cliEffort":{"enum":["","minimal","low","medium","high","xhigh"],"description":"仅 Codex 支持，空串使用 CLI 默认强度。"},
        "cliProvider":{"enum":["","responses","anthropic","anthropic-bearer","openai-compatible"],
            "description":"空串恢复 CLI 默认。Codex 支持 responses，Claude 支持 anthropic 和 anthropic-bearer，OpenCode 1.x 支持 openai-compatible 和 anthropic。"},
        "cliBaseUrl":{"type":"string","description":"自定义服务基址，HTTPS 或本机回环 HTTP，不含凭据、查询或片段。"}
    });
    let mut input = link.clone();
    input["apiKey"] = json!({"type":"string","writeOnly":true,"description":"同一程序和服务留空沿用。更换自定义提供商、地址或程序必须重填。"});
    let mut output = link;
    output["apiKeyConfigured"] = json!({"type":"boolean","readOnly":true});
    let mode = json!({"$ref":"#/components/schemas/NexusLinkMode"});
    let target = json!({"type":"string","minLength":1,"description":"组 ID 或 single:<id>。同名智能体必须指定所属目标。"});
    let mut patch = json!({
        "target":target,
        "link":{"type":"string","description":"省略保留，空串解绑。换绑时未指定用途则只外派。"},
        "linkMode":mode,"name":{"type":"string"},"domain":{"type":"string"},"description":{"type":"string"},
        "tools":{"type":"array","items":{"type":"string"}},"capabilities":{"type":"array","items":{"type":"string"}},
        "modelHint":{"type":"string"}
    });
    let update = json!({"type":"object","properties":patch});
    let props = patch.as_object_mut().unwrap();
    for field in ["target", "tools", "capabilities", "modelHint"] {
        props.remove(field);
    }
    for field in ["identifier", "prompt", "model"] {
        props.insert(field.to_owned(), json!({"type":"string"}));
    }
    let create_single =
        json!({"type":"object","properties":patch,"required":["identifier","name","description"]});
    for field in ["group", "tier", "template"] {
        patch[field] = json!({"type":"string"});
    }
    json!({
        "NexusLinkMode":{"type":"string","enum":["delegate","subagent","backend"],"description":"外派任务、按需 spawn 或直接 CLI 后台。旧定义缺省外派。"},
        "NexusLinkInput":{"type":"object","properties":input,"required":["id","name"],"description":"更新时省略的字段保留，切换连结类型后重置专属配置。"},
        "NexusLinkView":{"type":"object","additionalProperties":false,"properties":output,"required":["id","name","kind","enabled","apiKeyConfigured"]},
        "NexusLinkList":{"type":"object","required":["links","cliAgentBackend"],"properties":{"cliAgentBackend":{"const":true},"links":{"type":"array","items":{"$ref":"#/components/schemas/NexusLinkView"}}}},
        "NexusLinkReceipt":{"type":"object","required":["ok","link"],"properties":{"ok":{"const":true},"link":{"$ref":"#/components/schemas/NexusLinkView"}}},
        "NexusProbeReceipt":{"type":"object","required":["ok","message"],"properties":{
            "ok":{"type":"boolean"},"message":{"type":"string"}},
            "description":"探测结果以 ok 为准。原生 CLI 仅检查配置及程序路径，不运行推理。"},
        "NexusDeleteReceipt":{"type":"object","required":["ok","linkRemoved","cleanupComplete","pruned"],"properties":{
            "ok":{"const":true},"linkRemoved":{"const":true},"cleanupComplete":{"const":true},"pruned":{"type":"integer","minimum":0}}},
        "NexusEdgeInput":{"type":"object","required":["action","agentId","linkId"],"properties":{
            "target":target,"action":{"enum":["bind","unbind"]},"agentId":{"type":"string","minLength":1},"linkId":{"type":"string","minLength":1},"linkMode":mode}},
        "NexusEdgeReceipt":{"type":"object","required":["ok","target","agentId","linkId","linkMode"],"properties":{
            "ok":{"const":true},"target":target,"agentId":{"type":"string"},"linkId":{"type":["string","null"]},"linkMode":mode}},
        "NexusGraph":{"type":"object","required":["nodes","edges"],"properties":{
            "nodes":{"type":"array","items":{"type":"object","additionalProperties":false,
                "required":["id","kind","name","enabled","endpoint"],"properties":{
                    "id":{"type":"string"},"kind":{"type":"string"},"name":{"type":"string"},"enabled":{"type":"boolean"},
                    "endpoint":{"type":"string","description":"仅远程网关显示地址，原生 CLI 为空串。"}}}},
            "edges":{"type":"array","items":{"type":"object","required":["target","agentId","agentName","linkId","linkMode"],"properties":{
                "target":target,"agentId":{"type":"string"},"agentName":{"type":"string"},"linkId":{"type":"string"},"linkMode":mode}}}}},
        "AgentDefinitionPatch":update,
        "SingleAgentCreate":create_single,
        "GroupMemberCreate":{"type":"object","properties":patch,"required":["identifier","name","description"]}
    })
}

pub(super) fn describe(endpoint: Endpoint) -> Endpoint {
    let example = json!({"id":"local-codex","name":"Codex","kind":"codex","enabled":true,
        "cliModel":"example-model","cliEffort":"medium","cliProvider":"responses",
        "cliBaseUrl":"https://provider.example/v1","apiKeyConfigured":true});
    let agent = json!({"identifier":"editor","name":"Editor","description":"Review changes",
        "link":"local-codex","linkMode":"backend"});
    match (endpoint.method,endpoint.path) {
        ("get","/api/nexus/links") => endpoint.json_response("NexusLinkList",json!({"cliAgentBackend":true,"links":[example]})),
        ("post","/api/nexus/links/:id/probe") => endpoint.json_response("NexusProbeReceipt",json!({"ok":true,"message":""})),
        ("delete","/api/nexus/links/:id") => endpoint.json_response("NexusDeleteReceipt",json!({"ok":true,"linkRemoved":true,"cleanupComplete":true,"pruned":1})),
        ("post","/api/nexus/links") => {
            let mut request = example.clone();
            request.as_object_mut().unwrap().remove("apiKeyConfigured");
            request["apiKey"] = json!("replace-with-provider-key");
            endpoint.json_request("NexusLinkInput",request).json_response("NexusLinkReceipt",json!({"ok":true,"link":example}))
        }
        ("put","/api/nexus/edges") => endpoint.json_request("NexusEdgeInput",json!({"target":"single:editor","action":"bind","agentId":"editor","linkId":"local-codex","linkMode":"backend"}))
            .json_response("NexusEdgeReceipt",json!({"ok":true,"target":"single:editor","agentId":"editor","linkId":"local-codex","linkMode":"backend"})),
        ("get","/api/nexus/graph") => endpoint.json_response("NexusGraph",json!({
            "nodes":[{"id":"local-codex","name":"Codex","kind":"codex","enabled":true,"endpoint":""}],
            "edges":[{"target":"single:editor","agentId":"editor","agentName":"Editor","linkId":"local-codex","linkMode":"backend"}]})),
        ("put","/api/agents/:identifier"|"/api/singles/:id") => endpoint.json_request("AgentDefinitionPatch",json!({"link":"local-codex","linkMode":"backend"})),
        ("post","/api/singles") => endpoint.json_request("SingleAgentCreate",agent),
        ("post","/api/agents") => endpoint.json_request("GroupMemberCreate",agent),
        _ => endpoint,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_contract_separates_write_only_credentials_and_public_views() {
        let doc = super::super::generate();
        let schemas = &doc["components"]["schemas"];
        let input = &schemas["NexusLinkInput"]["properties"];
        let output = &schemas["NexusLinkView"]["properties"];
        assert_eq!(input["apiKey"]["writeOnly"], true);
        assert!(input.get("apiKeyConfigured").is_none());
        assert_eq!(output["apiKeyConfigured"]["readOnly"], true);
        assert!(output.get("apiKey").is_none());
        assert_eq!(schemas["NexusLinkView"]["additionalProperties"], false);
        for field in [
            "cliModel",
            "cliBaseUrl",
            "cliProvider",
            "cliProfile",
            "cliEffort",
        ] {
            assert!(input[field].is_object());
            assert_eq!(input[field], output[field]);
        }
        let list = &schemas["NexusLinkList"];
        assert_eq!(list["properties"]["cliAgentBackend"]["const"], true);
        assert!(list["required"]
            .as_array()
            .unwrap()
            .contains(&json!("cliAgentBackend")));
        let nodes = &schemas["NexusGraph"]["properties"]["nodes"]["items"];
        assert_eq!(nodes["additionalProperties"], false);
        for private in ["apiKey", "apiKeyConfigured", "cliBaseUrl", "command"] {
            assert!(nodes["properties"].get(private).is_none());
        }
        for (path, method, schema) in [
            ("/api/nexus/links", "get", "NexusLinkList"),
            ("/api/nexus/links", "post", "NexusLinkReceipt"),
            ("/api/nexus/links/{id}/probe", "post", "NexusProbeReceipt"),
            ("/api/nexus/links/{id}", "delete", "NexusDeleteReceipt"),
            ("/api/nexus/edges", "put", "NexusEdgeReceipt"),
            ("/api/nexus/graph", "get", "NexusGraph"),
        ] {
            let operation = &doc["paths"][path][method];
            assert!(!operation["security"].as_array().unwrap().is_empty());
            let response = &operation["responses"]["200"]["content"]["application/json"];
            assert_eq!(
                response["schema"]["$ref"],
                format!("#/components/schemas/{schema}")
            );
            assert!(schemas[schema].is_object());
            assert!(!response["example"].to_string().contains(r#""apiKey":"#));
            for key in schemas[schema]["required"].as_array().unwrap() {
                assert!(
                    response["example"].get(key.as_str().unwrap()).is_some(),
                    "{method} {path}: {key}"
                );
            }
        }
    }

    #[test]
    fn binding_requests_and_graph_share_the_same_link_mode() {
        let doc = super::super::generate();
        let schemas = &doc["components"]["schemas"];
        assert_eq!(
            schemas["NexusLinkMode"]["enum"],
            json!(["delegate", "subagent", "backend"])
        );
        let mode = json!({"$ref":"#/components/schemas/NexusLinkMode"});
        for (path, method, schema) in [
            ("/api/nexus/links", "post", "NexusLinkInput"),
            ("/api/nexus/edges", "put", "NexusEdgeInput"),
            ("/api/agents", "post", "GroupMemberCreate"),
            ("/api/singles", "post", "SingleAgentCreate"),
            ("/api/agents/{identifier}", "put", "AgentDefinitionPatch"),
            ("/api/singles/{id}", "put", "AgentDefinitionPatch"),
        ] {
            let content = &doc["paths"][path][method]["requestBody"]["content"]["application/json"];
            assert_eq!(
                content["schema"]["$ref"],
                format!("#/components/schemas/{schema}")
            );
            if schema == "NexusLinkInput" {
                assert!(content["example"]["apiKey"].is_string());
                assert!(content["example"].get("apiKeyConfigured").is_none());
            } else {
                assert_eq!(schemas[schema]["properties"]["linkMode"], mode);
                assert_eq!(content["example"]["linkMode"], "backend");
            }
        }
        let edge = &schemas["NexusGraph"]["properties"]["edges"]["items"];
        for view in [edge, &schemas["NexusEdgeReceipt"]] {
            assert_eq!(view["properties"]["linkMode"], mode);
            for key in ["target", "agentId", "linkMode", "linkId"] {
                assert!(view["required"].as_array().unwrap().contains(&json!(key)));
            }
        }
        let op = &doc["paths"]["/api/nexus/edges"]["put"];
        for code in ["400", "404", "409"] {
            assert!(op["responses"][code].is_object());
        }
    }
}
