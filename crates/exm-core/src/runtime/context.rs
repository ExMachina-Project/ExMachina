//! Validate the actual wire copy. Never alter the transcript used for another
//! candidate, the current user request or provider-native call/result pairs.

use crate::provider::{ChatMessage, ToolSpec};
use std::collections::{HashMap, HashSet};

#[derive(Debug)]
pub(crate) struct BoundedRoundContext {
    pub messages: Vec<ChatMessage>,
    #[cfg(test)]
    pub original_chars: usize,
    pub retained_chars: usize,
    pub shortened_messages: usize,
    pub preserved_references: usize,
}

/// Includes escaped content, image data, call IDs and arguments, results and schemas.
pub(crate) fn request_chars(messages: &[ChatMessage], tools: &[ToolSpec]) -> anyhow::Result<usize> {
    let schemas = serde_json::to_string(tools)?.chars().count();
    // wire_chars measures individual objects. Count both brackets and all
    // separators without serializing a second full copy of large attachments.
    Ok(crate::context_pruning::wire_chars(messages)
        .saturating_add(2)
        .saturating_add(messages.len().saturating_sub(1))
        .saturating_add(schemas))
}

/// Verify batches even if the request fits. An incomplete batch cannot be fixed
/// by dropping a receipt, inventing a result or replacing call arguments.
pub(crate) fn validate_batches(messages: &[ChatMessage]) -> anyhow::Result<()> {
    let mut seen = HashSet::new();
    let mut pending = HashMap::new();
    for message in messages {
        if message.role == "tool" {
            let id = message.tool_call_id.as_deref().unwrap_or_default();
            let name = pending
                .remove(id)
                .ok_or_else(|| anyhow::anyhow!("工具回执缺失对应调用或重复，未发送业务请求"))?;
            anyhow::ensure!(
                message
                    .name
                    .as_deref()
                    .is_none_or(|supplied| supplied == name)
                    && message.tool_calls.is_empty(),
                "工具回执名称与调用不符或混入新调用，未发送业务请求"
            );
            continue;
        }
        anyhow::ensure!(
            pending.is_empty() && message.tool_call_id.is_none(),
            "工具交互组缺少回执，未发送业务请求"
        );
        for call in &message.tool_calls {
            anyhow::ensure!(
                message.role == "assistant"
                    && !call.id.trim().is_empty()
                    && !call.name.trim().is_empty()
                    && seen.insert(call.id.as_str()),
                "工具调用的身份无效或重复，未发送业务请求"
            );
            pending.insert(call.id.as_str(), call.name.as_str());
        }
    }
    anyhow::ensure!(pending.is_empty(), "工具交互组缺少回执，未发送业务请求");
    Ok(())
}

/// Refuse an ambiguous batch before executing a tool with side effects. Waiting
/// until the next model request would leave a receipt that cannot be reconciled.
pub(crate) fn validate_next_calls(
    messages: &[ChatMessage],
    calls: &[crate::provider::ToolCall],
) -> anyhow::Result<()> {
    let mut seen = messages
        .iter()
        .flat_map(|message| &message.tool_calls)
        .map(|call| call.id.as_str())
        .collect::<HashSet<_>>();
    for call in calls {
        anyhow::ensure!(
            !call.name.trim().is_empty()
                && !call.id.trim().is_empty()
                && seen.insert(call.id.as_str()),
            "工具调用的身份无效或重复，整批未执行"
        );
    }
    Ok(())
}

fn protected_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    [
        "验收",
        "未完成",
        "未验证",
        "未收束",
        "未确认",
        "待处理",
        "审批",
        "回执",
        "证据",
        "产物",
        "失败",
        "冲突",
        "禁止",
        "不得",
        "必须",
        "约束",
        "acceptance",
        "blocker",
        "pending",
        "approval",
        "unknown",
        "failed",
        "error",
        "test_result",
        "artifact",
        "evidence",
        "receipt",
        "taskid",
        "task_id",
        "task id",
        "jobid",
        "job_id",
    ]
    .iter()
    .any(|key| lower.contains(key))
}

