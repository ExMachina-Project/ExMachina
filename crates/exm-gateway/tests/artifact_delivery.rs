//! 8.3：真实数据处理、Chromium 下载、send_file 和带鉴权资产端点的联合验收。
//! 只使用一次性项目与 loopback 服务；不代替工作台容器或真实模型验收。
#![cfg(target_os = "linux")]

#[allow(dead_code)]
#[path = "../../exm-core/tests/support/agent_acceptance.rs"]
mod acceptance_fixture;

use acceptance_fixture::IsolatedProject;
use axum::{
    body::{to_bytes, Body},
    extract::{Path as HttpPath, State},
    http::{header, Request, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::get,
    Router,
};
use exm_core::{config::ExmConfig, tools::ToolResult, types::ToolName, Core};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};
use tower::ServiceExt as _;

const KEY: &str = "fixture-artifact-auth";
const ALLOW: &[ToolName] = &[ToolName::Filesystem, ToolName::Terminal, ToolName::Browser];

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn core(fixture: &IsolatedProject) -> Arc<Core> {
    let state = fixture.root().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let mut cfg = ExmConfig::load(&state);
    cfg.workspace_root = fixture.root().join("instance");
    std::fs::create_dir_all(&cfg.workspace_root).unwrap();
    cfg.use_mock = true;
    cfg.memory_enabled = false;
    cfg.security.auth_key = KEY.into();
    cfg.security.exec_approval = "off".into();
    cfg.security.exec_allowlist = vec!["python3".into()];
    cfg.security.terminal_timeout_secs = 30;
    cfg.sandbox.allow_network = false;
    cfg.browser.executable = exm_core::browser::find_browser("")
        .expect("8.3 真实网页下载验收必须安装 Chromium，缺失不能跳过")
        .display()
        .to_string();
    cfg.browser.headless = true;
    cfg.browser.timeout_secs = 10;
    // 仅本地一次性夹具显式选择；不写生产配置或放宽联网策略。
    cfg.browser.sandbox = "unsafe-no-sandbox".into();
    Arc::new(Core::with_config(cfg).unwrap())
}

async fn tool(core: &Core, session: &str, name: ToolName, args: Value) -> ToolResult {
    tokio::time::timeout(
        Duration::from_secs(40),
        core.orchestrator()
            .tools
            .execute("machina", session, ALLOW, name, &args),
    )
    .await
    .expect("联合验收工具调用超时")
}

async fn browser(core: &Core, session: &str, args: Value) -> String {
    let result = tool(core, session, ToolName::Browser, args).await;
    assert!(result.ok, "浏览器工具失败：{:?}", result.error);
    result.output
}

fn wrapped_json(text: &str) -> Value {
    let start = text.find('{').expect("浏览器回执必须包含 JSON");
    let end = text.rfind('}').unwrap() + 1;
    serde_json::from_str(&text[start..end]).unwrap()
}

#[derive(Clone)]
struct DownloadState {
    // 由测试冻结的真实生成字节；计数不在任务可写目录，也不信任客户端声明。
    files: Arc<BTreeMap<String, Vec<u8>>>,
    requests: Arc<parking_lot::Mutex<Vec<String>>>,
}

struct DownloadFixture {
    base: String,
    state: DownloadState,
    server: tokio::task::JoinHandle<()>,
}

impl DownloadFixture {
    async fn start(files: BTreeMap<String, Vec<u8>>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let state = DownloadState {
            files: Arc::new(files),
            requests: Default::default(),
        };
        let app = Router::new()
            .route("/", get(|State(state): State<DownloadState>| async move {
                Html(format!("<!doctype html><title>Local artifacts</title>{}", state.files.keys().enumerate()
                    .map(|(i, name)| format!("<a id=\"file-{i}\" href=\"/download/{name}\">{name}</a>"))
                    .collect::<Vec<_>>().join("<br>")))
            }))
            .route("/download/:name", get(|State(state): State<DownloadState>, HttpPath(name): HttpPath<String>| async move {
                let Some(bytes) = state.files.get(&name) else { return StatusCode::NOT_FOUND.into_response() };
                state.requests.lock().push(name.clone());
                ([(header::CONTENT_TYPE, "application/octet-stream".to_string()),
                    (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\""))], bytes.clone()).into_response()
            }))
            .with_state(state.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            base,
            state,
            server,
        }
    }
}

