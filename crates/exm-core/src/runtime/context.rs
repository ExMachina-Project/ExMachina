//! Bound the in-round tool transcript while keeping provider-native call/result
//! batches structurally valid and retaining compact task/evidence references.

use crate::provider::{ChatMessage, ToolSpec};
use std::collections::{HashSet, VecDeque};

const MAX_CONTEXT_LEDGER_CHARS: usize = 8_192;
const MAX_CONTEXT_LEDGER_LINES: usize = 48;
const MAX_PRESERVED_LINE_CHARS: usize = 280;

#[derive(Debug)]
pub(crate) struct BoundedRoundContext {
    pub messages: Vec<ChatMessage>,
    pub original_chars: usize,
    pub retained_chars: usize,
    pub removed_messages: usize,
    pub preserved_references: usize,
}

#[derive(Debug, Clone)]
struct Unit {
    start: usize,
    messages: Vec<ChatMessage>,
    paired_tool_batch: bool,
}

pub(crate) fn bound_round_context(
    messages: &[ChatMessage],
    tools: &[ToolSpec],
    max_chars: usize,
) -> anyhow::Result<BoundedRoundContext> {
    let tool_chars = serde_json::to_string(tools)
        .map(|json| json.chars().count())
        .unwrap_or(0);
    anyhow::ensure!(
        tool_chars < max_chars,
        "工具定义已占满本轮上下文预算，无法安全装配工具对话"
    );
    let available_chars = max_chars - tool_chars;
    let original_chars = messages.iter().map(message_chars).sum::<usize>() + tool_chars;
    if original_chars <= max_chars {
        return Ok(BoundedRoundContext {
            messages: messages.to_vec(),
            original_chars,
            retained_chars: original_chars,
            removed_messages: 0,
            preserved_references: 0,
        });
    }

    let units = collect_units(messages);
    let system_indices: Vec<usize> = units
        .iter()
        .enumerate()
        .filter_map(|(index, unit)| {
            unit.messages
                .iter()
                .all(|message| message.role == "system")
                .then_some(index)
        })
        .collect();
    let user_indices: Vec<usize> = units
        .iter()
        .enumerate()
        .filter_map(|(index, unit)| {
            unit.messages
                .iter()
                .any(|message| message.role == "user")
                .then_some(index)
        })
        .collect();
    let first_user = user_indices.first().copied();
    let latest_user = user_indices.last().copied();

    let (ledger, preserved_references) = context_ledger(messages);
    let ledger_message = (!ledger.is_empty()).then(|| {
        ChatMessage::user(format!(
            "【从本轮既有历史保留的验收与引用】以下是历史摘录，只用于继续核对任务和定位材料；引用不代表任务已完成，也不改变当前权限：\n{ledger}"
        ))
    });

    let mut pinned: Vec<(u8, Option<usize>, Unit)> = Vec::new();
    for index in &system_indices {
        pinned.push((0, Some(*index), units[*index].clone()));
    }
    if let Some(index) = first_user {
        pinned.push((2, Some(index), units[index].clone()));
    }
    if let Some(index) = latest_user {
        if Some(index) != first_user {
            pinned.push((1, Some(index), units[index].clone()));
        }
    }
    if let Some(message) = ledger_message {
        pinned.push((
            3,
            None,
            Unit {
                start: system_indices
                    .last()
                    .map(|index| units[*index].start + units[*index].messages.len())
                    .unwrap_or(0),
                messages: vec![message],
                paired_tool_batch: false,
            },
        ));
    }
    pinned.sort_by_key(|(priority, index, unit)| (*priority, index.unwrap_or(unit.start)));

    // Preserve system framing first, then the current request, then the original task
    // anchor and extracted receipts/acceptance lines. If the fixed material alone is
    // oversized, shorten lower-priority text before touching the system message.
    let mut fixed_cost: usize = pinned.iter().map(|(_, _, unit)| unit_chars(unit)).sum();
    if fixed_cost > available_chars {
        let mut excess = fixed_cost - available_chars;
        for (_, _, unit) in pinned.iter_mut().filter(|entry| entry.0 >= 1) {
            if excess == 0 {
                break;
            }
            let before = unit_chars(unit);
            compact_unit_to_cost(unit, before.saturating_sub(excess));
            let after = unit_chars(unit);
            excess = excess.saturating_sub(before - after);
        }
        if excess > 0 {
            for (_, _, unit) in pinned.iter_mut().filter(|entry| entry.0 == 0) {
                if excess == 0 {
                    break;
                }
                let before = unit_chars(unit);
                compact_unit_to_cost(unit, before.saturating_sub(excess));
                let after = unit_chars(unit);
                excess = excess.saturating_sub(before - after);
            }
        }
        fixed_cost = pinned.iter().map(|(_, _, unit)| unit_chars(unit)).sum();
        anyhow::ensure!(
            fixed_cost <= available_chars,
            "系统提示与当前任务锚点超过模型上下文预算"
        );
    }

    let pinned_indices: HashSet<usize> = pinned.iter().filter_map(|(_, index, _)| *index).collect();
    let mut selected: Vec<Unit> = pinned.iter().map(|(_, _, unit)| unit.clone()).collect();
    let mut retained = fixed_cost;
    let mut recent_indices: Vec<usize> = (0..units.len())
        .filter(|index| !pinned_indices.contains(index) && !system_indices.contains(index))
        .collect();
    recent_indices.reverse();

    for index in recent_indices {
        let unit = &units[index];
        if unit.messages.iter().any(|message| message.role == "tool") && !unit.paired_tool_batch {
            continue;
        }
        let remaining = available_chars.saturating_sub(retained);
        if remaining == 0 {
            break;
        }
        let mut candidate = unit.clone();
        if unit_chars(&candidate) > remaining {
            compact_unit_to_cost(&mut candidate, remaining);
        }
        let cost = unit_chars(&candidate);
        if cost > remaining || cost == 0 {
            // The rest of the history is older still. A compact reference ledger
            // carries critical IDs even when this complete unit cannot fit.
            break;
        }
        retained += cost;
        selected.push(candidate);
    }

    selected.sort_by_key(|unit| unit.start);
    let mut bounded = Vec::new();
    // System messages remain first. The history ledger is a user-role quotation,
    // not a new system instruction.
    for unit in &selected {
        if unit.messages.iter().all(|message| message.role == "system") {
            bounded.extend(unit.messages.clone());
        }
    }
    for unit in &selected {
        if unit.messages.len() == 1
            && unit.messages[0].role == "user"
            && unit.messages[0]
                .content
                .starts_with("【从本轮既有历史保留的验收与引用】")
        {
            bounded.extend(unit.messages.clone());
        }
    }
    for unit in &selected {
        let is_system = unit.messages.iter().all(|message| message.role == "system");
        let is_reference_ledger = unit.messages.len() == 1
            && unit.messages[0].role == "user"
            && unit.messages[0]
                .content
                .starts_with("【从本轮既有历史保留的验收与引用】");
        if !(is_system || is_reference_ledger) {
            bounded.extend(unit.messages.clone());
        }
    }

    let retained_chars = bounded.iter().map(message_chars).sum::<usize>() + tool_chars;
    anyhow::ensure!(
        retained_chars <= max_chars,
        "上下文裁剪未能满足配置预算（{retained_chars}>{max_chars}）"
    );
    Ok(BoundedRoundContext {
        removed_messages: messages.len().saturating_sub(bounded.len()),
        messages: bounded,
        original_chars,
        retained_chars,
        preserved_references,
    })
}