const TRIM_MARK: &str = "…[历史内容已裁剪]…";

/// Shrink only unprotected text. Preserve every evidence line in its own role
/// and position, even when the original response contains many such lines.
fn shorten_body(body: &str, need: usize) -> (String, usize) {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut offset = 0;
    for line in body.split_inclusive('\n') {
        if protected_line(line) {
            if start < offset {
                lines.push(&body[start..offset]);
            }
            lines.push(line);
            start = offset + line.len();
        }
        offset += line.len();
    }
    if start < body.len() {
        lines.push(&body[start..]);
    }
    let mut candidates = Vec::new();
    let mut retained = 0;
    let mut replacements = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if protected_line(line) {
            retained += 1;
        } else {
            candidates.push((index, line.chars().count()));
        }
    }
    candidates.sort_by_key(|(_, len)| std::cmp::Reverse(*len));
    let mut remaining = need;
    for (index, len) in candidates {
        if remaining == 0 {
            break;
        }
        // Keep both status and trailing context and make loss explicit.
        let keep = len.saturating_sub(remaining).max(96);
        if keep >= len {
            continue;
        }
        let text = lines[index];
        let visible = keep - TRIM_MARK.chars().count();
        let start = text.char_indices().nth(visible / 2).unwrap().0;
        let end = text
            .char_indices()
            .nth(len - visible.div_ceil(2))
            .unwrap()
            .0;
        replacements.push((
            index,
            format!("{}{TRIM_MARK}{}", &text[..start], &text[end..]),
        ));
        remaining = remaining.saturating_sub(len - keep);
    }
    for (index, value) in &replacements {
        lines[*index] = value;
    }
    (lines.concat(), retained)
}

