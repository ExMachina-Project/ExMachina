//! 仅编写的发布错误回归，尚未运行。模拟设备仅证明本地契约，不是硬件证据。
use super::*;

#[test]
fn wrapped_typed_unknown_keeps_its_category_and_original_request_instead_of_the_outer_fallback() {
    let mut original = error(DeviceErrorCategory::CommitUnconfirmed, "设备审计提交未知");
    original.request_id = Some("exact-audit-request".into());
    let failure = anyhow::Error::new(original.clone())
        .context("读取单帧后的发布上下文")
        .context("HTTP动作发布");
    let mapped = publication_error(failure, "outer-action-request", true);
    assert_eq!(mapped.category, original.category);
    assert_eq!(mapped.request_id, original.request_id);
    assert_eq!(mapped.message, original.message);
    let final_error = associate_request(mapped, "outer-scope-request");
    assert_eq!(
        final_error.request_id.as_deref(),
        Some("exact-audit-request")
    );
}

#[test]
fn typed_unknown_anywhere_in_the_error_chain_takes_priority_over_a_typed_cancel_context() {
    let mut original = error(DeviceErrorCategory::CommitUnconfirmed, "原审计未确认");
    original.request_id = Some("original-commit-request".into());
    let mut cancellation_context =
        error(DeviceErrorCategory::Cancelled, "外层取消不能清除未知提交");
    cancellation_context.request_id = Some("outer-cancel-request".into());
    let failure = anyhow::Error::new(original)
        .context(cancellation_context)
        .context("发布失败");
    let mapped = publication_error(failure, "fallback-request", false);
    assert_eq!(mapped.category, DeviceErrorCategory::CommitUnconfirmed);
    assert_eq!(
        mapped.request_id.as_deref(),
        Some("original-commit-request")
    );
}

#[test]
fn other_typed_errors_keep_their_categories_and_receive_the_outer_request_only_when_missing() {
    for category in [
        DeviceErrorCategory::InvalidMedia,
        DeviceErrorCategory::Forbidden,
        DeviceErrorCategory::Unavailable,
        DeviceErrorCategory::Unsupported,
        DeviceErrorCategory::InvalidRequest,
        DeviceErrorCategory::NotFound,
        DeviceErrorCategory::Conflict,
        DeviceErrorCategory::LimitExceeded,
        DeviceErrorCategory::Internal,
        DeviceErrorCategory::Cancelled,
    ] {
        for request in [None, Some("inner-exact-request".to_owned())] {
            let mut original = error(
                category,
                "device_commit_unconfirmed cancelled forbidden只是上下文，不是类别",
            );
            original.request_id = request.clone();
            let mapped = publication_error(
                anyhow::Error::new(original).context("cancelled: 文本不能覆盖typed错误"),
                "outer-action",
                true,
            );
            assert_eq!(mapped.category, category);
            assert_eq!(
                mapped.request_id,
                request.or_else(|| Some("outer-action".into()))
            );
        }
    }
    let unknown = publication_error(
        anyhow::Error::new(error(DeviceErrorCategory::CommitUnconfirmed, "未知"))
            .context("wrapped"),
        "outer-action",
        true,
    );
    assert_eq!(unknown.request_id.as_deref(), Some("outer-action"));
}

#[test]
fn an_untyped_callback_failure_is_not_classified_from_its_text_as_a_cancel_or_commit_result() {
    let mapped = publication_error(
        anyhow::anyhow!("cancelled: device_commit_unconfirmed invalid_media"),
        "original-request",
        true,
    );
    assert_eq!(mapped.category, DeviceErrorCategory::Internal);
    assert_eq!(mapped.request_id.as_deref(), Some("original-request"));
}

