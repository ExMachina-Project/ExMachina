use super::*;

const MARKERS: &[&str] = &[
    "exit_code=23",
    "exitCode=23",
    "exit code 23",
    "退出码 23",
    "错误 unavailable",
    "failure=timeout",
    "unconfirmed write",
    "call_id=call-required",
    "callId=call-required",
    "call id call-required",
    "task id task-required",
    "job id job-required",
    "test_result=not-run",
    "blocker=missing-input",
    "未验证",
    "未收束",
    "待处理",
];

fn messages(body: String) -> Vec<ChatMessage> {
    let mut call = ChatMessage::assistant("");
    call.tool_calls.push(ToolCall {
        id: "call-observe".into(),
        name: "terminal".into(),
        arguments: serde_json::json!({"command":"fixture"}),
    });
    vec![
        ChatMessage::system("Keep original completion evidence."),
        ChatMessage::user("Check this task."),
        call,
        tool_message("call-observe", body),
    ]
}

#[test]
fn budget_trimming_preserves_status_and_reference_lines_in_their_original_envelope() {
    let noise = "ordinary output ".repeat(1_000);
    for marker in MARKERS {
        let evidence = format!("{marker} original-status-END");
        let messages = messages(format!("{noise}\n{evidence}\n{noise}"));
        let original = serde_json::to_value(&messages).unwrap();
        let bounded = bound_round_context(&messages, &[], 1_800).unwrap();
        assert!(bounded.messages[3].content.contains(&evidence), "{marker}");
        assert_eq!(bounded.preserved_references, 1, "{marker}");
        assert_eq!(bounded.messages[3].tool_call_id, messages[3].tool_call_id);
        assert_eq!(bounded.messages[3].name, messages[3].name);
        assert_eq!(bounded.messages[3].role, "tool");
        assert_eq!(
            serde_json::to_value(&bounded.messages[2]).unwrap(),
            serde_json::to_value(&messages[2]).unwrap()
        );
        assert_eq!(bounded.messages[0].content, messages[0].content);
        assert_eq!(bounded.messages[1].content, messages[1].content);
        validate_batches(&bounded.messages).unwrap();
        assert!(bounded.retained_chars <= 1_800);
        assert_eq!(
            bounded.retained_chars,
            request_chars(&bounded.messages, &[]).unwrap()
        );
        assert_eq!(serde_json::to_value(&messages).unwrap(), original);
    }
}

#[test]
fn oversized_status_lines_block_instead_of_losing_the_middle_of_the_evidence() {
    for marker in MARKERS {
        let messages = messages(format!("{marker} {} END", "original ".repeat(1_000)));
        let original = serde_json::to_value(&messages).unwrap();
        assert!(
            bound_round_context(&messages, &[], 1_800).is_err(),
            "{marker}"
        );
        assert_eq!(serde_json::to_value(&messages).unwrap(), original);
    }
}