pub(crate) fn bound_round_context(
    messages: &[ChatMessage],
    tools: &[ToolSpec],
    max_chars: usize,
) -> anyhow::Result<BoundedRoundContext> {
    validate_batches(messages)?;
    let original_chars = request_chars(messages, tools)?;
    let mut bounded = BoundedRoundContext {
        messages: messages.to_vec(),
        #[cfg(test)]
        original_chars,
        retained_chars: original_chars,
        shortened_messages: 0,
        preserved_references: 0,
    };
    if original_chars <= max_chars {
        return Ok(bounded);
    }
    // Only an older image followed by a completed assistant reply may be
    // omitted. Later steering and tool feedback do not retire current input.
    let last_answer = messages
        .iter()
        .rposition(|m| m.role == "assistant" && m.tool_calls.is_empty());
    for (index, message) in bounded.messages.iter_mut().enumerate() {
        if bounded.retained_chars <= max_chars {
            break;
        }
        if message.images.is_empty()
            || message.role != "user"
            || last_answer.is_none_or(|answer| index >= answer)
            || !messages[index + 1..]
                .iter()
                .any(|m| m.role == "user" && m.images.is_empty())
            || index
                .checked_sub(1)
                .is_some_and(|i| messages[i].role == "tool")
        {
            continue;
        }
        let before = crate::context_pruning::wire_chars(std::slice::from_ref(message));
        let notice = format!("\n【上下文预算】历史中的 {} 张图像附件未随本次请求发送，需要图像证据时请重新观察或截图。", message.images.len());
        if message
            .images
            .iter()
            .map(|img| img.chars().count())
            .sum::<usize>()
            <= notice.chars().count()
        {
            continue;
        }
        message.images.clear();
        message.content.push_str(&notice);
        let after = crate::context_pruning::wire_chars(std::slice::from_ref(message));
        bounded.retained_chars = bounded
            .retained_chars
            .saturating_sub(before)
            .saturating_add(after);
        bounded.shortened_messages += 1;
    }
    let mut candidates = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| matches!(message.role.as_str(), "assistant" | "tool"))
        .map(|(index, message)| (index, message.content.chars().count()))
        .collect::<Vec<_>>();
    candidates.sort_by_key(|(_, len)| std::cmp::Reverse(*len));
    for (index, _) in candidates {
        if bounded.retained_chars <= max_chars {
            break;
        }
        let message = &mut bounded.messages[index];
        let before = crate::context_pruning::wire_chars(std::slice::from_ref(message));
        let (body, references) = shorten_body(&message.content, bounded.retained_chars - max_chars);
        if body == message.content {
            continue;
        }
        message.content = body;
        let after = crate::context_pruning::wire_chars(std::slice::from_ref(message));
        bounded.retained_chars = bounded
            .retained_chars
            .saturating_sub(before)
            .saturating_add(after);
        bounded.shortened_messages += 1;
        bounded.preserved_references += references;
    }
    bounded.retained_chars = request_chars(&bounded.messages, tools)?;
    anyhow::ensure!(bounded.retained_chars <= max_chars,
        "受保护的系统指令、用户输入、验收或工具交互仍超出模型上下文预算（{}>{max_chars}），未发送业务请求",
        bounded.retained_chars);
    Ok(bounded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ToolCall;

    fn tool_message(call_id: &str, content: String) -> ChatMessage {
        let mut message = ChatMessage::tool_result(call_id, content);
        message.name = Some("terminal".into());
        message
    }

    #[test]
    fn large_tool_output_is_bounded_with_valid_pair_and_recovery_refs() {
        let mut call = ChatMessage::assistant("");
        call.tool_calls = vec![ToolCall {
            id: "call-build".into(),
            name: "terminal".into(),
            arguments: serde_json::json!({"command": "npm test"}),
        }];
        let output = format!(
            "{}\n后台任务 taskId=build-9f2\n验收状态：测试仍未完成\n〔回执 receipt-77〕",
            "large-script-output ".repeat(2_000)
        );
        let messages = vec![
            ChatMessage::system("system rules"),
            ChatMessage::user("目标：修复应用。验收：npm test 必须通过。"),
            call,
            tool_message("call-build", output),
            ChatMessage::assistant("继续处理"),
            ChatMessage::user("请继续检查验收状态"),
        ];

        let bounded = bound_round_context(&messages, &[], 2_600).unwrap();
        assert!(bounded.retained_chars <= 2_600);
        assert!(bounded.retained_chars < bounded.original_chars);
        let joined = bounded
            .messages
            .iter()
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("npm test 必须通过"));
        assert!(joined.contains("测试仍未完成"));
        assert!(joined.contains("build-9f2"));
        assert!(joined.contains("receipt-77"));

        let calls: HashSet<String> = bounded
            .messages
            .iter()
            .flat_map(|message| message.tool_calls.iter().map(|call| call.id.clone()))
            .collect();
        let results: HashSet<String> = bounded
            .messages
            .iter()
            .filter_map(|message| message.tool_call_id.clone())
            .collect();
        assert_eq!(calls, results, "必须完整保留工具调用/结果配对");
        assert_eq!(bounded.shortened_messages, 1);
        assert!(joined.contains("历史内容已裁剪"));
        assert!(calls.contains("call-build"));
    }

    #[test]
    fn trimming_never_keeps_orphan_tool_results() {
        let messages = vec![
            ChatMessage::system("system"),
            ChatMessage::user("goal"),
            tool_message("orphan", "should not be sent".into()),
            ChatMessage::assistant("noise ".repeat(1_000)),
            ChatMessage::user("latest"),
        ];
        for budget in [900, 90_000] {
            let error = bound_round_context(&messages, &[], budget).unwrap_err();
            assert!(error.to_string().contains("工具回执"));
        }
    }

    #[test]
    fn omitted_image_history_is_explicitly_reported() {
        let mut image = ChatMessage::user("检查当前页面");
        image.images = vec![format!("data:image/png;base64,{}", "A".repeat(4_000))];
        assert!(
            bound_round_context(&[ChatMessage::system("system"), image.clone()], &[], 900).is_err()
        );
        let bounded = bound_round_context(
            &[
                ChatMessage::system("system"),
                image,
                ChatMessage::assistant("已检查"),
                ChatMessage::user("下一个请求"),
            ],
            &[],
            900,
        )
        .unwrap();
        assert!(bounded.retained_chars <= 900);
        assert!(bounded
            .messages
            .iter()
            .any(|message| message.content.contains("图像附件未随本次请求发送")));
        assert!(bounded
            .messages
            .iter()
            .all(|message| message.images.is_empty()));
    }
    #[test]
    fn oversized_protected_messages_and_tool_envelopes_always_block() {
        for protected in [
            ChatMessage::system("规则".repeat(2_000)),
            ChatMessage::user("完整输入".repeat(2_000)),
            ChatMessage::assistant(format!("验收：{}", "完整条件".repeat(2_000))),
        ] {
            let messages = [
                ChatMessage::system("system"),
                protected,
                ChatMessage::user("steering"),
            ];
            assert!(bound_round_context(&messages, &[], 700).is_err());
        }
        let mut call = ChatMessage::assistant("");
        call.tool_calls.push(ToolCall {
            id: "call-a".into(),
            name: "terminal".into(),
            arguments: serde_json::json!({"input":"full".repeat(700)}),
        });
        assert!(bound_round_context(&[call.clone()], &[], 90_000).is_err());
        let receipt = tool_message("call-a", "verified".to_owned());
        assert!(bound_round_context(&[call.clone(), receipt.clone()], &[], 700).is_err());
        assert!(bound_round_context(
            &[call.clone(), receipt.clone(), receipt.clone()],
            &[],
            90_000
        )
        .is_err());
        assert!(validate_batches(&[call.clone(), receipt.clone()]).is_ok());
        assert!(
            validate_batches(&[call.clone(), receipt.clone(), call.clone(), receipt.clone()])
                .is_err()
        );
        assert!(validate_next_calls(&[call.clone(), receipt.clone()], &call.tool_calls).is_err());
        assert!(validate_next_calls(&[], &call.tool_calls).is_ok());
        let repeated = vec![call.tool_calls[0].clone(), call.tool_calls[0].clone()];
        assert!(validate_next_calls(&[], &repeated).is_err());
        let mut renamed = receipt;
        renamed.name = Some("different".to_owned());
        assert!(validate_batches(&[call, renamed]).is_err());
    }

    #[test]
    fn wire_budget_counts_array_delimiters_escaping_and_tool_schema() {
        let messages = [ChatMessage::system("中文\n\""), ChatMessage::user("goal")];
        let tools = [ToolSpec {
            name: "read".into(),
            description: "读取".into(),
            parameters: serde_json::json!({"type":"object"}),
        }];
        for rows in [&messages[..0], &messages[..1], &messages[..]] {
            let expected = serde_json::to_string(rows).unwrap().chars().count()
                + serde_json::to_string(&tools).unwrap().chars().count();
            assert_eq!(request_chars(rows, &tools).unwrap(), expected);
            assert!(bound_round_context(rows, &tools, expected).is_ok());
            assert!(bound_round_context(rows, &tools, expected - 1).is_err());
        }
    }

    #[test]
    fn retained_evidence_is_complete_in_the_original_role_and_wire_is_measured() {
        let evidence = format!("验收未完成 {} END", "长".repeat(350));
        let log = "line\n".repeat(1200);
        let messages = [
            ChatMessage::user("keep"),
            ChatMessage::assistant(format!("{log}{evidence}\n{log}")),
        ];
        let bounded = bound_round_context(&messages, &[], 1_200).unwrap();
        assert!(bounded.messages[1].content.contains(&evidence));
        assert_eq!(bounded.messages[0].content, "keep");
        assert_eq!(bounded.messages[1].role, "assistant");
        assert!(bounded.retained_chars <= 1_200);
        assert_eq!(
            bounded.retained_chars,
            request_chars(&bounded.messages, &[]).unwrap()
        );
        assert_eq!(bounded.preserved_references, 1);
        assert!(messages[1].content.starts_with(&log));
    }
}
