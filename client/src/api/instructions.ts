import type { RequestJson } from "./core";

export type InstructionStatus = "active" | "clarification" | "superseded" | "completed" | "revoked";
export type InstructionScope = { kind: "session" } | { kind: "task"; taskRef: string };
export interface InstructionSource { messageId: string; sourceVersion: string; start: number; end: number }
export interface SessionInstruction {
  id: string; sessionId: string; actor: string; scope: InstructionScope; kind: "goal" | "prohibition" | "acceptance" | "emphasis";
  text: string; status: InstructionStatus; pinned: boolean; revision: number; sources: InstructionSource[]; supersedes: string | null; evidence: string[];
}
export interface InstructionInput {
  messageId: string; sourceVersion: string; authority: { actor: string; session: string; project: string; entry: string };
  text: string; taskRef: string; generation: string; order: number; processed: boolean; attempt: string | null;
}
export interface InstructionEvent { id: string; revision: number; action: string; actor: string; ids: string[]; at: string }
export interface InstructionSnapshot {
  protocolVersion: 1; sessionId: string; workspace: string; revision: number; enabled: boolean; needsReconcile: boolean; closed: boolean;
  taskRef: string; inputHead: string; entries: SessionInstruction[]; pendingInputs: InstructionInput[]; sources: InstructionInput[]; history: InstructionEvent[]; retryAutomatically: false;
}
export type InstructionControl = { action: "pin" | "unpin" | "revoke" | "restore"; id: string }
  | { action: "revise"; id: string; text: string }
  | { action: "end_task" | "begin_task"; taskRef: string }
  | { action: "bind_task"; id: string; taskRef: string }
  | { action: "close_session" }
  | { action: "discard_input"; messageId: string }
  | { action: "reconcile"; inputHead: string; keepIds: string[]; keepInputIds: string[] };