impl Drop for DownloadFixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn asset(
    app: &Router,
    endpoint: &str,
    path: &str,
    session: Option<&str>,
    workspace: Option<&Path>,
    auth: Option<&str>,
    query_auth: bool,
) -> Response {
    let mut url = reqwest::Url::parse(&format!("http://fixture{endpoint}")).unwrap();
    url.query_pairs_mut().append_pair("path", path);
    if let Some(session) = session {
        url.query_pairs_mut().append_pair("sessionId", session);
    }
    if query_auth {
        if let Some(auth) = auth {
            url.query_pairs_mut().append_pair("key", auth);
        }
    }
    let mut request = Request::builder().uri(format!("{}?{}", url.path(), url.query().unwrap()));
    if !query_auth {
        if let Some(auth) = auth {
            request = request.header("x-auth-key", auth);
        }
    }
    if let Some(workspace) = workspace {
        request = request.header("x-exm-workspace", workspace.to_str().unwrap());
    }
    app.clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn generate_files(
    core: &Core,
    fixture: &IsolatedProject,
    session: &str,
) -> BTreeMap<String, Vec<u8>> {
    let input = fixture.project().join("input");
    std::fs::create_dir_all(&input).unwrap();
    let input_bytes = b"category,amount\nA,1.25\nB,2.00\nA,0.75\n";
    std::fs::write(input.join("amounts.csv"), input_bytes).unwrap();
    let skill = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../entities/skills/data-transform/SKILL.md"),
    )
    .unwrap();
    let sample = skill
        .split_once("```python\n")
        .unwrap()
        .1
        .split_once("\n```")
        .unwrap()
        .0;
    let report = r##"
summary = json.loads((out / 'data.json').read_text())
with (out / 'report.md').open('x', encoding='utf-8') as handle:
    handle.write(f"# 数据报告\n\n输入：input/amounts.csv\n行数：{summary['rows']}\n总额（分）：{summary['totalCents']}\n")
"##;
    std::fs::write(
        fixture.project().join("workflow.py"),
        format!("{sample}\n{report}"),
    )
    .unwrap();
    let result = tool(
        core,
        session,
        ToolName::Terminal,
        json!({"command":"python3 -I -S -B workflow.py", "timeoutSecs":25}),
    )
    .await;
    assert!(result.ok, "数据处理必须实际执行成功：{:?}", result.error);
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(fixture.project().join("artifacts/data.manifest.json")).unwrap(),
    )
    .unwrap();
    let mut files = BTreeMap::new();
    for name in ["data.csv", "data.json", "data.sqlite", "report.md"] {
        let bytes = std::fs::read(fixture.project().join("artifacts").join(name)).unwrap();
        if name != "report.md" {
            assert!(manifest
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["path"] == format!("artifacts/{name}")
                    && entry["bytes"] == bytes.len()
                    && entry["sha256"] == digest(&bytes)));
        }
        files.insert(name.into(), bytes);
    }
    assert_eq!(files["data.csv"], b"category,cents\r\nA,200\r\nB,200\r\n");
    let data: Value = serde_json::from_slice(&files["data.json"]).unwrap();
    assert_eq!(
        data,
        json!({"rows":3,"totalCents":400,"groups":[{"category":"A","cents":200},{"category":"B","cents":200}]})
    );
    assert!(files["data.sqlite"].starts_with(b"SQLite format 3\0"));
    let report = String::from_utf8(files["report.md"].clone()).unwrap();
    assert!(report.contains("行数：3") && report.contains("总额（分）：400"));
    assert_eq!(
        std::fs::read(input.join("amounts.csv")).unwrap(),
        input_bytes
    );
    files
}

