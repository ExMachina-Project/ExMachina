//! 配置退休与物理断开分离：同步 setter 只撤权/排队，不 spawn，不声称回收成功。
use super::*;

#[derive(Clone)]
pub(super) struct RetiredDeviceConnection {
    origin_request: String,
    context: DeviceRequestContext,
    record: DeviceRecord,
    /// 即使配置删除设备或替换网络适配器，也保留原 owner 的后端。
    adapter: Option<Arc<dyn DeviceAdapter>>,
    attempted: bool,
}

impl DeviceService {
    pub fn has_pending_connection_reclaims(&self) -> bool {
        !self.pending_disconnects.lock().is_empty()
    }

    pub fn pending_connection_reclaims(&self) -> Vec<serde_json::Value> {
        self.pending_disconnects.lock().values().map(|entry| serde_json::json!({
            "deviceId":entry.record.id,"requestId":entry.context.request_id,"originRequestId":entry.origin_request,
            "adapterId":entry.record.adapter_id,"status":"unknown","attempted":entry.attempted
        })).collect()
    }

    pub(super) fn retire_config_connections(
        &self,
        ctx: &DeviceRequestContext,
        was_enabled: bool,
        enabled: bool,
        next: &BTreeMap<String, DeviceRecord>,
    ) -> Result<(), DeviceError> {
        if !was_enabled {
            return Ok(());
        }
        for record in self.records() {
            if enabled && next.get(&record.id) == Some(&record) {
                continue;
            }
            let context = DeviceRequestContext::new(&ctx.actor, ctx.session_id.clone());
            // 配置动作 task-local id 不能使多个退休槽共享同一耐久预留。
            let context = DeviceRequestContext {
                request_id: crate::types::new_id(),
                ..context
            };
            self.journal(&context.request_id, true)?;
            let entry = RetiredDeviceConnection {
                origin_request: ctx.request_id.clone(),
                context: context.clone(),
                adapter: self.adapter_for(&record),
                record: record.clone(),
                attempted: false,
            };
            self.pending_disconnects
                .lock()
                .insert(record.id.clone(), entry);
            self.set_runtime(&record.id, DeviceStatus::Unknown, None, Some(&context));
            self.audit_success(
                &context,
                "connection.retired",
                Some(&record.id),
                "旧连接待生命周期 owner 显式断开；尚未确认物理回收",
            );
            self.confirmed_commit()?;
        }
        Ok(())
    }

    /// 必须由持有本次配置提交/管理生命周期的异步 owner 显式 await。
    /// 总时限5秒、单设备2秒；等待原动作停止后才调用原 adapter.disconnect 一次。
    /// 取消/超时/错误/未确认断开均保留 Unknown、原后端和耐久槽；本进程不重试。
    pub async fn reclaim_config_connections(
        &self,
        ctx: &DeviceRequestContext,
    ) -> Result<(), DeviceError> {
        self.validate_context(ctx)?;
        self.confirmed_commit()?;
        let _reclaim = self.reclaim_gate.try_lock().map_err(|_| {
            DeviceError::new(DeviceErrorCategory::Conflict, "连接回收 owner 已在执行")
        })?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let devices: Vec<_> = self.pending_disconnects.lock().keys().cloned().collect();
        for device in devices {
            let entry = {
                let mut pending = self.pending_disconnects.lock();
                let entry = pending.get_mut(&device).ok_or_else(|| {
                    DeviceError::new(DeviceErrorCategory::Conflict, "退休连接槽已变化")
                })?;
                if entry.origin_request != ctx.request_id || entry.attempted {
                    return Err(DeviceError::new(
                        DeviceErrorCategory::CommitUnconfirmed,
                        "必须由原配置 owner 回收一次；未知连接不接受在线重试",
                    ));
                }
                entry.attempted = true;
                entry.clone()
            };
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(2));
            let result = tokio::time::timeout(remaining, async {
                loop {
                    let settled = self.action_settled.notified();
                    tokio::pin!(settled);
                    settled.as_mut().enable();
                    if !self
                        .active
                        .lock()
                        .values()
                        .any(|action| action.device_id == device)
                    {
                        break;
                    }
                    settled.await;
                }
                self.confirmed_commit()?;
                let adapter = entry.adapter.as_ref().ok_or_else(|| {
                    DeviceError::new(
                        DeviceErrorCategory::Unsupported,
                        "旧连接缺少原适配器，不能确认回收",
                    )
                })?;
                adapter.disconnect(&entry.record).await
            })
            .await;
            if !matches!(result, Ok(Ok(DeviceStatus::Disconnected))) {
                let error = DeviceError::new(
                    DeviceErrorCategory::CommitUnconfirmed,
                    "旧设备连接未在时限内确认断开；保留原适配器/Unknown/耐久槽，禁止自动重试",
                );
                self.set_runtime(
                    &device,
                    DeviceStatus::Unknown,
                    Some(error.clone()),
                    Some(&entry.context),
                );
                self.audit_error(
                    &entry.context,
                    "connection.reclaim_unconfirmed",
                    Some(&device),
                    &error,
                );
                self.close_admission();
                return Err(error);
            }
            let _transition = self.transition.lock();
            self.audit_success(
                &entry.context,
                "connection.reclaimed",
                Some(&device),
                "原适配器已明确确认物理断开",
            );
            self.confirmed_commit()?;
            self.journal(&entry.context.request_id, false)?;
            self.pending_disconnects.lock().remove(&device);
            match self.record(&device) {
                Some(current) if current == entry.record => self.set_runtime(
                    &device,
                    DeviceStatus::Disconnected,
                    None,
                    Some(&entry.context),
                ),
                Some(_) => {
                    self.set_runtime(&device, DeviceStatus::Unknown, None, Some(&entry.context))
                }
                None => {
                    self.runtimes.write().remove(&device);
                }
            }
        }
        self.confirmed_commit()
    }
}
