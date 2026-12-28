//! Authenticated management owner for physical devices. Never registered as an Agent tool.
use super::*;
use crate::command::CommandActorKind;
use crate::command_service::CommandTransportContext;
use serde_json::{json, Value};

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum DeviceManagement {
    Discover {
        request: DiscoveryRequest,
        confirmed: bool,
    },
    Pair {
        device_id: String,
        agent_id: String,
        session_id: Option<String>,
        capabilities: BTreeSet<DeviceCapability>,
        confirmed: bool,
    },
    Grant {
        device_id: String,
        agent_id: String,
        session_id: Option<String>,
        capabilities: BTreeSet<DeviceCapability>,
        confirmed: bool,
    },
    Revoke {
        device_id: String,
    },
    Unpair {
        device_id: String,
    },
    Connect {
        device_id: String,
    },
    Disconnect {
        device_id: String,
    },
    Status {
        device_id: String,
    },
    ConfirmCamera {
        device_id: String,
        agent_id: String,
        session_id: String,
        confirmed: bool,
    },
    Cancel {
        request_id: String,
        agent_id: String,
        session_id: String,
    },
}

fn error(category: DeviceErrorCategory, message: &str) -> DeviceError {
    DeviceError::new(category, message)
}

fn associate_request(mut failure: DeviceError, request: &str) -> DeviceError {
    if failure.request_id.is_none() {
        failure.request_id = Some(request.to_owned());
    }
    failure
}

/// 仅处理仍保留类型的发布错误；上下文文本不是类别或提交结果的证明。
fn publication_error(
    failure: anyhow::Error,
    request: &str,
    publication_started: bool,
) -> DeviceError {
    let mut original = failure.downcast_ref::<DeviceError>();
    for cause in failure.chain() {
        if let Some(device) = cause.downcast_ref::<DeviceError>() {
            if device.category == DeviceErrorCategory::CommitUnconfirmed {
                original = Some(device);
                break;
            }
            if original.is_none() {
                original = Some(device);
            }
        }
    }
    let mapped = if let Some(original) = original {
        let mut preserved = original.clone();
        preserved.message = crate::tools::redact_str(&preserved.message);
        preserved
    } else if !publication_started {
        // publish_authorized在回调前只会返回typed提交错误或确切的范围失效；前者已优先保留。
        error(
            DeviceErrorCategory::Cancelled,
            "设备或授权范围已变化，结果未交付",
        )
    } else {
        error(
            DeviceErrorCategory::Internal,
            "设备结果发布失败，未交付；不自动重放采集或暂存",
        )
    };
    associate_request(mapped, request)
}

fn publish_action_result<T>(
    service: &DeviceService,
    ctx: &DeviceRequestContext,
    expected: &DeviceRecord,
    generation: (u64, u64),
    capability: DeviceCapability,
    publish: impl FnOnce() -> anyhow::Result<T>,
) -> Result<T, DeviceError> {
    let mut publication_started = false;
    service
        .publish_authorized(ctx, expected, generation, capability, || {
            publication_started = true;
            publish()
        })
        .map_err(|failure| publication_error(failure, &ctx.request_id, publication_started))
}

fn stage_camera_images(
    service: &DeviceService,
    ctx: &DeviceRequestContext,
    device: &str,
    tools: &crate::tools::ToolGateway,
    paths: &[String],
) -> Result<(), DeviceError> {
    let session = ctx
        .session_id
        .as_deref()
        .ok_or_else(|| error(DeviceErrorCategory::Forbidden, "单帧视觉交付必须绑定原会话"))?;
    let images: Vec<_> = paths
        .iter()
        .filter_map(|path| tools.read_image_data_url_for_session(session, path))
        .collect();
    if paths.len() != 1 || images.len() != 1 {
        return Err(error(
            DeviceErrorCategory::InvalidMedia,
            "单帧未能进入原会话视觉暂存，未报告成功",
        ));
    }
    service.audit_success(
        ctx,
        "camera.visual_staging",
        Some(device),
        "单帧已核验并获准进入原会话视觉暂存；不表示模型已观察画面",
    );
    service.confirmed_commit()?;
    crate::image_stash::stage(session, images);
    Ok(())
}

