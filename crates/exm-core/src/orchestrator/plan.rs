//! orchestrator/plan.rs —— 任务分解域（codebase-refactor 5.3 拆分）：
//! 规划提示组装、规划 LLM 调用（plan）、流式调用封装（call_orch_stream）。
//! 纯搬移：方法签名与实现零改动。

use super::*;

impl Orchestrator {
    pub(super) async fn plan(
        self: &Arc<Self>,
        session_id: &str,
        text: &str,
    ) -> anyhow::Result<OrchestratorPlan> {
        // 组感知：规划提示统一取组内主智能体的职责提示词；内置组即指挥体
        let primary = self.registry.primary().ok_or_else(|| {
            anyhow::anyhow!("当前组未设置主智能体（ exm group info 查看；用 agent_manage 或 exm agent create 创建）")
        })?;
        let mut system_prompt = self
            .registry
            .load_prompt(&primary.prompt_file)
            .unwrap_or_else(|_| {
                format!(
                    "# {}\n\n你是本组的主智能体，直接对接用户并调度组内个体。",
                    primary.name
                )
            });
        // 主智能体人格（用户面 SOUL）：智能体模式读 entities/agents/<id>/SOUL.md，组模式读组根 SOUL.md（热读取）
        let soul = if self.registry.single_mode() {
            self.registry
                .active_single()
                .and_then(|id| self.registry.single_persona(&id).ok())
        } else {
            self.registry.persona(&primary.identifier).ok()
        }
        .unwrap_or_else(|| LocalRegistry::DEFAULT_PERSONA.to_string());
        system_prompt.push_str(&format!("\n\n## SOUL（人格）\n{soul}"));
        if !self.registry.single_mode() {
            // 组模式：规划契约由系统统一追加，组提示词只负责人格与工作方式
            // （简洁人格提示词 + 该契约 = 指挥体能力；自定义组同口径）
            system_prompt.push_str(PLANNING_CONTRACT);
            system_prompt.push_str(&self.model_allocation_prompt());
            // IM 会话路由纪律（im-fast-path）：聊天输入绝大多数是闲聊/短问句，
            // 不值得拆解派发。部署实测反面案例：「@id 摸摸」被规划成 46 步
            // 工具探索轮（67s 延迟）——闲聊进了任务流水线纯属浪费。
            if is_im_session(session_id) {
                system_prompt.push_str("\n\n## IM 路由纪律（强制）\n本会话是即时通讯聊天：绝大多数输入是闲聊、短问句或一句话指令——一律 L0 直答（finalAnswer 即回复），几句话说完。\n只有用户明确要求「做某件事」（查资料/写代码/分析文件/多步任务等）且单次回答无法完成时才拆解 nodes 派发；派发是例外不是默认。\n不使用任何工具探索上下文：会话历史里有的信息直接用，没有就按常识答或说明缺什么。\n\n## IM 表达纪律（强制）\nfinalAnswer 就是送达聊天的消息本体，按聊天消息写：默认 1~5 句话直接回答；结论先行，不绕铺垫。\n禁止：状态播报前缀（▸/⚠/⛔）、多级标题、编号清单、「依据：1. 2. 3.」式分条罗列、置信度标注（P=0.x）、证据等级标注——聊天场景这些全是噪音。\n用户明确要求详细展开或生成长文时才可长回复，此时直接输出内容主体。");
            }
        }
        // Super Agent（实验性）：组模式同样受深度委托纪律约束——规划轮决定拆解与
        // 派发策略（并行拆独立子任务）/ L0 直答决定回复口径，两处都按「静默推进、
        // 按影响停、只在停机条件产出非空回复」执行
        if self.config_snapshot.read().experiments.super_agent {
            system_prompt.push_str("\n\n");
            system_prompt.push_str(crate::autonomy::SUPER_AGENT_DISCIPLINE);
        }
        let registry_brief = self
            .registry
            .units()
            .iter()
            .map(|d| format!("- {}（{}）：{}", d.identifier, d.name, d.description))
            .collect::<Vec<_>>()
            .join("\n");
        // 清单为空时不渲染该段（智能体模式不宣传派发能力，也不否认——交由模型自主判断）
        let registry_section = if registry_brief.is_empty() {
            String::new()
        } else {
            format!("## 当前可调度子个体\n{registry_brief}\n\n")
        };

        // 技能候选按本轮任务意图与触发标签筛选；完整正文仅按具体节点预算注入。
        // 技能来源被用户在本会话禁用：规划提示里不再出现技能目录——否则指挥体仍会
        // 看到并规划出依赖技能的派发（capability-parity 6.3；与派发路径 matched_skills 同闸）
        let skills_disabled = self
            .tools
            .context_source_disabled(session_id, crate::context_files::SourceKind::Skills);
        let skill_brief = match if skills_disabled { Ok(Vec::new()) } else {
            crate::skill_selection::skills_for_session(&self.registry, &self.store, Some(session_id))
        } {
            Ok(sk) if !sk.is_empty() => {
                let applicable = sk.into_iter().filter(|skill| skill.applies_to(&primary.identifier)).collect::<Vec<_>>();
                let candidates = crate::skill_selection::candidate_brief(&applicable, text);
                if candidates.is_empty() {
                    "## 技能沉淀\n完成任务后若形成可复用流程且本会话有真实成功证据，用 skill_manage 提议为技能候选并附上 evidence（工具结果末尾〔回执 …〕的标识或工作区内文件路径）；候选经用户确认后才生效，没有证据的自述会被拒绝（id 稳定、触发词具体、指令可执行）。\n".to_string()
                } else {
                    format!(
                        "## 相关技能候选（完整正文按节点预算注入）\n{candidates}\n\n技能维护：完成任务后若形成可复用流程**且本会话有真实成功证据**，用 skill_manage 提议为技能候选并附上证据（工具结果末尾〔回执 …〕的标识或工作区内文件路径）；候选经用户确认后才生效，没有证据的自述会被拒绝（触发词要具体、指令可执行）。\n"
                    )
                }
            }
            _ => "## 技能沉淀\n完成任务后若形成可复用流程且本会话有真实成功证据，用 skill_manage 提议为技能候选并附上 evidence（工具结果末尾〔回执 …〕的标识或工作区内文件路径）；候选经用户确认后才生效，没有证据的自述会被拒绝（id 稳定、触发词具体、指令可执行）。\n".to_string(),
        };

        // 链路模板清单（数据驱动）：与注册表一样注入规划提示，编成变化无需改代码
        let playbook_brief = match self.registry.load_playbooks() {
            Ok(pbs) if !pbs.is_empty() => {
                let lines = pbs
                    .iter()
                    .map(|p| {
                        format!(
                            "- {} {}：{}（触发：{}）",
                            p.id,
                            p.name,
                            p.description,
                            if p.trigger_signals.is_empty() {
                                "—".to_string()
                            } else {
                                p.trigger_signals.join("、")
                            }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                format!("## 可用链路模板\n{lines}\n")
            }
            _ => String::new(),
        };

        // 协议层（数据驱动，protocol/README.md）：常驻目录 + 命中触发词的协议全文按需注入
        let protocol_block = match self.registry.load_protocols() {
            Ok(ps) => protocol_plan_block(&ps, text),
            Err(_) => String::new(),
        };

        // ---- 记忆召回（docs/08 §5）：注入历史记忆与个体可靠性统计 ----
        // 记忆来源被用户在本会话禁用则不召回（含深层记忆关闭时的 memory.md 文件记忆
        // 回落——两者都是「记忆」来源；capability-parity 6.3）。模型主动调用 memory_recall
        // 工具是显式工具行为，不在此列。
        let mut memory_block = String::new();
        // 记忆命名空间：默认同组共享；通道开启隔离时会话带独立分区键
        let memory_disabled = self
            .tools
            .context_source_disabled(session_id, crate::context_files::SourceKind::Memory);
        if memory_disabled {
            memory_block = String::new();
        } else if self.memory_enabled {
            let embedding = self.embed_query(text).await;
            // 主智能体也只是原会话成员：保留它自己的私有记忆，但不能以None
            // 或管理scope借到其他个体。与工具/直连/派发共用成员及冻结归属检查。
            let graph_context = self
                .tools
                .memory_context(&primary.identifier, session_id)
                .ok();
            if let Some(context) = graph_context {
                let learning_visible = |entry: &crate::memory::MemoryEntry| {
                    crate::skill_selection::visible_memory_in_session(
                        &self.store,
                        &self.registry,
                        entry,
                        session_id,
                        &primary.identifier,
                    )
                };
                if let Ok(recalled) = self.memory.graph_recall_with_model_checked(
                    &context,
                    text,
                    self.memory_recall_limit.clamp(1, 32),
                    embedding.as_ref().map(|(m, v)| (m.as_str(), v.as_slice())),
                    chrono::Utc::now().timestamp_millis().max(1) as u64,
                    crate::memory::graph::GraphQueryLimits::default(),
                    &learning_visible,
                ) {
                    memory_block = recalled.prompt_block(8000);
                    self.emit(
                        session_id,
                        "memory.recall",
                        serde_json::json!({
                            "query": text,
                            "sourceOnly": recalled.graph.source_only,
                            "sourceOnlyReason": recalled.source_only_reason,
                            "paths": recalled.graph.paths,
                            "truncated": recalled.graph.truncated,
                            "hits": recalled.hits.iter().map(|h| serde_json::json!({
                                "id": h.entry.id,
                                "version": h.entry.version_label(),
                                "kind": h.entry.kind.key(),
                                "title": h.entry.title,
                                "score": h.score,
                                "reasons": h.reasons,
                            })).collect::<Vec<_>>()
                        }),
                    );
                }
            }
        } else {
            // 深层记忆关闭：回落 memory.md 文件记忆（文件记忆模式）；隔离档读独立文件
            let md_path = self.memory_md_path_for(session_id);
            if let Ok(md) = std::fs::read_to_string(&md_path) {
                let trimmed: String = md.chars().take(8000).collect();
                if !trimmed.trim().is_empty() {
                    memory_block = format!("## Memory (memory.md)\n{trimmed}\n\n");
                }
            }
        }
        let stats_block = match self.memory.agent_stats(12) {
            Ok(stats) if !stats.is_empty() => {
                let lines = stats
                    .iter()
                    .map(|s| {
                        format!(
                            "- {}：执行 {} 次，完成 {}，受阻 {}，失败 {}，平均置信度 {:.2}",
                            s.agent_id, s.runs, s.done, s.blocked, s.failed, s.avg_confidence
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                format!("## 个体可靠性统计（历史反馈，用于选路参考）\n{lines}\n")
            }
            _ => String::new(),
        };

        // 会话上下文（多轮记忆）：滚动摘要（压缩后的更早历史）+ 最近窗口原文。
        // 滚动摘要属于「会话检索」来源，禁用后不注入；最近窗口是会话历史本身
        // （不是独立来源，context_sources 同口径），始终在场。
        let (chain, target) = self
            .resolve_business_chain(
                &primary,
                crate::model_routing::ModelPurpose::Planning,
                text,
                session_id,
                None,
            )
            .await?;
        let mut context = RequestContext::default();
        let pruning_history = context
            .begin(
                self,
                &primary,
                session_id,
                text,
                HistoryMode::Planning,
                &target,
            )
            .await?;

        // 输入框定：IM 会话用群聊口径（生产实测：任务框定会让模型把每条命中的
        // 群聊消息当成「用户对我下的指令」，回复像应答机而非参与群聊；群聊
        // 语境下模型是「群里的一员看到发言」，回复是插话不是复命）
        let input_frame = if is_im_session(session_id) {
            format!("本轮群聊发言：{text}")
        } else {
            format!("用户任务输入：{text}")
        };
        let mut user_msg = ChatMessage::user(format!(
            "{input_frame}\n\n【要求】按 OrchestratorPlan 契约输出 JSON。nodes 中的 agentIdentifier 必须来自上方可调度清单。"
        ));
        if let Some(context) =
            crate::command_extensions::take_skill_context(session_id, &primary.identifier)
        {
            user_msg.content.push_str("\n\n");
            user_msg.content.push_str(&context);
        }
        // 多模态输入：本轮附带的图片（data URL）。生效模型未标记视觉能力时，
        // 走「视觉转述」模型把图片转成文字描述注入；未配置转述且明确无视觉 → 丢弃并说明。
        let images = crate::image_stash::take(session_id);
        match self.relay_images(&images, &chain).await? {
            Some(desc) => {
                let note = format!(
                    "\n\n以下是用户图片的视觉转述（背景资料，仅供你了解图片内容）：\n{desc}\n要求：像亲眼看过图片一样自然回应；不得把上面的转述文字抄进回复，不得提及「转述/转写/识图/图片描述」，不得逐条罗列图片细节。"
                );
                user_msg.content.push_str(&note);
            }
            None => {
                let vision = chain
                    .candidates
                    .first()
                    .and_then(|(pid, _, model)| self.model_pool.capability(pid, model, true));
                if vision == Some(false) && !images.is_empty() {
                    user_msg.content.push_str(
                        "\n\n（用户随本轮附带了图片，但当前模型不支持视觉且未配置视觉转述模型，图片已忽略。）",
                    );
                } else {
                    user_msg.images = images;
                }
            }
        }
        use request_context::OptionalBlock;
        let mut system = format!("{system_prompt}\n\n{registry_section}");
        context.append(&mut system, OptionalBlock::Skills, &skill_brief);
        system.push_str(&playbook_brief);
        system.push_str(&protocol_block);
        context.append(&mut system, OptionalBlock::Stats, &stats_block);
        context.append(&mut system, OptionalBlock::Memory, &memory_block);
        let mut messages = vec![ChatMessage::system(system)];
        messages.extend(pruning_history);
        messages.push(user_msg);

        // 轮次模式（思考模式）：direct = 强制 L0 直答；full = 强制拆解派发。提示注入 + 校验双保险
        let forced_mode = take_session_mode(session_id);
        if let Some(mode) = &forced_mode {
            let line = match mode.as_str() {
                "direct" => "【本轮模式：直答】routeLevel 必须为 \"L0\"，nodes 必须为空数组，答案完整写入 finalAnswer。",
                _ => "【本轮模式：集群】除非智能体模式，routeLevel 不得为 \"L0\"：必须拆解为可派发的 nodes（至少一个节点）。",
            };
            if let Some(last) = messages.last_mut() {
                last.content.push_str(&format!("\n\n{line}"));
            }
        }

        let mut last_err = String::new();
        for _attempt in 0..3 {
            // 规划阶段：输出为内部协议 JSON，不进可见输出区（改道思维轨收起栏）
            let output = self
                .call_orch_stream_with_chain(session_id, &messages, false, &chain, &mut context)
                .await?;
            match parse::parse_plan(&output) {
                Ok(plan) => {
                    let unknown: Vec<String> = plan
                        .nodes
                        .iter()
                        .filter(|n| self.registry.get(&n.agent_identifier).is_none())
                        .map(|n| n.agent_identifier.clone())
                        .collect();
                    let mode_violation = match forced_mode.as_deref() {
                        Some("direct") => {
                            !(matches!(plan.route_level, RouteLevel::L0) || plan.nodes.is_empty())
                        }
                        Some("full") => {
                            matches!(plan.route_level, RouteLevel::L0)
                                && plan.nodes.is_empty()
                                && !self.registry.single_mode()
                        }
                        _ => false,
                    };
                    if mode_violation {
                        last_err = "计划违反本轮模式约束（direct = 仅 L0 直答 / full = 必须派发），请重新规划".into();
                    } else if unknown.is_empty() {
                        let invalid = plan.nodes.iter().find_map(|node| {
                            let selection = node.model_selection.as_ref()?;
                            let def = self.registry.get(&node.agent_identifier)?;
                            self.validate_model_selection(&def, selection)
                                .err()
                                .map(|e| e.to_string())
                        });
                        if let Some(error) = invalid {
                            last_err = error;
                        } else {
                            return Ok(plan);
                        }
                    } else {
                        last_err =
                            format!("以下 agentIdentifier 不在注册表：{}", unknown.join("、"));
                    }
                }
                Err(e) => last_err = e,
            }
            messages.push(ChatMessage::assistant(output));
            messages.push(ChatMessage::user(format!(
                "【警告】计划未通过校验：{last_err}\n【要求】修正后仅输出 OrchestratorPlan JSON。"
            )));
        }
        anyhow::bail!("指挥体计划连续失败：{last_err}")
    }
    pub(super) async fn call_orch_stream(
        &self,
        session_id: &str,
        messages: &[ChatMessage],
        visible_tokens: bool,
    ) -> anyhow::Result<String> {
        // 回退链逐档尝试：失败且未发出任何 token 时切换下一档案并冷却失败者
        let primary = self
            .registry
            .primary()
            .ok_or_else(|| anyhow::anyhow!("当前交互目标没有主智能体"))?;
        let purpose = if visible_tokens {
            crate::model_routing::ModelPurpose::Summary
        } else {
            crate::model_routing::ModelPurpose::Planning
        };
        let task = messages.last().map(|m| m.content.as_str()).unwrap_or("");
        let chain = self
            .resolve_agent_chain(&primary, purpose, task, session_id, None)
            .await?;
        self.call_orch_stream_with_chain(
            session_id,
            messages,
            visible_tokens,
            &chain,
            &mut RequestContext::default(),
        )
        .await
    }

    async fn call_orch_stream_with_chain(
        &self,
        session_id: &str,
        messages: &[ChatMessage],
        visible_tokens: bool,
        chain: &ModelChain,
        context: &mut RequestContext,
    ) -> anyhow::Result<String> {
        let request_fence = crate::round_trace::ModelRequestFence::capture(session_id);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
        let primary = self
            .registry
            .primary()
            .ok_or_else(|| anyhow::anyhow!("当前目标没有主智能体"))?;
        let experiments = self.context_experiments();
        let managed = experiments.instruction_memory
            || experiments.context_pruning
            || crate::peer::current().is_some();
        let prepared = if managed {
            Some(
                context
                    .prepare_managed(
                        Some(self),
                        &self.tools,
                        Some(&primary.identifier),
                        session_id,
                        chain,
                        messages,
                        &[],
                        &experiments,
                    )
                    .await?,
            )
        } else {
            None
        };
        let validate = || -> anyhow::Result<()> {
            request_fence.check()?;
            self.tools.validate_context_policy_current()?;
            if let Some(request) = &prepared {
                request.validate(&self.tools)?;
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "原规划请求截止已到，不请求或交付迟到正文"
            );
            Ok(())
        };
        validate()?;
        if let Some(prepared) = &prepared {
            let (profile, provider, model) = chain
                .candidates
                .first()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("规划请求缺少明确模型"))?;
            let mut request = ChatRequest::new(model.clone(), prepared.messages.clone());
            request.max_tokens = Some(prepared.output);
            let response = if crate::peer::current().is_some() {
                crate::peer::chat_checked(provider.as_ref(), request, validate).await?
            } else {
                tokio::select! {
                    biased;
                    response = crate::provider::chat_single_attempt_checked(provider.as_ref(), request, deadline, 1024 * 1024, validate) => response?,
                    _ = crate::round_trace::wait_for_cancel(request_fence.cancellation()) => return Err(crate::round_trace::ModelRequestCancelled.into()),
                }
            };
            let model_reference = if profile.is_empty() {
                model.clone()
            } else {
                format!("{profile}/{model}")
            };
            self.tools.record_model_response_usage(
                session_id,
                response.prompt_tokens,
                response.completion_tokens,
                &model_reference,
            )?;
            validate()?;
            if visible_tokens {
                self.emit(
                    session_id,
                    "orchestrator.token",
                    serde_json::json!({"delta":response.content}),
                );
            }
            validate()?;
            return Ok(response.content);
        }
        let candidates = chain.candidates.clone();
        let mut last_err: Option<anyhow::Error> = None;
        'candidate: for candidate in candidates {
            validate()?;
            let prepared = context
                .prepare(
                    Some(self),
                    &self.tools,
                    session_id,
                    &candidate,
                    messages,
                    &[],
                )
                .await?;
            validate()?;
            let (pid, provider, model) = candidate;
            let mut req = ChatRequest::new(model.clone(), prepared.messages);
            req.max_tokens = prepared.output;
            req.key_hint = Some("__orch__".into());
            let (tx, mut rx) = unbounded_channel::<StreamDelta>();
            let req_clone = req.clone();
            let stream_provider = provider.clone();
            let stream_fence = request_fence.clone();
            let stream_tools = self.tools.clone();
            let usage_session = crate::context_pruning::execution::active_trace(session_id)
                .unwrap_or_else(|| session_id.into());
            let usage_model = if pid.is_empty() {
                model.clone()
            } else {
                format!("{pid}/{model}")
            };
            let stream_usage_model = usage_model.clone();
            let mut handle = tokio::spawn(async move {
                stream_fence.check()?;
                stream_tools.validate_context_policy_current()?;
                anyhow::ensure!(
                    tokio::time::Instant::now() < deadline,
                    "原规划流请求已过截止"
                );
                let response = stream_provider.stream(req_clone, tx).await?;
                // spawned流可能在宿主收流等待期间结束；真实回执由原worker先记账，
                // 不能等主任务join后才确认，亦不能借spawn丢失task-local改记到根会话。
                stream_tools.record_usage(
                    &usage_session,
                    response.prompt_tokens,
                    response.completion_tokens,
                    &stream_usage_model,
                )?;
                Ok::<_, anyhow::Error>(response)
            });
            struct AbortStream(tokio::task::AbortHandle);
            impl Drop for AbortStream {
                fn drop(&mut self) {
                    self.0.abort();
                }
            }
            let _abort = AbortStream(handle.abort_handle());

            let mut acc = String::new();
            // 收流 idle deadline（审计 错误处理 P1-1）：SSE 端点建连后不发帧不关流时
            // rx.recv() 永久阻塞 → run 永不收束 → run_lock 永久持有。帧间超过 180s
            // 无任何增量即判定僵死（正常端点两帧间隔远小于此；总时长上限由请求级
            // 600s 超时兜底）。超时后中断收流走回退链，流任务由 abort 收尾。
            let idle = std::time::Duration::from_secs(180);
            let mut idle_timeout = false;
            let mut emitted_delta = false;
            let observation: anyhow::Result<()> = async {
            loop {
                let delta = tokio::select! {
                    biased;
                    _ = crate::round_trace::wait_for_cancel(request_fence.cancellation()) => return Err(crate::round_trace::ModelRequestCancelled.into()),
                    delta = tokio::time::timeout_at((tokio::time::Instant::now() + idle).min(deadline), rx.recv()) => delta,
                };
                match delta {
                    Ok(Some(delta)) => match delta {
                        // 思维链单独成轨：渠道折叠呈现「思考」，不与回答混流
                        StreamDelta::Thinking(t) => {
                            validate()?;
                            emitted_delta = true;
                            // 思维增量随轮次留存（过程收起栏/落盘数据源）
                            crate::round_trace::push_thinking(session_id, &t);
                            self.emit(
                                session_id,
                                "orchestrator.thinking",
                                serde_json::json!({ "delta": t }),
                            );
                        }
                        StreamDelta::Text(t) => {
                            validate()?;
                            emitted_delta = true;
                            acc.push_str(&t);
                            // 规划阶段输出的是内部协议（OrchestratorPlan JSON），不是用户面文本：
                            // 改道思维轨（收起栏），可见输出区只保留收束阶段的用户面文本
                            let kind = if visible_tokens {
                                "orchestrator.token"
                            } else {
                                "orchestrator.thinking"
                            };
                            self.emit(session_id, kind, serde_json::json!({ "delta": t }));
                        }
                    },
                    // 流正常收尾（发送端 drop）：退出收流，等待任务终态
                    Ok(None) => break,
                    // 帧间超时：判定端点僵死——中断收流走回退链（任务由下方 abort 收尾）
                    Err(_) => {
                        idle_timeout = true;
                        anyhow::bail!("流式响应 {pid} 帧间超时（180s 无增量），判定端点僵死");
                    }
                }
            }
            Ok(())
            }.await;
            if let Err(error) = observation {
                let error = crate::round_trace::abort_model_worker(&mut handle, error).await;
                if error.is::<crate::tools::ModelUsageCommitUnconfirmed>() {
                    return Err(error);
                }
                validate()?;
                if !idle_timeout || emitted_delta {
                    return Err(error);
                }
                self.emit(
                    session_id,
                    "model.failover",
                    serde_json::json!({ "from": pid, "reason": "stream idle timeout" }),
                );
                self.failover
                    .cool(&pid, crate::provider::FAILOVER_COOLDOWN_SECS);
                last_err = Some(error);
                continue 'candidate;
            }
            let completion = tokio::select! {
                biased;
                completion = &mut handle => Ok(completion),
                _ = crate::round_trace::wait_for_cancel(request_fence.cancellation()) => Err(crate::round_trace::ModelRequestCancelled.into()),
                _ = tokio::time::sleep_until(deadline) => Err(anyhow::anyhow!("原规划流收束等待已过截止")),
            };
            let completion = match completion {
                Ok(completion) => completion,
                Err(error) => {
                    return Err(crate::round_trace::abort_model_worker(&mut handle, error).await)
                }
            };
            match completion {
                Ok(Ok(resp)) => {
                    self.failover.clear(&pid);
                    validate()?;
                    if acc.is_empty() && resp.content.is_empty() {
                        let fallback = tokio::select! {
                            biased;
                            response = crate::provider::chat_single_attempt_checked(provider.as_ref(), req, deadline, 1024 * 1024, validate) => response?,
                            _ = crate::round_trace::wait_for_cancel(request_fence.cancellation()) => return Err(crate::round_trace::ModelRequestCancelled.into()),
                        };
                        self.tools.record_model_response_usage(
                            session_id,
                            fallback.prompt_tokens,
                            fallback.completion_tokens,
                            &usage_model,
                        )?;
                        validate()?;
                        anyhow::ensure!(
                            !fallback.content.trim().is_empty(),
                            "模型返回空响应：{pid}/{model}"
                        );
                        self.emit(session_id,"model.used",serde_json::json!({"profile":pid,"model":model,"agentId":primary.identifier}));
                        validate()?;
                        if !fallback.reasoning.is_empty() {
                            crate::round_trace::push_thinking(session_id, &fallback.reasoning);
                            self.emit(
                                session_id,
                                "orchestrator.thinking",
                                serde_json::json!({ "delta": fallback.reasoning }),
                            );
                        }
                        // 非流式回退：内联 <think> 与协议正文按阶段分轨（不裸奔到可见输出）
                        for (is_think, part) in crate::provider::inline_think::route(
                            &mut (if resp.reasoning.is_empty()
                                && fallback.content.starts_with("<think>")
                            {
                                0u8
                            } else {
                                2u8
                            }),
                            &mut String::new(),
                            &fallback.content,
                        ) {
                            validate()?;
                            let kind = if is_think || !visible_tokens {
                                "orchestrator.thinking"
                            } else {
                                "orchestrator.token"
                            };
                            self.emit(session_id, kind, serde_json::json!({ "delta": part }));
                        }
                        validate()?;
                        return Ok(fallback.content);
                    }
                    self.emit(session_id,"model.used",serde_json::json!({"profile":pid,"model":model,"agentId":primary.identifier}));
                    validate()?;
                    return Ok(if resp.content.is_empty() {
                        acc
                    } else {
                        resp.content
                    });
                }
                Ok(Err(e)) => {
                    if e.is::<crate::tools::ModelUsageCommitUnconfirmed>() {
                        return Err(e);
                    }
                    validate()?;
                    if emitted_delta || e.to_string().contains("未配置 API Key") {
                        return Err(e);
                    }
                    self.failover
                        .cool(&pid, crate::provider::FAILOVER_COOLDOWN_SECS);
                    self.emit(
                        session_id,
                        "model.failover",
                        serde_json::json!({ "profile": pid, "error": e.to_string() }),
                    );
                    last_err = Some(e);
                }
                Err(e) => return Err(anyhow::anyhow!("流式任务失败: {e}")),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("没有可用的模型候选")))
    }
}