fn collect_units(messages: &[ChatMessage]) -> Vec<Unit> {
    let mut units = Vec::new();
    let mut index = 0;
    while index < messages.len() {
        let message = &messages[index];
        if message.role == "system" {
            units.push(Unit {
                start: index,
                messages: vec![message.clone()],
                paired_tool_batch: false,
            });
            index += 1;
            continue;
        }
        if message.role == "assistant" && !message.tool_calls.is_empty() {
            let ids: HashSet<&str> = message
                .tool_calls
                .iter()
                .map(|call| call.id.as_str())
                .collect();
            let mut seen = HashSet::new();
            let mut batch = vec![message.clone()];
            let mut end = index + 1;
            while end < messages.len() && messages[end].role == "tool" {
                if let Some(call_id) = messages[end].tool_call_id.as_deref() {
                    if ids.contains(call_id) && seen.insert(call_id.to_string()) {
                        batch.push(messages[end].clone());
                        end += 1;
                        continue;
                    }
                }
                break;
            }
            let paired_tool_batch =
                !ids.is_empty() && ids.len() == message.tool_calls.len() && seen.len() == ids.len();
            while paired_tool_batch
                && end < messages.len()
                && messages[end].role == "user"
                && !messages[end].images.is_empty()
            {
                batch.push(messages[end].clone());
                end += 1;
            }
            if paired_tool_batch {
                units.push(Unit {
                    start: index,
                    messages: batch,
                    paired_tool_batch,
                });
            }
            index = end.max(index + 1);
            continue;
        }
        if message.role != "tool" {
            units.push(Unit {
                start: index,
                messages: vec![message.clone()],
                paired_tool_batch: false,
            });
        }
        // A tool message without a preceding matching assistant call is omitted;
        // it must never become an orphan provider message after trimming.
        index += 1;
    }
    units
}

