//! 隔离HTTP开发夹具；尚未运行，不连接真实设备或模型。
use super::*;
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use exm_core::{
    device::{
        DeviceActionReceipt, DeviceAdapter, DeviceCandidate, DeviceKind, DeviceRecord,
        DeviceStatus, DeviceTransport, SimulatedAdapter,
    },
    types::{AgentDefinition, Tier, ToolName},
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tower::ServiceExt;

mod contract;

// 只证明内存适配器的取消契约，不证明任何生产蓝牙硬件可停止。
struct AudioHold {
    inner: Arc<SimulatedAdapter>,
    held: AtomicBool,
    started: tokio::sync::Notify,
    calls: AtomicUsize,
    cancels: AtomicUsize,
}
#[async_trait::async_trait]
impl DeviceAdapter for AudioHold {
    fn id(&self) -> &str {
        <SimulatedAdapter as DeviceAdapter>::id(&self.inner)
    }
    fn synchronous_actions(&self) -> bool {
        true
    }
    fn transports(&self) -> BTreeSet<DeviceTransport> {
        <SimulatedAdapter as DeviceAdapter>::transports(&self.inner)
    }
    fn capabilities(&self) -> BTreeSet<DeviceCapability> {
        <SimulatedAdapter as DeviceAdapter>::capabilities(&self.inner)
    }
    async fn discover(
        &self,
        request: &DiscoveryRequest,
    ) -> Result<Vec<DeviceCandidate>, DeviceError> {
        <SimulatedAdapter as DeviceAdapter>::discover(&self.inner, request).await
    }
    async fn pair(&self, candidate: &DeviceCandidate) -> Result<DeviceRecord, DeviceError> {
        <SimulatedAdapter as DeviceAdapter>::pair(&self.inner, candidate).await
    }
    async fn unpair(&self, record: &DeviceRecord) -> Result<(), DeviceError> {
        <SimulatedAdapter as DeviceAdapter>::unpair(&self.inner, record).await
    }
    async fn connect(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError> {
        <SimulatedAdapter as DeviceAdapter>::connect(&self.inner, record).await
    }
    async fn disconnect(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError> {
        <SimulatedAdapter as DeviceAdapter>::disconnect(&self.inner, record).await
    }
    async fn status(&self, record: &DeviceRecord) -> Result<DeviceStatus, DeviceError> {
        <SimulatedAdapter as DeviceAdapter>::status(&self.inner, record).await
    }
    async fn audio_play(
        &self,
        ctx: &exm_core::device::DeviceRequestContext,
        record: &DeviceRecord,
        audio: &[u8],
    ) -> Result<DeviceActionReceipt, DeviceError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.held.load(Ordering::SeqCst) {
            self.started.notify_one();
            std::future::pending::<()>().await;
        }
        <SimulatedAdapter as DeviceAdapter>::audio_play(&self.inner, ctx, record, audio).await
    }
    async fn cancel(&self, request: &str) -> Result<(), DeviceError> {
        self.cancels.fetch_add(1, Ordering::SeqCst);
        <SimulatedAdapter as DeviceAdapter>::cancel(&self.inner, request).await
    }
}

struct Fixture {
    root: std::path::PathBuf,
    core: Arc<Core>,
    session: exm_core::types::Session,
    app: Router,
    adapter: Arc<SimulatedAdapter>,
    #[cfg(unix)]
    hold: Arc<AudioHold>,
    #[cfg(unix)]
    camera: Arc<SimulatedAdapter>,
    #[cfg(unix)]
    image: Vec<u8>,
}
impl Fixture {
    fn new(enabled: bool, key: &str) -> Self {
        let root = std::path::PathBuf::from("/tmp/opencode")
            .join(format!("device-api-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        let mut config = exm_core::config::ExmConfig::load(&root);
        config.use_mock = true;
        config.data_dir = root.join("data");
        config.workspace_root = root.join("workspace");
        config.agents_dir = root.join("registry");
        config.memory_md_path = root.join("workspace/MEMORY.md");
        config.mcp_servers.clear();
        config.nexus.links.clear();
        config.nexus.devices.clear();
        config.memory_enabled = false;
        config.llm = Default::default();
        config.hooks = Default::default();
        config.tools.custom.clear();
        config.security = Default::default();
        config.experiments = Default::default();
        config.llm_profiles = vec![exm_core::config::LlmProfile {
            id: "offline-device".into(),
            name: "离线能力声明".into(),
            model: "vision".into(),
            models: vec![exm_core::config::ModelEntry {
                model: "vision".into(),
                vision: true,
                ..Default::default()
            }],
            ..Default::default()
        }];
        config.active_profile = "offline-device".into();
        config.security.auth_key = key.into();
        config.experiments.device_connectivity.enabled = enabled;
        let core = Arc::new(Core::with_config(config).unwrap());
        let registry = core.registry();
        registry
            .create_group(Some("device-fixture".into()), "设备夹具", "")
            .unwrap();
        registry
            .upsert_agent(
                "device-fixture",
                AgentDefinition {
                    identifier: "device-agent".into(),
                    name: "设备夹具".into(),
                    domain: "fixture".into(),
                    tier: Tier::Orchestrator,
                    description: "仅供模拟设备测试".into(),
                    capabilities: vec![],
                    tools: vec![ToolName::DeviceAudioPlay, ToolName::DeviceCameraCapture],
                    when_to_call: String::new(),
                    link: None,
                    link_mode: Default::default(),
                    max_steps: None,
                    dependencies: vec![],
                    composable_with: vec![],
                    input_schema: Default::default(),
                    output_schema: Default::default(),
                    prompt_file: String::new(),
                    model_hint: None,
                    model_routing: Some(exm_core::model_routing::ModelRouting {
                        purposes: [(
                            exm_core::model_routing::ModelPurpose::Vision,
                            exm_core::model_routing::ModelAssignment {
                                mode: exm_core::model_routing::AssignmentMode::Fixed,
                                model: "offline-device/vision".into(),
                                ..Default::default()
                            },
                        )]
                        .into_iter()
                        .collect(),
                        ..Default::default()
                    }),
                },
                None,
            )
            .unwrap();
        registry
            .set_primary("device-fixture", "device-agent")
            .unwrap();
        registry.set_active_single(None).unwrap();
        registry.set_active_group("device-fixture").unwrap();
        let workspace = root
            .join("workspace")
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let session = core
            .store
            .create_session_in("device fixture", "device-fixture", Some(workspace))
            .unwrap();
        let adapter = Arc::new(SimulatedAdapter::new(
            "http-fixture",
            DeviceTransport::Bluetooth,
        ));
        adapter.add_candidate(DeviceCandidate {
            id: "speaker".into(),
            name: "内存音响".into(),
            transport: DeviceTransport::Bluetooth,
            kind: DeviceKind::Speaker,
            endpoint: None,
            capabilities: [DeviceCapability::AudioOutput].into_iter().collect(),
        });
        adapter.set_online("speaker", true);
        let hold = Arc::new(AudioHold {
            inner: adapter.clone(),
            held: AtomicBool::new(false),
            started: tokio::sync::Notify::new(),
            calls: AtomicUsize::new(0),
            cancels: AtomicUsize::new(0),
        });
        core.devices().register_adapter(hold.clone()).unwrap();
        let camera = Arc::new(SimulatedAdapter::new(
            "http-camera-fixture",
            DeviceTransport::WifiHttpJpeg,
        ));
        camera.add_candidate(DeviceCandidate {
            id: "camera".into(),
            name: "内存摄像头".into(),
            transport: DeviceTransport::WifiHttpJpeg,
            kind: DeviceKind::Camera,
            endpoint: Some("http://192.168.1.20/snapshot.jpg".into()),
            capabilities: [DeviceCapability::ImageCapture].into_iter().collect(),
        });
        let mut encoded = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(2, 2, image::Rgba([17, 93, 201, 255]))
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let image = encoded.into_inner();
        camera.set_image("camera", "image/png", image.clone());
        camera.set_online("camera", true);
        core.devices().register_adapter(camera.clone()).unwrap();
        let app = crate::build_router(core.clone());
        Self {
            root,
            core,
            session,
            app,
            adapter,
            #[cfg(unix)]
            hold,
            #[cfg(unix)]
            camera,
            #[cfg(unix)]
            image,
        }
    }
    async fn request(
        &self,
        method: &str,
        suffix: &str,
        body: Value,
        key: Option<&str>,
        workspace: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("/api/nexus/devices{suffix}"))
            .header("content-type", "application/json");
        if let Some(key) = key {
            request = request.header("x-auth-key", key);
        }
        if let Some(workspace) = workspace {
            request = request.header("X-Exm-Workspace", workspace);
        }
        let response = self
            .app
            .clone()
            .oneshot(
                request
                    .body(if body.is_null() {
                        Body::empty()
                    } else {
                        Body::from(body.to_string())
                    })
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
    async fn call(&self, method: &str, suffix: &str, body: Value) -> (StatusCode, Value) {
        self.request(
            method,
            suffix,
            body,
            Some("isolated-key"),
            self.session.workspace.as_deref(),
        )
        .await
    }
    fn grant(&self, confirmed: bool) -> Value {
        json!({"agentId":"device-agent","sessionId":self.session.id,"capabilities":["audio_output"],"confirmed":confirmed})
    }
    async fn pair(&self) {
        let(status,value)=self.call("POST","/discover",json!({"request":{"transport":"bluetooth","scope":"http-fixture","durationSecs":1,"maxResults":1},"confirmed":true})).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let (status, value) = self.call("POST", "/speaker/pair", self.grant(true)).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert!(value["requestId"].is_string());
    }
    #[cfg(unix)]
    async fn pair_camera(&self) {
        let(status,value)=self.call("POST","/discover",json!({"request":{"transport":"wifi_http_jpeg","scope":"http://192.168.1.20/snapshot.jpg","durationSecs":1,"maxResults":1},"confirmed":true})).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let(status,value)=self.call("POST","/camera/pair",json!({"agentId":"device-agent","sessionId":self.session.id,"capabilities":["image_capture"],"confirmed":true})).await;
        assert_eq!(status, StatusCode::OK, "{value}");
    }
    #[cfg(unix)]
    fn asset(&self) -> String {
        let asset = ".exmachina/outbox/device-fixture.wav";
        let mut bytes = b"RIFF".to_vec();
        bytes.extend(68u32.to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16u32.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(8000u32.to_le_bytes());
        bytes.extend(16000u32.to_le_bytes());
        bytes.extend(2u16.to_le_bytes());
        bytes.extend(16u16.to_le_bytes());
        bytes.extend(b"data");
        bytes.extend(32u32.to_le_bytes());
        let mut data = [0; 32];
        let marker = b"DEVICE_MEDIA_BODY_CANARY!";
        data[..marker.len()].copy_from_slice(marker);
        bytes.extend(data);
        let root = self.root.join("workspace");
        std::fs::create_dir_all(root.join(".exmachina/outbox")).unwrap();
        std::fs::write(root.join(asset), bytes).unwrap();
        self.core
            .store
            .outbox_push(&self.session.id, "voice", asset, "夹具音频引用")
            .unwrap();
        asset.into()
    }
    #[cfg(unix)]
    fn no_bodies_or_model_calls(&self, responses: &Value) {
        use base64::Engine;
        let evidence = serde_json::to_string(&(
            responses,
            self.core.devices().audits(),
            test_evidence::audits(&self.root),
            self.core.store.list_events(&self.session.id).unwrap(),
            self.core.store.list_messages(&self.session.id, 0).unwrap(),
        ))
        .unwrap();
        for body in [
            "data:image/".to_owned(),
            base64::engine::general_purpose::STANDARD.encode(&self.image),
            "DEVICE_MEDIA_BODY_CANARY!".into(),
        ] {
            assert!(!evidence.contains(&body));
        }
        test_evidence::assert_no_usage(&self.root);
        assert_eq!(self.core.store.usage_total(&self.session.id), (0, 0, 0));
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        exm_core::image_stash::take(&self.session.id);
        exm_core::round_trace::end(&self.session.id);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn disabled_reads_are_zero_effect_and_discovery_requires_auth_and_user_confirmation() {
    let f = Fixture::new(false, "isolated-key");
    assert_eq!(
        f.request("GET", "", Value::Null, None, f.session.workspace.as_deref())
            .await
            .0,
        StatusCode::UNAUTHORIZED
    );
    let (status, value) = f.call("GET", "", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{value}");
    assert_eq!(value["enabled"], false);
    assert_eq!(value["candidates"], json!([]));
    let(status,value)=f.call("POST","/discover",json!({"request":{"transport":"bluetooth","scope":"http-fixture","durationSecs":1},"confirmed":true})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{value}");
    assert_eq!(value["retryAutomatically"], false);
    assert!(f.adapter.played().is_empty());
    assert_eq!(f.core.store.usage_total(&f.session.id), (0, 0, 0));
}

#[tokio::test]
async fn pairing_subject_grants_and_offline_errors_share_real_service_facts() {
    let f = Fixture::new(true, "isolated-key");
    let (status, value) = f.call("POST", "/speaker/pair", f.grant(false)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{value}");
    assert!(f.core.devices().records().is_empty());
    f.pair().await;
    let (status, value) = f.call("POST", "/speaker/connect", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{value}");
    assert_eq!(value["result"]["runtime"]["status"], "connected");
    let alien = json!({"agentId":"other-agent","sessionId":f.session.id,"asset":".exmachina/outbox/voice.wav"});
    assert_eq!(
        f.call("POST", "/speaker/actions/audio-play", alien).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        f.call("POST", "/speaker/revoke", Value::Null).await.0,
        StatusCode::OK
    );
    assert!(f
        .core
        .devices()
        .authorized_devices("device-agent", &f.session.id, DeviceCapability::AudioOutput)
        .is_empty());
    f.adapter.set_online("speaker", false);
    let (status, value) = f.call("POST", "/speaker/connect", Value::Null).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{value}");
    assert_eq!(value["status"], "failed");
    assert_eq!(
        value["code"], "device_commit_unconfirmed",
        "已dispatch的管理失败保留未知，不伪造断开或自动重试"
    );
    assert!(f.core.devices().is_closed());
    let (status, directory) = f.call("GET", "", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(directory["admissionClosed"], true);
    assert!(directory["devices"][0]["record"].get("endpoint").is_none());
}

#[tokio::test]
async fn evidence_sessions_and_forged_fields_never_gain_action_authority() {
    let f = Fixture::new(true, "isolated-key");
    f.pair().await;
    let child = f
        .core
        .store
        .create_child_session(&f.session.id, "private evidence")
        .unwrap();
    let input = json!({"agentId":"device-agent","sessionId":child.id,"confirmed":true});
    assert_eq!(
        f.call("POST", "/speaker/camera-confirmation", input)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let forged = json!({"agentId":"device-agent","sessionId":f.session.id,"confirmation":"forged","actor":"owner"});
    assert_eq!(
        f.call("POST", "/speaker/actions/camera-capture", forged)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert!(f.adapter.played().is_empty());
    assert_eq!(f.core.store.usage_total(&f.session.id), (0, 0, 0));
}

#[test]
fn device_openapi_requires_original_project_and_matches_all_route_schemas() {
    let doc = crate::openapi::generate();
    for (path, operations) in doc["paths"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(path, _)| path.starts_with("/api/nexus/devices"))
    {
        for (method, operation) in operations.as_object().unwrap() {
            if method == "parameters" {
                continue;
            }
            assert_eq!(
                operation["x-required-feature"], "device-connectivity-v1",
                "{path}"
            );
            assert_eq!(operation["x-experimental"], true);
            assert_eq!(operation["parameters"][0]["name"], "X-Exm-Workspace");
            for status in ["400", "401", "403", "404", "409", "413", "501", "503"] {
                assert!(
                    operation["responses"][status].is_object(),
                    "{path}: {status}"
                );
            }
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn authenticated_gateway_core_and_tool_gateway_deliver_one_original_session_frame_and_registered_audio(
) {
    use base64::Engine;
    let f = Fixture::new(true, "isolated-key");
    f.pair().await;
    f.pair_camera().await;
    assert_eq!(
        f.call("POST", "/speaker/connect", Value::Null).await.0,
        StatusCode::OK
    );
    let asset = f.asset();
    let (status, played) = f
        .call(
            "POST",
            "/speaker/actions/audio-play",
            json!({"agentId":"device-agent","sessionId":f.session.id,"asset":asset}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{played}");
    assert_eq!(played["status"], "succeeded");
    assert_eq!(f.adapter.played().len(), 1);
    let subject = json!({"agentId":"device-agent","sessionId":f.session.id});
    let (status, confirmed) = f
        .call(
            "POST",
            "/camera/camera-confirmation",
            json!({"agentId":"device-agent","sessionId":f.session.id,"confirmed":true}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{confirmed}");
    assert!(confirmed["result"].get("confirmationId").is_none());
    let (status, captured) = f
        .call("POST", "/camera/actions/camera-capture", subject.clone())
        .await;
    assert_eq!(status, StatusCode::OK, "{captured}");
    assert_eq!(captured["imageCount"], 1);
    assert_eq!(captured["stagedForSession"], f.session.id);
    assert_eq!(
        exm_core::image_stash::take(&f.session.id),
        vec![format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&f.image)
        )]
    );
    let (status, replay) = f
        .call("POST", "/camera/actions/camera-capture", subject)
        .await;
    assert_ne!(status, StatusCode::OK, "一次确认不能重复采集：{replay}");
    assert_eq!(f.camera.action_calls().len(), 1);
    assert!(exm_core::image_stash::take(&f.session.id).is_empty());
    assert!(f.core.devices().active_requests().is_empty());
    assert!(test_evidence::pending(&f.root).is_empty());
    f.no_bodies_or_model_calls(&json!([played, confirmed, captured, replay]));
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_auth_subject_session_and_one_use_confirmation_denials_never_call_the_camera() {
    let f = Fixture::new(true, "isolated-key");
    f.pair_camera().await;
    let subject = json!({"agentId":"device-agent","sessionId":f.session.id});
    assert_eq!(
        f.request(
            "POST",
            "/camera/actions/camera-capture",
            subject.clone(),
            None,
            f.session.workspace.as_deref()
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    let (status, missing) = f
        .call("POST", "/camera/actions/camera-capture", subject.clone())
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{missing}");
    let (status, forged) = f
        .call(
            "POST",
            "/camera/actions/camera-capture",
            json!({"agentId":"device-agent","sessionId":f.session.id,"confirmed":true}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{forged}");
    let (status, unpaired) = f
        .call(
            "POST",
            "/not-paired/actions/camera-capture",
            subject.clone(),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{unpaired}");
    let other = f
        .core
        .store
        .create_session_in(
            "另一个原会话",
            "device-fixture",
            f.session.workspace.clone(),
        )
        .unwrap();
    let (status, foreign) = f
        .call(
            "POST",
            "/camera/actions/camera-capture",
            json!({"agentId":"device-agent","sessionId":other.id}),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{foreign}");
    assert_eq!(
        f.call(
            "POST",
            "/camera/camera-confirmation",
            json!({"agentId":"device-agent","sessionId":f.session.id,"confirmed":true})
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        f.call("POST", "/camera/revoke", Value::Null).await.0,
        StatusCode::OK
    );
    let (status, revoked) = f
        .call("POST", "/camera/actions/camera-capture", subject)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{revoked}");
    assert!(f.camera.action_calls().is_empty());
    assert!(exm_core::image_stash::take(&f.session.id).is_empty());
    assert!(exm_core::image_stash::take(&other.id).is_empty());
    assert!(f
        .core
        .orchestrator()
        .tools
        .device_tool_specs(
            "device-agent",
            &f.session.id,
            &[ToolName::DeviceCameraCapture]
        )
        .is_empty());
    f.no_bodies_or_model_calls(&json!([missing, forged, unpaired, foreign, revoked]));
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_cancel_revoke_and_session_end_wait_for_the_original_action_owner_without_faking_completion(
) {
    for operation in ["cancel", "revoke", "end_session"] {
        let f = Fixture::new(true, "isolated-key");
        f.pair().await;
        assert_eq!(
            f.call("POST", "/speaker/connect", Value::Null).await.0,
            StatusCode::OK
        );
        let asset = f.asset();
        f.hold.held.store(true, Ordering::SeqCst);
        let action = f.call(
            "POST",
            "/speaker/actions/audio-play",
            json!({"agentId":"device-agent","sessionId":f.session.id,"asset":asset}),
        );
        tokio::pin!(action);
        tokio::time::timeout(std::time::Duration::from_secs(2),async {
            tokio::select! { response=&mut action=>panic!("动作不能先伪报完成：{response:?}"), _=f.hold.started.notified()=>{} }
        }).await.unwrap();
        let active = f.core.devices().active_requests();
        assert_eq!(active.len(), 1);
        let mut responses = Vec::new();
        match operation {
            "cancel" => {
                let request = active[0]["requestId"].as_str().unwrap();
                let (status, value) = f
                    .call(
                        "POST",
                        &format!("/speaker/actions/{request}/cancel"),
                        json!({"agentId":"device-agent","sessionId":f.session.id}),
                    )
                    .await;
                assert_eq!(status, StatusCode::OK, "{value}");
                assert_eq!(value["result"]["cancellationRequested"], true);
                assert_eq!(value["result"]["stopped"], false);
                responses.push(value);
            }
            "revoke" => {
                let (status, value) = f.call("POST", "/speaker/revoke", Value::Null).await;
                assert_eq!(status, StatusCode::OK, "{value}");
                responses.push(value);
            }
            _ => f.core.devices().end_session(&f.session.id),
        }
        let (status, value) = tokio::time::timeout(std::time::Duration::from_secs(2), &mut action)
            .await
            .unwrap();
        assert_eq!(status, StatusCode::CONFLICT, "{operation}: {value}");
        assert_eq!(value["code"], "cancelled");
        responses.push(value);
        assert_eq!(f.hold.calls.load(Ordering::SeqCst), 1);
        assert_eq!(f.hold.cancels.load(Ordering::SeqCst), 1);
        assert!(f.adapter.played().is_empty());
        assert!(f.core.devices().active_requests().is_empty());
        assert!(test_evidence::pending(&f.root).is_empty());
        f.no_bodies_or_model_calls(&json!(responses));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn gateway_offline_audio_is_a_real_failure_not_a_successful_queue_receipt() {
    let f = Fixture::new(true, "isolated-key");
    f.pair().await;
    assert_eq!(
        f.call("POST", "/speaker/connect", Value::Null).await.0,
        StatusCode::OK
    );
    let asset = f.asset();
    f.adapter.set_online("speaker", false);
    let (status, value) = f
        .call(
            "POST",
            "/speaker/actions/audio-play",
            json!({"agentId":"device-agent","sessionId":f.session.id,"asset":asset}),
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{value}");
    assert_eq!(value["code"], "unavailable");
    assert_eq!(value["status"], "failed");
    assert_eq!(value["retryAutomatically"], false);
    assert!(f.adapter.played().is_empty());
    assert!(f.core.devices().active_requests().is_empty());
    assert!(test_evidence::pending(&f.root).is_empty());
    f.no_bodies_or_model_calls(&value);
}