fn owner(context: &CommandTransportContext) -> Result<(), DeviceError> {
    if context.authenticated
        && matches!(context.actor.kind, CommandActorKind::User)
        && context.actor.roles.iter().any(|role| role == "owner")
    {
        Ok(())
    } else {
        Err(error(
            DeviceErrorCategory::Forbidden,
            "设备管理需要已认证的用户owner；登录不授予Agent执行能力",
        ))
    }
}

pub fn public_snapshot(snapshot: DeviceSnapshot) -> Value {
    let mut value = serde_json::to_value(snapshot).unwrap_or(Value::Null);
    if let Some(record) = value.get_mut("record").and_then(Value::as_object_mut) {
        record.remove("endpoint");
        record.remove("approvedAddresses");
    }
    value
}

impl crate::Core {
    pub fn local_device_context(
        &self,
        session: &str,
        entry: crate::command::CommandEntry,
    ) -> anyhow::Result<CommandTransportContext> {
        let context = self.local_instruction_context(session, entry)?;
        let original = self
            .store
            .get_session(session)?
            .ok_or_else(|| anyhow::anyhow!("原会话不存在"))?;
        anyhow::ensure!(
            original.collaboration_id.is_none()
                && !(original.parent_session.is_some() && original.parent_upto.is_none()),
            "设备管理不接受成员/协作证据会话"
        );
        Ok(context)
    }

    /// 本地CLI/TUI复用同一owner，不把斜杠文本或模型参数当作认证。
    pub async fn device_command(
        &self,
        context: &CommandTransportContext,
        input: &str,
    ) -> anyhow::Result<Value> {
        owner(context)?;
        anyhow::ensure!(input.len() <= 16 * 1024, "设备命令超限");
        let (verb, value) = input
            .trim()
            .split_once(char::is_whitespace)
            .unwrap_or((input.trim(), ""));
        match verb {
            "list" if value.is_empty() => Ok(self.device_directory(context)?),
            "manage" => Ok(self.manage_device(context,serde_json::from_str::<DeviceManagement>(value)?).await?),
            "play" | "capture" => {
                #[derive(Deserialize)]
                #[serde(rename_all="camelCase", deny_unknown_fields)]
                struct Action { device_id:String, agent_id:String, asset:Option<String> }
                let action: Action = serde_json::from_str(value)?;
                anyhow::ensure!(verb == "play" && action.asset.is_some() || verb == "capture" && action.asset.is_none(), "播放必须指定登记音频asset；摄像头不接受asset");
                let tool = if verb == "play" { crate::types::ToolName::DeviceAudioPlay } else { crate::types::ToolName::DeviceCameraCapture };
                Ok(self.execute_device_action(context,&action.agent_id,&action.device_id,tool,action.asset.as_deref()).await?)
            }
            _ => anyhow::bail!("用法：devices list | manage <JSON> | play <JSON> | capture <JSON>；确认采集须先显式manage confirm_camera"),
        }
    }

    /// Read cached facts only. Listing never probes hardware or grants capabilities.
    pub fn device_directory(
        &self,
        context: &CommandTransportContext,
    ) -> Result<Value, DeviceError> {
        owner(context)?;
        let service = self.devices();
        Ok(
            json!({"experimental":true,"enabled":service.enabled(),"admissionClosed":service.is_closed(),
            "devices":service.snapshots().into_iter().map(public_snapshot).collect::<Vec<_>>(),
            "candidates":service.candidates().into_iter().map(|mut item| {item.endpoint=None; item}).collect::<Vec<_>>(),
            "adapters":service.adapter_probes(),"activeRequests":service.active_requests()}),
        )
    }

