//! 扩展图像的真实落盘、错误与归属拒绝矩阵；不连接外部服务。

use crate::acceptance_fixture;

use super::*;
use crate::config::{CustomTool, PluginManifest, PluginProcessDecl};
use crate::plugin::bridge::ProcessPluginProvider;
use crate::plugin::{PluginProvider, ToolProvider};
use acceptance_fixture::IsolatedProject;
use serde_json::{json, Value};

fn gateway(fixture: &IsolatedProject) -> ToolGateway {
    let store = Arc::new(Store::open(fixture.root().join("state")).unwrap());
    let registry = Arc::new(LocalRegistry::new(fixture.root().join("entities")).unwrap());
    let (events, _) = tokio::sync::broadcast::channel(256);
    ToolGateway::new(
        fixture.project(),
        store,
        registry,
        events,
        SecurityConfig::default(),
    )
}

fn session(gateway: &ToolGateway, project: &Path) -> String {
    gateway
        .store
        .create_session_in(
            "扩展图像验收",
            "agent",
            Some(project.to_str().unwrap().into()),
        )
        .unwrap()
        .id
}

fn image_spec() -> CustomTool {
    CustomTool {
        name: "fixture__images".into(),
        description: "扩展图像夹具".into(),
        kind: "builtin".into(),
        target: String::new(),
        method: "POST".into(),
        headers: Default::default(),
        parameters: json!({"type":"object"}),
        agents: Vec::new(),
        response_max_chars: None,
        response_select: None,
    }
}

