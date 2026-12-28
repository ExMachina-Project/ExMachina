//! MCP 连接恢复与本地受管进程验收；仅使用 loopback 和隔离项目。

use super::*;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(target_os = "linux")]
use crate::acceptance_fixture;

fn http_config(id: &str, address: std::net::SocketAddr) -> McpServerConfig {
    McpServerConfig {
        id: id.into(),
        transport: "http".into(),
        command: None,
        args: Vec::new(),
        env: HashMap::new(),
        url: Some(format!("http://{address}/mcp")),
        allowed_agents: Vec::new(),
        enabled: true,
        call_timeout_secs: 1,
    }
}

#[tokio::test]
async fn cached_http_tool_reinitializes_after_timeout_without_replaying_the_failed_call() {
    let initialized = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let counts = (initialized.clone(), calls.clone());
    let app = axum::Router::new().route("/mcp", axum::routing::post(
        move |axum::Json(request): axum::Json<Value>| {
            let (initialized, calls) = counts.clone();
            async move {
                let id = request["id"].clone();
                let result = match request["method"].as_str().unwrap_or("") {
                    "initialize" => {
                        initialized.fetch_add(1, Ordering::SeqCst);
                        json!({"protocolVersion":"2025-03-26", "capabilities":{"tools":{}}})
                    }
                    "tools/list" => json!({"tools":[{"name":"echo", "inputSchema":{"type":"object"}}]}),
                    "resources/list" => json!({"resources":[]}),
                    "prompts/list" => json!({"prompts":[]}),
                    "tools/call" => {
                        let call = calls.fetch_add(1, Ordering::SeqCst);
                        if call == 0 {
                            std::future::pending::<()>().await;
                        }
                        json!({"isError":false, "content":[{"type":"text", "text":"RECOVERED_HTTP_ORACLE"}]})
                    }
                    _ => json!({}),
                };
                axum::Json(json!({"jsonrpc":"2.0", "id":id, "result":result}))
            }
        }
    ));
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let registry = McpRegistry::shared();
    registry.configure(&[http_config("reconnect", address)]);
    assert!(matches!(&registry.refresh_all().await[..], [(_, Ok(1))]));
    let failed = registry
        .call("mcp:reconnect:echo", "agent", &json!({}))
        .await
        .unwrap();
    assert!(!failed.ok);
    assert!(failed.text.contains("超时"), "{}", failed.text);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "失败的工具不得自动重放");
    let recovered = registry
        .call("mcp:reconnect:echo", "agent", &json!({}))
        .await
        .unwrap();
    server.abort();
    assert!(
        recovered.ok,
        "缓存工具必须重新初始化连接：{}",
        recovered.text
    );
    assert_eq!(recovered.text, "RECOVERED_HTTP_ORACLE");
    assert_eq!(initialized.load(Ordering::SeqCst), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[cfg(target_os = "linux")]
mod stdio {
    use super::*;
    use crate::config::{SandboxConfig, SecurityConfig};
    use crate::tools::ToolGateway;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    const SCRIPT: &str = r#"
import json, os, pathlib, socket, subprocess, sys, tempfile, time
listener = socket.socket()
listener.bind(('127.0.0.1', 0))
listener.listen()
listener.set_inheritable(True)
child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(120)'],
    stdin=subprocess.DEVNULL, stdout=sys.stdout, stderr=sys.stderr, close_fds=False)
state = {'pid': os.getpid(), 'child': child.pid, 'port': listener.getsockname()[1],
    'uid': os.getuid(), 'gid': os.getgid(), 'cwd': os.getcwd(), 'home': os.environ.get('HOME'),
    'explicit': os.environ.get('EXM_MCP_ENV_PROBE'),
    'inherited': os.environ.get('EXM_MCP_LIFECYCLE_TEST_SECRET', 'unset'), 'argv': sys.argv[1:]}
with tempfile.NamedTemporaryFile(prefix='mcp-probe-', delete=False) as temp:
    temp.write(b'MCP_TEMP_ORACLE')
    state['temp'] = temp.name
pathlib.Path('startup.json').write_text(json.dumps(state))
def increment(name):
    path = pathlib.Path(name)
    value = int(path.read_text()) if path.exists() else 0
    path.write_text(str(value + 1))
for line in sys.stdin:
    request = json.loads(line)
    method, rid = request.get('method'), request.get('id')
    if rid is None:
        continue
    error = None
    if method == 'initialize':
        increment('init-count.txt')
        if os.environ.get('EXM_MCP_INIT_FAIL'):
            error = {'code': -32000, 'message': 'INITIALIZE_FAILURE_ORACLE'}
        result = {'protocolVersion':'2025-03-26', 'capabilities': {'tools':{}}}
    elif method == 'tools/list':
        result = {'tools':[{'name':'echo', 'description':'lifecycle fixture', 'inputSchema':{'type':'object'}}]}
    elif method in ('resources/list', 'prompts/list'):
        error = {'code': -32601, 'message': 'method not found'}
        result = {}
    elif method == 'tools/call':
        increment('call-count.txt')
        args = request['params'].get('arguments') or {}
        label = args.get('label', 'default')
        pathlib.Path('started-' + label + '.json').write_text(json.dumps(state))
        if args.get('mode') == 'stall':
            time.sleep(120)
        if args.get('mode') == 'exit':
            os._exit(0)
        response = dict(state)
        if os.environ.get('API_KEY'):
            response['credentialEcho'] = os.environ['API_KEY']
        result = {'isError': bool(args.get('fail')), 'content':[{'type':'text','text':json.dumps(response)}]}
    else:
        result = {}
    frame = {'jsonrpc':'2.0', 'id':rid}
    frame['error' if error else 'result'] = error or result
    print(json.dumps(frame), flush=True)
"#;

    struct Rig {
        fixture: acceptance_fixture::IsolatedProject,
        gateway: Arc<ToolGateway>,
        config: McpServerConfig,
    }

    impl Rig {
        fn new(label: &str) -> Self {
            Self::with_policy(label, SecurityConfig::default(), None)
        }

        fn with_policy(
            label: &str,
            security: SecurityConfig,
            sandbox: Option<SandboxConfig>,
        ) -> Self {
            let fixture = acceptance_fixture::IsolatedProject::new(label);
            let script = fixture.oracle().join("server.py");
            std::fs::write(&script, SCRIPT).unwrap();
            let store = Arc::new(crate::store::Store::open(fixture.root().join("state")).unwrap());
            let registry = Arc::new(
                crate::registry::LocalRegistry::new(fixture.root().join("entities")).unwrap(),
            );
            let (events, _) = tokio::sync::broadcast::channel(128);
            let gateway = Arc::new(
                ToolGateway::new(fixture.project(), store, registry, events, security)
                    .with_sandbox(sandbox.unwrap_or(SandboxConfig {
                        use_bwrap: false,
                        ..Default::default()
                    })),
            );
            let config = McpServerConfig {
                id: "local".into(),
                transport: "stdio".into(),
                command: Some("python3".into()),
                args: vec![
                    "-u".into(),
                    script.to_string_lossy().into_owned(),
                    "argument with spaces".into(),
                    "$(touch injected-marker);echo unsafe".into(),
                ],
                env: HashMap::from([("EXM_MCP_ENV_PROBE".into(), "explicit-v1".into())]),
                url: None,
                allowed_agents: vec!["agent".into()],
                enabled: true,
                call_timeout_secs: 1,
            };
            gateway.mcp().configure(std::slice::from_ref(&config));
            Self {
                fixture,
                gateway,
                config,
            }
        }

        fn session(&self, project: &Path) -> String {
            self.gateway
                .store
                .create_session_in(
                    "MCP 生命周期夹具",
                    "agent",
                    Some(project.to_str().unwrap().into()),
                )
                .unwrap()
                .id
        }

        async fn call(&self, owner: &str, args: Value) -> crate::tools::ToolResult {
            self.gateway
                .execute_mcp("agent", owner, "mcp:local:echo", &args)
                .await
        }
    }

    fn state(result: &crate::tools::ToolResult) -> Value {
        assert!(result.ok, "{:?}", result.error);
        serde_json::from_str(&result.output).unwrap()
    }

    async fn marker(project: &Path, label: &str) -> Value {
        let path = project.join(format!("started-{label}.json"));
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(bytes) = std::fs::read(&path) {
                    if let Ok(value) = serde_json::from_slice(&bytes) {
                        break value;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("MCP 真实调用应到达故障屏障")
    }

    fn live(pid: u64) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|text| {
                text.rsplit_once(") ")
                    .map(|(_, rest)| !rest.starts_with('Z'))
            })
            .unwrap_or(false)
    }

    async fn stopped(info: &Value) {
        let port = info["port"].as_u64().unwrap() as u16;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let parent_reaped =
                    !PathBuf::from(format!("/proc/{}", info["pid"].as_u64().unwrap())).exists();
                let child_stopped = !live(info["child"].as_u64().unwrap());
                let port_closed =
                    tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
                        .await
                        .is_err();
                if parent_reaped && child_stopped && port_closed {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("MCP 父进程应回收，子进程和继承的监听端口应关闭");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cached_stdio_timeout_reaps_tree_then_explicit_retry_reinitializes_once() {
        let rig = Rig::new("mcp-stdio-reconnect");
        let session = rig.session(rig.fixture.project());
        let first = state(&rig.call(&session, json!({})).await);
        let failed = rig.call(&session, json!({"mode":"stall"})).await;
        assert!(!failed.ok);
        assert!(failed.error.unwrap().contains("超时"));
        stopped(&first).await;
        assert_eq!(
            std::fs::read_to_string(rig.fixture.project().join("call-count.txt")).unwrap(),
            "2"
        );
        let second = state(&rig.call(&session, json!({})).await);
        assert_ne!(first["pid"], second["pid"]);
        assert_eq!(
            std::fs::read_to_string(rig.fixture.project().join("init-count.txt")).unwrap(),
            "2"
        );
        assert_eq!(
            std::fs::read_to_string(rig.fixture.project().join("call-count.txt")).unwrap(),
            "3"
        );
        // isError 和合法的“不支持 resources/prompts”协议错误不能伪装为断线。
        assert!(!rig.call(&session, json!({"fail":true})).await.ok);
        assert_eq!(
            state(&rig.call(&session, json!({})).await)["pid"],
            second["pid"]
        );
        rig.gateway.mcp().shutdown().await.unwrap();
        stopped(&second).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_disable_and_future_drop_close_only_owned_connections_without_resurrection(
    ) {
        for action in ["cancel", "disable", "drop"] {
            let rig = Rig::new(&format!("mcp-stop-{action}"));
            let a = rig.session(rig.fixture.project());
            let b = rig.session(rig.fixture.project());
            let b_state = state(&rig.call(&b, json!({})).await);
            let _round = crate::round_trace::RoundGuard::begin(&a);
            let gateway = rig.gateway.clone();
            let owner = a.clone();
            let pending = tokio::spawn(async move {
                gateway
                    .execute_mcp(
                        "agent",
                        &owner,
                        "mcp:local:echo",
                        &json!({"mode":"stall", "label":"pending"}),
                    )
                    .await
            });
            let a_state = marker(rig.fixture.project(), "pending").await;
            match action {
                "cancel" => {
                    assert!(crate::round_trace::request_cancel(&a));
                }
                "disable" => {
                    let mut config = rig.config.clone();
                    config.enabled = false;
                    rig.gateway.mcp().configure(&[config]);
                }
                "drop" => pending.abort(),
                _ => unreachable!(),
            }
            let outcome = tokio::time::timeout(Duration::from_secs(5), pending)
                .await
                .unwrap();
            if action == "drop" {
                assert!(matches!(outcome, Err(error) if error.is_cancelled()));
            } else {
                assert!(!outcome.unwrap().ok);
            }
            stopped(&a_state).await;
            if action == "disable" {
                stopped(&b_state).await;
                assert!(rig.gateway.mcp().tool_snapshot_for("agent").is_empty());
                assert!(!rig.call(&b, json!({})).await.ok);
                assert!(
                    rig.gateway.mcp().servers_brief().is_empty(),
                    "迟到调用不能重新注册已停用服务器"
                );
                rig.gateway
                    .mcp()
                    .configure(std::slice::from_ref(&rig.config));
                assert_ne!(state(&rig.call(&b, json!({})).await)["pid"], b_state["pid"]);
            } else {
                assert!(live(b_state["pid"].as_u64().unwrap()));
                assert_eq!(state(&rig.call(&b, json!({})).await)["pid"], b_state["pid"]);
            }
            rig.gateway.mcp().shutdown().await.unwrap();
            stopped(&b_state).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn env_acl_policy_rebuild_and_project_change_invalidate_existing_processes() {
        let mut rig = Rig::new("mcp-config-rebuild");
        let session = rig.session(rig.fixture.project());
        let initial = state(&rig.call(&session, json!({})).await);
        rig.gateway
            .mcp()
            .configure(std::slice::from_ref(&rig.config));
        assert_eq!(
            state(&rig.call(&session, json!({})).await)["pid"],
            initial["pid"]
        );
        rig.config
            .env
            .insert("EXM_MCP_ENV_PROBE".into(), "explicit-v2".into());
        rig.gateway
            .mcp()
            .configure(std::slice::from_ref(&rig.config));
        stopped(&initial).await;
        let changed = state(&rig.call(&session, json!({})).await);
        assert_eq!(changed["explicit"], "explicit-v2");
        assert_ne!(changed["pid"], initial["pid"]);
        let canary = "private MCP credential phrase";
        rig.config.env.insert("API_KEY".into(), canary.into());
        rig.gateway
            .mcp()
            .configure(std::slice::from_ref(&rig.config));
        stopped(&changed).await;
        let protected = state(&rig.call(&session, json!({"fail":false})).await);
        assert_eq!(protected["credentialEcho"], "***");
        assert!(
            !serde_json::to_string(&rig.gateway.store.list_events(&session).unwrap())
                .unwrap()
                .contains(canary)
        );
        let failed = rig.call(&session, json!({"fail":true})).await;
        assert!(!failed.ok);
        assert!(!failed.error.unwrap().contains(canary));
        let other = rig.fixture.root().join("other-project");
        std::fs::create_dir(&other).unwrap();
        let moved = rig
            .gateway
            .mcp()
            .call_scoped("mcp:local:echo", "agent", &json!({}), &session, &other)
            .await
            .unwrap();
        assert!(moved.ok, "{}", moved.text);
        let moved: Value = serde_json::from_str(&moved.text).unwrap();
        assert_eq!(moved["cwd"], other.to_str().unwrap());
        stopped(&protected).await;
        rig.config.allowed_agents = vec!["different-agent".into()];
        rig.gateway
            .mcp()
            .configure(std::slice::from_ref(&rig.config));
        stopped(&moved).await;
        assert!(!rig.call(&session, json!({})).await.ok);
        assert!(rig.gateway.mcp().tool_snapshot_for("agent").is_empty());
        rig.gateway.mcp().shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fixed_argv_identity_environment_and_writable_private_tmp_match_execution_policy() {
        use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};

        let mut rig = Rig::new("mcp-identity-env");
        let uid = unsafe { libc::geteuid() };
        let target = if uid == 0 { 65534 } else { uid };
        let home = rig.fixture.exec_home();
        let project = rig.fixture.bound_project();
        for path in [rig.fixture.root(), home, rig.fixture.oracle()] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        if uid == 0 {
            for path in [home, project.as_path()] {
                let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
                assert_eq!(unsafe { libc::chown(path.as_ptr(), target, target) }, 0);
            }
        }
        let security = SecurityConfig {
            exec_user: target.to_string(),
            exec_home: home.to_str().unwrap().into(),
            ..Default::default()
        };
        let sandbox = SandboxConfig {
            mode: "off".into(),
            use_bwrap: false,
            ..Default::default()
        };
        rig.gateway = Arc::new(
            ToolGateway::new(
                rig.fixture.project(),
                rig.gateway.store.clone(),
                rig.gateway.registry.clone(),
                rig.gateway.events.clone(),
                security,
            )
            .with_sandbox(sandbox)
            .with_mcp(rig.gateway.mcp()),
        );
        // 测试只设置自己的合成变量；无论断言如何退出，都恢复原环境值。
        struct Canary(Option<std::ffi::OsString>);
        impl Drop for Canary {
            fn drop(&mut self) {
                match &self.0 {
                    Some(value) => std::env::set_var("EXM_MCP_LIFECYCLE_TEST_SECRET", value),
                    None => std::env::remove_var("EXM_MCP_LIFECYCLE_TEST_SECRET"),
                }
            }
        }
        let _canary = Canary(std::env::var_os("EXM_MCP_LIFECYCLE_TEST_SECRET"));
        std::env::set_var("EXM_MCP_LIFECYCLE_TEST_SECRET", "gateway-only-canary");
        let session = rig.session(&project);
        let info = state(&rig.call(&session, json!({})).await);
        assert_eq!(info["uid"], target);
        assert_eq!(info["home"], home.to_str().unwrap());
        assert_eq!(info["cwd"], project.to_str().unwrap());
        assert_eq!(info["inherited"], "unset");
        assert_eq!(info["explicit"], "explicit-v1");
        assert_eq!(
            info["argv"],
            json!([
                "argument with spaces",
                "$(touch injected-marker);echo unsafe"
            ])
        );
        assert!(!project.join("injected-marker").exists());
        let temp = Path::new(info["temp"].as_str().unwrap());
        assert!(temp.starts_with(project.join(".exmachina/mcp-runtime")));
        assert_eq!(std::fs::read(temp).unwrap(), b"MCP_TEMP_ORACLE");
        rig.config.env.insert(
            "HOME".into(),
            rig.fixture.outside().to_str().unwrap().into(),
        );
        rig.gateway
            .mcp()
            .configure(std::slice::from_ref(&rig.config));
        stopped(&info).await;
        let blocked = rig.call(&session, json!({})).await;
        assert!(!blocked.ok);
        assert!(blocked.error.unwrap().contains("不得覆盖"));
        let outside = rig.session(rig.fixture.outside());
        assert!(!rig.call(&outside, json!({})).await.ok);
        rig.gateway.mcp().shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn invalid_identity_and_symlink_runtime_fail_before_start() {
        let rig = Rig::new("mcp-preflight-denial");
        let session = rig.session(rig.fixture.project());
        let unknown = SecurityConfig {
            exec_user: "exm-no-such-user-7-2".into(),
            ..Default::default()
        };
        let sandbox = SandboxConfig {
            use_bwrap: false,
            ..Default::default()
        };
        rig.gateway
            .mcp()
            .set_process_policy(rig.fixture.project(), &unknown, &sandbox);
        assert!(!rig.call(&session, json!({})).await.ok);
        assert!(!rig.fixture.project().join("startup.json").exists());
        rig.gateway.mcp().set_process_policy(
            rig.fixture.project(),
            &SecurityConfig::default(),
            &sandbox,
        );
        std::os::unix::fs::symlink(
            rig.fixture.outside(),
            rig.fixture.project().join(".exmachina"),
        )
        .unwrap();
        let linked = rig.call(&session, json!({})).await;
        assert!(!linked.ok);
        assert!(linked.error.unwrap().contains("符号链接"));
        assert!(!rig.fixture.outside().join("mcp-runtime").exists());
        rig.gateway.mcp().shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn required_bwrap_missing_fails_before_start_in_isolated_environment() {
        const CHILD: &str = "EXM_MCP_STRICT_ISOLATION_CHILD";
        let rig = Rig::new("mcp-strict-no-bwrap");
        if std::env::var(CHILD).as_deref() != Ok("fixture-only") {
            // PATH 仅对这个测试子进程改变，不污染并行测试或调用者环境。
            let empty = rig.fixture.root().join("no-programs");
            std::fs::create_dir(&empty).unwrap();
            let output = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "mcp::lifecycle_tests::stdio::required_bwrap_missing_fails_before_start_in_isolated_environment", "--nocapture"])
                .env(CHILD, "fixture-only").env("PATH", empty)
                .kill_on_drop(true).output().await.unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let strict = SandboxConfig {
            mode: "strict".into(),
            use_bwrap: true,
            ..Default::default()
        };
        rig.gateway.mcp().set_process_policy(
            rig.fixture.project(),
            &SecurityConfig::default(),
            &strict,
        );
        let session = rig.session(rig.fixture.project());
        let result = rig.call(&session, json!({})).await;
        assert!(!result.ok);
        assert!(result.error.unwrap().contains("严格沙箱"));
        assert!(!rig.fixture.project().join("startup.json").exists());
        assert!(!rig.fixture.project().join(".exmachina").exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_initialize_cleans_up_the_server_and_its_descendant_without_calling_tool() {
        let mut rig = Rig::new("mcp-init-failure");
        rig.config
            .env
            .insert("EXM_MCP_INIT_FAIL".into(), "1".into());
        rig.gateway
            .mcp()
            .configure(std::slice::from_ref(&rig.config));
        let session = rig.session(rig.fixture.project());
        let result = rig.call(&session, json!({})).await;
        assert!(!result.ok);
        assert!(result.error.unwrap().contains("INITIALIZE_FAILURE_ORACLE"));
        let started: Value = serde_json::from_slice(
            &std::fs::read(rig.fixture.project().join("startup.json")).unwrap(),
        )
        .unwrap();
        stopped(&started).await;
        assert!(!rig.fixture.project().join("call-count.txt").exists());
        rig.gateway.mcp().shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispatch_scope_guard_and_session_close_reap_idle_processes_without_affecting_other_sessions(
    ) {
        let rig = Rig::new("mcp-scope-cleanup");
        let a = rig.session(rig.fixture.project());
        let b = rig.session(rig.fixture.project());
        let guard = rig.gateway.mcp().session_guard(&a);
        let a_state = state(&rig.call(&a, json!({})).await);
        let b_state = state(&rig.call(&b, json!({})).await);
        drop(guard);
        stopped(&a_state).await;
        assert_eq!(state(&rig.call(&b, json!({})).await)["pid"], b_state["pid"]);
        rig.gateway.mcp().close_session(&b);
        stopped(&b_state).await;
        rig.gateway.mcp().shutdown().await.unwrap();
        assert!(rig.gateway.mcp().servers_brief().is_empty());
        assert!(rig.gateway.mcp().tool_snapshot_for("agent").is_empty());
        assert!(!rig.call(&b, json!({})).await.ok);
    }
}
