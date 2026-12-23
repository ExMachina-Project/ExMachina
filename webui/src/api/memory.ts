//! Memory CRUD, retrieval, statistics, indexing, and rendering APIs.

import { req as request, requireFeature, authHeaders, serverBase } from "./core";
import { operationBinding, targetQuery } from "../operationState";
import { tr } from "../i18n/core";
import type {
  MemoryEntry,
  MemoryRestoreReceipt,
  MemoryRollbackReceipt,
  MemoryStats,
  MemoryVersionsResponse,
  RecallHit,
} from "./core";

export type MemoryGraphStatus = "active" | "pending" | "inferred" | "disputed" | "superseded" | "forgotten";
export type MemoryGraphNodeRef = { kind: "source" | "entity" | "assertion"; id: string };
export interface MemoryGraphEvidence { sourceId: string; sourceVersion: number; field: "title" | "body"; startByte: number; endByte: number;
  quote: string; confidence: number; stance: "supports" | "refutes" }
export interface MemoryGraphEntity { id: string; revision: number; kind: string; label: string; aliases: string[]; status: MemoryGraphStatus; evidence: MemoryGraphEvidence[] }
export interface MemoryGraphAssertion { id: string; revision: number; subject: string; predicate: string;
  object: { kind: "entity"; entityId: string } | { kind: "literal"; value: string }; status: MemoryGraphStatus;
  confidence: number; supportCount: number; refuteCount: number; evidence: MemoryGraphEvidence[];
  validTime: { fromMs: number | null; untilMs: number | null } | null;
}
export interface MemoryGraphRelation { id: string; revision: number; kind: "derived_from" | "contradicts" | "supersedes" | "supports" | "related";
  from: MemoryGraphNodeRef; to: MemoryGraphNodeRef; status: MemoryGraphStatus; evidence: MemoryGraphEvidence[] }
export interface MemoryGraphNeighborhood { entities: MemoryGraphEntity[]; assertions: MemoryGraphAssertion[];
  relations: MemoryGraphRelation[];
  sources: { id: string; entryVersion: number; title: string }[];
  paths: { seed: MemoryGraphNodeRef; via: MemoryGraphNodeRef[]; score: number; reason: string }[];
  truncated: boolean; sourceOnly: boolean;
}
export interface MemoryGraphResponse { state: "ready" | "source_only" | "unsupported" | "file_mode"; managementOnly: true; readOnly: boolean;
  managementCapabilities?: { edit: boolean; migration: boolean; scopeRepair?: boolean };
  graph: { revision: number; neighborhood: MemoryGraphNeighborhood } | null;
}
export interface MemoryGraphRecordTarget { id: string; expectedRevision: number }
export type MemoryGraphEditCommand =
  | { action: "set_status"; target: MemoryGraphRecordTarget; status: MemoryGraphStatus }
  | { action: "revise_entity"; target: MemoryGraphRecordTarget; label: string; aliases: string[] }
  | { action: "revise_assertion"; target: MemoryGraphRecordTarget; predicate: string; object: MemoryGraphAssertion["object"];
      validTime: MemoryGraphAssertion["validTime"]; evidence: MemoryGraphEvidence[] }
  | { action: "merge"; from: MemoryGraphRecordTarget; into: MemoryGraphRecordTarget }
  | { action: "split"; from: MemoryGraphRecordTarget; newId: string; label: string; evidence: MemoryGraphEvidence[]; assertions: MemoryGraphRecordTarget[] }
  | { action: "add_relation"; kind: MemoryGraphRelation["kind"]; from: MemoryGraphNodeRef; to: MemoryGraphNodeRef; evidence: MemoryGraphEvidence[] }
  | { action: "undo"; changeId: string };
export interface MemoryGraphCommitReceipt { changeId: string; revision: number; recordsChanged: number }
export interface MemoryGraphProcessingCounts { pending: number; running: number; complete: number; failed: number }
export interface MemoryGraphSourceDetail { sourceId: string; sourceVersion: number; currentVersion: number;
  forgotten: boolean; title: string; body: string; kind: string }

