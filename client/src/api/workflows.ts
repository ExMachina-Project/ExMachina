import type { RequestJson, WorkflowRelation } from "./core";

type ObjectValue = Record<string, unknown>;
const isObject = (value: unknown): value is ObjectValue => value !== null && typeof value === "object" && !Array.isArray(value);
const isCount = (value: unknown): value is number => Number.isSafeInteger(value) && (value as number) >= 0;
const isRevision = (value: unknown): value is number => isCount(value) && value > 0;
const isTexts = (value: unknown): value is string[] => Array.isArray(value) && value.every((item) => typeof item === "string");
const optional = (value: ObjectValue, key: string, check: (candidate: unknown) => boolean) => !(key in value) || check(value[key]);
const hasTexts = (value: ObjectValue, keys: string[]) => keys.every((key) => typeof value[key] === "string");
const hasTextLists = (value: ObjectValue, keys: string[]) => keys.every((key) => isTexts(value[key]));

export class WorkflowContractError extends Error {
  constructor() { super("Workflow response does not match the original session contract"); }
}

export function parseWorkflowRelation(value: unknown, sessionId: string): WorkflowRelation {
  if (!isObject(value) || value.sessionId !== sessionId || typeof value.todoPresent !== "boolean"
    || !isObject(value.plan) || !["plan", "execute"].includes(value.plan.mode as string)
    || !Array.isArray(value.plan.items) || !isCount(value.plan.count) || value.plan.count !== value.plan.items.length) {
    throw new WorkflowContractError();
  }
  const ids = new Set<string>();
  for (const item of value.plan.items) {
    if (!isObject(item) || !hasTexts(item, ["id", "tool", "target", "action", "createdAt"])
      || !("args" in item) || ids.has(item.id as string)) throw new WorkflowContractError();
    ids.add(item.id as string);
  }
  if (value.goal !== null) {
    const goal = value.goal;
    if (!isObject(goal) || !hasTexts(goal, ["id", "objective", "createdAt", "updatedAt"])
      || !isRevision(goal.revision) || !["active", "paused", "completed", "blocked", "cleared"].includes(goal.status as string)
      || !hasTextLists(goal, ["acceptance", "verification"]) || !isCount(goal.continueRoundsUsed)
      || !optional(goal, "autoContinue", (candidate) => typeof candidate === "boolean")
      || !optional(goal, "tokenBudget", isCount) || !optional(goal, "note", (candidate) => typeof candidate === "string")
      || !optional(goal, "audit", isTexts)) throw new WorkflowContractError();
  }
  if (value.spec !== null) {
    const spec = value.spec;
    if (!isObject(spec) || !hasTexts(spec, ["id", "objective", "source", "updatedAt"])
      || !isRevision(spec.revision) || !hasTextLists(spec, ["scope", "constraints", "acceptance", "verification"])
      || typeof spec.redacted !== "boolean" || !optional(spec, "goalId", (candidate) => typeof candidate === "string")) {
      throw new WorkflowContractError();
    }
  }
  return value as unknown as WorkflowRelation;
}

export async function readWorkflow(req: RequestJson, sessionId: string): Promise<WorkflowRelation> {
  return parseWorkflowRelation(await req<unknown>(`/sessions/${encodeURIComponent(sessionId)}/workflow`), sessionId);
}