#[tokio::test]
async fn 数据产物经真实网页下载和文件登记后从鉴权端点逐字节回读() {
    let fixture = IsolatedProject::new("artifact-browser-delivery");
    let core = core(&fixture);
    let session = core
        .store
        .create_session_in(
            "8.3",
            "exmachina",
            Some(fixture.project().to_str().unwrap().into()),
        )
        .unwrap()
        .id;
    let other = core
        .store
        .create_session_in(
            "other",
            "exmachina",
            Some(fixture.outside().to_str().unwrap().into()),
        )
        .unwrap()
        .id;
    let files = generate_files(&core, &fixture, &session).await;
    let web = DownloadFixture::start(files.clone()).await;
    let app = exm_gateway::build_router(core.clone());
    let loaded = browser(&core, &session, json!({"op":"open","url":web.base})).await;
    assert!(loaded.contains("Local artifacts"));
    for (i, (name, expected)) in files.iter().enumerate() {
        browser(&core, &session, json!({"op":"download","action":"prepare"})).await;
        let element = wrapped_json(
            &browser(
                &core,
                &session,
                json!({"op":"locate","selector":format!("#file-{i}")}),
            )
            .await,
        );
        browser(&core, &session, json!({"op":"click","ref":element["ref"]})).await;
        let downloaded = wrapped_json(
            &browser(
                &core,
                &session,
                json!({"op":"download","action":"wait","timeoutMs":10000}),
            )
            .await,
        );
        assert_eq!(downloaded["state"], "completed", "{downloaded}");
        assert_eq!(downloaded["receivedBytes"], expected.len());
        let path = downloaded["path"].as_str().unwrap();
        assert!(path.starts_with("downloads/") && !path.contains("://") && !path.contains(".."));
        let bytes = std::fs::read(fixture.project().join(path)).unwrap();
        assert_eq!(&bytes, expected);
        assert_eq!(digest(&bytes), digest(expected));
        let sent = tool(
            &core,
            &session,
            ToolName::Filesystem,
            json!({"op":"send_file","path":path,"caption":"已核对的本地产物"}),
        )
        .await;
        assert!(sent.ok, "{:?}", sent.error);
        assert!(core.store.outbox_drain(&other).unwrap().is_empty());
        let delivery = core.store.outbox_drain(&session).unwrap();
        assert_eq!(delivery.len(), 1);
        assert_eq!(delivery[0]["path"], path);
        assert_eq!(delivery[0]["kind"], "file");
        for query_auth in [false, true] {
            let response = asset(
                &app,
                "/api/asset/download",
                path,
                Some(&session),
                None,
                Some(KEY),
                query_auth,
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()[header::CONTENT_DISPOSITION],
                format!("attachment; filename=\"{name}\"")
            );
            let body = to_bytes(response.into_body(), 1_000_000).await.unwrap();
            assert_eq!(body.as_ref(), expected);
            assert_eq!(digest(&body), digest(expected));
        }
        if name.ends_with(".json") || name.ends_with(".md") {
            let response = asset(
                &app,
                "/api/asset",
                path,
                Some(&session),
                None,
                Some(KEY),
                false,
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                to_bytes(response.into_body(), 1_000_000)
                    .await
                    .unwrap()
                    .as_ref(),
                expected
            );
        }
        let wrong_project = asset(
            &app,
            "/api/asset/download",
            path,
            Some(&session),
            Some(fixture.outside()),
            Some(KEY),
            false,
        )
        .await;
        assert_eq!(wrong_project.status(), StatusCode::NOT_FOUND);
        let no_owner = asset(
            &app,
            "/api/asset/download",
            path,
            None,
            None,
            Some(KEY),
            false,
        )
        .await;
        assert_eq!(
            no_owner.status(),
            StatusCode::BAD_REQUEST,
            "缺原会话明确拒绝，不能把会话产物误取自实例默认目录"
        );
    }
    assert_eq!(
        *web.state.requests.lock(),
        files.keys().cloned().collect::<Vec<_>>()
    );
    // 独立进程只读重开真正下载的 SQLite，而不只看文件头或工具成功文案。
    let verified = fixture
        .spawn_process(
            "python3",
            &[
                "-I",
                "-S",
                "-B",
                "-c",
                r#"
import sqlite3
from pathlib import Path
path = Path('downloads/data.sqlite').resolve()
with sqlite3.connect(path.as_uri() + '?mode=ro', uri=True) as db:
    assert db.execute('PRAGMA integrity_check').fetchone() == ('ok',)
    assert db.execute('SELECT COUNT(*), SUM(cents) FROM amounts').fetchone() == (3, 400)
print('SQLITE-REREAD-3-400')
"#,
            ],
        )
        .await
        .unwrap()
        .wait_output()
        .await
        .unwrap();
    assert!(
        verified.status.success(),
        "{}",
        String::from_utf8_lossy(&verified.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&verified.stdout).trim(),
        "SQLITE-REREAD-3-400"
    );
    browser(&core, &session, json!({"op":"close"})).await;
}