    fn device_subject(
        &self,
        context: &CommandTransportContext,
        agent: &str,
        session: Option<&str>,
    ) -> Result<(), DeviceError> {
        if agent.is_empty() || agent.len() > 128 {
            return Err(error(
                DeviceErrorCategory::InvalidRequest,
                "授权必须指定Agent",
            ));
        }
        if let Some(id) = session {
            let original = self
                .store
                .get_session(id)
                .map_err(|_| error(DeviceErrorCategory::Internal, "无法读取原会话"))?
                .ok_or_else(|| error(DeviceErrorCategory::NotFound, "原会话不存在"))?;
            if original.workspace != context.project
                || context.session.as_deref().is_some_and(|scope| scope != id)
            {
                return Err(error(
                    DeviceErrorCategory::NotFound,
                    "原会话不属于当前项目/请求范围",
                ));
            }
            if original.collaboration_id.is_some()
                || (original.parent_session.is_some() && original.parent_upto.is_none())
            {
                return Err(error(
                    DeviceErrorCategory::Forbidden,
                    "成员证据会话不能作为设备管理入口",
                ));
            }
            let scope =
                crate::core::sessions::parse_session_scope(&self.registry, &original.group_id)
                    .ok_or_else(|| error(DeviceErrorCategory::Forbidden, "原会话对象已失效"))?;
            let exists = crate::registry::round_scope_decl::ROUND_SCOPE
                .sync_scope(Some(scope), || self.registry.get(agent).is_some());
            if !exists {
                return Err(error(
                    DeviceErrorCategory::Forbidden,
                    "Agent不属于原会话对象",
                ));
            }
        } else if context.project.is_some() || context.session.is_some() {
            return Err(error(
                DeviceErrorCategory::Forbidden,
                "项目管理入口必须把授权限制到明确原会话",
            ));
        } else {
            let registry = self.registry();
            let exists = registry
                .list_singles()
                .iter()
                .any(|item| item.identifier == agent)
                || registry.list_groups().iter().any(|group| {
                    registry
                        .agents_in_group(&group.id)
                        .iter()
                        .any(|item| item.identifier == agent)
                });
            if !exists {
                return Err(error(DeviceErrorCategory::NotFound, "Agent不存在"));
            }
        }
        Ok(())
    }