export const MEMORY_GRAPH_SCOPE_REPAIR_FEATURE = "memory-graph-scope-repair-v1";
export interface MemoryGraphScopeRepairPlanInput { expectedRevision: number; targets: MemoryGraphRecordTarget[] }
export interface MemoryGraphScopeRepairPlan extends MemoryGraphScopeRepairPlanInput {
  projectId: string; sourceVersions: { id: string; expectedVersion: number }[]; fingerprint: string;
}
export interface MemoryGraphScopeRepairPrepared { target: string; projectId: string; plan: MemoryGraphScopeRepairPlan;
  committed: false; replayAllowed: false }
export interface MemoryGraphScopeRepairCommitted { target: string; projectId: string; receipt: MemoryGraphCommitReceipt;
  committed: true; replayAllowed: false }

const repairId = (value: unknown): value is string => typeof value === "string" && /^[A-Za-z0-9_.:-]{1,128}$/.test(value);
const repairRevision = (value: unknown): value is number => typeof value === "number" && Number.isSafeInteger(value)
  && value > 0 && value < Number.MAX_SAFE_INTEGER;
const repairObject = (value: unknown, keys: string[]): value is Record<string, unknown> => Boolean(value && typeof value === "object"
  && !Array.isArray(value) && Object.keys(value).length === keys.length && keys.every((key) => Object.hasOwn(value, key)));

/** 手工隔离目标输入只接受精确 ID/CAS，不从普通图邻域或侧栏自动生成闭包。 */
export function validateMemoryGraphScopeRepairInput(value: unknown): MemoryGraphScopeRepairPlanInput {
  if (!repairObject(value, ["expectedRevision", "targets"]) || !repairRevision(value.expectedRevision)
    || !Array.isArray(value.targets) || !value.targets.length || value.targets.length > 256
    || !value.targets.every((target) => repairObject(target, ["id", "expectedRevision"]) && repairId(target.id) && repairRevision(target.expectedRevision))
    || new Set(value.targets.map((target) => target.id)).size !== value.targets.length) throw new Error(tr("memoryGraph.invalidResponse"));
  return value as unknown as MemoryGraphScopeRepairPlanInput;
}

export function validateMemoryGraphScopeRepairPlan(value: unknown): MemoryGraphScopeRepairPlan {
  if (!repairObject(value, ["expectedRevision", "targets", "projectId", "sourceVersions", "fingerprint"])) throw new Error(tr("memoryGraph.invalidResponse"));
  const input = validateMemoryGraphScopeRepairInput({ expectedRevision: value.expectedRevision, targets: value.targets });
  const ids = new Set(input.targets.map((target) => target.id));
  if (typeof value.projectId !== "string" || !/^workspace-[a-f0-9]{64}$/.test(value.projectId)
    || typeof value.fingerprint !== "string" || !/^[a-f0-9]{64}$/.test(value.fingerprint)
    || !Array.isArray(value.sourceVersions) || !value.sourceVersions.length || value.sourceVersions.length > 256
    || !value.sourceVersions.every((source) => repairObject(source, ["id", "expectedVersion"])
      && repairId(source.id) && ids.has(source.id) && repairRevision(source.expectedVersion))
    || new Set(value.sourceVersions.map((source) => source.id)).size !== value.sourceVersions.length) throw new Error(tr("memoryGraph.invalidResponse"));
  return value as unknown as MemoryGraphScopeRepairPlan;
}

function sameRepairTargets(first: MemoryGraphRecordTarget[], second: MemoryGraphRecordTarget[]): boolean {
  const revisions = new Map(first.map((target) => [target.id, target.expectedRevision]));
  return first.length === second.length && second.every((target) => revisions.get(target.id) === target.expectedRevision);
}

function explicitRepairScope(target: string | null | undefined, workspace: string): string {
  if (!target || !workspace || workspace !== workspace.trim() || !workspace.startsWith("/") || workspace.length > 4096
    || Array.from(workspace).some((char) => char.charCodeAt(0) <= 31 || char.charCodeAt(0) === 127)) throw new Error(tr("memoryGraph.invalidResponse"));
  return target;
}