fn publication_rig() -> (DeviceService, DeviceRecord, DeviceRequestContext) {
    let record = DeviceRecord {
        id: "publication-device".into(),
        name: "内存单帧契约".into(),
        transport: DeviceTransport::Bluetooth,
        kind: DeviceKind::Camera,
        endpoint: None,
        approved_addresses: BTreeSet::new(),
        adapter_id: None,
        capabilities: [DeviceCapability::ImageCapture].into_iter().collect(),
        enabled: true,
        grants: vec![DeviceGrant {
            id: "fixture-grant".into(),
            device_id: "publication-device".into(),
            capabilities: [DeviceCapability::ImageCapture].into_iter().collect(),
            agent_id: Some("agent".into()),
            session_id: Some("session".into()),
            granted_at: crate::types::now_iso(),
            revoked_at: None,
        }],
    };
    let (events, _) = broadcast::channel(8);
    let service = DeviceService::new(
        crate::config::DeviceConnectivityConfig {
            enabled: true,
            ..Default::default()
        },
        vec![record.clone()],
        events,
    )
    .unwrap();
    (
        service,
        record,
        DeviceRequestContext::new("agent", Some("session".into())),
    )
}

#[test]
fn exact_scope_retirement_is_cancelled_without_entering_or_replaying_the_publication_callback() {
    let (service, record, ctx) = publication_rig();
    let generation = service.publication_version("session");
    service.end_session("session");
    let calls = std::cell::Cell::new(0);
    let mapped = publish_action_result(
        &service,
        &ctx,
        &record,
        generation,
        DeviceCapability::ImageCapture,
        || {
            calls.set(calls.get() + 1);
            Ok(())
        },
    )
    .unwrap_err();
    assert_eq!(mapped.category, DeviceErrorCategory::Cancelled);
    assert_eq!(mapped.request_id.as_deref(), Some(ctx.request_id.as_str()));
    assert_eq!(calls.get(), 0);
    assert!(!service.is_closed());
}

#[test]
fn closed_admission_preserves_unknown_before_the_callback_even_when_scope_is_also_retired() {
    let (service, record, ctx) = publication_rig();
    let generation = service.publication_version("session");
    service.end_session("session");
    service.close_admission();
    let calls = std::cell::Cell::new(0);
    let mapped = publish_action_result(
        &service,
        &ctx,
        &record,
        generation,
        DeviceCapability::ImageCapture,
        || {
            calls.set(calls.get() + 1);
            Ok(())
        },
    )
    .unwrap_err();
    assert_eq!(mapped.category, DeviceErrorCategory::CommitUnconfirmed);
    assert_eq!(mapped.request_id.as_deref(), Some(ctx.request_id.as_str()));
    assert_eq!(calls.get(), 0);
}

#[cfg(unix)]
mod visual_publication {
    use super::*;
    use crate::types::{AgentDefinition, ToolName};
    use std::{io::Write, path::PathBuf};