const object = (value: unknown): value is Record<string, unknown> => !!value && typeof value === "object" && !Array.isArray(value);
const integer = (value: unknown): value is number => typeof value === "number" && Number.isSafeInteger(value) && value >= 0;
const ref = (value: unknown): value is string => typeof value === "string" && /^[A-Za-z0-9_:-]{1,128}$/.test(value);
const hash = (value: unknown): value is string => typeof value === "string" && /^[a-f0-9]{64}$/.test(value);
const string = (value: unknown): value is string => typeof value === "string" && !!value.trim();
const keys = (value: Record<string, unknown>, allowed: string[]) => Object.keys(value).every((key) => allowed.includes(key));
const chars = (value: string) => Array.from(value);
const sameInput = (left: InstructionInput, right: Record<string, unknown>) => {
  if (!object(right.authority)) return false;
  return keys(right, ["messageId", "sourceVersion", "authority", "text", "taskRef", "generation", "order", "processed", "attempt"])
    && keys(right.authority, ["actor", "session", "project", "entry"])
    && ["messageId", "sourceVersion", "text", "taskRef", "generation", "order", "processed", "attempt"].every((key) => left[key as keyof InstructionInput] === right[key])
    && ["actor", "session", "project", "entry"].every((key) => left.authority[key as keyof InstructionInput["authority"]] === (right.authority as Record<string, unknown>)[key]);
};
export function parseInstructionSnapshot(value: unknown, session: string, workspace: string): InstructionSnapshot {
  const fail = () => { throw new Error("指令记忆协议、原会话或来源版本不符"); };
  if (!object(value) || !keys(value, ["protocolVersion", "sessionId", "workspace", "revision", "enabled", "needsReconcile", "closed", "taskRef", "inputHead", "entries", "pendingInputs", "sources", "history", "retryAutomatically"])
    || value.protocolVersion !== 1 || value.sessionId !== session || value.workspace !== workspace || !integer(value.revision) || !ref(value.taskRef) || !hash(value.inputHead)
    || ![value.enabled, value.needsReconcile, value.closed].every((item) => typeof item === "boolean") || value.retryAutomatically !== false
    || !Array.isArray(value.entries) || value.entries.length > 256 || !Array.isArray(value.sources) || value.sources.length > 256
    || !Array.isArray(value.pendingInputs) || value.pendingInputs.length > 256 || !Array.isArray(value.history) || value.history.length > 512) return fail();
  const inputs = new Map<string, InstructionInput>();
  for (const input of value.sources) {
    if (!object(input) || !keys(input, ["messageId", "sourceVersion", "authority", "text", "taskRef", "generation", "order", "processed", "attempt"])
      || !ref(input.messageId) || inputs.has(input.messageId) || !hash(input.sourceVersion) || !ref(input.taskRef) || !ref(input.generation)
      || !integer(input.order) || input.order < 1 || input.order > value.revision || !string(input.text) || chars(input.text).length > 32768
      || typeof input.processed !== "boolean" || !(input.attempt === null || ref(input.attempt)) || !object(input.authority)
      || !keys(input.authority, ["actor", "session", "project", "entry"]) || !string(input.authority.actor) || chars(input.authority.actor).length > 256 || input.authority.session !== session || input.authority.project !== workspace
      || !["cli", "tui", "http", "web_ui", "chat"].includes(String(input.authority.entry))) return fail();
    inputs.set(input.messageId, input as unknown as InstructionInput);
  }
  const ids = new Set<string>();
  for (const entry of value.entries) {
    if (!object(entry) || !keys(entry, ["id", "sessionId", "actor", "scope", "kind", "text", "status", "pinned", "revision", "sources", "supersedes", "evidence"])
      || !ref(entry.id) || ids.has(entry.id) || entry.sessionId !== session || !string(entry.actor) || !object(entry.scope)
      || !((entry.scope.kind === "session" && keys(entry.scope, ["kind"])) || (entry.scope.kind === "task" && keys(entry.scope, ["kind", "taskRef"]) && ref(entry.scope.taskRef)))
      || !["goal", "prohibition", "acceptance", "emphasis"].includes(String(entry.kind)) || !["active", "clarification", "superseded", "completed", "revoked"].includes(String(entry.status))
      || !string(entry.text) || chars(entry.text).length > 1000 || typeof entry.pinned !== "boolean" || !integer(entry.revision) || entry.revision < 1 || entry.revision > value.revision
      || !Array.isArray(entry.sources) || !entry.sources.length || entry.sources.length > 32 || !(entry.supersedes === null || ref(entry.supersedes))
      || !Array.isArray(entry.evidence) || entry.evidence.length > 512 || !entry.evidence.every((item) => string(item) && chars(item).length <= 512)) return fail();
    for (const source of entry.sources) {
      if (!object(source) || !keys(source, ["messageId", "sourceVersion", "start", "end"]) || !ref(source.messageId) || !hash(source.sourceVersion)
        || !integer(source.start) || !integer(source.end) || source.start >= source.end) return fail();
      const input = inputs.get(source.messageId);
      if (!input || input.authority.actor !== entry.actor || input.sourceVersion !== source.sourceVersion || source.end > chars(input.text).length
        || chars(input.text).slice(source.start, source.end).join("") !== entry.text) return fail();
    }
    ids.add(entry.id);
  }
  const entries = new Map((value.entries as SessionInstruction[]).map((entry) => [entry.id, entry]));
  for (const entry of entries.values()) {
    const seen = new Set([entry.id]); let previous = entry.supersedes;
    while (previous !== null) {
      const old = entries.get(previous);
      if (!old || seen.has(previous) || old.actor !== entry.actor) return fail();
      seen.add(previous); previous = old.supersedes;
    }
  }
  const pending = new Set<string>();
  for (const input of value.pendingInputs) {
    if (!object(input) || !ref(input.messageId) || pending.has(input.messageId)) return fail();
    const original = inputs.get(input.messageId);
    if (!original || original.processed || !sameInput(original, input)) return fail();
    pending.add(input.messageId);
  }
  if ([...inputs.values()].some((input) => pending.has(input.messageId) === input.processed)) return fail();
  if ([...inputs.values()].filter((input) => !input.processed).reduce((sum, input) => sum + chars(input.text).length, 0) > 65536) return fail();
  let previous = 0; const events = new Set<string>();
  for (const event of value.history) {
    if (!object(event) || !keys(event, ["id", "revision", "action", "actor", "ids", "at"]) || !ref(event.id) || events.has(event.id)
      || !integer(event.revision) || event.revision <= previous || event.revision > value.revision || !string(event.action) || !string(event.actor) || !string(event.at)
      || !Array.isArray(event.ids) || event.ids.length > 512 || !event.ids.every(ref)) return fail();
    previous = event.revision; events.add(event.id);
  }
  if (value.history.length && previous !== value.revision) return fail();
  return value as unknown as InstructionSnapshot;
}
function validateControl(command: InstructionControl): boolean {
  if (!object(command)) return false;
  switch (command.action) {
    case "pin": case "unpin": case "revoke": case "restore": return keys(command, ["action", "id"]) && ref(command.id);
    case "revise": return keys(command, ["action", "id", "text"]) && ref(command.id) && string(command.text) && chars(command.text).length <= 1000;
    case "begin_task": case "end_task": return keys(command, ["action", "taskRef"]) && ref(command.taskRef);
    case "bind_task": return keys(command, ["action", "id", "taskRef"]) && ref(command.id) && ref(command.taskRef);
    case "close_session": return keys(command, ["action"]);
    case "discard_input": return keys(command, ["action", "messageId"]) && ref(command.messageId);
    case "reconcile": return keys(command, ["action", "inputHead", "keepIds", "keepInputIds"]) && hash(command.inputHead) && Array.isArray(command.keepIds)
      && command.keepIds.length <= 64 && command.keepIds.every(ref) && new Set(command.keepIds).size === command.keepIds.length && Array.isArray(command.keepInputIds)
      && command.keepInputIds.length <= 256 && command.keepInputIds.every(ref) && new Set(command.keepInputIds).size === command.keepInputIds.length;
    default: return false;
  }
}
export function createInstructionsApi(req: RequestJson) {
  const feature = async (signal?: AbortSignal) => {
    signal?.throwIfAborted(); const health = await req<{ features?: unknown }>("/health", { signal }); signal?.throwIfAborted();
    if (!Array.isArray(health.features) || !health.features.includes("instruction-memory-v1")) throw new Error("网关不支持会话临时指令协议；不会回退到长期记忆写入");
  };
  const base = (session: string) => { if (!ref(session)) throw new Error("原会话标识无效"); return `/sessions/${encodeURIComponent(session)}/instructions`; };
  const scoped = (workspace: string, init?: RequestInit): RequestInit => {
    if (!workspace.trim()) throw new Error("指令管理需要原会话冻结项目");
    const headers = new Headers(init?.headers); headers.set("X-Exm-Workspace", encodeURIComponent(workspace)); return { ...init, headers };
  };
  return {
    list: async (session: string, workspace: string, signal?: AbortSignal) => {
      const path = base(session); const init = scoped(workspace, { signal }); await feature(signal);
      const result = await req<unknown>(path, init); signal?.throwIfAborted(); return parseInstructionSnapshot(result, session, workspace);
    },
    history: async (session: string, workspace: string, signal?: AbortSignal) => {
      const path = `${base(session)}/history`; const init = scoped(workspace, { signal }); await feature(signal);
      const result = await req<unknown>(path, init); signal?.throwIfAborted(); return parseInstructionSnapshot(result, session, workspace);
    },
    control: async (session: string, workspace: string, expectedRevision: number, command: InstructionControl, signal?: AbortSignal) => {
      if (!integer(expectedRevision) || !validateControl(command)) throw new Error("指令控制版本或参数无效");
      const path = `${base(session)}/control`; const init = scoped(workspace, { method: "POST", body: JSON.stringify({ expectedRevision, command }), signal });
      await feature(signal); // 单次POST；断线、冲突或提交/审计未知均不得自动重放。
      const result = await req<unknown>(path, init); signal?.throwIfAborted(); return parseInstructionSnapshot(result, session, workspace);
    },
  };
}
export type InstructionsApi = ReturnType<typeof createInstructionsApi>;