    pub async fn manage_device(
        &self,
        context: &CommandTransportContext,
        command: DeviceManagement,
    ) -> Result<Value, DeviceError> {
        owner(context)?;
        let service = self.devices();
        let cancellation = matches!(&command, DeviceManagement::Cancel { .. });
        // 关闩和另一个管理await均不能阻断停止信号；停止确认仍由原动作宿主负责。
        let _management = if cancellation {
            None
        } else {
            Some(service.management.try_lock().map_err(|_| {
                error(
                    DeviceErrorCategory::Conflict,
                    "设备管理操作进行中；不自动重放",
                )
            })?)
        };
        if !cancellation {
            service.confirmed_commit()?;
        }
        let expected = self.config();
        let ctx = DeviceRequestContext::new(&context.actor.id, context.session.clone());
        let _request = service.guard_request(&ctx.request_id);
        let operation = async {
            let (value, persist) = match command {
                DeviceManagement::Discover { request, confirmed } => {
                    if !confirmed {
                        return Err(error(
                            DeviceErrorCategory::Forbidden,
                            "发现前必须明确确认范围及隐私影响",
                        ));
                    }
                    if request.scope.trim().is_empty()
                        || request.scope.len() > 256
                        || request.scope.chars().any(char::is_control)
                        || !(1..=300).contains(&request.duration_secs)
                        || request.max_results > 256
                    {
                        return Err(error(
                            DeviceErrorCategory::InvalidRequest,
                            "设备发现范围、时长或候选数量无效",
                        ));
                    }
                    service.ensure_enabled(&ctx, "discover_prepare", None)?;
                    if matches!(
                        request.transport,
                        DeviceTransport::WifiHttpJpeg | DeviceTransport::OnvifSnapshot
                    ) {
                        service.prepare_wifi_discovery(&request).await?;
                    }
                    let candidates = service.discover(&ctx, request).await?;
                    (
                        json!({"candidates":candidates.into_iter().map(|mut item| {item.endpoint=None; item}).collect::<Vec<_>>()}),
                        false,
                    )
                }
                DeviceManagement::Pair {
                    device_id,
                    agent_id,
                    session_id,
                    capabilities,
                    confirmed,
                } => {
                    if !capabilities.is_empty() {
                        self.device_subject(context, &agent_id, session_id.as_deref())?;
                    }
                    (
                        public_snapshot(
                            service
                                .pair(
                                    &ctx,
                                    &device_id,
                                    &agent_id,
                                    session_id.as_deref(),
                                    capabilities,
                                    confirmed,
                                )
                                .await?,
                        ),
                        true,
                    )
                }
                DeviceManagement::Grant {
                    device_id,
                    agent_id,
                    session_id,
                    capabilities,
                    confirmed,
                } => {
                    if !confirmed {
                        return Err(error(DeviceErrorCategory::Forbidden, "能力授权须用户确认"));
                    }
                    self.device_subject(context, &agent_id, session_id.as_deref())?;
                    (
                        public_snapshot(service.grant_capabilities(
                            &ctx,
                            &device_id,
                            &agent_id,
                            session_id.as_deref(),
                            capabilities,
                        )?),
                        true,
                    )
                }
                DeviceManagement::Revoke { device_id } => (
                    public_snapshot(service.revoke_authorization(&ctx, &device_id, None)?),
                    true,
                ),
                DeviceManagement::Unpair { device_id } => {
                    service.unpair(&ctx, &device_id).await?;
                    (json!({"removed":true}), true)
                }
                DeviceManagement::Connect { device_id } => (
                    public_snapshot(service.connect(&ctx, &device_id).await?),
                    false,
                ),
                DeviceManagement::Disconnect { device_id } => (
                    public_snapshot(service.disconnect(&ctx, &device_id).await?),
                    false,
                ),
                DeviceManagement::Status { device_id } => (
                    public_snapshot(service.status(&ctx, &device_id).await?),
                    false,
                ),
                DeviceManagement::ConfirmCamera {
                    device_id,
                    agent_id,
                    session_id,
                    confirmed,
                } => {
                    if !confirmed {
                        return Err(error(
                            DeviceErrorCategory::Forbidden,
                            "单帧采集须用户逐次确认",
                        ));
                    }
                    self.device_subject(context, &agent_id, Some(&session_id))?;
                    // Confirmation id is deliberately not returned as a bearer credential.
                    service.confirm_camera_capture(&ctx, &device_id, &agent_id, &session_id)?;
                    (
                        json!({"confirmationPending":true,"expiresInSecs":60,"oneUse":true}),
                        false,
                    )
                }
                DeviceManagement::Cancel {
                    request_id,
                    agent_id,
                    session_id,
                } => {
                    self.device_subject(context, &agent_id, Some(&session_id))?;
                    let ctx = DeviceRequestContext::new(agent_id, Some(session_id));
                    service.cancel(&ctx, &request_id).await?;
                    (json!({"cancellationRequested":true,"stopped":false}), false)
                }
            };
            if persist {
                let _apply = self.config_apply_lock.try_lock().map_err(|_| {
                    service.close_admission();
                    error(
                        DeviceErrorCategory::CommitUnconfirmed,
                        "设备已变更但配置正在更新；关闭准入，禁止自动重放",
                    )
                })?;
                if !Arc::ptr_eq(&self.config(), &expected) {
                    service.close_admission();
                    return Err(error(
                        DeviceErrorCategory::CommitUnconfirmed,
                        "设备已变更但配置版本竞争；关闭准入，禁止自动重放",
                    ));
                }
                let mut next = (*expected).clone();
                next.nexus.devices = service.records();
                if next.save_durable().is_err() {
                    service.close_admission();
                    return Err(error(
                        DeviceErrorCategory::CommitUnconfirmed,
                        "设备配置耐久写入未知；关闭准入，禁止自动重放",
                    ));
                }
                *self.config.write() = Arc::new(next);
            }
            service.confirmed_commit()?;
            service.journal(&ctx.request_id, false)?;
            Ok(
                json!({"experimental":true,"requestId":ctx.request_id,"status":"succeeded","result":value}),
            )
        };
        let result = match tokio::time::timeout(Duration::from_secs(310), operation).await {
            Ok(result) => {
                if result.is_err()
                    && self
                        .store
                        .pending_devices()
                        .map_or(true, |pending| pending.contains(&ctx.request_id))
                {
                    service.close_admission();
                    let mut unknown = error(
                        DeviceErrorCategory::CommitUnconfirmed,
                        "设备变更或配对活动待核验；准入已关闭，不自动重放",
                    );
                    unknown.request_id = Some(ctx.request_id.clone());
                    return Err(unknown);
                }
                result
            }
            Err(_) => {
                service.close_admission();
                Err(error(
                    DeviceErrorCategory::CommitUnconfirmed,
                    "管理动作超过时限，外部状态未知；不自动重放",
                ))
            }
        };
        result.map_err(|mut error| {
            error.request_id = Some(ctx.request_id.clone());
            error
        })
    }

