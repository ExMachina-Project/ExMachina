import type { WorkflowRelation } from "../../client/src/api/core";

export function workflowFixture(sessionId = "a"): WorkflowRelation {
  const time = "2026-12-30T00:00:00Z";
  return { sessionId, goal: { id: "fixture-goal", revision: 2, objective: "Inspect isolated fixture", status: "paused",
    acceptance: ["Read original bytes"], verification: [], continueRoundsUsed: 0, createdAt: time, updatedAt: time },
    spec: { id: "fixture-spec", revision: 1, goalId: "fixture-goal", objective: "Inspect isolated fixture",
      scope: ["temporary project"], constraints: ["Do not publish"], acceptance: ["Read original bytes"], verification: [],
      source: "user", updatedAt: time, redacted: false },
    plan: { mode: "plan", count: 1, items: [{ id: "fixture-plan", tool: "edit", target: "unused.txt", action: "edit",
      args: { path: "unused.txt" }, createdAt: time }] }, todoPresent: false };
}