function validateGraphResponse(value: MemoryGraphResponse): MemoryGraphResponse {
  const id = (value: unknown): value is string => typeof value === "string" && /^[A-Za-z0-9_.:-]{1,128}$/.test(value);
  const text = (value: unknown, max: number): value is string => typeof value === "string" && value.trim().length > 0 && Array.from(value).length <= max;
  const safeRevision = (revision: unknown) => typeof revision === "number" && Number.isSafeInteger(revision) && revision > 0;
  const node = (value: MemoryGraphNodeRef) => value && ["source", "entity", "assertion"].includes(value.kind) && id(value.id);
  const evidence = (values: MemoryGraphEvidence[]) => Array.isArray(values) && values.length <= 32 && values.every((value) =>
    value && id(value.sourceId) && safeRevision(value.sourceVersion) && text(value.quote, 2048)
    && ["title", "body"].includes(value.field) && Number.isSafeInteger(value.startByte) && value.startByte >= 0
    && Number.isSafeInteger(value.endByte) && value.endByte > value.startByte && value.endByte <= 32_000
    && new TextEncoder().encode(value.quote).byteLength === value.endByte - value.startByte
    && Number.isFinite(value.confidence) && value.confidence >= 0 && value.confidence <= 1 && ["supports", "refutes"].includes(value.stance));
  const status = (value: string) => ["active", "pending", "inferred", "disputed", "superseded", "forgotten"].includes(value);
  const count = (value: unknown) => typeof value === "number" && Number.isSafeInteger(value) && value >= 0 && value <= 32;
  const time = (value: MemoryGraphAssertion["validTime"]) => value === null || (value &&
    [value.fromMs, value.untilMs].every((value) => value === null || (typeof value === "number" && Number.isSafeInteger(value) && value >= 0))
    && (value.fromMs === null || value.untilMs === null || value.fromMs < value.untilMs));
  let valid = value && value.managementOnly === true && typeof value.readOnly === "boolean"
    && ["ready", "source_only", "unsupported", "file_mode"].includes(value.state);
  if (valid && value.state === "ready") {
    const graph = value.graph; const data = graph?.neighborhood;
    valid = Boolean(graph && safeRevision(graph.revision) && data && typeof data.sourceOnly === "boolean" && typeof data.truncated === "boolean"
      && Array.isArray(data.entities) && Array.isArray(data.sources) && data.entities.length + data.sources.length <= 256
      && Array.isArray(data.assertions) && Array.isArray(data.relations) && data.assertions.length + data.relations.length <= 512
       && data.entities.every((entry) => entry && id(entry.id) && text(entry.label, 200) && safeRevision(entry.revision)
         && ["person", "organization", "project", "software", "device", "concept", "event", "place"].includes(entry.kind)
         && Array.isArray(entry.aliases) && entry.aliases.length <= 16 && entry.aliases.every((alias) => text(alias, 200)) && status(entry.status) && evidence(entry.evidence))
       && data.sources.every((entry) => entry && id(entry.id) && text(entry.title, 200) && safeRevision(entry.entryVersion))
       && data.assertions.every((entry) => entry && id(entry.id) && id(entry.subject) && text(entry.predicate, 128)
        && safeRevision(entry.revision) && status(entry.status) && evidence(entry.evidence)
        && Number.isFinite(entry.confidence) && entry.confidence >= 0 && entry.confidence <= 1 && count(entry.supportCount) && count(entry.refuteCount) && time(entry.validTime)
         && entry.object && ((entry.object.kind === "entity" && id(entry.object.entityId)) || (entry.object.kind === "literal" && text(entry.object.value, 2048))))
       && data.relations.every((entry) => entry && id(entry.id) && typeof entry.kind === "string" && safeRevision(entry.revision)
         && ["derived_from", "contradicts", "supersedes", "supports", "related"].includes(entry.kind) && status(entry.status)
        && node(entry.from) && node(entry.to) && evidence(entry.evidence))
      && Array.isArray(data.paths) && data.paths.length <= 768 && data.paths.every((entry) => node(entry.seed) && Array.isArray(entry.via)
         && entry.via.length >= 1 && entry.via.length <= 16 && entry.via.every(node) && Number.isFinite(entry.score) && entry.score >= 0 && text(entry.reason, 512)));
    if (valid && data) {
      const entities = new Set(data.entities.map((entry) => entry.id));
      const sources = new Set(data.sources.map((entry) => entry.id));
      const assertions = new Set(data.assertions.map((entry) => entry.id));
      const versions = new Map(data.sources.map((entry) => [entry.id, entry.entryVersion]));
      const exists = (reference: MemoryGraphNodeRef) => ({ source: sources, entity: entities, assertion: assertions }[reference.kind]).has(reference.id);
      valid = entities.size === data.entities.length && sources.size === data.sources.length && assertions.size === data.assertions.length
        && new Set([...data.entities, ...data.sources, ...data.assertions, ...data.relations].map((entry) => entry.id)).size ===
          data.entities.length + data.sources.length + data.assertions.length + data.relations.length
        && data.assertions.every((entry) => entities.has(entry.subject) && (entry.object.kind !== "entity" || entities.has(entry.object.entityId)))
        && [...data.entities, ...data.assertions, ...data.relations].every((entry) => entry.evidence.every((entry) => versions.get(entry.sourceId) === entry.sourceVersion))
        && data.relations.every((entry) => exists(entry.from) && exists(entry.to)) && data.paths.every((entry) => exists(entry.seed) && entry.via.every(exists));
    }
  } else if (valid) valid = value.graph === null;
  if (!valid || new TextEncoder().encode(JSON.stringify(value)).byteLength > 64_512) throw new Error(tr("memoryGraph.invalidResponse"));
  return value;
}
/** 给已打开的私域编辑器冻结目标，后续侧栏选择不参与请求构造。 */
export function memoryForTarget(target?: string | null) {
const req = <T>(path: string, init?: RequestInit): Promise<T> => {
  const binding = target === undefined ? operationBinding() : target;
  return binding ? request<T>(targetQuery(path, binding), init) : Promise.reject(new Error(tr("operation.pickTarget")));
};
return { listMemory: (opts?: { kind?: string; agent?: string; limit?: number }) => {
    const p = new URLSearchParams();
    if (opts?.kind) p.set("kind", opts.kind);
    if (opts?.agent) p.set("agent", opts.agent);
    p.set("limit", String(opts?.limit ?? 50));
    return req<MemoryEntry[]>(`/memory?${p.toString()}`);
  },

  searchMemory: (query: string, limit = 8, agent?: string) =>
    req<{ query: string; hits: RecallHit[] }>("/memory/search", {
      method: "POST",
      body: JSON.stringify({ query, limit, agent }),
    }),

  memoryStats: () => req<MemoryStats>("/memory/stats"),
  memoryGraphStatus: async (): Promise<MemoryGraphProcessingCounts> => {
    await requireFeature("memory-graph-status-v1");
    const binding = target === undefined ? operationBinding() : target;
    const value = await req<{ target: string; managementOnly: boolean; readOnly: boolean; extractionTriggered: boolean; migrationTriggered: boolean;
      counts: MemoryGraphProcessingCounts }>("/memory/graph/status");
    if (!value || value.target !== binding || value.managementOnly !== true || value.readOnly !== true
      || value.extractionTriggered !== false || value.migrationTriggered !== false || !value.counts
      || Object.keys(value.counts).length !== 4 || !["pending", "running", "complete", "failed"].every((key) => {
        const count = value.counts[key as keyof MemoryGraphProcessingCounts]; return Number.isSafeInteger(count) && count >= 0 && count <= 16_384;
      }) || Object.values(value.counts).reduce((sum, count) => sum + count, 0) > 16_384) throw new Error(tr("memoryGraph.invalidResponse"));
    return value.counts;
  },
  memoryGraphSource: async (sourceId: string, version: number): Promise<MemoryGraphSourceDetail> => {
    await requireFeature("memory-graph-source-v1");
    const binding = target === undefined ? operationBinding() : target;
    if (!/^[A-Za-z0-9_.:-]{1,128}$/.test(sourceId) || !Number.isSafeInteger(version) || version < 1) throw new Error(tr("memoryGraph.invalidResponse"));
    const value = await req<{ target: string; managementOnly: boolean; readOnly: boolean; source: MemoryGraphSourceDetail }>(
      `/memory/graph/source/${encodeURIComponent(sourceId)}?version=${version}`);
    const source = value?.source;
    if (!value || value.target !== binding || value.managementOnly !== true || value.readOnly !== true || !source
      || source.sourceId !== sourceId || source.sourceVersion !== version || !Number.isSafeInteger(source.currentVersion) || source.currentVersion < version
      || typeof source.forgotten !== "boolean" || typeof source.title !== "string" || Array.from(source.title).length > 200
      || typeof source.body !== "string" || Array.from(source.body).length > 8000
      || !["fact", "decision", "preference", "evidence", "digest", "lesson"].includes(source.kind)
      || new TextEncoder().encode(JSON.stringify(value)).byteLength > 65_536) throw new Error(tr("memoryGraph.invalidResponse"));
    return source;
  },
  memoryGraph: async (query?: { q?: string; seed?: MemoryGraphNodeRef; includeInactive?: boolean }) => {
    await requireFeature("memory-graph-query-v1");
    const params = new URLSearchParams();
    if (query?.q) params.set("q", query.q);
    if (query?.seed) { params.set("seed", query.seed.id); params.set("seedKind", query.seed.kind); }
    if (query?.includeInactive) params.set("includeInactive", "true");
    return validateGraphResponse(await req<MemoryGraphResponse>(`/memory/graph?${params}`));
  },
  editMemoryGraph: async (expectedRevision: number, command: MemoryGraphEditCommand): Promise<MemoryGraphCommitReceipt> => {
    await requireFeature("memory-graph-edit-v1");
    if (!Number.isSafeInteger(expectedRevision) || expectedRevision < 1) throw new Error(tr("memoryGraph.invalidResponse"));
    const response = await req<{ committed: boolean; target: string; receipt: MemoryGraphCommitReceipt }>("/memory/graph/edits", {
      method: "POST", body: JSON.stringify({ expectedRevision, command }),
    });
    const receipt = response?.receipt;
    const binding = target === undefined ? operationBinding() : target;
    if (!response || response.committed !== true || response.target !== binding || !receipt || typeof receipt.changeId !== "string" || !receipt.changeId
      || !Number.isSafeInteger(receipt.revision) || receipt.revision !== expectedRevision + 1 || !Number.isSafeInteger(receipt.recordsChanged)
      || receipt.recordsChanged < 1 || receipt.recordsChanged > 256) throw new Error(tr("memoryGraph.invalidReceipt"));
    return receipt;
  },
  planMemoryGraphScopeRepair: async (workspace: string, input: MemoryGraphScopeRepairPlanInput): Promise<MemoryGraphScopeRepairPrepared> => {
    // target 必须由专用编辑器显式冻结；不读取 operationBinding，也不继承默认项目。
    const binding = explicitRepairScope(target, workspace);
    const frozen = JSON.parse(JSON.stringify(validateMemoryGraphScopeRepairInput(input))) as MemoryGraphScopeRepairPlanInput;
    await requireFeature(MEMORY_GRAPH_SCOPE_REPAIR_FEATURE);
    const value = await request<MemoryGraphScopeRepairPrepared>(targetQuery("/memory/graph/scope-repair/plan", binding), {
      method: "POST", headers: { "X-Exm-Workspace": encodeURIComponent(workspace) }, body: JSON.stringify(frozen),
      redirect: "error", credentials: "same-origin",
    });
    if (!repairObject(value, ["target", "projectId", "plan", "committed", "replayAllowed"]) || value.target !== binding
      || value.committed !== false || value.replayAllowed !== false || new TextEncoder().encode(JSON.stringify(value)).byteLength > 256 * 1024) {
      throw new Error(tr("memoryGraph.invalidResponse"));
    }
    const plan = validateMemoryGraphScopeRepairPlan(value.plan);
    if (value.projectId !== plan.projectId || plan.expectedRevision !== frozen.expectedRevision || !sameRepairTargets(frozen.targets, plan.targets)) {
      throw new Error(tr("memoryGraph.invalidResponse"));
    }
    return value as unknown as MemoryGraphScopeRepairPrepared;
  },
  confirmMemoryGraphScopeRepair: async (workspace: string, prepared: MemoryGraphScopeRepairPrepared, confirmed: boolean): Promise<MemoryGraphScopeRepairCommitted> => {
    const binding = explicitRepairScope(target, workspace);
    const plan = JSON.parse(JSON.stringify(validateMemoryGraphScopeRepairPlan(prepared.plan))) as MemoryGraphScopeRepairPlan;
    if (!confirmed || prepared.target !== binding || prepared.projectId !== plan.projectId
      || prepared.committed !== false || prepared.replayAllowed !== false) throw new Error(tr("memoryGraph.invalidResponse"));
    await requireFeature(MEMORY_GRAPH_SCOPE_REPAIR_FEATURE);
    const value = await request<MemoryGraphScopeRepairCommitted>(targetQuery("/memory/graph/scope-repair/confirm", binding), {
      method: "POST", headers: { "X-Exm-Workspace": encodeURIComponent(workspace) }, body: JSON.stringify({ plan, confirmed: true }),
      redirect: "error", credentials: "same-origin",
    });
    const receipt = value?.receipt;
    if (!repairObject(value, ["target", "projectId", "receipt", "committed", "replayAllowed"]) || value.target !== binding
      || value.projectId !== plan.projectId || value.committed !== true || value.replayAllowed !== false
      || !repairObject(receipt, ["changeId", "revision", "recordsChanged"]) || !repairId(receipt.changeId)
      || receipt.revision !== plan.expectedRevision + 1 || !Number.isSafeInteger(receipt.revision)
      || receipt.recordsChanged !== plan.targets.length) throw new Error(tr("memoryGraph.invalidReceipt"));
    return value as unknown as MemoryGraphScopeRepairCommitted;
  },
  reopenMemoryGraph: async (): Promise<void> => {
    await requireFeature("memory-graph-reopen-v1");
    const binding = target === undefined ? operationBinding() : target;
    const value = await req<{ target: string; replayed: boolean; availability: { state: string } }>("/memory/graph/reopen", {
      method: "POST", body: JSON.stringify({ confirm: true }),
    });
    if (!value || value.target !== binding || value.replayed !== false || !["ready", "source_only", "unsupported"].includes(value.availability?.state)) {
      throw new Error(tr("memoryGraph.invalidReceipt"));
    }
  },
  exportMemoryGraph: async (): Promise<Blob> => {
    await requireFeature("memory-graph-export-v1"); await requireFeature("operation-scope-v1");
    const binding = target === undefined ? operationBinding() : target;
    if (!binding) throw new Error(tr("operation.pickTarget"));
    const controller = new AbortController(); const timer = window.setTimeout(() => controller.abort(), 30_000);
    try {
    const response = await fetch(`${serverBase()}/api${targetQuery("/memory/graph/export", binding)}`, {
      headers: authHeaders(), redirect: "error", credentials: "same-origin", signal: controller.signal,
    });
    if (!response.ok || response.status !== 200 || !response.headers.get("content-type")?.startsWith("application/json")) {
      await response.body?.cancel(); throw new Error(tr("memoryGraph.exportFailed"));
    }
    const reader = response.body?.getReader(); if (!reader) throw new Error(tr("memoryGraph.exportFailed"));
    const chunks: ArrayBuffer[] = []; let size = 0;
    try {
      while (true) {
        const part = await reader.read(); if (part.done) break;
        size += part.value.byteLength; if (size > 32 * 1024 * 1024) throw new Error(tr("memoryGraph.exportFailed"));
        chunks.push(new Uint8Array(part.value).buffer);
      }
    } finally { await reader.cancel().catch(() => undefined); reader.releaseLock(); }
    // 原始字节交付，不经JSON重序列化；否则u64精度/顺序可能破坏后端备份摘要。
    const blob = new Blob(chunks, { type: "application/json" });
    // 只检查下载封装，不重序列化、不把摘要外观当权限/密码学证明。u64原字节保留。
    const envelope = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(await blob.arrayBuffer())) as {
      payload?: { format?: string; backupVersion?: number; id?: string; records?: unknown[]; sourceHistory?: unknown };
      sha256?: string;
    };
    if (!envelope || envelope.payload?.format !== "exmachina-memory-graph" || envelope.payload.backupVersion !== 1
      || typeof envelope.payload.id !== "string" || !/^[A-Za-z0-9_.:-]{1,128}$/.test(envelope.payload.id)
      || !Array.isArray(envelope.payload.records) || envelope.payload.records.length > 16_384
      || !envelope.payload.sourceHistory || typeof envelope.payload.sourceHistory !== "object" || Array.isArray(envelope.payload.sourceHistory)
      || typeof envelope.sha256 !== "string" || !/^[a-f0-9]{64}$/.test(envelope.sha256)) throw new Error(tr("memoryGraph.exportFailed"));
    return blob;
    } finally { window.clearTimeout(timer); }
  },
  memoryMd: () => req<{ content: string; path: string }>("/memory/md"),
  saveMemoryMd: (content: string) => req<{ ok: boolean; compacting?: boolean }>("/memory/md", { method: "PUT", body: JSON.stringify({ content }) }),

  addMemory: (body: {
    kind?: string;
    title: string;
    body: string;
    tags?: string[];
    pin?: boolean;
    importance?: number;
    agentId?: string;
  }) => req<MemoryEntry>("/memory", { method: "POST", body: JSON.stringify(body) }),

  pinMemory: (id: string, pinned: boolean) =>
    req<{ ok: boolean }>(`/memory/${id}/pin`, { method: "POST", body: JSON.stringify({ pinned }) }),

  forgetMemory: (id: string) => req<{ ok: boolean }>(`/memory/${id}`, { method: "DELETE" }),

  updateMemory: (id: string, body: { title?: string; body?: string; tags?: string[]; kind?: string }) =>
    req<MemoryEntry>(`/memory/${id}`, { method: "PUT", body: JSON.stringify(body) }),

  reindexMemory: () => req<{ ok: boolean }>("/memory/reindex", { method: "POST" }),

  decayMemory: () => req<{ ok: boolean }>("/memory/decay", { method: "POST" }),

  renderMemory: () => req<{ ok: boolean }>("/memory/render", { method: "POST" }),

  // ---------------- 版本链（capability-parity 6.5）----------------
  // 与 CLI（exm memory versions/rollback/restore）、面板（/memory versions…）
  // 共用后端同一版本事实源；这里是它的 WebUI 入口。

  /** 版本历史（旧 → 新）。已遗忘的条目仍可读：current=null、forgotten=true。 */
  memoryVersions: (id: string) => req<MemoryVersionsResponse>(`/memory/${id}/versions`),

  /** 已遗忘（可撤销）的条目，遗忘时间倒序。条目从常规列表消失后，从这里撤销。 */
  forgottenMemory: () => req<{ entries: MemoryEntry[] }>("/memory/forgotten"),

  /** 回滚到历史版本：以旧内容写新版本行（回执带新版本号）。 */
  rollbackMemory: (id: string, toVersion: number) =>
    req<MemoryRollbackReceipt>(`/memory/${id}/rollback`, {
      method: "POST",
      body: JSON.stringify({ toVersion }),
    }),

  /** 撤销遗忘：以被遗忘时的内容重建条目，归属恢复原样。 */
  restoreMemory: (id: string) =>
    req<MemoryRestoreReceipt>(`/memory/${id}/restore`, { method: "POST" }),
};
}
export const apiMemory = memoryForTarget();