    struct Directory(PathBuf);
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    struct Fixture {
        core: crate::Core,
        session: crate::types::Session,
        camera: Arc<SimulatedAdapter>,
        _root: Directory,
    }
    impl Fixture {
        fn new() -> Self {
            let root = PathBuf::from("/tmp/opencode").join(format!(
                "device-publication-error-{}",
                crate::types::new_id()
            ));
            std::fs::create_dir_all(root.join("project")).unwrap();
            let mut config = crate::config::ExmConfig::load_readonly(&root);
            config.data_dir = root.join("data");
            config.workspace_root = root.join("project");
            config.agents_dir = root.join("registry");
            config.memory_md_path = root.join("project/MEMORY.md");
            config.memory_enabled = false;
            config.use_mock = true;
            config.llm = Default::default();
            config.security = Default::default();
            config.hooks = Default::default();
            config.tools.custom.clear();
            config.mcp_servers.clear();
            config.nexus.links.clear();
            config.nexus.devices.clear();
            config.experiments = Default::default();
            config.experiments.device_connectivity.enabled = true;
            config.llm_profiles = vec![crate::config::LlmProfile {
                id: "offline-publication".into(),
                name: "仅能力声明".into(),
                model: "vision".into(),
                models: vec![crate::config::ModelEntry {
                    model: "vision".into(),
                    vision: true,
                    ..Default::default()
                }],
                ..Default::default()
            }];
            config.active_profile = "offline-publication".into();
            let core = crate::Core::with_config(config).unwrap();
            let registry = core.registry();
            registry
                .create_group(Some("publication-fixture".into()), "发布隔离夹具", "")
                .unwrap();
            let mut agent: AgentDefinition = serde_json::from_value(json!({"identifier":"agent","name":"发布夹具","tier":"orchestrator","domain":"fixture","description":"无模型调用"})).unwrap();
            agent.tools = vec![ToolName::DeviceCameraCapture];
            agent.model_routing = Some(crate::model_routing::ModelRouting {
                purposes: [(
                    crate::model_routing::ModelPurpose::Vision,
                    crate::model_routing::ModelAssignment {
                        mode: crate::model_routing::AssignmentMode::Fixed,
                        model: "offline-publication/vision".into(),
                        ..Default::default()
                    },
                )]
                .into_iter()
                .collect(),
                ..Default::default()
            });
            registry
                .upsert_agent("publication-fixture", agent, None)
                .unwrap();
            registry
                .set_primary("publication-fixture", "agent")
                .unwrap();
            registry.set_active_single(None).unwrap();
            registry.set_active_group("publication-fixture").unwrap();
            let session = core
                .store
                .create_session_in(
                    "原视觉会话",
                    "publication-fixture",
                    Some(
                        root.join("project")
                            .canonicalize()
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                    ),
                )
                .unwrap();
            let camera = Arc::new(SimulatedAdapter::new(
                "publication-camera",
                DeviceTransport::WifiHttpJpeg,
            ));
            camera.add_candidate(DeviceCandidate {
                id: "camera".into(),
                name: "内存单帧".into(),
                transport: DeviceTransport::WifiHttpJpeg,
                kind: DeviceKind::Camera,
                endpoint: Some("http://192.168.1.20/snapshot.jpg".into()),
                capabilities: [DeviceCapability::ImageCapture].into_iter().collect(),
            });
            let mut encoded = std::io::Cursor::new(Vec::new());
            image::RgbaImage::new(2, 2)
                .write_to(&mut encoded, image::ImageFormat::Png)
                .unwrap();
            camera.set_image("camera", "image/png", encoded.into_inner());
            camera.set_online("camera", true);
            core.devices().register_adapter(camera.clone()).unwrap();
            Self {
                core,
                session,
                camera,
                _root: Directory(root),
            }
        }
        async fn capture(
            &self,
        ) -> (
            crate::tools::ToolResult,
            DeviceRequestContext,
            DeviceRecord,
            (u64, u64),
        ) {
            let service = self.core.devices();
            let ctx = DeviceRequestContext::new("agent", Some(self.session.id.clone()));
            let owner = self
                .core
                .local_device_context(&self.session.id, crate::command::CommandEntry::Cli)
                .unwrap();
            self.core
                .manage_device(
                    &owner,
                    DeviceManagement::Discover {
                        request: DiscoveryRequest {
                            transport: DeviceTransport::WifiHttpJpeg,
                            scope: "http://192.168.1.20/snapshot.jpg".into(),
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
                    &owner,
                    DeviceManagement::Pair {
                        device_id: "camera".into(),
                        agent_id: "agent".into(),
                        session_id: Some(self.session.id.clone()),
                        capabilities: [DeviceCapability::ImageCapture].into_iter().collect(),
                        confirmed: true,
                    },
                )
                .await
                .unwrap();
            self.core
                .manage_device(
                    &owner,
                    DeviceManagement::ConfirmCamera {
                        device_id: "camera".into(),
                        agent_id: "agent".into(),
                        session_id: self.session.id.clone(),
                        confirmed: true,
                    },
                )
                .await
                .unwrap();
            // 此处直接使用真实ToolGateway采集，发布阶段再调用与Core同一个私有生产helper。
            let record = service.record("camera").unwrap();
            let version = service.publication_version(&self.session.id);
            let tools = self.core.orchestrator().tools.clone();
            let result = DEVICE_REQUEST_ID
                .scope(
                    ctx.request_id.clone(),
                    tools.execute(
                        "agent",
                        &self.session.id,
                        &[ToolName::DeviceCameraCapture],
                        ToolName::DeviceCameraCapture,
                        &json!({"deviceId":"camera"}),
                    ),
                )
                .await;
            assert!(result.ok, "{:?}", result.error);
            assert_eq!(result.images.len(), 1);
            assert!(self.core.store.pending_devices().unwrap().is_empty());
            (result, ctx, record, version)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            crate::image_stash::take(&self.session.id);
        }
    }

    #[tokio::test]
    async fn completed_capture_with_real_visual_staging_audit_failure_stays_unknown_and_never_stages_or_succeeds(
    ) {
        let f = Fixture::new();
        let (result, ctx, record, version) = f.capture().await;
        let service = f.core.devices();
        let before = service.audits();
        assert!(before
            .iter()
            .any(|audit| audit.action == "capture_finished"));
        assert!(before
            .iter()
            .any(|audit| audit.action == "camera.visual_ready"));
        let path = PathBuf::from(f.core.store.root()).join("device_audit/events.jsonl");
        let partial = b"{publication-audit-write-unconfirmed";
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(partial)
            .unwrap();
        let evidence = std::fs::read(&path).unwrap();
        let tools = f.core.orchestrator().tools.clone();
        let failure = publish_action_result(
            &service,
            &ctx,
            &record,
            version,
            DeviceCapability::ImageCapture,
            || {
                stage_camera_images(&service, &ctx, "camera", &tools, &result.images).map_err(
                    |failure| anyhow::Error::new(failure).context("采集已结束，但视觉暂存审计失败"),
                )
            },
        )
        .unwrap_err();
        let failure = associate_request(failure, "outer-management-request");
        assert_eq!(failure.category, DeviceErrorCategory::CommitUnconfirmed);
        assert_eq!(failure.request_id.as_deref(), Some(ctx.request_id.as_str()));
        assert!(service.is_closed());
        assert!(crate::image_stash::take(&f.session.id).is_empty());
        assert_eq!(f.camera.action_calls().len(), 1);
        assert_eq!(service.audits(), before, "不重放采集或暂存来补写失败审计");
        assert_eq!(std::fs::read(&path).unwrap(), evidence);
        assert!(
            f.core.store.device_audits().is_err(),
            "坏审计仍保留原证据，不由错误映射修复或截断"
        );
        assert!(f
            .core
            .store
            .pending_devices()
            .unwrap()
            .contains("admission-closed"));
        assert!(!service.consume_camera_confirmation(&ctx, "camera"));
        assert!(service.active_requests().is_empty());
        assert_eq!(
            f.core.store.usage_total_checked(&f.session.id).unwrap(),
            (0, 0, 0)
        );
    }

    #[tokio::test]
    async fn invalid_single_frame_publication_keeps_invalid_media_and_does_not_stage_or_audit_success(
    ) {
        let f = Fixture::new();
        let (result, ctx, record, version) = f.capture().await;
        let service = f.core.devices();
        std::fs::remove_file(
            PathBuf::from(f.session.workspace.as_deref().unwrap()).join(&result.images[0]),
        )
        .unwrap();
        let before = service.audits();
        let tools = f.core.orchestrator().tools.clone();
        let failure = publish_action_result(
            &service,
            &ctx,
            &record,
            version,
            DeviceCapability::ImageCapture,
            || {
                stage_camera_images(&service, &ctx, "camera", &tools, &result.images)
                    .map_err(anyhow::Error::new)
            },
        )
        .unwrap_err();
        assert_eq!(failure.category, DeviceErrorCategory::InvalidMedia);
        assert!(!service.is_closed());
        assert!(crate::image_stash::take(&f.session.id).is_empty());
        assert_eq!(service.audits(), before);
        assert_eq!(f.camera.action_calls().len(), 1);
    }
}
