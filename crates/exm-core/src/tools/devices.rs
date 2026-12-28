//! Structured device actions; identity comes from ToolGateway, never model parameters.
use super::*;
use crate::device::{DeviceCapability, DeviceRequestContext, DeviceService};

impl ToolGateway {
    pub(crate) fn bind_device_service(&self, service: Arc<DeviceService>) {
        *self.device_service.write() = Some(service);
    }

    pub fn device_tool_specs(
        &self,
        agent: &str,
        session: &str,
        allowlist: &[ToolName],
    ) -> Vec<crate::provider::ToolSpec> {
        if !self.session_scope_of(session).allows_tools() {
            return Vec::new();
        }
        if !self
            .store
            .get_session(session)
            .ok()
            .flatten()
            .is_some_and(|original| {
                original.workspace.is_some()
                    && original.collaboration_id.is_none()
                    && !(original.parent_session.is_some() && original.parent_upto.is_none())
            })
        {
            return Vec::new();
        }
        let Some(service) = self.device_service.read().clone() else {
            return Vec::new();
        };
        let mut specs = Vec::new();
        for (tool, capability, description) in [
            (ToolName::DeviceAudioPlay, DeviceCapability::AudioOutput, "仅向已授权设备播放本会话已登记的音频产物。asset 是 outbox 引用，不接受任意路径、URL、音频正文或 shell。没有真实完成回执不算播放完成。"),
            (ToolName::DeviceCameraCapture, DeviceCapability::ImageCapture, "采集一张图像并回灌本会话视觉链。必须先由认证管理面为此设备/会话/Agent确认一次；参数不能代替用户确认。不会启动连续流。"),
        ] {
            if !allowlist.contains(&tool) { continue; }
            if !cfg!(unix) || tool == ToolName::DeviceCameraCapture && !self.device_vision_ready(agent) { continue; }
            let ids = service.authorized_devices(agent, session, capability);
            if ids.is_empty() { continue; }
            let mut properties = serde_json::json!({ "deviceId": {"type":"string", "enum":ids} });
            let mut required = vec!["deviceId"];
            if tool == ToolName::DeviceAudioPlay {
                properties["asset"] = serde_json::json!({"type":"string","maxLength":512,"description":"本会话登记的音频outbox相对引用"});
                required.push("asset");
            }
            specs.push(crate::provider::ToolSpec { name: tool.key().into(), description: description.into(),
                parameters: serde_json::json!({"type":"object","additionalProperties":false,"properties":properties,"required":required}) });
        }
        self.filter_delegated_tool_specs(session, &mut specs);
        specs
    }

    fn device_vision_ready(&self, agent: &str) -> bool {
        self.registry.get(agent).is_some_and(|def| {
            self.agent_purpose_ready(&def, crate::model_routing::ModelPurpose::Vision, false)
        })
    }

    pub(crate) async fn tool_device(
        &self,
        agent: &str,
        session: &str,
        tool: ToolName,
        args: &serde_json::Value,
    ) -> ToolResult {
        match self.device_action(agent, session, tool, args).await {
            Ok(result) => result,
            Err(error) => ToolResult::err(redact_str(&error.to_string())),
        }
    }

