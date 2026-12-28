//! 原任务显式状态查询的一次性 HTTP 传输；不装配路由、工具或生产 owner。
//! 正文只能是领取时的 RemoteCorrelation；收到报告不更新原业务状态、验收或效果。
use super::adapter_registry::AdapterAction;
use super::authorization::ConnectionGrantAdmission;
use super::capability::CapabilityGuarantee;
use super::operation_control::ConnectionStopReason;
use super::operation_ledger::{ConnectionOperationLedger, ConnectionOperationServices};
use super::operation_recovery::{
    ConnectionRecoveryOutcome, ConnectionRecoveryPermit, ConnectionRecoveryReply,
};
use super::operation_state::{OperationAssociation, OperationRevision};
use super::operation_transport::{send_once, ConnectionHttpFailure};
use super::outbound::{ApprovedHttpEndpoint, HttpCredentialLease};
use super::registration_store::CredentialReference;
use anyhow::{ensure, Context, Result};
use std::time::Duration;
use tokio::time::Instant;

/// 不能 Clone/Serialize；丢弃只中断这次读取，保留未确认计量并禁止重放原领取。
pub(crate) struct ConnectionRecoveryHttpDispatch {
    ledger: ConnectionOperationLedger,
    permit: ConnectionRecoveryPermit,
    association: OperationAssociation,
    input: serde_json::Value,
    credential: Option<CredentialReference>,
    client: reqwest::Client,
    request: reqwest::Request,
    started: Instant,
    started_at_ms: u64,
    transport_deadline_unix_ms: u64,
}

impl ConnectionRecoveryHttpDispatch {
    pub(crate) fn prepare(
        ledger: &ConnectionOperationLedger,
        target: (&str, OperationRevision),
        request: &ConnectionGrantAdmission<'_>,
        endpoint: &ApprovedHttpEndpoint,
        credential: Option<&HttpCredentialLease>,
        services: &ConnectionOperationServices<'_>,
    ) -> Result<Self> {
        let started = Instant::now();
        let permit = ledger.begin_recovery_query(target.0, target.1, request, services)?;
        let timeout_ms = endpoint
            .check_dispatch_window(credential, permit.deadline_unix_ms(), request.now_ms)?
            .min(request.capability.limits.timeout_ms);
        let transport_deadline_unix_ms = request
            .now_ms
            .checked_add(timeout_ms)
            .context("状态查询截止溢出")?;
        let (client, mut outbound) = endpoint.build_recovery_query(
            &permit,
            request.association,
            request.capability.destination,
            credential,
            services.grants.registrations(),
            timeout_ms,
            request.now_ms,
        )?;
        for (name, value) in [
            ("x-exm-operation-id", target.0),
            ("x-exm-query-ref", permit.query_ref.as_str()),
            ("x-exm-connection-action", "status"),
        ] {
            outbound.headers_mut().insert(
                name,
                reqwest::header::HeaderValue::from_str(value)
                    .map_err(|_| anyhow::anyhow!("状态查询关联不能用于受控协议"))?,
            );
        }
        ensure!(
            Instant::now() < permit.query_deadline()
                && started.elapsed() < Duration::from_millis(timeout_ms),
            "状态查询构建已超时，不能排队发送"
        );
        Ok(Self {
            ledger: ledger.clone(),
            permit,
            association: request.association.clone(),
            input: request.capability.input.clone(),
            credential: credential.map(|lease| lease.reference().clone()),
            client,
            request: outbound,
            started,
            started_at_ms: request.now_ms,
            transport_deadline_unix_ms,
        })
    }

