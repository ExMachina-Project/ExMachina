import type { RequestJson } from "./core";

export interface PeerStartOptions { instances: string[]; reporterIndex?: number }
export type PeerRunStatus = "active" | "completed" | "partial" | "blocked" | "cancelled" | "interrupted";
export type PeerTaskStatus = "proposed" | "ready" | "claimed" | "running" | "review" | "done" | "blocked" | "cancelled" | "interrupted";
export interface PeerInstance { id: string; definitionId: string; name: string; evidenceSession: string; status: "idle" | "running" | "stopped" | "interrupted"; modelCalls: number }
export interface PeerTask {
  id: string; revision: number; objective: string; acceptance: string[]; dependencies: string[];
  owner: string | null; proposedBy: string | null; suggestedOwner: string | null; status: PeerTaskStatus;
  transfers: number; transfer: { to: string; proposedAtRevision: number } | null;
  evidence: string[]; blockers: string[]; result: string | null; completionReason: string | null; userAccepted: boolean;
}
export interface PeerMessage { id: string; fromInstance: string; toInstance: string; taskRef: string; causalRef: string | null; sequence: number; text: string }
export interface PeerRunSummary {
  id: string; sessionId: string; groupId: string; revision: number; status: PeerRunStatus; objective: string;
  reporter: string; reporterReason: string; startedAtMs: number; deadlineAtMs: number;
  modelCalls: number; knownTokens: number; reservedTokens: number; taskCount: number;
}
export type PeerWriteResolution = "confirmed_applied" | "confirmed_not_applied";
export interface PeerWriteVerification { runId: string; instanceId: string; epoch: number; actionDigest: string; resolution: PeerWriteResolution; evidence: string; actor: string; occurredAt: string }
export interface PeerWriteAction {
  id: string; sessionId: string; evidenceSessionId: string; callId: string; tool: string; effect: "may_write";
  state: "started" | "returned" | "interrupted"; resultOk: boolean | null; requiresVerification: boolean;
  node: { sessionId: string; graphId: string; nodeId: string; executionId: string };
}
export interface PeerProjectWrite {
  epoch: number; pendingInstance: string | null; actionDigest: string; actions: PeerWriteAction[];
  hasLiveHost: boolean; storageUnconfirmed: boolean; lastVerification: PeerWriteVerification | null;
}
export interface PeerRun extends PeerRunSummary { instances: PeerInstance[]; tasks: PeerTask[]; messages: PeerMessage[]; blockers: string[]; report: string | null; projectWrite?: PeerProjectWrite | null }
export type PeerControl = { action: "stop_run" }
  | { action: "stop_instance" | "set_reporter"; instanceId: string }
  | { action: "accept_task"; taskId: string; expectedTaskRevision: number }
  | { action: "dispute_task"; taskId: string; expectedTaskRevision: number; reason: string }
  | { action: "verify_project_write"; expectedEpoch: number; actionDigest: string; writerQuiescent: boolean; resolution: PeerWriteResolution; evidence: string };

