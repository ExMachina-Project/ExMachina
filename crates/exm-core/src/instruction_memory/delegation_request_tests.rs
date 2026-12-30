//! 只运行脚本执行器与捕获 provider，覆盖真实 spawn 的约束及权限边界。
use super::*;
use crate::types::ToolName;
use anyhow::Context;

#[tokio::test]
#[cfg_attr(not(unix), ignore = "requires Unix durable instruction storage")]
async fn synchronous_and_background_spawn_keep_constraints_without_tools_or_cross_parent_control() {
    for background in [false, true] {
        let rig = Rig::new(true, Reply::Valid, AssignmentMode::Fixed);
        let constraint = "Never publish without explicit user approval.";
        rig.input(constraint);
        rig.send(&[ChatMessage::user("Prepare the bounded task.")])
            .await
            .unwrap();
        rig.core
            .store
            .add_message(
                &rig.session.id,
                MessageRole::Orchestrator,
                None,
                vec![Statement::report("PRIVATE_PARENT_HISTORY_ONLY")],
            )
            .unwrap();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let host = Arc::downgrade(&rig.orchestrator);
        let chain = Arc::new(ModelChain {
            candidates: rig.chain.candidates.clone(),
            failover: rig.chain.failover.clone(),
        });
        let started = entered.clone();
        let released = release.clone();
        rig.orchestrator.tools.set_spawn_outcome_executor(Arc::new(
            move |agent, child, task, selection| {
                let host = host.clone();
                let chain = chain.clone();
                let started = started.clone();
                let released = released.clone();
                let agent = agent.to_string();
                let child = child.to_string();
                let task = task.to_string();
                Box::pin(async move {
                    let host = host.upgrade().context("isolated host released")?;
                    assert_eq!(selection.builtins, [ToolName::Read]);
                    assert!(selection.extensions.is_empty());
                    let denied = host
                        .tools
                        .execute(
                            &agent,
                            &child,
                            &[ToolName::Read, ToolName::Edit],
                            ToolName::Edit,
                            &json!({"path":"unauthorized.txt","old_string":"x","new_string":"y"}),
                        )
                        .await;
                    assert!(!denied.ok);
                    let recursive = host
                        .tools
                        .tool_spawn(
                            &[ToolName::Spawn, ToolName::Read],
                            &agent,
                            &child,
                            &json!({"task":"forbidden recursive task","tools":["read"]}),
                        )
                        .await;
                    assert!(!recursive.ok);
                    let history = [ChatMessage::user(task)];
                    host.unit_runtime
                        .call_llm(
                            &child,
                            &history,
                            &Some(agent.clone()),
                            &chain,
                            &[],
                            None,
                            &mut |_| {},
                        )
                        .await?;
                    started.notify_one();
                    released.notified().await;
                    let stopped = host
                        .unit_runtime
                        .call_llm(
                            &child,
                            &history,
                            &Some(agent),
                            &chain,
                            &[],
                            None,
                            &mut |_| {},
                        )
                        .await;
                    assert!(stopped.is_err(), "父要求变化后不能继续发送旧子执行快照");
                    Ok(crate::runtime::SpawnExecutionOutput::completed(
                        "isolated child observed the constraint boundary",
                    ))
                })
            },
        ));
        let gateway = rig.orchestrator.tools.clone();
        let parent = rig.session.id.clone();
        let agent = rig.agent.clone();
        let execution = tokio::spawn(async move {
            gateway
                .execute(
                    &agent,
                    &parent,
                    &[ToolName::Spawn, ToolName::Read],
                    ToolName::Spawn,
                    &json!({"task":"Read the isolated fixture only.","tools":["read","edit","spawn"],"background":background}),
                )
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
            .await
            .unwrap();
        let records = rig
            .core
            .store
            .list_spawn_executions(&rig.session.id)
            .unwrap();
        assert_eq!(records.len(), 1);
        let record = &records[0];
        let foreign = rig
            .core
            .create_session("unrelated control fixture")
            .unwrap();
        let denied = rig
            .orchestrator
            .tools
            .execute(
                &rig.agent,
                &foreign.id,
                &[ToolName::Spawn, ToolName::Read],
                ToolName::Spawn,
                &json!({"op":"cancel","spawnId":record.spawn_id}),
            )
            .await;
        assert!(!denied.ok);
        assert!(crate::round_trace::is_running(&record.child_session_id));
        let mut child_context = rig.context();
        child_context.session = Some(record.child_session_id.clone());
        assert!(authority::Authority::from_context(&rig.core.store, &child_context).is_err());
        rig.input("Never modify the database schema. PRIVATE_PENDING_CORRECTION");
        release.notify_one();
        let result = execution.await.unwrap();
        assert!(result.ok, "{:?}", result.error);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let saved = rig
                    .core
                    .store
                    .get_spawn_execution(&record.spawn_id)
                    .unwrap()
                    .unwrap();
                if saved.status != "running" {
                    assert_eq!(saved.status, "done", "{:?}", saved.error);
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(!rig.root.join("project/unauthorized.txt").exists());
        let requests = rig.capture.requests.lock();
        let business: Vec<_> = requests
            .iter()
            .filter(|request| request.model == "business-model")
            .collect();
        assert_eq!(business.len(), 2);
        let child_wire = business.last().unwrap();
        let blocks: Vec<_> = child_wire
            .messages
            .iter()
            .filter(|message| message.content.starts_with("〔会话临时指令｜"))
            .collect();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].content.matches(constraint).count(), 1);
        assert!(child_wire.messages.iter().all(|message| {
            !message.content.contains("PRIVATE_PARENT_HISTORY_ONLY")
                && !message.content.contains("PRIVATE_PENDING_CORRECTION")
        }));
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.model == "summary-model")
                .count(),
            1
        );
    }
}