    /// Management actions use the same ToolGateway identity, whitelist, scope, budget and media chain.
    pub async fn execute_device_action(
        &self,
        context: &CommandTransportContext,
        agent: &str,
        device: &str,
        tool: crate::types::ToolName,
        asset: Option<&str>,
    ) -> Result<Value, DeviceError> {
        owner(context)?;
        let session = context
            .session
            .as_deref()
            .ok_or_else(|| error(DeviceErrorCategory::Forbidden, "设备动作必须绑定原会话"))?;
        self.device_subject(context, agent, Some(session))?;
        if !matches!(
            tool,
            crate::types::ToolName::DeviceAudioPlay | crate::types::ToolName::DeviceCameraCapture
        ) {
            return Err(error(DeviceErrorCategory::Forbidden, "不是结构化设备动作"));
        }
        let original = self
            .store
            .get_session(session)
            .map_err(|_| error(DeviceErrorCategory::Internal, "读取会话失败"))?
            .ok_or_else(|| error(DeviceErrorCategory::NotFound, "原会话不存在"))?;
        if crate::plan::is_plan_mode(session) {
            return Err(error(
                DeviceErrorCategory::Forbidden,
                "计划模式不能执行或声称完成设备动作；先显式退出计划模式",
            ));
        }
        let scope = crate::core::sessions::parse_session_scope(&self.registry, &original.group_id)
            .ok_or_else(|| error(DeviceErrorCategory::Forbidden, "原会话对象无效"))?;
        let request_id = crate::types::new_id();
        let service = self.devices();
        let expected = service
            .record(device)
            .ok_or_else(|| error(DeviceErrorCategory::NotFound, "设备不存在"))?;
        let generation = service.publication_version(session);
        DEVICE_REQUEST_ID.scope(request_id.clone(), crate::registry::round_scope_decl::ROUND_SCOPE.scope(Some(scope), async {
            let def = self.registry.get(agent).ok_or_else(|| error(DeviceErrorCategory::Forbidden, "Agent不属于原会话"))?;
            let tools = self.orchestrator().tools.clone();
            let allowlist = crate::tools::ToolGateway::scoped_runtime_allowlist(&def, self.registry.active_group_meta().as_ref(), crate::types::ToolScope::Tools);
            let mut args = json!({"deviceId":device});
            if let Some(asset) = asset { args["asset"] = json!(asset); }
            let result = tools.execute(agent, session, &allowlist, tool, &args).await;
            if result.ok {
                let capability = if tool == crate::types::ToolName::DeviceCameraCapture { DeviceCapability::ImageCapture } else { DeviceCapability::AudioOutput };
                let publication = DeviceRequestContext::new(agent, Some(session.into()));
                publish_action_result(&service, &publication, &expected,generation,capability, || {
                    self.device_subject(context,agent,Some(session))?;
                    if crate::round_trace::is_cancelled(session) || !Arc::ptr_eq(&tools,&self.orchestrator().tools) {
                        return Err(error(DeviceErrorCategory::Cancelled, "原会话已停止或宿主已重建").into());
                    }
                    if tool == crate::types::ToolName::DeviceCameraCapture {
                        stage_camera_images(&service, &publication, device, &tools, &result.images)?;
                    }
                    Ok(())
                })?;
                Ok(json!({"experimental":true,"requestId":&request_id,"status":"succeeded","summary":result.output,"imageCount":result.images.len(),"stagedForSession":session}))
            }
            else {
                let message = result.error.unwrap_or_default();
                let category = if message.contains("device_commit_unconfirmed") { DeviceErrorCategory::CommitUnconfirmed }
                    else if message.contains("forbidden") { DeviceErrorCategory::Forbidden }
                    else if message.contains("unsupported") { DeviceErrorCategory::Unsupported }
                    else if message.contains("limit_exceeded") { DeviceErrorCategory::LimitExceeded }
                    else if message.contains("invalid_media") { DeviceErrorCategory::InvalidMedia }
                    else if message.contains("cancelled") { DeviceErrorCategory::Cancelled }
                    else { DeviceErrorCategory::Unavailable };
                Err(DeviceError::new(category, crate::tools::redact_str(&message)))
            }
        })).await.map_err(|failure| associate_request(failure, &request_id))
    }
}