const runStates = new Set(["active", "completed", "partial", "blocked", "cancelled", "interrupted"]);
const taskStates = new Set(["proposed", "ready", "claimed", "running", "review", "done", "blocked", "cancelled", "interrupted"]);
const safeInteger = (value: unknown): value is number => typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
const object = (value: unknown): value is Record<string, unknown> => !!value && typeof value === "object" && !Array.isArray(value);
const strings = (value: unknown, max: number): value is string[] => Array.isArray(value) && value.length <= max && value.every((item) => typeof item === "string");
const reference = (value: unknown): value is string => typeof value === "string" && /^[A-Za-z0-9_:-]{1,128}$/.test(value);
const digest = (value: unknown): value is string => typeof value === "string" && /^[a-f0-9]{64}$/.test(value);
const resolution = (value: unknown): value is PeerWriteResolution => value === "confirmed_applied" || value === "confirmed_not_applied";
function summary(value: unknown, session: string): PeerRunSummary {
  if (!object(value) || value.sessionId !== session || !reference(value.id) || !reference(value.groupId)
    || !safeInteger(value.revision) || value.revision < 1 || !runStates.has(String(value.status)) || typeof value.objective !== "string"
    || !reference(value.reporter) || typeof value.reporterReason !== "string"
    || ![value.startedAtMs, value.deadlineAtMs, value.modelCalls, value.knownTokens, value.reservedTokens, value.taskCount].every(safeInteger)
    || Number(value.startedAtMs) < 1 || Number(value.deadlineAtMs) <= Number(value.startedAtMs)
    || Number(value.deadlineAtMs) - Number(value.startedAtMs) > 600000
    || Number(value.taskCount) < 1 || Number(value.taskCount) > 128 || Number(value.modelCalls) > 64 || Number(value.knownTokens) + Number(value.reservedTokens) > 262144) {
    throw new Error("平级根快照格式、会话归属或安全整数无效");
  }
  return value as unknown as PeerRunSummary;
}
export function parsePeerRun(value: unknown, session: string, run: string): PeerRun {
  const head = summary(value, session);
  if (head.id !== run || !object(value) || !Array.isArray(value.instances) || value.instances.length < 2 || value.instances.length > 8
    || !Array.isArray(value.tasks) || value.tasks.length > 128 || !Array.isArray(value.messages) || value.messages.length > 256
    || !strings(value.blockers, 256) || !(value.report == null || typeof value.report === "string")) throw new Error("平级任务板回执不符");
  const members = new Set<string>(); const tasks = new Set<string>(); const evidenceSessions = new Set<string>();
  for (const member of value.instances) {
    if (!object(member) || !reference(member.id) || typeof member.name !== "string" || !reference(member.definitionId)
      || !reference(member.evidenceSession) || member.evidenceSession === session || !["idle", "running", "stopped", "interrupted"].includes(String(member.status))
      || !safeInteger(member.modelCalls) || member.modelCalls > 24 || members.has(member.id) || evidenceSessions.has(member.evidenceSession)) throw new Error("实例快照无效");
    members.add(member.id); evidenceSessions.add(member.evidenceSession);
  }
  if (!members.has(head.reporter) || (value.instances as PeerInstance[]).reduce((sum, member) => sum + member.modelCalls, 0) !== head.modelCalls) throw new Error("汇报者或根/实例用量归属不符");
  const activeOwners = new Set<string>();
  for (const task of value.tasks) {
    if (!object(task) || !reference(task.id) || tasks.has(task.id) || !safeInteger(task.revision) || task.revision < 1
      || !taskStates.has(String(task.status)) || typeof task.objective !== "string" || !strings(task.acceptance, 16) || !task.acceptance.length
      || !strings(task.dependencies, 32) || !strings(task.evidence, 32) || !strings(task.blockers, 16)
      || !(task.owner == null || (typeof task.owner === "string" && members.has(task.owner)))
      || ![task.proposedBy, task.suggestedOwner].every((id) => id == null || (typeof id === "string" && members.has(id)))
      || !safeInteger(task.transfers) || task.transfers > 4
      || !(task.transfer == null || (object(task.transfer) && members.has(String(task.transfer.to)) && safeInteger(task.transfer.proposedAtRevision) && task.transfer.proposedAtRevision === task.revision))
       || !(task.result == null || typeof task.result === "string") || !(task.completionReason == null || ["completed", "in_progress", "blocked", "awaiting_decision", "cancelled", "timed_out", "failed"].includes(String(task.completionReason)))
       || typeof task.userAccepted !== "boolean" || (task.status === "done" && !task.userAccepted)) throw new Error("事项状态、版本或归属无效");
    if (new Set(task.dependencies).size !== task.dependencies.length || new Set(task.evidence).size !== task.evidence.length
      || ((task.status === "review" || task.status === "done") && (task.owner == null || !task.evidence.length || task.result == null))
      || (task.status === "done" && (task.completionReason !== "completed" || task.blockers.length))
      || (task.transfer != null && (task.status !== "claimed" || (task.transfer as { to: string }).to === task.owner))) throw new Error("事项证据、依赖或转交状态无效");
    if (task.status === "claimed" || task.status === "running") {
      if (typeof task.owner !== "string" || activeOwners.has(task.owner)) throw new Error("实例存在重复或缺失的活动所有权");
      activeOwners.add(task.owner);
    }
    tasks.add(task.id);
  }
  for (const task of value.tasks as PeerTask[]) if (task.dependencies.some((id) => !tasks.has(id) || id === task.id)) throw new Error("依赖越出本根");
  if (head.taskCount !== tasks.size) throw new Error("任务数量与摘要不同");
  if (head.status === "completed" && (value.tasks as PeerTask[]).some((task) => task.status !== "done")) throw new Error("根不能把未验收事项声明为完成");
  const byId = new Map((value.tasks as PeerTask[]).map((task) => [task.id, task]));
  for (const task of byId.values()) {
    const pending = [...task.dependencies]; const visited = new Set<string>();
    while (pending.length) { const id = pending.pop()!; if (id === task.id) throw new Error("任务依赖成环"); if (!visited.has(id)) { visited.add(id); pending.push(...byId.get(id)!.dependencies); } }
  }
  const messages = new Map<string, PeerMessage>();
  for (const [index, item] of value.messages.entries()) {
    if (!object(item) || !reference(item.id) || messages.has(item.id) || typeof item.text !== "string" || item.sequence !== index + 1
       || item.fromInstance === item.toInstance || !members.has(String(item.fromInstance)) || !members.has(String(item.toInstance)) || !tasks.has(String(item.taskRef))) throw new Error("协作消息引用无效");
    if (item.causalRef != null) {
      const cause = messages.get(String(item.causalRef));
      if (!cause || cause.toInstance !== item.fromInstance || cause.taskRef !== item.taskRef) throw new Error("协作消息因果引用无效");
    }
    messages.set(item.id, item as unknown as PeerMessage);
  }
  if (value.projectWrite != null) {
    const project = value.projectWrite;
    if (!object(project) || !safeInteger(project.epoch) || !digest(project.actionDigest)
      || !(project.pendingInstance == null || members.has(String(project.pendingInstance)))
      || typeof project.hasLiveHost !== "boolean" || typeof project.storageUnconfirmed !== "boolean"
      || !Array.isArray(project.actions) || project.actions.length > 2000) throw new Error("项目写屏障快照无效");
    const pendingMember = (value.instances as PeerInstance[]).find((member) => member.id === project.pendingInstance);
    const actionIds = new Set<string>();
    for (const action of project.actions) {
       if (!object(action) || !reference(action.id) || actionIds.has(action.id) || action.sessionId !== session || action.evidenceSessionId !== pendingMember?.evidenceSession
        || typeof action.callId !== "string" || typeof action.tool !== "string" || action.effect !== "may_write"
        || !["started", "returned", "interrupted"].includes(String(action.state)) || typeof action.requiresVerification !== "boolean"
        || !(action.resultOk == null || typeof action.resultOk === "boolean") || !object(action.node)
         || action.node.sessionId !== session || action.node.graphId !== run || !reference(action.node.executionId)
         || !tasks.has(String(action.node.nodeId))) throw new Error("项目写动作不属于原根/实例");
       actionIds.add(action.id);
    }
    if (project.lastVerification != null) {
      const verified = project.lastVerification;
       if (!object(verified) || verified.runId !== run || !members.has(String(verified.instanceId)) || !safeInteger(verified.epoch) || verified.epoch >= project.epoch
        || !digest(verified.actionDigest) || !resolution(verified.resolution) || typeof verified.evidence !== "string"
        || typeof verified.actor !== "string" || typeof verified.occurredAt !== "string") throw new Error("项目写核验记录无效");
    }
  }
  return value as unknown as PeerRun;
}
export function createPeerApi(req: RequestJson) {
  const requireFeature = async (signal?: AbortSignal) => {
    signal?.throwIfAborted();
    const health = await req<{ features?: unknown }>("/health", signal ? { signal } : undefined);
    signal?.throwIfAborted();
    if (!Array.isArray(health.features) || !health.features.includes("peer-agent-groups-v1")) throw new Error("网关不支持平级任务板；不会回落到层级执行");
  };
  const base = (session: string) => `/sessions/${encodeURIComponent(session)}/peer-runs`;
  const scoped = (workspace: string, init?: RequestInit): RequestInit => {
    if (!workspace.trim()) throw new Error("平级任务板需要原会话冻结项目");
    return { ...init, headers: { ...Object.fromEntries(new Headers(init?.headers).entries()), "X-Exm-Workspace": encodeURIComponent(workspace) } };
  };
  return {
    list: async (session: string, workspace: string, signal?: AbortSignal) => {
      const path = base(session); const init = scoped(workspace, { signal }); await requireFeature(signal);
      const values = await req<unknown>(path, init); signal?.throwIfAborted();
      if (!Array.isArray(values) || values.length > 256) throw new Error("根任务清单无效");
      const list = values.map((value) => summary(value, session));
      if (new Set(list.map((run) => run.id)).size !== list.length) throw new Error("根任务清单包含重复标识");
      return list;
    },
    detail: async (session: string, run: string, workspace: string, signal?: AbortSignal) => {
      const path = `${base(session)}/${encodeURIComponent(run)}`; const init = scoped(workspace, { signal }); await requireFeature(signal);
      const result = await req<unknown>(path, init); signal?.throwIfAborted(); return parsePeerRun(result, session, run);
    },
    control: async (session: string, run: string, workspace: string, expectedRevision: number, command: PeerControl, signal?: AbortSignal) => {
      if (!safeInteger(expectedRevision) || expectedRevision < 1) throw new Error("CAS版本无效");
      const path = `${base(session)}/${encodeURIComponent(run)}/control`;
      const init = scoped(workspace, { method: "POST", body: JSON.stringify({ expectedRevision, command }), signal }); await requireFeature(signal);
      const result = await req<unknown>(path, init); signal?.throwIfAborted();
      const receipt = parsePeerRun(result, session, run);
      if (receipt.revision <= expectedRevision
        || (command.action === "stop_instance" && !receipt.instances.some((member) => member.id === command.instanceId && member.status === "stopped"))
        || (command.action === "stop_run" && receipt.status !== "cancelled")
        || (command.action === "set_reporter" && receipt.reporter !== command.instanceId)) throw new Error("平级裁决回执版本或目标不符");
      return receipt;
    },
    recover: async (session: string, run: string, workspace: string, expectedRevision: number, signal?: AbortSignal) => {
      if (!safeInteger(expectedRevision) || expectedRevision < 1) throw new Error("CAS版本无效");
      const path = `${base(session)}/${encodeURIComponent(run)}/recover`;
      const init = scoped(workspace, { method: "POST", body: JSON.stringify({ expectedRevision }), signal }); await requireFeature(signal);
      const result = await req<unknown>(path, init); signal?.throwIfAborted();
      const receipt = parsePeerRun(result, session, run);
      if (receipt.revision <= expectedRevision || receipt.status === "active") throw new Error("平级恢复回执版本或状态不符");
      return receipt;
    },
  };
}
export type PeerApi = ReturnType<typeof createPeerApi>;
