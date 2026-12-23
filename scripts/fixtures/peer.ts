import type { PeerRun } from "../../client/src/api/peer";

/** 仅供隔离REST/UI夹具；不把静态success文本当真实执行验收。 */
export function peerFixture(sessionId = "a"): PeerRun {
  return {
    id: `peer-${sessionId}`, sessionId, groupId: "peer-fixture", revision: 7, status: "active", objective: "保持原项目权限并提交可核验产物",
    reporter: "instance-0", reporterReason: "用户明确选择，仅汇总", startedAtMs: 1796200000000, deadlineAtMs: 1796200600000,
    modelCalls: 3, knownTokens: 120, reservedTokens: 2048, taskCount: 1,
    instances: [0, 1].map((index) => ({ id: `instance-${index}`, definitionId: "reviewer", name: `同档案实例 ${index + 1}`,
      evidenceSession: `evidence-${sessionId}-${index}`, status: "idle", modelCalls: index + 1 })),
    tasks: [{ id: "task-1", revision: 3, objective: "原根的待验收事项", acceptance: ["独立核验真实产物"], dependencies: [], owner: "instance-0",
      proposedBy: "instance-1", suggestedOwner: "instance-0", status: "review", transfers: 0, transfer: null,
      evidence: ["host-call-1"], blockers: [], result: "只有工具回执，不是用户验收", completionReason: "completed", userAccepted: false }],
    messages: [{ id: "message-1", fromInstance: "instance-1", toInstance: "instance-0", taskRef: "task-1", causalRef: null, sequence: 1, text: "定向公共材料，不广播其他私有历史" }],
    blockers: [], report: null, projectWrite: null,
  };
}