impl DeviceService {
    pub(crate) fn restore_wifi_adapters(&self) -> Result<(), DeviceError> {
        for transport in [
            DeviceTransport::WifiHttpJpeg,
            DeviceTransport::OnvifSnapshot,
        ] {
            self.replace_wifi_adapter(transport, self.wifi_approvals(transport))?;
        }
        Ok(())
    }

    fn wifi_approvals(&self, transport: DeviceTransport) -> Vec<(String, BTreeSet<IpAddr>)> {
        let id = format!("wifi-snapshot-{transport:?}");
        self.records()
            .into_iter()
            .filter(|record| {
                record.transport == transport && record.adapter_id.as_deref() == Some(id.as_str())
            })
            .filter_map(|record| {
                record
                    .endpoint
                    .map(|endpoint| (endpoint, record.approved_addresses))
            })
            .collect()
    }

    pub(crate) async fn prepare_wifi_discovery(
        &self,
        request: &DiscoveryRequest,
    ) -> Result<(), DeviceError> {
        if !matches!(
            request.transport,
            DeviceTransport::WifiHttpJpeg | DeviceTransport::OnvifSnapshot
        ) || request.duration_secs == 0
            || request.scope.len() > 256
        {
            return Err(DeviceError::new(
                DeviceErrorCategory::InvalidRequest,
                "发现范围或时长无效；未解析设备地址",
            ));
        }
        let mut endpoints = self.wifi_approvals(request.transport);
        let normalized = normalize_wifi_endpoint(&request.scope)?;
        // 已登记的绑定不因再次发现或 DNS 变化而扩大。缺绑定的旧记录仍须解绑后重配。
        if !endpoints.iter().any(|(endpoint, _)| {
            normalize_wifi_endpoint(endpoint).ok().as_deref() == Some(normalized.as_str())
        }) {
            let addresses =
                WifiEndpointAllowlist::approve_endpoint(&normalized, Duration::from_secs(10))
                    .await?;
            endpoints.push((normalized, addresses));
        }
        self.replace_wifi_adapter(request.transport, endpoints)
    }

    fn replace_wifi_adapter(
        &self,
        transport: DeviceTransport,
        endpoints: Vec<(String, BTreeSet<IpAddr>)>,
    ) -> Result<(), DeviceError> {
        let id = format!("wifi-snapshot-{transport:?}");
        if endpoints.is_empty() {
            self.adapters.write().retain(|existing| existing.id() != id);
            return Ok(());
        }
        let adapter = Arc::new(WifiSnapshotAdapter::new(
            id,
            transport,
            WifiEndpointAllowlist::with_approved_addresses(endpoints)?,
            Duration::from_secs(10),
            capture_byte_limit(&self.config()) as usize,
        )?);
        let mut adapters = self.adapters.write();
        adapters.retain(|existing| existing.id() != adapter.id());
        adapters.push(adapter);
        Ok(())
    }
}

#[cfg(test)]
#[path = "management_error_tests.rs"]
mod management_error_tests;