    pub(crate) async fn run(
        self,
        request_context: &ConnectionGrantAdmission<'_>,
        services: &ConnectionOperationServices<'_>,
    ) -> std::result::Result<ConnectionRecoveryOutcome, ConnectionHttpFailure> {
        let Self {
            ledger,
            mut permit,
            association,
            input,
            credential,
            client,
            request,
            started,
            started_at_ms,
            transport_deadline_unix_ms,
        } = self;
        let elapsed = u64::try_from(started.elapsed().as_millis())
            .map_err(|_| ConnectionHttpFailure::StorageUnconfirmed)?;
        let now_ms = started_at_ms
            .checked_add(elapsed)
            .ok_or(ConnectionHttpFailure::StorageUnconfirmed)?
            .max(request_context.now_ms);
        let transport_deadline_unix_ms = transport_deadline_unix_ms.min(
            started_at_ms
                .checked_add(request_context.capability.limits.timeout_ms)
                .ok_or(ConnectionHttpFailure::StorageUnconfirmed)?,
        );
        let checked_at = Instant::now();
        let mut deadline = (started
            + Duration::from_millis(transport_deadline_unix_ms.saturating_sub(started_at_ms)))
        .min(checked_at + Duration::from_millis(transport_deadline_unix_ms.saturating_sub(now_ms)))
        .min(permit.query_deadline());
        let current = ConnectionGrantAdmission {
            now_ms,
            ..*request_context
        };
        let admitted = services.with_transport_admission(
            &current,
            AdapterAction::Status,
            credential.as_ref(),
            |_, _, mut window| {
                ensure!(
                    association == *current.association && input == *current.capability.input,
                    "状态查询不是原授权输入或执行身份"
                );
                window.tighten_unix_ms(
                    current
                        .snapshot
                        .verified_guarantee_expires_at_ms(
                            CapabilityGuarantee::TaskLifecycle,
                            now_ms,
                        )
                        .context("当前任务关联保证已失效")?,
                )?;
                deadline = deadline.min(window.deadline());
                ensure!(
                    now_ms < transport_deadline_unix_ms && Instant::now() < deadline,
                    "原状态端点或凭据租约已过期"
                );
                services.root_budget.check_dispatched(current.context)?;
                ledger.check_recovery_query_current(&permit, &current)
            },
        );
        if admitted.is_err() {
            let reason = if now_ms >= transport_deadline_unix_ms || Instant::now() >= deadline {
                ConnectionStopReason::Deadline
            } else if permit.control.is_stopped() {
                permit.control.stopped().await
            } else {
                ConnectionStopReason::Interrupted
            };
            permit
                .interrupt()
                .map_err(|_| ConnectionHttpFailure::StorageUnconfirmed)?;
            return Err(ConnectionHttpFailure::Stopped(reason));
        }
        let limit = permit
            .max_response_bytes()
            .min(current.capability.limits.max_output_bytes);
        let response = tokio::select! {
            biased;
            reason = permit.control.stopped() => Err(ConnectionHttpFailure::Stopped(reason)),
            _ = tokio::time::sleep_until(deadline) => Err(ConnectionHttpFailure::Stopped(ConnectionStopReason::Deadline)),
            response = send_once(client, request, limit) => response,
        };
        let (status, bytes) = match response {
            Ok(response) => response,
            Err(error) => {
                if error == ConnectionHttpFailure::ResponseTooLarge {
                    ledger
                        .close_transport(&permit.operation_id, ConnectionStopReason::BudgetExceeded)
                        .map_err(|_| ConnectionHttpFailure::StorageUnconfirmed)?;
                }
                permit
                    .interrupt()
                    .map_err(|_| ConnectionHttpFailure::StorageUnconfirmed)?;
                return Err(error);
            }
        };
        let received_at_ms = now_ms
            .checked_add(
                u64::try_from(checked_at.elapsed().as_millis())
                    .map_err(|_| ConnectionHttpFailure::StorageUnconfirmed)?,
            )
            .ok_or(ConnectionHttpFailure::StorageUnconfirmed)?;
        // 从原始有界正文严格解码，不经 Value 丢弃重复字段；202 不是状态完成证明。
        let outcome = match serde_json::from_slice::<ConnectionRecoveryReply>(&bytes) {
            Ok(reply) if status == 200 && reply.remote == permit.remote => reply.outcome,
            _ => ConnectionRecoveryOutcome::InvalidResponse,
        };
        let remote = permit.remote.clone();
        // 先保存实际完整读取事实。即使随后授权/期限变化，也不回滚耐久记录、不重发。
        let permit = ledger
            .finish_recovery_query(
                permit,
                &remote,
                outcome,
                bytes.len() as u64,
                received_at_ms,
                services.audit,
            )
            .map_err(|_| ConnectionHttpFailure::StorageUnconfirmed)?;
        let delivered = ConnectionGrantAdmission {
            now_ms: received_at_ms,
            ..current
        };
        services
            .with_transport_admission(
                &delivered,
                AdapterAction::Status,
                credential.as_ref(),
                |_, _, mut window| {
                    window.tighten(deadline);
                    window.tighten_unix_ms(
                        delivered
                            .snapshot
                            .verified_guarantee_expires_at_ms(
                                CapabilityGuarantee::TaskLifecycle,
                                received_at_ms,
                            )
                            .context("状态交付前的任务关联保证已失效")?,
                    )?;
                    services.root_budget.check_dispatched(delivered.context)?;
                    window.check()?;
                    ledger.check_recovery_query_current(&permit, &delivered)
                },
            )
            .map_err(|_| {
                ConnectionHttpFailure::Stopped(if Instant::now() >= deadline {
                    ConnectionStopReason::Deadline
                } else {
                    ConnectionStopReason::Interrupted
                })
            })?;
        if outcome == ConnectionRecoveryOutcome::InvalidResponse {
            return Err(ConnectionHttpFailure::InvalidResponse);
        }
        // 只返回闭合观察枚举；远端完成/不存在都不形成验收、无效果、释放槽或零费用。
        Ok(outcome)
    }
}
