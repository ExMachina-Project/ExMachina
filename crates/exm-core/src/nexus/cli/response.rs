//! 只交付原生协议中已完成的最终正文，忽略过程、工具和思考内容。
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;

fn json(bytes: &[u8]) -> Result<Value> {
    serde_json::from_slice(bytes).map_err(|_| anyhow::anyhow!("CLI 返回的 JSON 无效"))
}

pub(super) fn parse(kind: &str, raw: &[u8]) -> Result<String> {
    let mut answer = String::new();
    if kind == "claude" {
        let value = json(raw)?;
        ensure!(
            value["type"] == "result"
                && value["subtype"] == "success"
                && value["is_error"] == false,
            "Claude Code 未成功完成本次请求"
        );
        answer.push_str(
            value["result"]
                .as_str()
                .context("Claude Code 缺少最终答复")?,
        );
    } else {
        let mut complete = false;
        for line in raw
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
        {
            let event = json(line)?;
            let tag = event["type"].as_str().context("CLI 事件缺少类型")?;
            match (kind, tag) {
                (_, "error" | "turn.failed" | "session.error") => bail!("CLI 未成功完成本次请求"),
                ("codex", "turn.started") | ("opencode", "step_start") => {
                    answer.clear();
                    complete = false;
                }
                ("codex", "item.completed") if event["item"]["type"] == "agent_message" => {
                    ensure!(!complete, "Codex 事件顺序无效");
                    answer.clear();
                    if event["item"]["phase"] != "commentary" {
                        answer.push_str(
                            event["item"]["text"]
                                .as_str()
                                .context("Codex 答复格式无效")?,
                        );
                    }
                }
                ("codex", "turn.completed") => complete = true,
                ("opencode", "text") => {
                    ensure!(!complete, "OpenCode 事件顺序无效");
                    answer.push_str(
                        event["part"]["text"]
                            .as_str()
                            .context("OpenCode 答复格式无效")?,
                    );
                }
                ("opencode", "step_finish") => complete = event["part"]["reason"] == "stop",
                _ => {}
            }
        }
        ensure!(complete, "CLI 未返回完整结束事件");
    }
    ensure!(!answer.trim().is_empty(), "CLI 未返回最终答复");
    Ok(answer)
}
