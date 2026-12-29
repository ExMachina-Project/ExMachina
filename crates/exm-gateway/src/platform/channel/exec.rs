//! channel 域分文件：通道消息冻结作用域执行（ChannelRun）与快捷指令。

use super::*;

// ---------------------------------------------------------------- 通道消息统一执行

/// 通道入站消息的执行上下文：**冻结绑定 → 会话复用 → 事件订阅 → 原会话执行**。
/// 六个内置适配器（telegram / qqbot / napcat / discord / slack / matrix）共用这一段，
/// 避免「切组」与「会话键复用」两处语义在各自的适配器里各写一遍而慢慢漂移。
///
/// 用法：`begin` 建立上下文并拿到事件订阅（**先订阅再执行**，确保不漏收束事件）
/// → `spawn_reply` 挂回帖 → `run` 执行本轮 → await 回帖任务。
///
/// 注意：上下文本身可 Clone（回帖任务与执行方各持一份），
/// 但 `broadcast::Receiver` 不可 Clone，故它由 `begin` 单独交出。
#[derive(Clone)]
pub(crate) struct ChannelRun {
    pub(crate) core: std::sync::Arc<exm_core::Core>,
    pub session_id: String,
    /// 平台 kind（能力矩阵判定用）
    pub kind: String,
    /// 本轮能力边界（通道配置在 begin 时快照，执行期不变）
    pub(crate) scope: exm_core::types::ToolScope,
    /// 本轮消息来源标记（None = 人工触发的平台消息；"auto:video" = 主动观看等系统自动内容；
    /// "im:<名字|id>" = 群聊发送者——落库进消息 agent_id，展示层据此在消息头显示发送者，
    /// 模型侧上下文渲染为「[用户·名字]」区分群聊多人发言）
    pub origin: Option<String>,
    /// 发送者平台外部 ID（approval-ergonomics 通道裁决权限判定：
    /// origin 用户本人或跨通道 admins 才能裁 ok:/no:；非 flow 入口为 None）
    pub external_id: Option<String>,
    /// 本轮是否主动回复放行（未 @、经漏斗判断插话）：true 时 run() 前把
    /// scope 降为 Chat 档——插话是参与讨论不是接受任务，工具白名单清空
    /// （im-proactive-scope）。@ 点名 / 私聊 / 系统触发不受影响。
    pub(crate) proactive: bool,
    /// 聊天流定位（begin 时快照；run 落库后回写流预览用）
    pub(crate) flow: Option<(String, String)>,
    /// begin时冻结的会话身份；后续排队/回帖不能从侧栏或新流重新解析。
    pub(crate) frozen_session: Option<exm_core::types::Session>,
    /// 本轮执行完成标记（`run()` 返回时置位）：回帖任务的退出判定输入之一。
    /// 收束事件（run.finished/run.error）在 emit 后微秒级到达，可能先于本标记
    /// 置位——因此回帖任务用「事件 + 定时轮询」双通道观察，绝不对该标记做
    /// 单次等待（notify 单发会因观察时机错过而永久悬挂，测试实测踩过）。
    /// Clone 共享同一实例（回帖任务与执行方各持一份）。
    pub(crate) round_done: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// steering-only 轮次标记（capability-parity 3.4）：本「轮」没有自己的
    /// 执行——消息被运行中的前序轮次作为 steering 消费。置位后回帖任务
    /// 的退出条件变为「被引导轮次的收束事件」（代发其答复后退出），
    /// round_done 不再置位（自己没有可等待的执行完成）。
    pub(crate) steering_only: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl ChannelRun {
    pub(crate) fn check_binding(&self) -> anyhow::Result<()> {
        if let Some(original) = &self.frozen_session {
            self.core.check_channel_session(original)?;
        }
        if let Some((channel, chat)) = &self.flow {
            anyhow::ensure!(
                self.core.flow_active_session(channel, chat).as_deref()
                    == Some(self.session_id.as_str()),
                "原通道流已换绑；不把在途输入或回复发送到新会话"
            );
        }
        Ok(())
    }
    /// 非模型、非主动插话且仍绑定本流的管理员，才可把本次输入登记为用户约束。
    /// origin仅用于展示，None/im:均不构成控制权证明。
    fn instruction_context(
        &self,
    ) -> anyhow::Result<Option<exm_core::command_service::CommandTransportContext>> {
        if !self.core.config().experiments.instruction_memory
            || self.proactive
            || self.origin.as_deref().is_some_and(|origin| {
                origin.starts_with("auto:")
                    || origin.starts_with("imctx:")
                    || origin.starts_with("agent:")
            })
        {
            return Ok(None);
        }
        let (Some(external), Some((channel, chat))) =
            (self.external_id.as_deref(), self.flow.as_ref())
        else {
            return Ok(None);
        };
        let Some(config) = load_channels(&self.core)
            .into_iter()
            .find(|config| &config.id == channel)
        else {
            return Ok(None);
        };
        if !super::gate::is_channel_admin(&self.core, &config, external) {
            return Ok(None);
        }
        anyhow::ensure!(
            self.core.flow_active_session(channel, chat).as_deref()
                == Some(self.session_id.as_str()),
            "通道原会话绑定已变化，不能改令到其他会话"
        );
        let session = self
            .core
            .store
            .get_session(&self.session_id)?
            .ok_or_else(|| anyhow::anyhow!("原会话不存在"))?;
        let project = session
            .workspace
            .ok_or_else(|| anyhow::anyhow!("原会话没有冻结项目"))?;
        Ok(Some(exm_core::command_service::CommandTransportContext {
            entry: exm_core::command::CommandEntry::Chat,
            actor: exm_core::command::CommandActor {
                id: format!("channel:{channel}:{external}"),
                kind: exm_core::command::CommandActorKind::User,
                roles: vec!["admin".into()],
            },
            authenticated: true,
            session: Some(self.session_id.clone()),
            project: Some(project),
            flow: Some(format!("{channel}:{chat}")),
            capabilities: Vec::new(),
        }))
    }
    /// 复用原流绑定，缺绑定时只为新会话选择目标；不切换全局交互上下文。
    /// 返回 (上下文, 运行事件订阅)
    pub(crate) async fn begin(
        core: &std::sync::Arc<exm_core::Core>,
        ch: &Channel,
        chat_key: &str,
    ) -> Option<(Self, tokio::sync::broadcast::Receiver<CoreEvent>)> {
        Self::begin_named(core, ch, chat_key, None, None).await
    }

    /// 下载前冻结的输入不得在等待后跟随/reset或新流；失败只报告受阻，不创建替代会话。
    pub(crate) async fn begin_inbound(
        core: &std::sync::Arc<exm_core::Core>,
        ch: &Channel,
        chat_key: &str,
        destination: Option<&InboundMediaDestination>,
        flow_name: Option<&str>,
        is_group: Option<bool>,
    ) -> Option<(Self, tokio::sync::broadcast::Receiver<CoreEvent>)> {
        let Some(destination) = destination else {
            crate::platform::report_status(
                &ch.id,
                "error",
                "入站原会话未能冻结；不在等待后新建或跟随其他流",
            );
            return None;
        };
        let current =
            |session: Option<&str>| destination.matches_input(core, &ch.id, chat_key, session);
        if !current(None) {
            crate::platform::report_status(
                &ch.id,
                "error",
                "入站原流/会话在下载期间变化；未接纳到新会话，也不重发材料",
            );
            return None;
        }
        // 沿用下载前冻结的确切身份；不重新解析流，也不把后来改变的分区写回旧值。
        let session = destination.original_session()?;
        let (run, receiver) = Self::finish_begin(
            core,
            ch,
            chat_key,
            session,
            flow_name,
            is_group.unwrap_or(false),
            false,
        )
        .await?;
        if !current(Some(run.session_id.as_str())) || run.check_binding().is_err() {
            crate::platform::report_status(
                &ch.id,
                "error",
                "入站装配后的原绑定复核失败；未注入或执行，不回退其他对象",
            );
            return None;
        }
        Some((run, receiver))
    }

    /// begin 带流名变体（会话管理可用性修复）：适配器把入站事件自带的
    /// 展示名（群名 / 对端昵称）传进来，建流/补名用——流列表不再显示裸
    /// chat_key（QQ 号）。名称只空填不覆盖（ensure_flow_named 语义）。
    pub(crate) async fn begin_named(
        core: &std::sync::Arc<exm_core::Core>,
        ch: &Channel,
        chat_key: &str,
        flow_name: Option<&str>,
        is_group: Option<bool>,
    ) -> Option<(Self, tokio::sync::broadcast::Receiver<CoreEvent>)> {
        // 已有会话优先；通道配置只决定未来新会话，不以并发侧栏切换重绑原会话。
        let target = ch
            .group
            .clone()
            .unwrap_or_else(|| format!("{SINGLE_PREFIX}{}", default_single_id(core)));
        let scope = if let Some(id) = core.flow_active_session(&ch.id, chat_key) {
            core.store.get_session(&id).ok().flatten()?.group_id
        } else {
            expected_scope_of(core, &target)?
        };
        // 聊天流（chat flow）会话定位：流绑定优先——不主动切换时固定复用
        // 同一会话（跨轮上下文与记忆自然延续）。旧数据（按 title 寻址的存量
        // 通道会话）自动认领迁移到流上，行为无缝升级。
        // 原子版（竞态 P1-3）：查绑定→建会话→回写绑定整体临界区——并发同流
        // 消息不再各建会话（孤儿+绑定互抹）。已有绑定以原会话为准，不因
        // 新默认或通道配置变化自动归档、换组或新建替代会话。
        let title = format!("channel:{}:{chat_key}", ch.id);
        let session = {
            let sid = core.ensure_flow_session_atomic(
                &ch.id,
                chat_key,
                &scope,
                &title,
                flow_name,
                is_group.unwrap_or(false),
            )?;
            core.store.get_session(&sid).ok().flatten().filter(|s| {
                s.archived_at.is_none()
                    && s.collaboration_id.is_none()
                    && (s.parent_session.is_none() || s.parent_upto.is_some())
            })
        };
        let session = session?;
        Self::finish_begin(
            core,
            ch,
            chat_key,
            session,
            flow_name,
            is_group.unwrap_or(false),
            true,
        )
        .await
    }

    /// begin 尾段（会话已定位）：公共装配（流名回填/IM 登记/预算档位/记忆分区/订阅）
    async fn finish_begin(
        core: &std::sync::Arc<exm_core::Core>,
        ch: &Channel,
        chat_key: &str,
        session: exm_core::types::Session,
        flow_name: Option<&str>,
        is_group: bool,
        synchronize_partition: bool,
    ) -> Option<(Self, tokio::sync::broadcast::Receiver<CoreEvent>)> {
        let scope = session.group_id.clone();
        // 流名回填（空填不覆盖）：流已存在但名为空（更早版本建的）时补上
        if let Some(n) = flow_name.filter(|n| !n.trim().is_empty()) {
            core.ensure_flow_named(&ch.id, chat_key, n, is_group);
        }
        // IM 通道会话登记：轮次组装系统提示时注入简洁表达纪律
        // （治理「一次性回复大量内容」：提示层约束 + 通道层截断双保险）
        exm_core::orchestrator::mark_im_session(&session.id);
        // 会话作用域快照（agent-budget-audit）：工具预算档位按通道 capability
        // 联动（chat < tools < computer）;begin 时写入,轮次内不变。
        core.orchestrator()
            .tools
            .set_session_scope(&session.id, ch.tool_scope());
        // 记忆隔离即时生效：通道每次执行前把分区键同步到会话；
        // 关闭只解除通道细分，Store保留原会话的项目/私域分区。
        let partition = ch.memory_partition(&scope);
        let session = if synchronize_partition {
            core.check_channel_session(&session).ok()?;
            let refreshed = core
                .store
                .set_session_memory_partition_checked(&session, partition.as_deref())
                .ok()?;
            core.check_channel_session(&refreshed).ok()?;
            refreshed
        } else {
            core.check_channel_session(&session).ok()?;
            session
        };
        let rx = core.subscribe();
        Some((
            ChannelRun {
                core: core.clone(),
                session_id: session.id.clone(),
                frozen_session: Some(session),
                kind: ch.kind.clone(),
                scope: ch.tool_scope(),
                origin: None,
                external_id: None,
                proactive: false,
                flow: Some((ch.id.clone(), chat_key.to_string())),
                round_done: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                steering_only: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
            rx,
        ))
    }

    /// 标记本轮消息来源（auto:xxx 系统自动内容 / im:xxx 群聊发送者；
    /// 落库进消息 agent_id，展示层与模型侧按前缀区分语义）
    pub(crate) fn with_origin(mut self, origin: impl Into<String>) -> Self {
        self.origin = Some(origin.into());
        self
    }

    /// 标记发送者平台外部 ID（approval-ergonomics：通道裁决 ok:/no: 权限判定）。
    /// 六适配器在 stamp_session_origin 同位调用（同一个人的两个标记）。
    pub(crate) fn with_external_id(mut self, external_id: impl Into<String>) -> Self {
        self.external_id = Some(external_id.into());
        self
    }

    /// 标记本轮为主动回复放行（im-proactive-scope）：执行层把能力边界降为
    /// Chat 档（工具白名单清空——提示与执行双保险）。主动插话是参与讨论，
    /// 不是接受任务；需要干活的场景由 @ 点名触发完整能力。通道本身配
    /// chat 档时无变化。
    pub(crate) fn with_proactive(mut self, proactive: bool) -> Self {
        self.proactive = proactive;
        self
    }

    /// 收束事件 → 回帖文本（非收束事件返回 None；已按平台上限截断）
    pub(crate) fn take_reply(&self, evt: &CoreEvent, max_chars: usize) -> Option<String> {
        match evt.kind.as_str() {
            "run.progress"
                if !self.proactive
                    && !self
                        .origin
                        .as_deref()
                        .is_some_and(|origin| origin.starts_with("auto:"))
                    && evt.payload.get("stage").and_then(|v| v.as_str()) == Some("preparing")
                    && evt.payload.get("announce").and_then(|v| v.as_bool()) == Some(true) =>
            {
                evt.payload
                    .get("message")
                    .and_then(|v| v.as_str())
                    .map(|message| message.chars().take(max_chars).collect())
            }
            "run.finished" => {
                let text = flatten_statements(&evt.payload, max_chars);
                // 沉默约定（IM silence）：模型宣告无话可说 → None（不投递），
                // 所有直调方（spawn_reply / rss / video 插件）统一免发送。
                if text.trim().is_empty() {
                    None
                } else {
                    Some(text)
                }
            }
            "run.error" => {
                let msg = evt
                    .payload
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("运行失败");
                // 消息自带句式前缀（【报告】/【警告】等）时不再包裹——
                // emit_run_error 的调用方文案已按语言纪律定稿，二次包裹会产生
                // 「【警告】【报告】…」双层前缀（部署实测）
                let already =
                    msg.starts_with('【') && msg.chars().skip(1).take(4).any(|c| c == '】');
                let text = if already {
                    msg.to_string()
                } else {
                    format!("【警告】{msg}")
                };
                Some(text.chars().take(max_chars).collect())
            }
            // 工具预算熔断内联提示（agent-budget-audit 3.2）：预算耗尽的首次拦截
            // 内联一条警告（用户感知「为什么停了」）；后续同轮再拦截不重复推——
            // 模型收束前可能连续多次尝试，逐条推送会刷屏。
            "tool.budget" => {
                let reason = evt
                    .payload
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("工具调用预算已耗尽");
                let key = format!("budget-notified:{}", evt.session_id);
                if self.core.consume_once_flag(&key) {
                    Some(
                        format!("【警告】{reason}")
                            .chars()
                            .take(max_chars)
                            .collect(),
                    )
                } else {
                    None
                }
            }
            // steering 回执（capability-parity 3.4）：独立事件形态（非收束），
            // 回帖任务投递其 message 后继续等被引导轮次的收束——不触发排空。
            "session.steering_receipt" => evt
                .payload
                .get("message")
                .and_then(|v| v.as_str())
                .map(|m| m.chars().take(max_chars).collect()),
            // 计划待审批（spec plan-mode 跨端呈现）：文本摘要 + 快捷审批指引。
            // 各 IM 适配器把本回复推回通道，即完成「推送文本摘要 + 快捷审批回复方式」
            "plan.pending" => {
                let count = evt
                    .payload
                    .get("count")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let items = self.core.plan_list(&self.session_id);
                let mut lines = vec![format!("📋 计划待审批（{count} 条）：")];
                for (i, it) in items.iter().take(8).enumerate() {
                    let target: String = it.target.chars().take(60).collect();
                    lines.push(format!("{}. [{}] {} {}", i + 1, it.action, it.tool, target));
                }
                if items.len() > 8 {
                    lines.push(format!("… 共 {} 条", items.len()));
                }
                lines.push("回复「plan:yes」批准执行，「plan:no」拒绝保留".into());
                Some(lines.join("\n").chars().take(max_chars).collect())
            }
            // 审批单待裁决（approval-ergonomics 跨端呈现）：与 plan.pending 同位。
            // 推单号 + 命令摘要 + 裁决用法;单号支持前缀匹配（完整 8 位或其唯一前缀）。
            // 通道裁决只走 once 档（设计决策:档位在文本界面无法可靠表达,升档去控制台）。
            "approval.required" => {
                let id = evt
                    .payload
                    .get("approvalId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let cmd = evt
                    .payload
                    .get("command")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let wait = self.core.config().security.approval_wait_secs;
                let cmd_short: String = cmd.chars().take(120).collect();
                let mut lines = vec![
                    format!("⛔ 审批请求（单号 {id}）："),
                    cmd_short,
                    format!("{wait} 秒内回复 ok:{id} 批准 / no:{id} 拒绝，或到控制台裁决"),
                ];
                if cmd.len() > 120 {
                    lines.insert(2, "…（命令已截断）".into());
                }
                Some(lines.join("\n").chars().take(max_chars).collect())
            }
            "plan.applied" => {
                let ok = evt
                    .payload
                    .get("ok")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let target = evt
                    .payload
                    .get("target")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                Some(format!(
                    "{} 计划条目已执行：{target}",
                    if ok { "✅" } else { "❌" }
                ))
            }
            _ => None,
        }
    }

    /// 执行本轮；仅使用冻结作用域，正常返回或任务中止均不写全局侧栏。
    pub(crate) async fn run(self, text: &str) {
        Box::pin(self.run_guarded(text, || Ok(()))).await;
    }

    /// 自动来源在取得会话运行锁后重新判定开关，避免排队期间关闭后仍落库 / 推理。
    pub(crate) async fn run_guarded(
        self,
        text: &str,
        check: impl Fn() -> anyhow::Result<()> + Send + Sync,
    ) {
        let check_current = || -> anyhow::Result<()> {
            self.check_binding()?;
            check()
        };
        if let Err(error) = check_current() {
            self.core
                .emit_run_error(&self.session_id, &format!("通道输入未接纳：{error}"));
            self.round_done
                .store(true, std::sync::atomic::Ordering::Release);
            return;
        }
        // 主动回复降档（im-proactive-scope）：漏斗放行的插话轮次按 Chat 档执行
        // （工具白名单清空，提示层同步注入「仅聊天」边界）。群友间闲聊经主动
        // 插话进入轮次，不应被当作工作指令执行工具；需要干活由 @ 点名触发。
        let scope = if self.proactive {
            exm_core::types::ToolScope::Chat
        } else {
            self.scope
        };
        // 聊天流预览回写（列表展示最新一条；失败不影响执行）
        if let Some((ch_id, chat_key)) = &self.flow {
            let _ = self.core.touch_flow_message(ch_id, chat_key, text.trim());
        }
        // 计划/审批快捷指令（plan-mode / approval-ergonomics）：plan:yes / plan:no /
        // ok:<单号> / no:<单号> 直达裁决，不进模型轮次。
        // 适配器已在 begin 前调用 quick_directive_reply 直发回帖；这里保留同一入口
        // 兜底（非适配器调用方 / 旧路径），行为与直发一致。
        if let Some(reply) = Box::pin(quick_directive_reply_checked(
            &self.core,
            Some(&self.session_id),
            self.external_id.as_deref(),
            text,
            &check_current,
        ))
        .await
        {
            self.core.emit_run_error(&self.session_id, &reply);
            self.round_done
                .store(true, std::sync::atomic::Ordering::Release);
            return;
        }
        // steering 分流（capability-parity 3.4 / session-steering spec）：会话已有
        // 运行中轮次时，普通文本不取消、不排队开新轮——立即作为当前任务的
        // steering 暂存，在安全检查点被消费（工具动作继续到检查点，绝不打断）。
        // 入口立即回执（不等运行完成，通道入口不同步等待）；运行方在下一处
        // 检查点合并/引导。空闲（Idle）或收尾窗口（Closed→Idle）回落普通轮次。
        // 注意：必须在获取会话运行锁之前分流，否则会排队等锁退化为
        // 「同步等待当前运行完成」——spec 明确禁止的旧语义。
        // 仅人工消息 steering：系统自动来源（auto:*，如主动观看）保持锁排队——
        // 机器任务的执行时机归其触发器管理，把自动任务并进人类正在跑的轮次
        // 既污染用户上下文，也绕过触发器自身的开关/预算闸门。
        let human_input = self
            .origin
            .as_deref()
            .is_none_or(|o| !o.starts_with("auto:"));
        let input_context = match self.instruction_context() {
            Ok(context) => context,
            Err(error) => {
                self.core
                    .emit_run_error(&self.session_id, &format!("指令输入未接纳：{error}"));
                self.round_done
                    .store(true, std::sync::atomic::Ordering::Release);
                return;
            }
        };
        if human_input {
            let admission = match &input_context {
                Some(context) => {
                    self.core
                        .admit_user_steering(context, text, self.origin.as_deref())
                }
                None => self
                    .core
                    .admit_steering(&self.session_id, text, self.origin.as_deref()),
            };
            match admission {
                Ok(exm_core::SteeringAdmission::Running) => {
                    // steering-only 轮次：自己没有执行，round_done 不置位；回帖任务
                    // 的退出条件切换为「被引导轮次的收束事件」（见 reply.rs）。
                    self.steering_only
                        .store(true, std::sync::atomic::Ordering::Release);
                    // steering 回执（「回执不冒充完成」）：已接收、正在引导——不是答案。
                    // 用独立事件形态 session.steering_receipt（广播 + 落事件库，
                    // WS/刷新可回放——capability-parity 3.5/3.6 的事件恢复口径），
                    // 不借 run.error：收束事件会驱动回帖任务排空退出，回执若伪装
                    // 收束形态会让任务在被引导轮次收束前提前退出（答复丢失）。
                    self.core.emit_session_event(
                        &self.session_id,
                        "session.steering_receipt",
                        serde_json::json!({
                            "status": "steering_accepted",
                            "message": "【报告】已接收：当前任务运行中，本消息将在安全检查点作为 steering 引导当前任务（不取消、不等待）。如需排队为后续独立任务请用 /queue <指令>。",
                        }),
                    );
                    return;
                }
                Ok(exm_core::SteeringAdmission::Idle) => {}
                Err(e) => {
                    // QueueFull / 落库失败等：如实回执，不静默吞也不打断运行。
                    // 回执经 run.error（终端错误形态）后置位 round_done：
                    // 本轮确实没有执行可等，回帖任务凭「收束 + round_done」
                    // 正常排空退出（与预算闸门短路路径同构）。
                    self.core.emit_run_error(
                        &self.session_id,
                        &format!("【警告】steering 受理失败：{e}"),
                    );
                    self.round_done
                        .store(true, std::sync::atomic::Ordering::Release);
                    return;
                }
            }
        }
        // 周期 token 配额（外部来源会话）：耗尽即拒绝新轮次并经 run.error 回帖提示；
        // 组内派发会话无来源登记，天然不受限（设计 D10）
        let limits = self.core.config().limits.clone();
        if limits.enabled && limits.quota_tokens > 0 {
            if let Some((_subject, _role)) = self.core.session_origin(&self.session_id) {
                let used = self.core.session_tokens_estimate(&self.session_id);
                if used >= limits.quota_tokens {
                    self.core.emit_run_error(
                        &self.session_id,
                        &format!(
                            "【报告】周期 token 配额已耗尽（已用 {used} / 上限 {}）：本轮拒绝执行，请联系管理员调整配额。",
                            limits.quota_tokens
                        ),
                    );
                    self.round_done
                        .store(true, std::sync::atomic::Ordering::Release);
                    return;
                }
            }
        }
        let _ = limits;
        let execute = Box::pin(self.core.chat_scoped_origin_guarded(
            &self.session_id,
            text,
            scope,
            self.origin.as_deref(),
            &check_current,
        ));
        let result = if let Some(context) = &input_context {
            exm_core::instruction_memory::with_input_authority(
                &self.core.store,
                context,
                text,
                execute,
            )
            .await
            .and_then(|result| result)
        } else {
            execute.await
        };
        if let Err(e) = result {
            eprintln!("[channel:{}] 执行失败：{e}", self.session_id);
        }
        // 本轮执行完成（含失败路径）：回帖任务据此在「无收束事件」的异常路径
        //（如预算闸门 bail!）下也能退出（轮询 round_done + 排空广播，见 spawn_reply）。
        self.round_done
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

/// 审批快捷指令解析（approval-ergonomics）：`ok:<单号>` / `no:<单号>`。
/// 单号 = 8 位审批单 id（approval.required 推送文本所带）。返回 (是否批准, 单号)。
/// 大小写不敏感；单号非空即受理（不存在/已处理在裁决点报告,不在解析点挡）。
pub(crate) fn parse_approval_directive(text: &str) -> Option<(bool, String)> {
    let lower = text.trim().to_lowercase();
    let (approve, rest) = lower
        .strip_prefix("ok:")
        .map(|r| (true, r))
        .or_else(|| lower.strip_prefix("no:").map(|r| (false, r)))?;
    let id = rest.trim();
    if id.is_empty() {
        return None;
    }
    Some((approve, id.to_string()))
}

/// 是否快捷裁决指令（plan:yes / plan:no / ok:<单号> / no:<单号>）。
/// 适配器用它在建会话/回帖任务前分流，避免为裁决消息启动模型轮次。
pub(crate) fn is_quick_directive(text: &str) -> bool {
    let t = text.trim();
    t == "plan:yes" || t == "plan:no" || parse_approval_directive(t).is_some()
}

/// 快捷指令直裁（plan-mode / approval-ergonomics 跨端审批）：
/// `plan:yes` / `plan:no` / `ok:<单号>` / `no:<单号>` 直达裁决，不进模型轮次。
/// 返回 Some(回帖文本) = 已处理；None = 非指令。
///
/// 适配器应在 `ChannelRun::begin` / `spawn_reply` 之前调用：同一会话可能仍有
/// 原轮次在跑（审批等待中），再建一个回帖任务会与原任务争抢同一事件流——
/// 裁决回帖被重复投递，且原任务提前退出会吞掉原轮最终答复。
pub(crate) async fn quick_directive_inbound(
    core: &std::sync::Arc<exm_core::Core>,
    ch: &Channel,
    chat_key: &str,
    destination: Option<&InboundMediaDestination>,
    external_id: Option<&str>,
    text: &str,
) -> Option<String> {
    if !is_quick_directive(text) {
        return None;
    }
    let Some(input) = destination.filter(|input| input.matches_input(core, &ch.id, chat_key, None))
    else {
        return Some("【报告】原输入绑定不可核验；未裁决审批或跟随新流。".into());
    };
    let Some(session) = input.original_session() else {
        return Some("【报告】原输入未绑定会话；未查询或裁决其他会话的审批。".into());
    };
    let current = || -> anyhow::Result<()> {
        anyhow::ensure!(
            input.matches_input(core, &ch.id, chat_key, Some(&session.id)),
            "原裁决输入绑定已失效，不交付旧结果或继续回放"
        );
        Ok(())
    };
    let result = Box::pin(quick_directive_reply_checked(
        core,
        Some(&session.id),
        external_id,
        text,
        &current,
    ))
    .await;
    if current().is_err() {
        return Some(
            "【报告】原裁决输入绑定已失效；已开始动作的真实回执保留在原会话，不跟随新流。".into(),
        );
    }
    result
}

async fn quick_directive_reply_checked(
    core: &std::sync::Arc<exm_core::Core>,
    session_id: Option<&str>,
    external_id: Option<&str>,
    text: &str,
    check: &(dyn Fn() -> anyhow::Result<()> + Send + Sync),
) -> Option<String> {
    let trimmed = text.trim();
    if !is_quick_directive(trimmed) {
        return None;
    }
    if check().is_err() {
        return Some("【报告】原裁决输入绑定已失效，未开始执行。".into());
    }
    let caller = external_id.filter(|id| !id.trim().is_empty());
    let Some(caller) = caller else {
        return Some("【报告】裁决缺少可核验发送者，未执行。".into());
    };
    // 计划快捷审批（spec plan-mode 跨端审批）：无待审清单时提示当前状态
    // 权限（im-command-auth）：计划批准 = 回放整份写操作清单，与审批单裁决同级——
    // 仅会话来源用户本人或跨通道 admins 可裁。群聊流是共享会话，任何成员
    // plan:yes 都能触发执行 = 越权执行写操作。非授权者给拒绝回执（指令
    // 显式可辨，不适用静默——用户知道自己在发指令）。
    if trimmed == "plan:yes" || trimmed == "plan:no" {
        let approve = trimmed == "plan:yes";
        let Some(session_id) = session_id else {
            return Some("【报告】当前无待审批计划（清单为空或已处理）。".into());
        };
        if core.plan_list(session_id).is_empty() {
            return Some("【报告】当前无待审批计划（清单为空或已处理）。".into());
        }
        let origin_user = core
            .session_origin(session_id)
            .map(|(ext, _)| ext)
            .unwrap_or_default();
        let is_admin = !caller.is_empty()
            && super::channels::load_channels(core)
                .iter()
                .any(|c| c.admins.iter().any(|a| a.trim() == caller));
        if origin_user != caller && !is_admin {
            return Some(
                "【报告】计划裁决被拒绝：发送者无权批准/拒绝该会话的计划（仅发起用户或管理员）。"
                    .to_string(),
            );
        }
        if approve {
            let plan_current = || -> anyhow::Result<()> {
                check()?;
                let origin = core
                    .session_origin(session_id)
                    .map(|(external, _)| external)
                    .unwrap_or_default();
                let admin = super::channels::load_channels(core)
                    .iter()
                    .any(|channel| channel.admins.iter().any(|id| id.trim() == caller));
                anyhow::ensure!(
                    origin == caller || admin,
                    "原计划裁决者已失权，不继续后续条目"
                );
                Ok(())
            };
            return Some(
                match Box::pin(core.plan_approve_guarded(session_id, &plan_current)).await {
                    Ok(rs) => {
                        let ok_n = rs.iter().filter(|(_, r)| r.ok).count();
                        let fail_n = rs.len() - ok_n;
                        format!("【报告】计划已批准并回放：{ok_n} 条成功，{fail_n} 条失败。")
                    }
                    Err(e) => format!("【警告】计划回放失败：{e}"),
                },
            );
        }
        core.plan_reject(session_id);
        return Some("【报告】计划已拒绝（清单保留，可继续修改后再次生成）。".into());
    }
    // 审批快捷裁决（approval-ergonomics 跨端审批）：单号支持前缀匹配
    //（完整 8 位或唯一前缀）。权限口径：审批单 origin 用户本人，或任一通道
    // admins 命中（判权跟人走，跨通道）。通道裁决只走 once 档（档位在文本
    // 界面无法可靠表达，升档去控制台）。
    let (approve, id_input) = parse_approval_directive(trimmed)?;
    let Some(session_id) = session_id else {
        return Some("【报告】原输入未绑定会话，未查询审批。".into());
    };
    let pendings = match core.approval_list(Some("pending"), 500) {
        Ok(pendings) => pendings,
        Err(_) => return Some("【报告】待审单读取失败；未把读取失败解释为无审批，未执行。".into()),
    };
    let is_admin = super::channels::load_channels(core)
        .iter()
        .any(|channel| channel.admins.iter().any(|admin| admin.trim() == caller));
    let hits: Vec<exm_core::types::ApprovalRequest> = pendings
        .into_iter()
        .filter(|a| {
            a.session_id == session_id
                && (is_admin || a.origin_user.as_deref() == Some(caller))
                && a.id.starts_with(&id_input)
        })
        .collect();
    let ap = match hits.as_slice() {
        [one] => one.clone(),
        [] => return Some(format!("【报告】审批单 {id_input} 不存在或已处理。")),
        _ => {
            return Some(format!(
                "【报告】单号前缀 {} 命中 {} 张待审单（{}），请补全单号。",
                id_input,
                hits.len(),
                hits.iter()
                    .map(|a| a.id.as_str())
                    .collect::<Vec<_>>()
                    .join(" / ")
            ))
        }
    };
    let id = ap.id.clone();
    let is_origin_user = ap
        .origin_user
        .as_deref()
        .is_some_and(|u| !u.is_empty() && caller == u);
    if !is_origin_user && !is_admin {
        return Some(format!(
            "【报告】审批裁决被拒绝：发送者无权裁决审批单 {id}（仅发起用户或管理员）。"
        ));
    }
    let approval_current = || -> anyhow::Result<()> {
        check()?;
        let request = core
            .approval_get(&id)?
            .ok_or_else(|| anyhow::anyhow!("原审批单不可核验"))?;
        let admin = super::channels::load_channels(core).iter().any(|channel| {
            channel
                .admins
                .iter()
                .any(|external| external.trim() == caller)
        });
        anyhow::ensure!(
            request.session_id == session_id
                && (request.origin_user.as_deref() == Some(caller) || admin),
            "原审批单归属或裁决者权限已变化，不继续执行或交付结果"
        );
        Ok(())
    };
    Some(
        match Box::pin(core.approval_decide_scoped_guarded(
            &id,
            if approve {
                exm_core::types::ApprovalScope::Once { approve: true }
            } else {
                exm_core::types::ApprovalScope::Once { approve: false }
            },
            session_id,
            &approval_current,
        ))
        .await
        {
            Ok(r) => {
                let head = match r.status.as_str() {
                    "executed" => "已执行",
                    "approved" => "已批准（不代表已执行或发送）",
                    "denied" => "已拒绝",
                    "failed" => "执行失败",
                    _ => "尚未确认执行终态",
                };
                let detail = exm_core::tools::redact_str(r.result.as_deref().unwrap_or(""));
                let note: String = detail.chars().take(300).collect();
                format!("【报告】审批单 {id} {head}。{note}")
            }
            Err(e) => format!("【警告】审批单 {id} 裁决失败：{e}"),
        },
    )
}

/// 通道缺省绑定目标：默认单智能体 machina；不存在时取任意首个单智能体；都无则回落组模式
pub(crate) fn default_single_id(core: &exm_core::Core) -> String {
    if core.registry().single("machina").is_some() {
        return "machina".into();
    }
    core.registry()
        .list_singles()
        .first()
        .map(|d| d.identifier.clone())
        .unwrap_or_default()
}

/// 挂本轮回帖任务：订阅运行事件，收束即用 `send` 把文本发回原会话（发完或流断即退出）。
/// 各适配器只需给出发送闭包（平台 API 差异全部封在这里面）。
/// 媒体产物条目（run.finished artifacts → 平台投递）
#[derive(Debug, Clone)]
pub(crate) struct MediaItem {
    /// image | file | voice
    pub kind: String,
    /// 绝对路径（spawn_reply 已从工作区相对路径解析）
    pub path: std::path::PathBuf,
    pub caption: String,
}

/// 审批推送的富消息钩子载荷（approval-ergonomics 平台交互）：文本摘要 + 审批单号。
/// 平台适配器可据此附加原生交互控件（如 QQ 官方机器人按钮）；钩子返回 false
/// 表示富消息发送失败，调用方回落普通文本（审批单不丢）。
pub(crate) struct ApprovalPrompt {
    pub approval_id: String,
    pub text: String,
}

/// 审批富消息发送钩子：返回是否已成功送达（false = 回落普通文本）。
pub(crate) type ApprovalHook = Box<
    dyn Fn(ApprovalPrompt) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>
        + Send,
>;

/// 媒体发送钩子（Box 化便于适配器侧多处克隆捕获）：返回是否已成功送达
///（false = 回落降级注记）。
pub(crate) type MediaHook = Box<
    dyn Fn(MediaItem) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> + Send,
>;
