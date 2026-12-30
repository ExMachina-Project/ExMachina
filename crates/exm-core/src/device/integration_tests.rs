//! 真实 Core/ToolGateway 组合开发夹具。只注入内存设备契约，不调用模型/网络/生产蓝牙。
//! 本轮仅准备，不执行；媒体文件和数据均位于独立 /tmp/opencode 子目录。
use super::*;
use crate::{
    command::CommandEntry,
    command_service::CommandTransportContext,
    types::{AgentDefinition, ToolName},
};
use serde_json::json;

mod retirement;

struct Fixture {
    core: crate::Core,
    session: crate::types::Session,
    context: CommandTransportContext,
    root: std::path::PathBuf,
    audio: Arc<SimulatedAdapter>,
    camera: Arc<SimulatedAdapter>,
    image: Vec<u8>,
}

impl Fixture {
    fn new(vision: bool) -> Self {
        let root = std::path::PathBuf::from("/tmp/opencode")
            .join(format!("device-combination-{}", crate::types::new_id()));
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        let mut config = crate::config::ExmConfig::load(&root);
        config.data_dir = root.join("data");
        config.workspace_root = root.join("workspace");
        config.agents_dir = root.join("agents");
        config.memory_md_path = root.join("workspace/MEMORY.md");
        config.memory_enabled = false;
        config.use_mock = true;
        config.llm = Default::default();
        config.hooks = Default::default();
        config.security = Default::default();
        config.mcp_servers.clear();
        config.nexus.links.clear();
        config.nexus.devices.clear();
        config.tools.custom.clear();
        config.experiments = Default::default();
        config.experiments.device_connectivity.enabled = true;
        config.llm_profiles = vec![crate::config::LlmProfile {
            id: "offline-fixture".into(),
            name: "离线能力声明".into(),
            model: "vision".into(),
            models: vec![crate::config::ModelEntry {
                model: "vision".into(),
                vision: true,
                ..Default::default()
            }],
            ..Default::default()
        }];
        config.active_profile = "offline-fixture".into();
        let core = crate::Core::with_config(config).unwrap();
        let registry = core.registry();
        registry
            .create_group(Some("device-combination".into()), "设备隔离组合", "")
            .unwrap();
        let mut agent:AgentDefinition=serde_json::from_value(json!({"identifier":"device-agent","name":"设备夹具","tier":"orchestrator","domain":"fixture","description":"仅验证设备契约"})).unwrap();
        agent.tools = vec![ToolName::DeviceAudioPlay, ToolName::DeviceCameraCapture];
        agent.model_routing = Some(crate::model_routing::ModelRouting {
            purposes: [(
                crate::model_routing::ModelPurpose::Vision,
                crate::model_routing::ModelAssignment {
                    mode: if vision {
                        crate::model_routing::AssignmentMode::Fixed
                    } else {
                        crate::model_routing::AssignmentMode::Disabled
                    },
                    model: if vision {
                        "offline-fixture/vision".into()
                    } else {
                        String::new()
                    },
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        });
        registry
            .upsert_agent("device-combination", agent, None)
            .unwrap();
        registry
            .set_primary("device-combination", "device-agent")
            .unwrap();
        registry.set_active_single(None).unwrap();
        registry.set_active_group("device-combination").unwrap();
        let workspace = root
            .join("workspace")
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let session = core
            .store
            .create_session_in("设备原会话", "device-combination", Some(workspace))
            .unwrap();
        let context = core
            .local_device_context(&session.id, CommandEntry::Cli)
            .unwrap();
        let audio = Arc::new(SimulatedAdapter::new(
            "combination-audio",
            DeviceTransport::Bluetooth,
        ));
        audio.add_candidate(DeviceCandidate {
            id: "speaker".into(),
            name: "内存音响".into(),
            transport: DeviceTransport::Bluetooth,
            kind: DeviceKind::Speaker,
            endpoint: None,
            capabilities: [DeviceCapability::AudioOutput].into_iter().collect(),
        });
        audio.set_online("speaker", true);
        core.devices().register_adapter(audio.clone()).unwrap();
        let camera = Arc::new(SimulatedAdapter::new(
            "combination-camera",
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
        Self {
            core,
            session,
            context,
            root,
            audio,
            camera,
            image,
        }
    }

    async fn pair(&self, camera: bool) {
        let (transport, scope, device, capability) = if camera {
            (
                DeviceTransport::WifiHttpJpeg,
                "http://192.168.1.20/snapshot.jpg",
                "camera",
                DeviceCapability::ImageCapture,
            )
        } else {
            (
                DeviceTransport::Bluetooth,
                "combination-audio",
                "speaker",
                DeviceCapability::AudioOutput,
            )
        };
        self.core
            .manage_device(
                &self.context,
                DeviceManagement::Discover {
                    request: DiscoveryRequest {
                        transport,
                        scope: scope.into(),
                        duration_secs: 1,
                        max_results: 1,
                    },
                    confirmed: true,
                },
            )
            .await
            .unwrap();
        self.core
            .manage_device(
                &self.context,
                DeviceManagement::Pair {
                    device_id: device.into(),
                    agent_id: "device-agent".into(),
                    session_id: Some(self.session.id.clone()),
                    capabilities: [capability].into_iter().collect(),
                    confirmed: true,
                },
            )
            .await
            .unwrap();
        if !camera {
            self.core
                .manage_device(
                    &self.context,
                    DeviceManagement::Connect {
                        device_id: device.into(),
                    },
                )
                .await
                .unwrap();
        }
    }

    fn asset(&self) -> String {
        register_audio(&self.core.store, &self.session)
    }

    fn confirm(&self) {
        self.core
            .devices()
            .confirm_camera_capture(
                &DeviceRequestContext::new("fixture-owner", Some(self.session.id.clone())),
                "camera",
                "device-agent",
                &self.session.id,
            )
            .unwrap();
    }

    fn no_bodies_or_model_calls(&self) {
        let evidence = serde_json::to_string(&(
            self.core.devices().audits(),
            self.core.store.device_audits().unwrap(),
            self.core.store.list_events(&self.session.id).unwrap(),
            self.core.store.list_messages(&self.session.id, 0).unwrap(),
        ))
        .unwrap();
        for body in [
            "data:image/".to_owned(),
            crate::computer::b64_encode(&self.image),
            "DEVICE_MEDIA_BODY_CANARY!".into(),
        ] {
            assert!(!evidence.contains(&body));
        }
        assert_eq!(
            self.core
                .store
                .usage_total_checked(&self.session.id)
                .unwrap(),
            (0, 0, 0)
        );
    }
}

pub(super) fn register_audio(
    store: &crate::store::Store,
    session: &crate::types::Session,
) -> String {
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
    let root = std::path::Path::new(session.workspace.as_deref().unwrap());
    std::fs::create_dir_all(root.join(".exmachina/outbox")).unwrap();
    std::fs::write(root.join(asset), bytes).unwrap();
    store
        .outbox_push(&session.id, "voice", asset, "夹具音频引用")
        .unwrap();
    asset.into()
}

impl Drop for Fixture {
    fn drop(&mut self) {
        crate::image_stash::take(&self.session.id);
        crate::round_trace::end(&self.session.id);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn core_management_tool_gateway_and_original_session_share_single_frame_and_audio_facts() {
    let f = Fixture::new(true);
    f.pair(false).await;
    f.pair(true).await;
    let asset = f.asset();
    let played = f
        .core
        .execute_device_action(
            &f.context,
            "device-agent",
            "speaker",
            ToolName::DeviceAudioPlay,
            Some(&asset),
        )
        .await
        .unwrap();
    assert_eq!(played["status"], "succeeded");
    assert_eq!(f.audio.played().len(), 1);
    f.confirm();
    let captured = f
        .core
        .execute_device_action(
            &f.context,
            "device-agent",
            "camera",
            ToolName::DeviceCameraCapture,
            None,
        )
        .await
        .unwrap();
    assert_eq!(captured["status"], "succeeded");
    assert_eq!(captured["imageCount"], 1);
    assert_eq!(captured["stagedForSession"], f.session.id);
    assert_eq!(
        crate::image_stash::take(&f.session.id),
        vec![format!(
            "data:image/png;base64,{}",
            crate::computer::b64_encode(&f.image)
        )]
    );
    assert_eq!(f.camera.action_calls().len(), 1);
    assert!(f.core.devices().active_requests().is_empty());
    assert!(f.core.store.pending_devices().unwrap().is_empty());
    let audits = f.core.devices().audits();
    for phase in [
        "capture_finished",
        "camera.visual_ready",
        "camera.visual_staging",
    ] {
        assert!(audits.iter().any(|audit| audit.action == phase));
    }
    f.no_bodies_or_model_calls();
}

#[tokio::test]
async fn real_tool_gateway_rejects_forged_confirmation_foreign_scope_and_whitelist_before_adapter_call(
) {
    let f = Fixture::new(true);
    f.pair(true).await;
    let tools = f.core.orchestrator().tools.clone();
    let allowlist = [ToolName::DeviceCameraCapture];
    let denied = tools
        .execute(
            "device-agent",
            &f.session.id,
            &allowlist,
            ToolName::DeviceCameraCapture,
            &json!({"deviceId":"camera"}),
        )
        .await;
    assert!(!denied.ok);
    assert!(f.camera.action_calls().is_empty());
    f.confirm();
    for (agent, session, allowed, args) in [
        (
            "device-agent",
            f.session.id.clone(),
            allowlist.to_vec(),
            json!({"deviceId":"camera","confirmed":true}),
        ),
        (
            "other-agent",
            f.session.id.clone(),
            allowlist.to_vec(),
            json!({"deviceId":"camera"}),
        ),
        (
            "device-agent",
            f.session.id.clone(),
            Vec::new(),
            json!({"deviceId":"camera"}),
        ),
        (
            "device-agent",
            f.session.id.clone(),
            allowlist.to_vec(),
            json!({"deviceId":"unpaired"}),
        ),
    ] {
        let denied = tools
            .execute(
                agent,
                &session,
                &allowed,
                ToolName::DeviceCameraCapture,
                &args,
            )
            .await;
        assert!(!denied.ok);
    }
    let other = f
        .core
        .store
        .create_session_in(
            "另一个原会话",
            "device-combination",
            f.session.workspace.clone(),
        )
        .unwrap();
    let denied = tools
        .execute(
            "device-agent",
            &other.id,
            &allowlist,
            ToolName::DeviceCameraCapture,
            &json!({"deviceId":"camera"}),
        )
        .await;
    assert!(!denied.ok);
    assert!(f.camera.action_calls().is_empty());
    assert!(crate::image_stash::take(&other.id).is_empty());
    let ready = tools
        .execute(
            "device-agent",
            &f.session.id,
            &allowlist,
            ToolName::DeviceCameraCapture,
            &json!({"deviceId":"camera"}),
        )
        .await;
    assert!(ready.ok, "{:?}", ready.error);
    assert_eq!(ready.images.len(), 1);
    assert_eq!(f.camera.action_calls().len(), 1);
    assert!(tools
        .read_image_data_url_for_session(&f.session.id, &ready.images[0])
        .is_some());
    assert!(tools
        .read_image_data_url_for_session(&other.id, &ready.images[0])
        .is_none());
    assert!(
        tools.read_image_data_url(&ready.images[0]).is_none(),
        "无原会话读取入口不能读取设备私有图像"
    );
    assert!(!f.core.devices().consume_camera_confirmation(
        &DeviceRequestContext::new("device-agent", Some(f.session.id.clone())),
        "camera"
    ));
    f.no_bodies_or_model_calls();
}

#[tokio::test]
async fn absent_vision_revocation_offline_and_stopped_original_never_report_delivery() {
    let f = Fixture::new(false);
    f.pair(true).await;
    f.confirm();
    let error = f
        .core
        .execute_device_action(
            &f.context,
            "device-agent",
            "camera",
            ToolName::DeviceCameraCapture,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(error.category, DeviceErrorCategory::Unsupported);
    assert!(f.camera.action_calls().is_empty());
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
    assert!(crate::image_stash::take(&f.session.id).is_empty());
    f.no_bodies_or_model_calls();
    let f = Fixture::new(true);
    f.pair(false).await;
    let asset = f.asset();
    f.audio.set_online("speaker", false);
    let error = f
        .core
        .execute_device_action(
            &f.context,
            "device-agent",
            "speaker",
            ToolName::DeviceAudioPlay,
            Some(&asset),
        )
        .await
        .unwrap_err();
    assert_eq!(error.category, DeviceErrorCategory::Unavailable);
    assert!(f.audio.played().is_empty());
    f.core
        .manage_device(
            &f.context,
            DeviceManagement::Revoke {
                device_id: "speaker".into(),
            },
        )
        .await
        .unwrap();
    let calls = f.audio.action_calls().len();
    assert!(f
        .core
        .execute_device_action(
            &f.context,
            "device-agent",
            "speaker",
            ToolName::DeviceAudioPlay,
            Some(&asset)
        )
        .await
        .is_err());
    assert_eq!(f.audio.action_calls().len(), calls);
    crate::round_trace::begin(&f.session.id);
    crate::round_trace::request_cancel(&f.session.id);
    f.core.devices().end_session(&f.session.id);
    assert!(f
        .core
        .execute_device_action(
            &f.context,
            "device-agent",
            "speaker",
            ToolName::DeviceAudioPlay,
            Some(&asset)
        )
        .await
        .is_err());
    assert_eq!(f.audio.action_calls().len(), calls);
    assert!(f.core.devices().active_requests().is_empty());
    f.no_bodies_or_model_calls();
}

#[tokio::test]
async fn completed_physical_capture_is_not_visual_success_when_original_inbox_cannot_be_published()
{
    let f = Fixture::new(true);
    f.pair(true).await;
    f.confirm();
    let devices = f.root.join("workspace/.exmachina/inbox/devices");
    std::fs::create_dir_all(&devices).unwrap();
    let outside = f.root.join("not-an-inbox");
    std::fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(
        &outside,
        devices.join(crate::mcp::image_session_key(&f.session.id)),
    )
    .unwrap();
    let error = f
        .core
        .execute_device_action(
            &f.context,
            "device-agent",
            "camera",
            ToolName::DeviceCameraCapture,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(error.category, DeviceErrorCategory::InvalidMedia);
    assert_eq!(f.camera.action_calls().len(), 1);
    assert!(crate::image_stash::take(&f.session.id).is_empty());
    assert!(
        std::fs::read_dir(&outside).unwrap().next().is_none(),
        "不能沿替换的inbox路径写入媒体"
    );
    let audits = f.core.devices().audits();
    assert!(audits
        .iter()
        .any(|audit| audit.action == "capture_finished"));
    assert!(!audits.iter().any(|audit| matches!(
        audit.action.as_str(),
        "camera.visual_ready" | "camera.visual_staging"
    )));
    assert!(f.core.devices().active_requests().is_empty());
    assert!(f.core.store.pending_devices().unwrap().is_empty());
    f.no_bodies_or_model_calls();
}
