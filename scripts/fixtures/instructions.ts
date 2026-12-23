/** 仅用于隔离协议/界面回归，不是已执行的验收记录或真实用户材料。 */
import type { InstructionSnapshot } from "../../client/src/api/instructions";

export function instructionFixture(sessionId = "a", workspace = "/fixture/project"): InstructionSnapshot {
  const text = "不要改动生产配置。"; const prefix = "SOURCE-ONLY-ON-EXPAND\n";
  const authority = { actor: "fixture-owner", session: sessionId, project: workspace, entry: "http" };
  const source = { messageId: "message-1", sourceVersion: "a".repeat(64), authority, text: prefix + text,
    taskRef: "task-a", generation: "generation-1", order: 1, processed: true, attempt: null };
  const pending = { messageId: "message-2", sourceVersion: "b".repeat(64), authority, text: "保留完整原输入，等待用户核对。",
    taskRef: "task-a", generation: "generation-1", order: 6, processed: false, attempt: "attempt-2" };
  return { protocolVersion: 1, sessionId, workspace, revision: 7, enabled: true, needsReconcile: false, closed: false, taskRef: "task-a", inputHead: "c".repeat(64),
    entries: [{ id: "i-rule", sessionId, actor: authority.actor, scope: { kind: "session" }, kind: "prohibition", text, status: "active", pinned: false, revision: 7,
      sources: [{ messageId: source.messageId, sourceVersion: source.sourceVersion, start: Array.from(prefix).length, end: Array.from(source.text).length }], supersedes: null, evidence: [] }],
    sources: [source, pending], pendingInputs: [pending], history: [{ id: "event-7", revision: 7, action: "extracted", actor: "host", ids: ["i-rule"], at: "2026-01-01T00:00:00Z" }], retryAutomatically: false };
}
