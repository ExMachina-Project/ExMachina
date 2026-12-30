import type { RequestJson } from "./core";

export type ProjectionAction = { action: "keep" | "exclude" } | { action: "summarize"; summary: string };
export interface PruneDecision { sourceVersion: string; reason: string; action: ProjectionAction }
export interface PruneFragmentState { decision: PruneDecision | null; pinned: boolean; restored: boolean }
export interface PruneSource {
  fragmentId: string; sourceRef: string; sourceVersion: string; role: string; order: number; chars: number;
  protection: string[]; supersededBy: string | null; toolEnvelope: boolean;
  taskRefs: string[]; protectionVersion: string | null;
}
export interface PruneFragment { source: PruneSource; state: PruneFragmentState; applied: boolean; originalAvailable: boolean }
export interface PruneChange { fragmentId: string; before: PruneFragmentState; after: PruneFragmentState }
export interface PruneBatch { id: string; revision: number; origin: string; changes: PruneChange[]; beforeChars?: number | null; afterChars?: number | null }
export interface PruneAttempt {
  id: string; rootExecution: string; candidateDigest: string; model: string; startedAtMs: number;
  reservedTokens: number; actualTokens: number | null; status: string;
}
export interface PruneSnapshot {
  sessionId: string; revision: number; enabled: boolean; storageUnconfirmed: boolean;
  fragments: PruneFragment[]; history: PruneBatch[]; attempts: PruneAttempt[];
}
export interface PruneOriginal {
  sessionId: string; revision: number; fragment: PruneSource; originalAvailable: boolean;
  messages: { role: string; content: string; tool_calls?: unknown[]; tool_call_id?: string | null; name?: string | null; images?: string[] }[];
}
export type PruneControl = { action: "pin" | "unpin" | "restore"; fragmentId: string } | { action: "undo"; batchId: string };