    async fn device_action(
        &self,
        agent: &str,
        session: &str,
        tool: ToolName,
        args: &serde_json::Value,
    ) -> anyhow::Result<ToolResult> {
        let object = args
            .as_object()
            .context("invalid_request: 设备动作必须为对象")?;
        let allowed: &[&str] = if tool == ToolName::DeviceAudioPlay {
            &["deviceId", "asset"]
        } else {
            &["deviceId"]
        };
        anyhow::ensure!(
            object.keys().all(|key| allowed.contains(&key.as_str())),
            "invalid_request: 不接受确认、身份、路径或额外设备参数"
        );
        let device = args["deviceId"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 256)
            .context("invalid_request: 缺少设备id")?;
        let original = self
            .store
            .get_session(session)?
            .context("forbidden: 原会话不存在")?;
        anyhow::ensure!(
            original.collaboration_id.is_none()
                && !(original.parent_session.is_some() && original.parent_upto.is_none()),
            "forbidden: 成员/协作证据会话不能使用设备动作"
        );
        let root = crate::workspace::pinned(
            original
                .workspace
                .as_deref()
                .context("forbidden: 原会话缺少冻结项目")?,
        )?;
        anyhow::ensure!(
            self.session_scope_of(session).allows_tools(),
            "forbidden: 原会话仅聊天，不能使用设备工具"
        );
        anyhow::ensure!(
            !crate::round_trace::is_cancelled(session),
            "cancelled: 原会话已停止"
        );
        anyhow::ensure!(
            self.invocation_allowlist(agent, session)
                .is_some_and(|allowed| allowed.contains(&tool)),
            "forbidden: 缺少宿主工具调用身份"
        );
        let service = self
            .device_service
            .read()
            .clone()
            .context("unsupported: 未装配设备服务")?;
        let ctx = DeviceRequestContext::new(agent, Some(session.into()));
        let capability = if tool == ToolName::DeviceAudioPlay {
            DeviceCapability::AudioOutput
        } else {
            DeviceCapability::ImageCapture
        };
        anyhow::ensure!(
            service
                .authorized_devices(agent, session, capability)
                .iter()
                .any(|id| id == device),
            "forbidden: 实验、原会话、Agent、设备grant或适配器未就绪"
        );
        let expected = service
            .records()
            .into_iter()
            .find(|record| record.id == device)
            .context("not_found: 设备不存在")?;
        let generation = service.publication_version(session);
        let mut stored = None;
        let mut captured = None;
        let mut result = if tool == ToolName::DeviceAudioPlay {
            let asset = args["asset"]
                .as_str()
                .filter(|value| !value.is_empty() && value.len() <= 512)
                .context("invalid_request: 缺少登记音频引用")?;
            let outbox = self.store.outbox_snapshot(session)?;
            anyhow::ensure!(
                outbox
                    .iter()
                    .any(|item| item["path"].as_str() == Some(asset)
                        && matches!(item["kind"].as_str(), Some("voice" | "audio" | "file"))),
                "forbidden: 音频不是本会话登记产物"
            );
            let audio =
                crate::device::read_audio_asset(&root, asset, service.config().max_audio_bytes)?;
            let receipt = service.audio_play(&ctx, device, &audio).await?;
            service.publish_authorized(&ctx, &expected, generation, capability, || {
                self.device_session_unchanged(session, &original)?;
                Ok(ToolResult::ok(serde_json::to_string(&receipt)?))
            })?
        } else {
            anyhow::ensure!(
                self.device_vision_ready(agent),
                "unsupported: 当前Agent未配置视觉模型"
            );
            anyhow::ensure!(cfg!(unix), "unsupported: 当前宿主缺少受控设备图像落盘后端");
            let capture = service.camera_capture(&ctx, device).await?;
            let ready =
                service.publish_authorized(&ctx, &expected, generation, capability, || {
                    self.device_session_unchanged(session, &original)?;
                    let saved = crate::device::persist_capture(&root, session, &capture)?;
                    let path = saved.path().to_owned();
                    stored = Some(saved);
                    // 与后续运行时/管理面使用同一读取入口；可落盘不代表能回灌视觉。
                    let (_, mime, bytes) = self
                        .read_image_bytes_for_session(session, &path)
                        .context("invalid_media: 物理采集已结束，但单帧不能进入原会话视觉链")?;
                    anyhow::ensure!(
                        mime == capture.mime_type && bytes == capture.bytes,
                        "invalid_media: 原会话视觉读取与采集结果不匹配，未交付"
                    );
                    self.device_session_unchanged(session, &original)?;
                    Ok(ToolResult::ok_with_images(
                        format!("单帧已登记，requestId={}", ctx.request_id),
                        vec![path],
                    ))
                })?;
            captured = Some(capture);
            ready
        };
        service.publish_authorized(&ctx, &expected, generation, capability, || {
            self.device_session_unchanged(session, &original)?;
            // 不让适配器把端点或任意正文放入事件。失败时未发布文件随guard清理。
            if tool == ToolName::DeviceCameraCapture {
                let path = result
                    .images
                    .first()
                    .context("invalid_media: 缺少原会话单帧引用")?;
                let (_, mime, bytes) = self
                    .read_image_bytes_for_session(session, path)
                    .context("invalid_media: 提交前原会话视觉链已不可用，未交付")?;
                let capture = captured
                    .as_ref()
                    .context("invalid_media: 缺少已验证采集结果")?;
                anyhow::ensure!(
                    self.device_vision_ready(agent)
                        && mime == capture.mime_type
                        && bytes == capture.bytes,
                    "invalid_media: 提交前原会话视觉链或图像内容变化，未交付"
                );
                service.record_visual_ready(&ctx, device)?;
                result.output = format!(
                    "单帧已验证可交付当前会话视觉链，requestId={}",
                    ctx.request_id
                );
            }
            if let Some(saved) = stored {
                saved.commit();
            }
            Ok(result)
        })
    }

    fn device_session_unchanged(
        &self,
        session: &str,
        original: &crate::types::Session,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            !crate::round_trace::is_cancelled(session)
                && self
                    .store
                    .get_session(session)?
                    .is_some_and(|current| current.group_id == original.group_id
                        && current.workspace == original.workspace
                        && current.collaboration_id == original.collaboration_id
                        && current.parent_session == original.parent_session
                        && current.parent_upto == original.parent_upto),
            "cancelled: 原会话已结束或绑定变化，结果未交付"
        );
        Ok(())
    }
}
