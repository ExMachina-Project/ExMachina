//! 大历史、传统压缩、实际工具、steering 与冷宿主重开的请求验收。
use super::group_request_tests::{control, disable_optional_sources, scripted_host};
use super::*;
use crate::types::{ToolName, ToolScope};
use std::sync::atomic::{AtomicUsize, Ordering};

struct RecoveryScript {
    requests: Mutex<Vec<ChatRequest>>,
    business: AtomicUsize,
    resumed: bool,
    checkpoint: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
impl RecoveryScript {
    fn new(resumed: bool) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            business: AtomicUsize::new(0),
            resumed,
            checkpoint: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        }
    }
}
#[async_trait::async_trait]
impl LlmProvider for RecoveryScript {
    fn name(&self) -> &'static str {
        "isolated-instruction-recovery-loop"
    }
    async fn chat(&self, request: ChatRequest) -> Result<ChatResponse> {
        self.requests.lock().push(request.clone());
        if request.messages.first().is_some_and(|message| {
            message
                .content
                .starts_with(crate::compaction::COMPACTER_SYSTEM)
        }) {
            return Ok(ChatResponse {
                content: "HISTORICAL_SUMMARY_WITHOUT_CONSTRAINTS".into(),
                prompt_tokens: 8,
                completion_tokens: 3,
                ..Default::default()
            });
        }
        let mut calls = Vec::new();
        let content = if request.model == "summary-model" {
            let payload: serde_json::Value =
                serde_json::from_str(&request.messages.last().unwrap().content)?;
            let text = payload["text"].as_str().unwrap();
            json!([{"messageId":payload["messageId"],"sourceVersion":payload["sourceVersion"],
                "start":0,"end":text.chars().count(),"kind":if text.starts_with("Never") {"prohibition"} else {"acceptance"}}]).to_string()
        } else {
            let index = self.business.fetch_add(1, Ordering::SeqCst) + 1;
            if self.resumed {
                "Restored bounded task state has been inspected.".into()
            } else {
                anyhow::ensure!(index <= 3, "脚本只允许三次原业务请求");
                if index < 3 {
                    calls.push(ToolCall {
                        id: format!("recovery-read-{index}"),
                        name: "read".into(),
                        arguments: json!({"path":"observation.txt"}),
                    });
                }
                if index == 2 {
                    calls.push(ToolCall {
                        id: "recovery-checkpoint".into(),
                        name: "fixture__checkpoint".into(),
                        arguments: json!({}),
                    });
                }
                "Two bounded local observations will be retained.".into()
            }
        };
        Ok(ChatResponse {
            content,
            tool_calls: calls,
            prompt_tokens: 4,
            completion_tokens: 2,
            ..Default::default()
        })
    }
    async fn stream(
        &self,
        request: ChatRequest,
        tx: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> Result<ChatResponse> {
        let response = self.chat(request).await?;
        let _ = tx.send(StreamDelta::Text(response.content.clone()));
        Ok(response)
    }
}
struct RestartRoot(PathBuf);
impl Drop for RestartRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
#[cfg_attr(not(unix), ignore = "requires Unix durable instruction storage")]
async fn long_history_compaction_tools_steering_and_cold_reopen_preserve_constraints_and_explicit_task_end(
) {
    for enabled in [false, true] {
        let mut rig = Rig::new(enabled, Reply::Valid, AssignmentMode::Fixed);
        let mut definition = rig.core.registry.single(&rig.agent).unwrap();
        definition.tools = vec![ToolName::Read];
        definition.max_steps = Some(4);
        rig.core
            .registry
            .upsert_single(
                definition,
                Some("Read the isolated local observation.".into()),
            )
            .unwrap();
        disable_optional_sources(&rig.core, &rig.session.id);
        let context = rig.context();
        if enabled {
            control(
                &rig.core,
                &context,
                json!({"action":"begin_task","taskRef":"recovery-task"}),
            )
            .await;
        }
        let prohibition = "Never publish without explicit user approval.";
        let task = "Acceptance requires exactly 2 local observations.";
        let correction = "Acceptance also requires retaining both local observation receipts.";
        rig.input(prohibition);
        for index in 0..30 {
            for role in [MessageRole::User, MessageRole::Orchestrator] {
                rig.core
                    .store
                    .add_message(
                        &rig.session.id,
                        role,
                        None,
                        vec![Statement::report(format!(
                            "OLD_HISTORY_{index} {}",
                            "bounded synthetic background ".repeat(16)
                        ))],
                    )
                    .unwrap();
            }
        }
        let originals = rig.core.store.list_messages(&rig.session.id, 0).unwrap();
        std::fs::write(
            rig.root.join("project/observation.txt"),
            "ISOLATED_RECOVERY_OBSERVATION",
        )
        .unwrap();
        let script = Arc::new(RecoveryScript::new(false));
        rig.orchestrator = scripted_host(&rig.core, script.clone());
        rig.orchestrator
            .tools
            .set_session_scope(&rig.session.id, ToolScope::Tools);
        let checkpoint = script.clone();
        rig.orchestrator.tools.inject_session_tools(
            &rig.session.id,
            vec![(
                crate::config::CustomTool {
                    name: "fixture__checkpoint".into(),
                    description: "Isolated synchronization without external effects".into(),
                    parameters: json!({"type":"object","properties":{}}),
                    ..Default::default()
                },
                crate::tools::dynamic_exec(move |_, _, _| {
                    let checkpoint = checkpoint.clone();
                    async move {
                        checkpoint.checkpoint.notify_one();
                        checkpoint.release.notified().await;
                        Ok("ISOLATED_RECOVERY_CHECKPOINT".into())
                    }
                }),
            )],
        );
        let run = authority::with_input_authority(
            &rig.core.store,
            &context,
            task,
            rig.orchestrator.handle_user_message_scoped(
                &rig.session.id,
                task,
                ToolScope::Tools,
                None,
            ),
        );
        let steer = async {
            script.checkpoint.notified().await;
            assert_eq!(
                rig.core
                    .admit_user_steering(&context, correction, None)
                    .unwrap(),
                crate::SteeringAdmission::Running
            );
            script.release.notify_one();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            tokio::join!(run, steer)
        })
        .await
        .unwrap();
        result.unwrap().unwrap();
        rig.orchestrator.tools.clear_session_tools(&rig.session.id);
        let stored = rig
            .core
            .store
            .get_session(&rig.session.id)
            .unwrap()
            .unwrap();
        assert_eq!(
            stored.rolling_summary.as_deref(),
            Some("HISTORICAL_SUMMARY_WITHOUT_CONSTRAINTS")
        );
        assert!(stored.summary_cursor.is_some() && stored.summary_upto.unwrap() > 0);
        let after = rig.core.store.list_messages(&rig.session.id, 0).unwrap();
        assert_eq!(
            crate::context_pruning::digest(&&after[..originals.len()]).unwrap(),
            crate::context_pruning::digest(&originals).unwrap()
        );
        {
            let requests = script.requests.lock();
            let compactions: Vec<_> = requests
                .iter()
                .filter(|request| {
                    request.messages.first().is_some_and(|message| {
                        message
                            .content
                            .starts_with(crate::compaction::COMPACTER_SYSTEM)
                    })
                })
                .collect();
            assert_eq!(compactions.len(), 1);
            assert!(compactions[0]
                .messages
                .iter()
                .any(|message| message.content.contains("OLD_HISTORY_0")
                    && message.content.contains(prohibition)));
            let business: Vec<_> = requests
                .iter()
                .filter(|request| request.model == "business-model")
                .collect();
            assert_eq!(business.len(), 3);
            for (index, request) in business.iter().enumerate() {
                assert!(request.messages.iter().any(|message| message
                    .content
                    .contains("HISTORICAL_SUMMARY_WITHOUT_CONSTRAINTS")));
                assert!(request
                    .messages
                    .iter()
                    .all(|message| !message.content.contains("OLD_HISTORY_0 ")));
                assert_eq!(
                    request
                        .messages
                        .iter()
                        .filter(|message| message.role == "tool"
                            && message.content.contains("ISOLATED_RECOVERY_OBSERVATION"))
                        .count(),
                    index
                );
                let blocks: Vec<_> = request
                    .messages
                    .iter()
                    .filter(|message| message.content.starts_with("〔会话临时指令｜"))
                    .collect();
                assert_eq!(blocks.len(), usize::from(enabled));
                if enabled {
                    for requirement in [prohibition, task] {
                        assert_eq!(blocks[0].content.matches(requirement).count(), 1);
                    }
                    assert_eq!(
                        blocks[0].content.matches(correction).count(),
                        usize::from(index == 2)
                    );
                }
            }
            assert_eq!(requests.len(), if enabled { 6 } else { 4 });
        }
        assert_eq!(
            rig.core.store.usage_total_checked(&rig.session.id).unwrap(),
            if enabled { (28, 13, 6) } else { (20, 9, 4) }
        );
        let maintenance = rig
            .core
            .store
            .usage_recent(&rig.session.id, 0)
            .into_iter()
            .filter(|entry| entry["kind"] == "instruction_memory")
            .count();
        assert_eq!(maintenance, if enabled { 2 } else { 0 });
        if !enabled {
            continue;
        }
        let before_reopen = service::snapshot(&rig.core.store, &rig.session.id)
            .unwrap()
            .0;
        assert_eq!(before_reopen.entries.len(), 2);
        assert!(before_reopen
            .entries
            .values()
            .all(|entry| entry.status == InstructionStatus::Active));
        assert_eq!(
            before_reopen
                .inputs
                .values()
                .filter(|input| !input.processed && input.text == correction)
                .count(),
            1
        );
        let config = (*rig.core.config()).clone();
        let session = rig.session.id.clone();
        let agent = rig.agent.clone();
        let _root = RestartRoot(std::mem::take(&mut rig.root));
        drop(rig);
        drop(script);
        let core = Core::with_config(config).unwrap();
        assert_eq!(
            serde_json::to_value(service::snapshot(&core.store, &session).unwrap().0).unwrap(),
            serde_json::to_value(before_reopen).unwrap()
        );
        let resumed = Arc::new(RecoveryScript::new(true));
        let host = scripted_host(&core, resumed.clone());
        let _round = crate::round_trace::RoundGuard::begin(&session);
        let chain = ModelChain {
            candidates: vec![(
                "fixture-business".into(),
                resumed.clone(),
                "business-model".into(),
            )],
            failover: host.failover.clone(),
        };
        host.unit_runtime
            .call_llm(
                &session,
                &[ChatMessage::user("Inspect the restored task state.")],
                &Some(agent.clone()),
                &chain,
                &[],
                None,
                &mut |_| {},
            )
            .await
            .unwrap();
        {
            let requests = resumed.requests.lock();
            assert_eq!(
                requests.len(),
                2,
                "重开仅提取尚未成功的更正，已处理来源不得重放"
            );
            let blocks: Vec<_> = requests
                .last()
                .unwrap()
                .messages
                .iter()
                .filter(|message| message.content.starts_with("〔会话临时指令｜"))
                .collect();
            assert_eq!(blocks.len(), 1);
            for requirement in [prohibition, task, correction] {
                assert_eq!(blocks[0].content.matches(requirement).count(), 1);
            }
            assert!(!blocks[0].content.contains("pending_extraction"));
        }
        assert_eq!(
            core.store.usage_total_checked(&session).unwrap(),
            (36, 17, 8)
        );
        control(
            &core,
            &context,
            json!({"action":"end_task","taskRef":"recovery-task"}),
        )
        .await;
        control(
            &core,
            &context,
            json!({"action":"begin_task","taskRef":"following-task"}),
        )
        .await;
        host.unit_runtime
            .call_llm(
                &session,
                &[ChatMessage::user("Inspect the following task boundary.")],
                &Some(agent),
                &chain,
                &[],
                None,
                &mut |_| {},
            )
            .await
            .unwrap();
        let state = service::snapshot(&core.store, &session).unwrap().0;
        assert_eq!(state.task_ref, "following-task");
        assert_eq!(
            state
                .entries
                .values()
                .filter(|entry| entry.status == InstructionStatus::Completed)
                .count(),
            2
        );
        assert_eq!(state.active().count(), 1);
        assert_eq!(state.active().next().unwrap().text, prohibition);
        let requests = resumed.requests.lock();
        assert_eq!(requests.len(), 3);
        let final_wire = requests.last().unwrap();
        let blocks: Vec<_> = final_wire
            .messages
            .iter()
            .filter(|message| message.content.starts_with("〔会话临时指令｜"))
            .collect();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].content.matches(prohibition).count(), 1);
        assert!(!blocks[0].content.contains(task) && !blocks[0].content.contains(correction));
        assert_eq!(
            core.store.usage_total_checked(&session).unwrap(),
            (40, 19, 9)
        );
    }
}