#[tokio::test]
async fn 文件交付拒绝虚构链接越界符号链接超大文件和错误鉴权() {
    let fixture = IsolatedProject::new("artifact-denials");
    let core = core(&fixture);
    let session = core
        .store
        .create_session_in(
            "8.3-negative",
            "exmachina",
            Some(fixture.project().to_str().unwrap().into()),
        )
        .unwrap()
        .id;
    let app = exm_gateway::build_router(core.clone());
    std::fs::write(fixture.project().join("local.json"), br#"{"local":true}"#).unwrap();
    std::fs::write(
        fixture.outside().join("private.txt"),
        b"OUTSIDE-NOT-DELIVERABLE",
    )
    .unwrap();
    std::os::unix::fs::symlink(
        fixture.outside().join("private.txt"),
        fixture.project().join("escape.txt"),
    )
    .unwrap();
    std::fs::File::create(fixture.project().join("oversized.bin"))
        .unwrap()
        .set_len(exm_core::media_delivery::MAX_MEDIA_BYTES + 1)
        .unwrap();
    for path in [
        "https://example.test/made-up.csv",
        "sandbox:/mnt/data/report.md",
        "missing.csv",
        "../outside/private.txt",
        "escape.txt",
        "oversized.bin",
        fixture.outside().join("private.txt").to_str().unwrap(),
    ] {
        let result = tool(
            &core,
            &session,
            ToolName::Filesystem,
            json!({"op":"send_file","path":path}),
        )
        .await;
        assert!(!result.ok, "不存在或越界的文件不能被登记：{path}");
        assert!(core.store.outbox_drain(&session).unwrap().is_empty());
    }
    for endpoint in ["/api/asset", "/api/asset/download"] {
        for (auth, query_auth) in [(None, false), (Some("wrong"), false), (Some("wrong"), true)] {
            assert_eq!(
                asset(
                    &app,
                    endpoint,
                    "local.json",
                    Some(&session),
                    None,
                    auth,
                    query_auth
                )
                .await
                .status(),
                StatusCode::UNAUTHORIZED
            );
        }
        for path in [
            "../outside/private.txt",
            "escape.txt",
            fixture.outside().join("private.txt").to_str().unwrap(),
        ] {
            let response =
                asset(&app, endpoint, path, Some(&session), None, Some(KEY), false).await;
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "{endpoint}: 未登记路径在接触字节前统一拒绝，不泄漏是否存在：{path}"
            );
            assert!(!String::from_utf8_lossy(
                &to_bytes(response.into_body(), 10000).await.unwrap()
            )
            .contains("OUTSIDE-NOT-DELIVERABLE"));
        }
    }
    for path in [
        "https://example.test/made-up.csv",
        "sandbox:/mnt/data/report.md",
        "missing.csv",
    ] {
        assert_eq!(
            asset(
                &app,
                "/api/asset/download",
                path,
                Some(&session),
                None,
                Some(KEY),
                false
            )
            .await
            .status(),
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        asset(
            &app,
            "/api/asset/download",
            "oversized.bin",
            Some(&session),
            None,
            Some(KEY),
            false
        )
        .await
        .status(),
        StatusCode::NOT_FOUND,
        "未登记的大文件也不能通过通用端点读取或探测大小"
    );
    assert_eq!(
        asset(
            &app,
            "/api/asset/download",
            "local.json",
            Some("missing-session"),
            None,
            Some(KEY),
            false
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        std::fs::read(fixture.outside().join("private.txt")).unwrap(),
        b"OUTSIDE-NOT-DELIVERABLE"
    );
}