#[tokio::test]
async fn dynamic_and_session_images_validate_bytes_size_paths_and_failure_status() {
    let fixture = IsolatedProject::new("extension-image-paths");
    let gateway = gateway(&fixture);
    let good = fixture.write_png("shot.png");
    let png = std::fs::read(&good).unwrap();
    std::fs::write(fixture.outside().join("foreign.png"), &png).unwrap();
    std::fs::write(fixture.project().join("fake.jpg"), &png).unwrap();
    std::fs::write(fixture.project().join("fake.png"), "not an image").unwrap();
    for (name, size) in [
        ("oversized.png", crate::mcp::MAX_MCP_IMAGE_BYTES + 1),
        (
            "aggregate.png",
            crate::mcp::MAX_MCP_TOTAL_IMAGE_BYTES / 2 + 1,
        ),
    ] {
        let mut file = std::fs::File::create(fixture.project().join(name)).unwrap();
        std::io::Write::write_all(&mut file, &png).unwrap();
        file.set_len(size as u64).unwrap();
    }
    let foreign_session = session(&gateway, fixture.project());
    let foreign_private = format!(
        ".exmachina/mcp-images/{}/foreign.png",
        crate::mcp::image_session_key(&foreign_session)
    );
    std::fs::create_dir_all(fixture.project().join(&foreign_private).parent().unwrap()).unwrap();
    std::fs::write(fixture.project().join(&foreign_private), &png).unwrap();

    let exec: DynamicToolExec = Arc::new(|_, _, args| {
        Box::pin(async move {
            DynamicToolOutput {
                ok: args.get("ok").and_then(Value::as_bool).unwrap_or(true),
                text: "EXTENSION_TEXT_ORACLE".into(),
                images: args["paths"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|path| path.as_str().unwrap().to_string())
                    .collect(),
            }
        })
    });
    let rejected = vec![
        json!(["fake.jpg"]),
        json!(["fake.png"]),
        json!(["oversized.png"]),
        json!(["aggregate.png", "aggregate.png"]),
        json!(vec!["shot.png"; crate::mcp::MAX_MCP_IMAGES_PER_CALL + 1]),
        json!([fixture.outside().join("foreign.png")]),
        json!(["../outside/foreign.png"]),
        json!([foreign_private]),
    ];
    #[cfg(unix)]
    let rejected = {
        let mut rejected = rejected;
        std::os::unix::fs::symlink(
            fixture.outside().join("foreign.png"),
            fixture.project().join("linked.png"),
        )
        .unwrap();
        rejected.push(json!(["linked.png"]));
        rejected
    };
    for scoped in [false, true] {
        let session = session(&gateway, fixture.project());
        if scoped {
            gateway.inject_session_tools(&session, vec![(image_spec(), exec.clone())]);
        } else {
            gateway.register_dynamic_tool(image_spec(), exec.clone());
        }
        let mut events = gateway.events.subscribe();
        for paths in [
            json!(["shot.png"]),
            json!([good]),
            json!(vec!["shot.png"; 8]),
        ] {
            let result = gateway
                .execute_named(
                    "agent",
                    &session,
                    &[],
                    "fixture__images",
                    &json!({"paths":paths}),
                )
                .await;
            assert!(result.ok, "{:?}", result.error);
            assert!(result.output.contains("EXTENSION_TEXT_ORACLE"));
            assert_eq!(result.images.len(), paths.as_array().unwrap().len());
            for path in result.images {
                assert_eq!(path, "shot.png");
                assert_eq!(std::fs::read(fixture.project().join(path)).unwrap(), png);
            }
        }
        let failed = gateway
            .execute_named(
                "agent",
                &session,
                &[],
                "fixture__images",
                &json!({"ok":false, "paths":["shot.png"]}),
            )
            .await;
        assert!(!failed.ok);
        assert!(failed.error.unwrap().contains("EXTENSION_TEXT_ORACLE"));
        assert!(failed.images.is_empty());
        for paths in &rejected {
            let result = gateway
                .execute_named(
                    "agent",
                    &session,
                    &[],
                    "fixture__images",
                    &json!({"paths":paths}),
                )
                .await;
            assert!(!result.ok, "不安全附件不能通过：{paths}");
            assert!(result.error.as_deref().unwrap().contains("扩展图像"));
            assert!(result.error.unwrap().contains("EXTENSION_TEXT_ORACLE"));
            assert!(result.images.is_empty());
        }
        let mut success_images = 0;
        let mut failed_results = 0;
        while let Ok(event) = events.try_recv() {
            if event.kind == "tool.result" {
                if event.payload["ok"] == true {
                    success_images += event.payload["images"].as_array().unwrap().len();
                } else {
                    failed_results += 1;
                    assert_eq!(event.payload["images"], json!([]));
                }
                assert!(!event.payload.to_string().contains("base64"));
            }
        }
        assert_eq!(success_images, 10);
        assert_eq!(failed_results, rejected.len() + 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_plugin_preserves_namespaced_text_images_and_is_error_without_path_escape() {
    use base64::Engine as _;

    let fixture = IsolatedProject::new("process-image-results");
    let gateway = gateway(&fixture);
    let png = std::fs::read(fixture.write_png("expected.png")).unwrap();
    let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
    std::fs::write(fixture.oracle().join("image.txt"), &encoded).unwrap();
    std::fs::write(fixture.oracle().join("plugin.py"), r#"
import json, pathlib, sys
image = pathlib.Path('image.txt').read_text()
for line in sys.stdin:
    request = json.loads(line)
    method, rid = request.get('method'), request.get('id')
    if method == 'shutdown':
        break
    if rid is None:
        continue
    if method == 'initialize':
        result = {'serverInfo': {'name': 'image-fixture'}}
    elif method == 'tools/list':
        result = {'tools': [{'name': 'images', 'description': 'image fixture', 'inputSchema': {'type': 'object'}}]}
    elif method == 'tools/call':
        assert request['params']['name'] == 'images'
        args = request['params'].get('arguments') or {}
        if args.get('oversized'):
            sys.stdout.write('x' * (12 * 1024 * 1024 + 1) + '\n')
            sys.stdout.flush()
            continue
        result = {'isError': bool(args.get('fail')), 'content': [
            {'type': 'text', 'text': 'PROCESS_TEXT_ORACLE ' + args.get('api_key', '')},
            {'type': 'image', 'mimeType': 'image/png', 'data': image},
        ]}
    else:
        result = {}
    print(json.dumps({'jsonrpc': '2.0', 'id': rid, 'result': result}), flush=True)
"#).unwrap();
    let manifest = PluginManifest {
        id: "fixture".into(),
        process: Some(PluginProcessDecl {
            command: vec!["python3".into(), "-u".into(), "plugin.py".into()],
            handshake_secs: 5,
            call_timeout_secs: 5,
            max_concurrency: 1,
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut provider = ProcessPluginProvider::build(&manifest, fixture.oracle());
    provider.start(None).await.unwrap();
    let supervisor = provider.supervisor().clone();
    let direct = provider
        .call_tool_output("fixture__images", &json!({}))
        .unwrap();
    assert!(direct.ok);
    assert_eq!(direct.images[0].bytes, png);
    let direct_error = provider.call_tool("fixture__images", &json!({"fail":true}));
    assert!(direct_error
        .unwrap_err()
        .to_string()
        .contains("PROCESS_TEXT_ORACLE"));

    gateway.register_plugin_runtime_tools("fixture", provider.tool_provider().unwrap());
    let session = session(&gateway, fixture.project());
    let result = gateway
        .execute_named("agent", &session, &[], "fixture__images", &json!({}))
        .await;
    assert!(result.ok, "{:?}", result.error);
    assert!(result.output.contains("PROCESS_TEXT_ORACLE"));
    assert!(result.output.contains("fixture__images"));
    assert_eq!(result.images.len(), 1);
    assert_eq!(
        std::fs::read(fixture.project().join(&result.images[0])).unwrap(),
        png
    );
    let error = gateway
        .execute_named(
            "agent",
            &session,
            &[],
            "fixture__images",
            &json!({"fail":true}),
        )
        .await;
    assert!(!error.ok);
    assert!(error.error.unwrap().contains("PROCESS_TEXT_ORACLE"));
    assert!(error.images.is_empty());

    // 超过旧解析器文本截断点的敏感参数必须完整匹配脱敏，不能先截断后泄漏前缀。
    let phrase = "private fixture phrase 7.1 ";
    let redacted = gateway
        .execute_named(
            "agent",
            &session,
            &[],
            "fixture__images",
            &json!({"api_key":phrase.repeat(4000)}),
        )
        .await;
    assert!(redacted.ok, "{:?}", redacted.error);
    assert!(!redacted.output.contains(phrase));
    assert!(
        !serde_json::to_string(&gateway.store.list_events(&session).unwrap())
            .unwrap()
            .contains(phrase)
    );
    assert!(
        !serde_json::to_string(&gateway.store.list_tool_audit("agent", 100).unwrap())
            .unwrap()
            .contains(phrase)
    );

    #[cfg(unix)]
    {
        let project = fixture.root().join("symlink-project");
        std::fs::create_dir(&project).unwrap();
        std::os::unix::fs::symlink(fixture.outside(), project.join(".exmachina")).unwrap();
        let other = self::session(&gateway, &project);
        let refused = gateway
            .execute_named("agent", &other, &[], "fixture__images", &json!({}))
            .await;
        assert!(!refused.ok);
        assert!(refused.error.unwrap().contains("符号链接"));
        assert!(refused.images.is_empty());
        assert!(!fixture.outside().join("mcp-images").exists());
    }
    let overflow = gateway
        .execute_named(
            "agent",
            &session,
            &[],
            "fixture__images",
            &json!({"oversized":true}),
        )
        .await;
    supervisor.stop().await;
    assert!(!overflow.ok);
    assert!(overflow.error.unwrap().contains("12 MiB"));
    assert!(overflow.images.is_empty());
}