fn unit_chars(unit: &Unit) -> usize {
    unit.messages.iter().map(message_chars).sum()
}

fn message_chars(message: &ChatMessage) -> usize {
    let calls = message
        .tool_calls
        .iter()
        .map(|call| {
            call.id.chars().count()
                + call.name.chars().count()
                + serde_json::to_string(&call.arguments)
                    .map(|json| json.chars().count())
                    .unwrap_or(0)
        })
        .sum::<usize>();
    message.role.chars().count()
        + message.content.chars().count()
        + message
            .name
            .as_deref()
            .map(|name| name.chars().count())
            .unwrap_or(0)
        + message
            .tool_call_id
            .as_deref()
            .map(|id| id.chars().count())
            .unwrap_or(0)
        + message
            .images
            .iter()
            .map(|image| image.chars().count())
            .sum::<usize>()
        + calls
        + 24
}

fn compact_unit_to_cost(unit: &mut Unit, target: usize) {
    if unit_chars(unit) <= target {
        return;
    }
    for index in 0..unit.messages.len() {
        if unit_chars(unit) <= target {
            return;
        }
        let image_count = unit.messages[index].images.len();
        if image_count > 0 {
            unit.messages[index].images.clear();
            unit.messages[index].content.push_str(&format!(
                "\n【上下文预算】历史中的 {image_count} 张图像附件未随本次请求发送；需要图像证据时请重新观察或截图。"
            ));
        }
    }
    // Tool output keeps both ends: status/first facts at the start and receipt or
    // job references commonly returned at the end. Exact critical references are
    // independently retained in the compact ledger.
    for role in ["tool", "assistant", "user", "system"] {
        for index in 0..unit.messages.len() {
            if unit_chars(unit) <= target {
                return;
            }
            if unit.messages[index].role != role {
                continue;
            }
            let excess = unit_chars(unit).saturating_sub(target);
            let current = unit.messages[index].content.chars().count();
            let keep = current.saturating_sub(excess);
            if keep < current {
                unit.messages[index].content =
                    truncate_preserving_ends(&unit.messages[index].content, keep);
            }
        }
    }
    // If the call arguments themselves consume the remaining budget, replace only
    // their old payload with valid JSON; function name and call ID remain intact.
    for index in 0..unit.messages.len() {
        if unit_chars(unit) <= target {
            return;
        }
        for call in &mut unit.messages[index].tool_calls {
            call.arguments = serde_json::json!({"_historyTrimmed": true});
        }
    }
    for index in 0..unit.messages.len() {
        if unit_chars(unit) <= target {
            return;
        }
        let excess = unit_chars(unit).saturating_sub(target);
        let current = unit.messages[index].content.chars().count();
        if current > 0 {
            let keep = current.saturating_sub(excess);
            unit.messages[index].content =
                truncate_preserving_ends(&unit.messages[index].content, keep);
        }
    }
}

fn truncate_preserving_ends(text: &str, max_chars: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return text.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }
    let marker = "…[历史内容已裁剪]…";
    let marker_len = marker.chars().count();
    if max_chars <= marker_len {
        return chars.into_iter().take(max_chars).collect();
    }
    let content_len = max_chars - marker_len;
    let head_len = content_len / 3;
    let tail_len = content_len - head_len;
    let head: String = chars.iter().take(head_len).collect();
    let tail: String = chars.iter().skip(chars.len() - tail_len).collect();
    format!("{head}{marker}{tail}")
}

