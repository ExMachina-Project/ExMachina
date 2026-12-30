//! 真实单体和定向聊天循环，只读取临时文件并捕获脚本 provider 请求。
use super::*;
use crate::types::{CompletionReason, ToolName, ToolScope};

pub(super) struct BusinessLoop {
    tool_checkpoint: tokio::sync::Notify,
    resume: tokio::sync::Notify,
}
impl BusinessLoop {
    pub(super) async fn respond(&self, index: usize) -> Result<ChatResponse> {
        anyhow::ensure!(index <= 3, "脚本只允许三次业务请求");
        let mut calls = Vec::new();
        if index < 3 {
            calls.push(ToolCall {
                id: format!("instruction-read-{index}"),
                name: "read".into(),
                arguments: json!({"path":"observation.txt"}),
            });
        }
        if index == 2 {
            calls.push(ToolCall {
                id: "instruction-checkpoint".into(),
                name: "fixture__checkpoint".into(),
                arguments: json!({}),
            });
        }
        Ok(ChatResponse {
            content: if index < 3 {
                "Read the bounded observation.".into()
            } else {
                "The two read-only observations are complete.".into()
            },
            tool_calls: calls,
            prompt_tokens: 4,
            completion_tokens: 2,
            ..Default::default()
        })
    }
}

#[tokio::test]
#[cfg_attr(not(unix), ignore = "requires Unix durable instruction storage")]
async fn single_and_directed_chat_loops_keep_one_constraint_block_after_tools_and_steering() {
    for directed in [false, true] {
        let mut rig = Rig::new(true, Reply::Valid, AssignmentMode::Fixed);
        let mut definition = rig.core.registry.single(&rig.agent).unwrap();
        definition.tools = vec![ToolName::Read];
        definition.max_steps = Some(4);
        let target = if directed {
            let group = rig
                .core
                .registry
                .create_group(None, "instruction-loop", "isolated request fixture")
                .unwrap();
            rig.core.registry.set_active_single(None).unwrap();
            rig.core.registry.set_active_group(&group.id).unwrap();
            definition.prompt_file.clear();
            rig.core
                .registry
                .upsert_agent(
                    &group.id,
                    definition,
                    Some("Only read the isolated observation.".into()),
                )
                .unwrap();
            group.id
        } else {
            rig.core
                .registry
                .upsert_single(
                    definition,
                    Some("Only read the isolated observation.".into()),
                )
                .unwrap();
            format!("single:{}", rig.agent)
        };
        rig.session = rig
            .core
            .create_session_for_target_in(
                "isolated instruction loop",
                &target,
                rig.session.workspace.clone(),
            )
            .unwrap();
        rig._round = crate::round_trace::RoundGuard::begin(&rig.session.id);
        rig.core
            .store
            .set_disabled_context_sources(
                &rig.session.id,
                &[
                    "file:AGENTS.md".into(),
                    "file:.exmachina/context.md".into(),
                    "file:context.md".into(),
                    "memory".into(),
                    "skills".into(),
                ],
            )
            .unwrap();
        rig.orchestrator
            .tools
            .set_session_scope(&rig.session.id, ToolScope::Tools);
        std::fs::write(
            rig.root.join("project/observation.txt"),
            "ISOLATED_READ_OBSERVATION",
        )
        .unwrap();
        let script = Arc::new(BusinessLoop {
            tool_checkpoint: tokio::sync::Notify::new(),
            resume: tokio::sync::Notify::new(),
        });
        *rig.capture.business_loop.lock() = Some(script.clone());
        // 更正在工具执行检查点到达，不能使正在交付的旧模型响应冒充当前响应。
        let checkpoint = script.clone();
        rig.orchestrator.tools.inject_session_tools(
            &rig.session.id,
            vec![(
                crate::config::CustomTool {
                    name: "fixture__checkpoint".into(),
                    description: "Isolated test synchronization without external effects".into(),
                    parameters: json!({"type":"object","properties":{}}),
                    ..Default::default()
                },
                crate::tools::dynamic_exec(move |_, _, _| {
                    let checkpoint = checkpoint.clone();
                    async move {
                        checkpoint.tool_checkpoint.notify_one();
                        checkpoint.resume.notified().await;
                        Ok("ISOLATED_STEERING_CHECKPOINT".into())
                    }
                }),
            )],
        );
        let original = "Never publish without user approval. Acceptance requires exactly 2 read-only observations.";
        let correction = "Do not alter the database schema. Keep both observation receipts.";
        let context = rig.context();
        let run = authority::with_input_authority(&rig.core.store, &context, original, async {
            if directed {
                let reason = rig
                    .orchestrator
                    .unit_direct_round_origin_outcome(&rig.session.id, &rig.agent, original, None)
                    .await?;
                assert_eq!(reason, CompletionReason::Completed);
                Ok(())
            } else {
                rig.orchestrator
                    .handle_user_message_scoped(&rig.session.id, original, ToolScope::Tools, None)
                    .await
            }
        });
        let steer = async {
            script.tool_checkpoint.notified().await;
            assert_eq!(
                rig.core
                    .admit_user_steering(&context, correction, None)
                    .unwrap(),
                crate::SteeringAdmission::Running
            );
            script.resume.notify_one();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::join!(run, steer)
        })
        .await
        .unwrap();
        result.unwrap().unwrap();
        rig.orchestrator.tools.clear_session_tools(&rig.session.id);
        let state = service::snapshot(&rig.core.store, &rig.session.id)
            .unwrap()
            .0;
        assert_eq!(state.entries.len(), 2);
        let requests = rig.capture.requests.lock();
        let business: Vec<_> = requests
            .iter()
            .filter(|request| request.model == "business-model")
            .collect();
        assert_eq!(business.len(), 3);
        for (index, request) in business.iter().enumerate() {
            let blocks: Vec<_> = request
                .messages
                .iter()
                .filter(|message| message.content.starts_with("〔会话临时指令｜"))
                .collect();
            assert_eq!(blocks.len(), 1);
            assert_eq!(blocks[0].content.matches(original).count(), 1);
            assert_eq!(
                blocks[0].content.matches(correction).count(),
                usize::from(index == 2)
            );
            assert_eq!(
                request
                    .messages
                    .iter()
                    .filter(|message| {
                        message.role == "tool"
                            && message.content.contains("ISOLATED_READ_OBSERVATION")
                    })
                    .count(),
                index
            );
            assert!(request.tools.iter().any(|tool| tool.name == "read"));
            assert!(request
                .tools
                .iter()
                .all(|tool| !matches!(tool.name.as_str(), "edit" | "terminal" | "spawn")));
        }
        assert!(business[2].messages.iter().any(|message| {
            message.role == "tool" && message.content.contains("ISOLATED_STEERING_CHECKPOINT")
        }));
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.model == "summary-model")
                .count(),
            2
        );
        assert_eq!(
            rig.core.store.usage_total_checked(&rig.session.id).unwrap(),
            (20, 10, 5)
        );
        let messages = rig.core.store.list_messages(&rig.session.id, 100).unwrap();
        assert!(messages.iter().any(|message| {
            message.role != MessageRole::User
                && message.statements.iter().any(|statement| {
                    statement
                        .text
                        .contains("two read-only observations are complete")
                })
        }));
    }
}