const object = (value: unknown): value is Record<string, unknown> => !!value && typeof value === "object" && !Array.isArray(value);
const integer = (value: unknown): value is number => typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
const reference = (value: unknown): value is string => typeof value === "string" && /^[A-Za-z0-9_:-]{1,128}$/.test(value);
const hash = (value: unknown): value is string => typeof value === "string" && /^[a-f0-9]{64}$/.test(value);
const keys = (value: Record<string, unknown>, allowed: string[]) => Object.keys(value).every((key) => allowed.includes(key));
function source(value: unknown): value is PruneSource {
  if (!object(value) || !reference(value.fragmentId) || !reference(value.sourceRef) || !hash(value.sourceVersion)) return false;
  if (value.fragmentId.startsWith("legacy-") || value.sourceRef === "legacy-summary") {
    if (value.fragmentId !== `legacy-${value.sourceVersion}` || value.sourceRef !== "legacy-summary"
      || value.role !== "user" || value.toolEnvelope !== false || value.supersededBy !== null
      || !Array.isArray(value.protection) || !value.protection.includes("legacy_original_unavailable")) return false;
  }
  return typeof value.role === "string"
    && keys(value, ["fragmentId", "sourceRef", "sourceVersion", "role", "order", "chars", "protection", "supersededBy", "toolEnvelope", "taskRefs", "protectionVersion"])
    && ["user", "system", "assistant"].includes(value.role) && integer(value.order) && integer(value.chars) && typeof value.toolEnvelope === "boolean"
    && (value.supersededBy === null || reference(value.supersededBy)) && Array.isArray(value.protection)
    && value.protection.every((item) => typeof item === "string") && new Set(value.protection).size === value.protection.length
    && Array.isArray(value.taskRefs) && value.taskRefs.every((item) => typeof item === "string" && !!item)
    && (value.protectionVersion === null || hash(value.protectionVersion));
}
export function isLegacySummary(source: PruneSource): boolean {
  return source.fragmentId.startsWith("legacy-") && source.sourceRef === "legacy-summary";
}
function state(value: unknown): value is PruneFragmentState {
  if (!object(value) || !keys(value, ["decision", "pinned", "restored"]) || typeof value.pinned !== "boolean" || typeof value.restored !== "boolean") return false;
  if (value.decision === null) return true;
  const decision = value.decision;
  return object(decision) && keys(decision, ["sourceVersion", "reason", "action"]) && hash(decision.sourceVersion) && typeof decision.reason === "string" && !!decision.reason.trim() && decision.reason.length <= 1024
    && object(decision.action) && ((["keep", "exclude"].includes(String(decision.action.action)) && keys(decision.action, ["action"]))
      || (decision.action.action === "summarize" && keys(decision.action, ["action", "summary"]) && typeof decision.action.summary === "string" && !!decision.action.summary.trim() && decision.action.summary.length <= 8192));
}
export function parsePruneSnapshot(value: unknown, session: string): PruneSnapshot {
  if (!object(value) || !keys(value, ["sessionId", "revision", "enabled", "storageUnconfirmed", "fragments", "history", "attempts"]) || value.sessionId !== session || !integer(value.revision) || typeof value.enabled !== "boolean" || typeof value.storageUnconfirmed !== "boolean"
    || !Array.isArray(value.fragments) || !Array.isArray(value.history) || value.history.length > 256 || !Array.isArray(value.attempts) || value.attempts.length > 256) throw new Error("片段投影快照格式或原会话不符");
  const ids = new Set<string>(); const batches = new Set<string>(); const attempts = new Set<string>();
  for (const fragment of value.fragments) {
    if (!object(fragment) || !keys(fragment, ["source", "state", "applied", "originalAvailable"]) || !source(fragment.source) || !state(fragment.state) || ids.has(fragment.source.fragmentId)
      || typeof fragment.applied !== "boolean" || typeof fragment.originalAvailable !== "boolean"
      || (isLegacySummary(fragment.source) && fragment.originalAvailable)
      || (fragment.applied && (!fragment.originalAvailable || !value.enabled || value.storageUnconfirmed || fragment.state.pinned || fragment.state.restored || fragment.source.protection.length
        || !fragment.state.decision || fragment.state.decision.action.action === "keep" || fragment.state.decision.sourceVersion !== fragment.source.sourceVersion))) throw new Error("片段来源、保护或投影状态无效");
    ids.add(fragment.source.fragmentId);
  }
  for (const batch of value.history) {
    if (!object(batch) || !keys(batch, ["id", "revision", "origin", "changes", "beforeChars", "afterChars"]) || !reference(batch.id) || batches.has(batch.id) || !integer(batch.revision) || batch.revision > value.revision || typeof batch.origin !== "string"
      || !Array.isArray(batch.changes) || batch.changes.length > 32 || ![batch.beforeChars, batch.afterChars].every((item) => item == null || integer(item))) throw new Error("投影批次版本无效");
    const changed = new Set<string>();
    for (const change of batch.changes) {
      if (!object(change) || !keys(change, ["fragmentId", "before", "after"]) || !reference(change.fragmentId) || changed.has(change.fragmentId) || !state(change.before) || !state(change.after)) throw new Error("投影批次片段无效");
      changed.add(change.fragmentId);
    }
    batches.add(batch.id);
  }
  for (const attempt of value.attempts) {
    if (!object(attempt) || !keys(attempt, ["id", "rootExecution", "candidateDigest", "model", "startedAtMs", "reservedTokens", "actualTokens", "status"]) || !reference(attempt.id) || attempts.has(attempt.id) || !reference(attempt.rootExecution) || !hash(attempt.candidateDigest)
      || typeof attempt.model !== "string" || !attempt.model.trim() || !integer(attempt.startedAtMs) || attempt.startedAtMs === 0 || !integer(attempt.reservedTokens) || attempt.reservedTokens === 0
      || !(attempt.actualTokens === null || (integer(attempt.actualTokens) && attempt.actualTokens > 0 && attempt.actualTokens <= attempt.reservedTokens))
      || !["usage_unknown", "receipt_unknown", "returned", "stale"].includes(String(attempt.status))
      || (["usage_unknown", "receipt_unknown"].includes(String(attempt.status)) !== (attempt.actualTokens === null))) throw new Error("治理用量或调用归属无效");
    attempts.add(attempt.id);
  }
  for (const fragment of value.fragments) {
    const replacement = value.fragments.find((other) => other.source.fragmentId === fragment.source.supersededBy);
    if (fragment.applied && (!replacement?.originalAvailable || replacement === fragment || replacement.applied
      || !(replacement.source.protection.length || replacement.state.pinned || replacement.state.restored))) throw new Error("生效投影缺少仍完整保留的同目录替代来源");
  }
  return value as unknown as PruneSnapshot;
}
export function parsePruneOriginal(value: unknown, session: string, fragment: string): PruneOriginal {
  if (!object(value) || !keys(value, ["sessionId", "revision", "fragment", "originalAvailable", "messages"]) || value.sessionId !== session || !integer(value.revision) || !source(value.fragment) || value.fragment.fragmentId !== fragment
    || typeof value.originalAvailable !== "boolean" || value.originalAvailable === isLegacySummary(value.fragment)
    || !Array.isArray(value.messages) || !value.messages.length
    || !value.messages.every((message) => object(message) && keys(message, ["role", "content", "tool_calls", "tool_call_id", "name", "images"])
      && typeof message.role === "string" && ["user", "system", "assistant", "tool"].includes(message.role) && typeof message.content === "string"
      && (message.tool_calls === undefined || Array.isArray(message.tool_calls))
      && (message.tool_call_id == null || typeof message.tool_call_id === "string")
      && (message.name == null || typeof message.name === "string")
      && (message.images === undefined || (Array.isArray(message.images) && message.images.every((item) => typeof item === "string"))))) throw new Error("原片段展开回执不符");
  if (isLegacySummary(value.fragment) && (value.messages.length !== 1 || value.messages[0].role !== "user"
    || value.messages[0].images?.length || !value.messages[0].content.trim())) throw new Error("旧摘要不是可恢复的原始消息");
  const pending = new Map<string, string>(); const seen = new Set<string>();
  for (const message of value.messages) {
    if (message.role === "tool") {
      if (typeof message.tool_call_id !== "string" || !pending.has(message.tool_call_id) || message.tool_calls?.length
        || (message.name != null && message.name !== pending.get(message.tool_call_id))) throw new Error("原片段工具结果不匹配");
      pending.delete(message.tool_call_id);
    } else {
      if (pending.size || message.tool_call_id != null || (message.tool_calls?.length && message.role !== "assistant")) throw new Error("原片段工具封套不完整");
      for (const call of message.tool_calls ?? []) {
        if (!object(call) || !keys(call, ["id", "name", "arguments"]) || typeof call.id !== "string" || !call.id || seen.has(call.id)
          || typeof call.name !== "string" || !call.name || !Object.hasOwn(call, "arguments")) throw new Error("原片段工具调用无效");
        pending.set(call.id, call.name); seen.add(call.id);
      }
    }
  }
  if (pending.size) throw new Error("原片段缺少工具结果");
  return value as unknown as PruneOriginal;
}
export function createContextPruningApi(req: RequestJson) {
  const requireFeature = async (signal?: AbortSignal) => {
    signal?.throwIfAborted();
    const health = await req<{ features?: unknown }>("/health", signal ? { signal } : undefined);
    signal?.throwIfAborted();
    if (!Array.isArray(health.features) || !health.features.includes("context-pruning-v1")) throw new Error("网关不支持片段投影协议；不会调用旧全量压缩替代");
  };
  const base = (session: string) => {
    if (!reference(session)) throw new Error("原会话标识无效");
    return `/sessions/${encodeURIComponent(session)}/context-pruning`;
  };
  const scoped = (workspace: string, init?: RequestInit): RequestInit => {
    if (!workspace.trim()) throw new Error("片段管理需要原会话冻结项目");
    const headers = new Headers(init?.headers); headers.set("X-Exm-Workspace", encodeURIComponent(workspace));
    return { ...init, headers };
  };
  return {
    list: async (session: string, workspace: string, signal?: AbortSignal) => {
      const path = base(session); const init = scoped(workspace, { signal }); await requireFeature(signal);
      const result = await req<unknown>(path, init); signal?.throwIfAborted(); return parsePruneSnapshot(result, session);
    },
    show: async (session: string, workspace: string, fragment: string, signal?: AbortSignal) => {
      if (!reference(fragment)) throw new Error("片段标识无效");
      const path = `${base(session)}/fragments/${encodeURIComponent(fragment)}`; const init = scoped(workspace, { signal }); await requireFeature(signal);
      const result = await req<unknown>(path, init); signal?.throwIfAborted(); return parsePruneOriginal(result, session, fragment);
    },
    control: async (session: string, workspace: string, expectedRevision: number, command: PruneControl, signal?: AbortSignal) => {
      if (!integer(expectedRevision) || !object(command) || !(command.action === "undo"
        ? keys(command, ["action", "batchId"]) && reference(command.batchId)
        : ["pin", "unpin", "restore"].includes(command.action) && keys(command, ["action", "fragmentId"]) && reference(command.fragmentId))) throw new Error("片段控制版本或标识无效");
      // 单次POST。冲突、网络中断、服务端审计/存储未知都交给用户显式重读，不重放。
      const path = `${base(session)}/control`; const init = scoped(workspace, { method: "POST", body: JSON.stringify({ expectedRevision, command }), signal });
      await requireFeature(signal);
      const result = await req<unknown>(path, init); signal?.throwIfAborted(); return parsePruneSnapshot(result, session);
    },
  };
}
export type ContextPruningApi = ReturnType<typeof createContextPruningApi>;