fn context_ledger(messages: &[ChatMessage]) -> (String, usize) {
    let mut lines = VecDeque::new();
    let mut seen = HashSet::new();
    let mut add = |line: String| {
        let line = truncate_preserving_ends(&line, MAX_PRESERVED_LINE_CHARS);
        if !line.is_empty() && seen.insert(line.clone()) && lines.len() < MAX_CONTEXT_LEDGER_LINES {
            lines.push_back(line);
        }
    };

    for message in messages.iter().rev() {
        for line in message.content.lines().rev() {
            let lower = line.to_ascii_lowercase();
            if [
                "验收",
                "acceptance",
                "未完成",
                "未验证",
                "未收束",
                "blocker",
                "test_result",
                "artifact_file",
                "证据引用",
            ]
            .iter()
            .any(|needle| lower.contains(needle) || line.contains(needle))
            {
                add(format!("验收/证据摘录：{line}"));
            }
        }

        let mut sources = vec![message.content.clone()];
        sources.extend(
            message
                .tool_calls
                .iter()
                .filter_map(|call| serde_json::to_string(&call.arguments).ok()),
        );
        for source in &sources {
            for key in ["taskid", "task_id", "task id", "jobid", "job_id"] {
                if let Some(value) = labeled_value(source, key) {
                    add(format!("后台作业标识（未确认终态）：{value}"));
                }
            }
            if let Some(receipt) = between(source, "〔回执", "〕") {
                add(format!("工具回执引用（不是完成判定）：{}", receipt.trim()));
            }
            if let Some(reference) = between(source, "artifact_file:", "\n")
                .or_else(|| between(source, "evidence_ref:", "\n"))
            {
                add(format!("产物/证据引用：{}", reference.trim()));
            }
        }
    }

    let mut lines: Vec<String> = lines.into_iter().collect();
    lines.reverse();
    let mut ledger = String::new();
    for line in &lines {
        let remaining = MAX_CONTEXT_LEDGER_CHARS.saturating_sub(ledger.chars().count());
        if remaining == 0 {
            break;
        }
        let line = truncate_preserving_ends(line, remaining.saturating_sub(1));
        if line.is_empty() {
            break;
        }
        ledger.push_str(&line);
        ledger.push('\n');
    }
    (ledger, lines.len())
}

fn labeled_value(source: &str, key: &str) -> Option<String> {
    let lower = source.to_ascii_lowercase();
    let start = lower.find(key)? + key.len();
    let tail = source.get(start..)?;
    let tail = tail.trim_start_matches(|c: char| {
        c.is_whitespace() || matches!(c, ':' | '=' | '"' | '\'' | '`')
    });
    let value: String = tail
        .chars()
        .take_while(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | ',' | '}' | ']' | '`'))
        .take(128)
        .collect();
    (!value.is_empty()).then_some(value)
}

fn between(source: &str, start: &str, end: &str) -> Option<String> {
    let start_at = source.find(start)? + start.len();
    let tail = source.get(start_at..)?;
    let end_at = tail.find(end)?;
    Some(tail[..end_at].to_string())
}

impl super::AgentRuntime {
    pub(super) fn enforce_context_budget(
        &self,
        session_id: &str,
        messages: &mut Vec<ChatMessage>,
        tools: &[ToolSpec],
        max_chars: Option<usize>,
    ) -> anyhow::Result<()> {
        // 新模式在call_llm发送检查点投影副本；这里不破坏可恢复的原始轮内wire。
        if self.experiments.context_pruning { return Ok(()); }
        let Some(max_chars) = max_chars else {
            return Ok(());
        };
        let bounded = bound_round_context(messages, tools, max_chars)?;
        if bounded.retained_chars < bounded.original_chars {
            self.tools.emit_and_persist(crate::types::CoreEvent {
                kind: "context.trim".into(),
                session_id: session_id.to_string(),
                payload: serde_json::json!({
                    "source": "round_tool_context",
                    "maxChars": max_chars,
                    "beforeChars": bounded.original_chars,
                    "afterChars": bounded.retained_chars,
                    "removedMessages": bounded.removed_messages,
                    "preservedReferences": bounded.preserved_references,
                }),
            });
            *messages = bounded.messages;
        }
        Ok(())
    }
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
        assert!(bounded.removed_messages > 0 || joined.contains("历史内容已裁剪"));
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
        let bounded = bound_round_context(&messages, &[], 900).unwrap();
        assert!(bounded.retained_chars <= 900);
        assert!(bounded
            .messages
            .iter()
            .all(|message| message.role != "tool"));
    }

    #[test]
    fn omitted_image_history_is_explicitly_reported() {
        let mut image = ChatMessage::user("检查当前页面");
        image.images = vec![format!("data:image/png;base64,{}", "A".repeat(4_000))];
        let bounded =
            bound_round_context(&[ChatMessage::system("system"), image], &[], 900).unwrap();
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
}
