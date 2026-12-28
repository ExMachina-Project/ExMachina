//! 固定批准目标的一次性 HTTP 传输。没有路由/工具注册，不接受 URL、argv 或调用方 client。
//! 真实来源权限、凭据和端点仍由原 owner 装配；无这些服务就不能构造发送许可。
//! HTTP 完整回读只证明收到正文，不证明远端任务完成、效果、限费或全链停止。

use super::authorization::{ConnectionAdmissionWindow, ConnectionGrantAdmission};
use super::operation_control::ConnectionStopReason;
use super::operation_ledger::{
    ConnectionHttpAdmission, ConnectionOperationLedger, ConnectionOperationServices,
};
use super::operation_state::{OperationAssociation, OperationRevision};
use super::outbound::{ApprovedHttpEndpoint, HttpCredentialLease, OutboundPayload};
use super::registration_store::CredentialReference;
use anyhow::{ensure, Context, Result};
use serde::de::DeserializeOwned;
use std::time::Duration;
use tokio::time::Instant;

/// 不实现 Clone/Debug/Serialize。构造已经领取发送 CAS；丢失本值不重新签发。
pub(crate) struct ConnectionHttpDispatch {
    ledger: ConnectionOperationLedger,
    operation_id: String,
    association: OperationAssociation,
    credential: Option<CredentialReference>,
    input: serde_json::Value,
    client: reqwest::Client,
    request: reqwest::Request,
    http: ConnectionHttpAdmission,
    started_at_ms: u64,
    started: Instant,
    transport_deadline_unix_ms: u64,
    guard: HttpOperationGuard,
}

/// 调用方丢弃许可/future 时只收口准入与未知状态，不声称已回收传输或远端任务。
struct HttpOperationGuard {
    ledger: ConnectionOperationLedger,
    operation_id: String,
    complete: bool,
}
impl Drop for HttpOperationGuard {
    fn drop(&mut self) {
        if !self.complete
            && self
                .ledger
                .close_transport(&self.operation_id, ConnectionStopReason::Interrupted)
                .is_err()
        {
            eprintln!("[connections] HTTP 监督结束，但账本停止提交未确认；不得重发");
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum ConnectionHttpFailure {
    #[error("连接传输已停止，远端停止与外部效果仍须另行核验")]
    Stopped(ConnectionStopReason),
    #[error("连接请求超时或断连，未确认响应和效果，禁止自动重发")]
    Interrupted,
    #[error("连接响应超过预留上限，已关闭同根准入，效果及超额传输待核验")]
    ResponseTooLarge,
    #[error("连接响应格式、编码或 HTTP 状态不符合受控协议")]
    InvalidResponse,
    #[error("连接账本提交未确认，禁止交付正文或再次发送")]
    StorageUnconfirmed,
}

/// 正文不进入普通事件/日志；只有原适配器在当前授权下可解码，后续交付仍须脱敏。
pub(crate) struct ConnectionHttpResponse {
    ledger: ConnectionOperationLedger,
    operation_id: String,
    response_ref: String,
    association: OperationAssociation,
    credential: Option<CredentialReference>,
    input: serde_json::Value,
    status: u16,
    bytes: Vec<u8>,
    received_at_ms: u64,
    deadline_unix_ms: u64,
    deadline: Instant,
    guard: HttpOperationGuard,
}

/// 仅在原 HTTP 响应已完整计量、重新授权并通过输出校验后产生；不能反序列化/克隆。
/// 供适配器提交受信结果元数据，不能用回调正文伪造已读取的 HTTP 响应。
/// scope 由同步授权段借出，返回类型与该借用无关；票据不能逃逸后再使用旧授权提交。
pub(super) struct ConnectionHttpReadback<'scope> {
    _scope: &'scope (),
    ledger: ConnectionOperationLedger,
    operation_id: String,
    response_ref: String,
    association: OperationAssociation,
    window: ConnectionAdmissionWindow,
    deadline: Instant,
    completion_evidence_ref: Option<String>,
    context: &'scope crate::execution_context::ExecutionContext,
    root_budget: &'scope dyn super::operation_resources::ConnectionRootBudgetSource,
    audit: &'scope crate::store::Store,
}
impl ConnectionHttpReadback<'_> {
    pub fn operation_id(&self) -> &str {
        &self.operation_id
    }
    pub fn response_ref(&self) -> &str {
        &self.response_ref
    }
    pub fn association(&self) -> &OperationAssociation {
        &self.association
    }
    pub fn now_ms(&self) -> Result<u64> {
        self.window.now_ms()
    }
    pub fn check_current_window(&self) -> Result<()> {
        self.window.check()
    }
    pub fn check_root_current(&self) -> Result<()> {
        self.root_budget.check_dispatched(self.context)
    }
    pub fn audit(&self) -> &crate::store::Store {
        self.audit
    }
    pub fn deadline(&self) -> Instant {
        self.deadline
    }
    pub fn completion_evidence_ref(&self) -> Option<&str> {
        self.completion_evidence_ref.as_deref()
    }
    pub fn record_document(
        &self,
        observation: &super::reference_documents::ReferenceDocumentObservation,
    ) -> Result<String> {
        self.ledger.record_document_result(self, observation)
    }
}

impl ConnectionHttpDispatch {
    /// 先构建不联网的请求，再原子领取发送意图、响应字节及原截止监督器。
    /// 无副作用启动许可/完整来源 owner 的装配者不能通过本内部接口自动获得授权。
    pub(crate) fn prepare(
        ledger: &ConnectionOperationLedger,
        target: (&str, OperationRevision),
        request: &ConnectionGrantAdmission<'_>,
        payload: &OutboundPayload,
        endpoint: &ApprovedHttpEndpoint,
        credential: Option<&HttpCredentialLease>,
        services: &ConnectionOperationServices<'_>,
    ) -> Result<Self> {
        let deadline = ledger.http_dispatch_deadline(target, request.association)?;
        let timeout_ms = endpoint
            .check_dispatch_window(credential, deadline, request.now_ms)?
            .min(request.capability.limits.timeout_ms);
        let transport_deadline_unix_ms = request
            .now_ms
            .checked_add(timeout_ms)
            .context("传输截止溢出")?;
        let started = Instant::now();
        let (client, mut outbound) = endpoint.build_post(
            payload,
            credential,
            services.grants.registrations(),
            timeout_ms,
            request.now_ms,
        )?;
        let idempotency = reqwest::header::HeaderValue::from_str(target.0)
            .map_err(|_| anyhow::anyhow!("原操作标识不能用于受控协议"))?;
        let request_id = reqwest::header::HeaderValue::from_str(&request.association.request_id)
            .map_err(|_| anyhow::anyhow!("原请求标识不能用于受控协议"))?;
        outbound
            .headers_mut()
            .insert("idempotency-key", idempotency.clone());
        outbound
            .headers_mut()
            .insert("x-exm-operation-id", idempotency);
        outbound
            .headers_mut()
            .insert("x-exm-request-id", request_id);
        let http = ledger.begin_http_dispatch(
            target,
            request,
            payload,
            credential.map(HttpCredentialLease::reference),
            services,
        )?;
        let guard = HttpOperationGuard {
            ledger: ledger.clone(),
            operation_id: target.0.into(),
            complete: false,
        };
        Ok(Self {
            ledger: ledger.clone(),
            operation_id: target.0.into(),
            association: request.association.clone(),
            credential: credential.map(|lease| lease.reference().clone()),
            input: request.capability.input.clone(),
            client,
            request: outbound,
            http,
            started_at_ms: request.now_ms,
            started,
            transport_deadline_unix_ms,
            guard,
        })
    }

    /// 仅执行一次，没有失败重试或向另一目标/旧执行器回退的分支。
    pub(crate) async fn run(
        self,
        request_context: &ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
    ) -> std::result::Result<ConnectionHttpResponse, ConnectionHttpFailure> {
        let Self {
            ledger,
            operation_id,
            association,
            credential,
            input,
            client,
            request,
            mut http,
            started_at_ms,
            started,
            transport_deadline_unix_ms,
            guard,
        } = self;
        let transport_deadline_unix_ms = transport_deadline_unix_ms.min(
            started_at_ms
                .checked_add(request_context.capability.limits.timeout_ms)
                .ok_or(ConnectionHttpFailure::StorageUnconfirmed)?,
        );
        let checked_at = Instant::now();
        let elapsed_ms = u64::try_from(checked_at.duration_since(started).as_millis())
            .map_err(|_| ConnectionHttpFailure::StorageUnconfirmed)?;
        let now_ms = started_at_ms
            .checked_add(elapsed_ms)
            .ok_or(ConnectionHttpFailure::StorageUnconfirmed)?
            .max(request_context.now_ms);
        // 单调耗时与当前可信墙钟只可缩短剩余期限。墙钟向前跳不能继续沿用较长 timeout，
        // 向后跳也不能延长；短期传输 lease 不改写原业务截止。
        let mut transport_deadline = (started
            + Duration::from_millis(transport_deadline_unix_ms - started_at_ms))
        .min(checked_at + Duration::from_millis(transport_deadline_unix_ms.saturating_sub(now_ms)));
        let operation_deadline = (started
            + Duration::from_millis(http.deadline_unix_ms - started_at_ms))
        .min(checked_at + Duration::from_millis(http.deadline_unix_ms.saturating_sub(now_ms)));
        let current = ConnectionGrantAdmission {
            now_ms,
            ..*request_context
        };
        let gate = services.with_transport_admission(
            &current,
            super::operation_admission::initial_action(current.capability.role),
            credential.as_ref(),
            |admission, _, window| {
                transport_deadline = transport_deadline.min(window.deadline());
                ensure!(
                    current.now_ms < transport_deadline_unix_ms,
                    "原传输端点或凭据租约已过期"
                );
                ensure!(
                    association == *current.association && input == *current.capability.input,
                    "传输不是原执行上下文或批准输入"
                );
                if admission.approval() == super::capability::ApprovalRequirement::Required {
                    ensure!(
                        !crate::plan::is_plan_mode(&current.owner.session_id),
                        "计划模式不能发送排队的连接动作"
                    );
                }
                services.root_budget.check_dispatched(current.context)?;
                ledger.check_http_dispatch_current(&operation_id, &http.response_ref, &current)
            },
        );
        if gate.is_err() {
            let reason =
                if now_ms >= transport_deadline_unix_ms || Instant::now() >= transport_deadline {
                    ConnectionStopReason::Deadline
                } else if http.control.is_stopped() {
                    http.control.stopped().await
                } else {
                    ConnectionStopReason::Interrupted
                };
            ledger
                .close_transport(&operation_id, reason)
                .map_err(|_| ConnectionHttpFailure::StorageUnconfirmed)?;
            return Err(ConnectionHttpFailure::Stopped(reason));
        }
        // 请求构建、审计及耐久提交所耗时间也属于原截止；排队不刷新 HTTP timeout。
        let result = tokio::select! {
            biased;
            reason = http.control.stopped() => Err(ConnectionHttpFailure::Stopped(reason)),
            _ = tokio::time::sleep_until(transport_deadline) => Err(ConnectionHttpFailure::Stopped(ConnectionStopReason::Deadline)),
            response = send_once(client, request, http.max_response_bytes.min(current.capability.limits.max_output_bytes)) => response,
        };
        let (status, bytes) = match result {
            Ok(response) => response,
            Err(error) => {
                let reason = match error {
                    ConnectionHttpFailure::Stopped(reason) => reason,
                    ConnectionHttpFailure::ResponseTooLarge => ConnectionStopReason::BudgetExceeded,
                    _ => ConnectionStopReason::Interrupted,
                };
                ledger
                    .close_transport(&operation_id, reason)
                    .map_err(|_| ConnectionHttpFailure::StorageUnconfirmed)?;
                // 不结算不完整响应，不释放未知远端槽或费用；取消 reqwest future/Drop
                // 不是实际传输/进程树回收证据，因此绝不写 localStopped/remoteConfirmed。
                return Err(error);
            }
        };
        ledger
            .finish_http_readback(
                &operation_id,
                &http.response_ref,
                bytes.len() as u64,
                services.audit,
            )
            .map_err(|_| ConnectionHttpFailure::StorageUnconfirmed)?;
        let elapsed_ms = u64::try_from(checked_at.elapsed().as_millis())
            .map_err(|_| ConnectionHttpFailure::StorageUnconfirmed)?;
        let received_at_ms = now_ms
            .checked_add(elapsed_ms)
            .ok_or(ConnectionHttpFailure::StorageUnconfirmed)?;
        Ok(ConnectionHttpResponse {
            ledger,
            operation_id,
            response_ref: http.response_ref,
            association,
            credential,
            input,
            status,
            bytes,
            received_at_ms,
            deadline_unix_ms: http.deadline_unix_ms,
            deadline: operation_deadline,
            guard,
        })
    }
}

pub(super) async fn send_once(
    client: reqwest::Client,
    request: reqwest::Request,
    limit: u64,
) -> std::result::Result<(u16, Vec<u8>), ConnectionHttpFailure> {
    let mut response = client
        .execute(request)
        .await
        .map_err(|_| ConnectionHttpFailure::Interrupted)?;
    // 不接受压缩体或自动重定向后的资源。客户端固定 identity，禁用代理/重定向/重试。
    let headers = response.headers();
    let status = response.status().as_u16();
    if !matches!(status, 200 | 201 | 202)
        || headers.contains_key(reqwest::header::CONTENT_RANGE)
        || headers
            .get_all(reqwest::header::CONTENT_ENCODING)
            .iter()
            .count()
            > 1
        || headers
            .get_all(reqwest::header::CONTENT_TYPE)
            .iter()
            .count()
            > 1
        || headers
            .get(reqwest::header::CONTENT_ENCODING)
            .is_some_and(|value| value.as_bytes() != b"identity")
        || !headers
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                value
                    .split(';')
                    .next()
                    .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
            })
    {
        return Err(ConnectionHttpFailure::InvalidResponse);
    }
    if response.content_length().is_some_and(|size| size > limit) {
        return Err(ConnectionHttpFailure::ResponseTooLarge);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| ConnectionHttpFailure::Interrupted)?
    {
        if (bytes.len() as u64)
            .checked_add(chunk.len() as u64)
            .is_none_or(|size| size > limit)
        {
            return Err(ConnectionHttpFailure::ResponseTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    // HTTP 错误正文也不回显。即使 HTTP 2xx，这里也不生成成功/无效果/释放并发证据。
    Ok((status, bytes))
}

impl ConnectionHttpResponse {
    pub(super) fn operation_id(&self) -> &str {
        &self.operation_id
    }
    pub(crate) fn status(&self) -> u16 {
        self.status
    }
    pub(crate) fn received_at_ms(&self) -> u64 {
        self.received_at_ms
    }

    /// 原适配器仍须验证精确远端关联、协议回执及实际验收。schema通过不形成宿主事实。
    pub(crate) fn decode_json<T: DeserializeOwned>(
        self,
        request: &ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
    ) -> Result<T> {
        self.decode_json_with(request, services, |value, _| Ok(value))
    }

    pub(super) fn decode_json_with<T: DeserializeOwned, R>(
        mut self,
        request: &ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
        consume: impl for<'scope> FnOnce(T, ConnectionHttpReadback<'scope>) -> Result<R>,
    ) -> Result<R> {
        let result = (|| {
            ensure!(
                &self.association == request.association
                    && self.input == *request.capability.input
                    && request.now_ms >= self.received_at_ms
                    && request.now_ms < self.deadline_unix_ms
                    && Instant::now() < self.deadline,
                "结果不是原操作当前权限/截止内的响应"
            );
            services.with_transport_admission(
                request,
                super::operation_admission::initial_action(request.capability.role),
                self.credential.as_ref(),
                |admission, _, mut window| {
                    window.tighten(self.deadline);
                    window.check()?;
                    services.root_budget.check_dispatched(request.context)?;
                    let operation = self
                        .ledger
                        .get(&self.operation_id)?
                        .context("原操作不存在")?;
                    ensure!(
                        operation.identity().association() == request.association
                            && !operation.admission_closed(),
                        "原操作准入已关闭，迟到正文不能交付或恢复执行"
                    );
                    let value = serde_json::from_slice::<serde_json::Value>(&self.bytes)
                        .map_err(|_| anyhow::anyhow!("连接响应不是合法 JSON"))?;
                    admission
                        .validate_output(&value)
                        .map_err(|_| anyhow::anyhow!("连接响应不符合原能力输出约束"))?;
                    // 从原始正文再次解码，不能经 Value 丢掉重复字段后绕过适配器的严格结构。
                    let decoded = serde_json::from_slice(&self.bytes)
                        .map_err(|_| anyhow::anyhow!("连接响应不符合原适配器协议"))?;
                    window.check()?;
                    let completion = super::capability::CapabilityGuarantee::SynchronousCompletion;
                    let completion_evidence_ref = request
                        .snapshot
                        .verified_guarantee_reference(completion, request.now_ms)
                        .map(str::to_owned);
                    if let Some(expires_at_ms) = request
                        .snapshot
                        .verified_guarantee_expires_at_ms(completion, request.now_ms)
                    {
                        window.tighten_unix_ms(expires_at_ms)?;
                    }
                    let delivery_deadline = window.deadline();
                    // 返回类型 R 与此借用无关，票据不能逃逸 grant/登记同步段后再提交结果。
                    let scope = ();
                    let result = consume(
                        decoded,
                        ConnectionHttpReadback {
                            _scope: &scope,
                            ledger: self.ledger.clone(),
                            operation_id: self.operation_id.clone(),
                            response_ref: self.response_ref.clone(),
                            association: self.association.clone(),
                            window,
                            deadline: self.deadline,
                            completion_evidence_ref,
                            context: request.context,
                            root_budget: services.root_budget,
                            audit: services.audit,
                        },
                    )?;
                    ensure!(
                        Instant::now() < delivery_deadline,
                        "结果提交耗时已越过当前准入或原业务截止，不能交付正文"
                    );
                    services.root_budget.check_dispatched(request.context)?;
                    Ok(result)
                },
            )
        })();
        if result.is_err() {
            let reason =
                if Instant::now() >= self.deadline || request.now_ms >= self.deadline_unix_ms {
                    ConnectionStopReason::Deadline
                } else {
                    ConnectionStopReason::Interrupted
                };
            if self
                .ledger
                .close_transport(&self.operation_id, reason)
                .is_err()
            {
                eprintln!("[connections] 适配器结果未交付，停止提交未确认；禁止重发");
            }
        }
        // 未解码响应始终带监督器；正常消费或明确失败收口后才结束所有权。
        // 丢弃完整响应不再留下可继续认领的活动，但仍不证明本地回收/远端已停。
        self.guard.complete = true;
        result
    }
}
