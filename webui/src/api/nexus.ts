//! Nexus agent-link graph and probe APIs.

import { authHeaders, req, serverBase } from "./core";
import type { NexusEdge, NexusLink, NexusLinkInput, NexusLinkMode, NexusProbeResult } from "./core";
import { matchesNexusLink } from "../nexus";
import { parseDeviceNodes } from "./devices";

export type ConnectionKind = "software" | "external_agent" | "device";
export type ConnectionSourceKind = "nexus" | "mcp" | "plugin" | "device" | "software";

/** Display identity only. Neither a source reference nor a registration grants execution. */
export interface ConnectionSourceRef {
  kind: ConnectionSourceKind;
  sourceId: string;
  scope: { instanceId: string; authorityId: string; accountId: string; projectId?: string | null };
  subresourceId?: string | null;
  lifecycle: { state: "known"; generation: string } | { state: "legacy_unresolved" };
  revision: string;
}

export interface ConnectionReference {
  instanceId: string;
  connectionId: string;
  generation: string;
  kind: ConnectionKind;
}

export interface ConnectionDirectoryCapability {
  name: string;
  role: string;
  origin: string;
  effects: string[];
  verification: string;
  authorization: string;
}

export interface ConnectionDirectoryRelation {
  id: string;
  kind: ConnectionRelationValue["kind"];
  revision: number;
  from: { reference: ConnectionReference; displayName: string };
  to: { reference: ConnectionReference; displayName: string };
}

export interface ConnectionRelationValue {
  id: string;
  kind: "embedded_in" | "provided_by";
  revision: number;
  from: ConnectionReference;
  to: ConnectionReference;
}

export interface ConnectionRelationMutation {
  connection: ConnectionReference;
  action: "upsert" | "remove";
  relation: ConnectionRelationValue;
  expectedRevision: number;
}

export interface ConnectionRelationReceipt {
  relationId: string;
  revision: number;
  removed: boolean;
  managementOnly: true;
  executionAuthorization: "unknown";
}

export function connectionKey({ instanceId, kind, connectionId, generation }: ConnectionReference): string {
  return JSON.stringify([instanceId, kind, connectionId, generation]);
}

/** 只从已校验的同一对投影端点构造写请求，不接受第二套嵌套关系。 */
export function connectionRelationValue({ id, kind, revision, from, to }: ConnectionDirectoryRelation): ConnectionRelationValue {
  return { id, kind, revision, from: from.reference, to: to.reference };
}

export class ConnectionManagementError extends Error {
  constructor(public readonly code: "unsupported" | "forbidden" | "conflict" | "not_found" | "unconfirmed" | "audit_unconfirmed" | "invalid_response") {
    super(code);
    this.name = "ConnectionManagementError";
  }
}

export interface ConnectionDirectoryRecord {
  kind: ConnectionKind;
  displayName: string;
  sourceRef: ConnectionSourceRef;
  sourceEditTarget: { surface: string; sourceId: string };
  reference?: ConnectionReference;
  registrationState?: string;
  readiness: {
    enabled: boolean;
    availability: string;
    handshake: string;
    freshness: string;
    reasons: string[];
  };
  capabilities: ConnectionDirectoryCapability[];
  capabilitiesTotal: number;
  capabilitiesTruncated: boolean;
  relations?: ConnectionDirectoryRelation[];
  relationsTotal?: number;
  relationsTruncated?: boolean;
  device?: { kind: string; status: string; pairing: string; backend: string };
}

export interface ConnectionDirectoryPage {
  records: ConnectionDirectoryRecord[];
  issues: Array<{ source: string; reason: string }>;
  total: number;
  limit: number;
  offset: number;
  truncated: boolean;
  nextOffset: number | null;
  nextCursor: string | null;
  managementOnly: true;
  executionAuthorization: "unknown";
  /** Missing on an old gateway: no mutation UI and no fallback to legacy writes. */
  managementCapabilities?: { version: 1; relations: boolean; enrollment: boolean; probe: boolean };
}

export interface ConnectionDirectoryQuery {
  search?: string;
  kind?: ConnectionKind;
  sourceKind?: ConnectionSourceKind;
  limit?: number;
  /** Server paging position. A non-zero offset MUST be paired with the server-issued cursor. */
  offset?: number;
  /** Opaque, query-bound cursor from the preceding page. Omit on the first page. */
  cursor?: string;
}

export class ConnectionDirectoryError extends Error {
  constructor(public readonly status: number, public readonly code: "unsupported" | "forbidden" | "cursor_expired" | "unavailable" | "invalid_response") {
    super(code);
    this.name = "ConnectionDirectoryError";
  }
}

const CONNECTION_KINDS = new Set<ConnectionKind>(["software", "external_agent", "device"]);
const SOURCE_KINDS = new Set<ConnectionSourceKind>(["nexus", "mcp", "plugin", "device", "software"]);

function isObject(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function isNonEmptyString(value: unknown): value is string {
  return typeof value === "string" && value.trim().length > 0;
}

function uuid(value: unknown): value is string {
  return typeof value === "string" && /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/.test(value)
    && value !== "00000000-0000-0000-0000-000000000000";
}

function sourceId(value: unknown): value is string {
  return typeof value === "string" && new TextEncoder().encode(value).length <= 512
    && /^[\p{Alphabetic}\p{Number}_.:@/-]+$/u.test(value) && value.split("/").every((part) => part && part !== "." && part !== "..");
}

function only(value: object, keys: string[]): boolean {
  return Object.keys(value).every((key) => keys.includes(key));
}

function isConnectionReference(value: unknown): value is ConnectionReference {
  return isObject(value)
    && only(value, ["instanceId", "connectionId", "generation", "kind"])
    && uuid(value.instanceId) && uuid(value.connectionId)
    && uuid(value.generation) && value.generation[14] === "4" && /[89ab]/.test(value.generation[19])
    && typeof value.kind === "string"
    && CONNECTION_KINDS.has(value.kind as ConnectionKind);
}

function boundRelation(anchor: ConnectionReference, relation: ConnectionRelationValue): boolean {
  const { from, to, kind, revision } = relation;
  return uuid(relation.id) && (kind === "embedded_in" || kind === "provided_by")
    && Number.isSafeInteger(revision) && revision > 0
    && isConnectionReference(from) && isConnectionReference(to)
    && from.kind === "external_agent" && (to.kind === "software" || to.kind === "device")
    && from.instanceId === to.instanceId && from.connectionId !== to.connectionId
    && connectionKey(anchor) === connectionKey(anchor.kind === "external_agent" ? from : to);
}

function validRelation(entry: unknown, anchor: ConnectionReference): entry is ConnectionDirectoryRelation {
  if (!isObject(entry) || !only(entry, ["id", "kind", "from", "to", "revision"])) return false;
  for (const end of [entry.from, entry.to]) {
    if (!isObject(end) || !isConnectionReference(end.reference) || !isNonEmptyString(end.displayName)) return false;
  }
  return boundRelation(anchor, connectionRelationValue(entry as unknown as ConnectionDirectoryRelation));
}

const surfaces: Record<ConnectionSourceKind, string[]> = {
  software: ["software_registration"], nexus: ["nexus_links"], plugin: ["plugins"], mcp: ["mcp_servers"],
  device: ["device_pairing", "device_registration"],
};

function isDirectoryRecord(value: unknown): value is ConnectionDirectoryRecord {
  if (!isObject(value) || !CONNECTION_KINDS.has(value.kind as ConnectionKind)
    || !isNonEmptyString(value.displayName) || !isObject(value.sourceRef)
    || !isObject(value.sourceRef.scope) || !isObject(value.sourceRef.lifecycle)
    || !isObject(value.sourceEditTarget) || !isObject(value.readiness)
    || !Array.isArray(value.capabilities)) return false;

  const source = value.sourceRef;
  const scope = source.scope as Record<string, unknown>;
  const lifecycle = source.lifecycle as Record<string, unknown>;
  const readiness = value.readiness as Record<string, unknown>;
  if (typeof source.kind !== "string" || !SOURCE_KINDS.has(source.kind as ConnectionSourceKind)
    || !sourceId(source.sourceId) || !uuid(scope.instanceId) || !sourceId(scope.authorityId)
    || !sourceId(scope.accountId) || scope.projectId != null
    || (source.subresourceId != null && !sourceId(source.subresourceId))
    || (source.kind === "nexus" && value.kind !== "external_agent")
    || (value.kind === "device" && source.kind !== "device")
    || (source.kind === "device" && value.kind !== "device" && !(value.kind === "external_agent" && source.subresourceId))
    || !isNonEmptyString(source.revision)
    || !(lifecycle.state === "legacy_unresolved"
      || (lifecycle.state === "known" && sourceId(lifecycle.generation)))
    || typeof value.sourceEditTarget.surface !== "string" || !surfaces[source.kind as ConnectionSourceKind].includes(value.sourceEditTarget.surface)
    || value.sourceEditTarget.sourceId !== source.sourceId
    || typeof readiness.enabled !== "boolean"
    || !isNonEmptyString(readiness.availability)
    || !isNonEmptyString(readiness.handshake)
    || !isNonEmptyString(readiness.freshness)
    || !Array.isArray(readiness.reasons)
    || !readiness.reasons.every(isNonEmptyString)
    || value.capabilities.length > 200 || !Number.isSafeInteger(value.capabilitiesTotal) || (value.capabilitiesTotal as number) < value.capabilities.length
    || typeof value.capabilitiesTruncated !== "boolean"
    || value.capabilitiesTruncated !== ((value.capabilitiesTotal as number) > value.capabilities.length)
    || value.capabilities.some((capability) => !isObject(capability)
      || !isNonEmptyString(capability.name) || !isNonEmptyString(capability.role)
      || !isNonEmptyString(capability.origin) || !Array.isArray(capability.effects)
      || !capability.effects.every(isNonEmptyString)
      || capability.verification !== "unverified" || capability.authorization !== "unknown")) {
    return false;
  }
  const anchor = value.reference;
  if (anchor !== undefined && (!isConnectionReference(anchor) || anchor.kind !== value.kind || anchor.instanceId !== scope.instanceId)) return false;
  if (value.registrationState !== undefined && (!anchor || typeof value.registrationState !== "string"
    || !["enabled", "disabled", "legacy_unresolved"].includes(value.registrationState))) return false;
  if (value.device !== undefined && (value.kind !== "device" || !isObject(value.device)
    || ![value.device.kind, value.device.status, value.device.backend, value.device.pairing].every(isNonEmptyString))) return false;
  if (value.sourceEditTarget.surface === "device_pairing" && (!isObject(value.device) || value.device.pairing !== "unpaired")) return false;
  if (value.relations !== undefined && (!Array.isArray(value.relations) || value.relations.length > 200
    || value.relations.some((entry) => !anchor || !validRelation(entry, anchor))
    || new Set(value.relations.map((entry) => entry.id)).size !== value.relations.length)) return false;
  if (value.relationsTotal !== undefined
    && (!Number.isSafeInteger(value.relationsTotal) || (value.relationsTotal as number) < (value.relations?.length ?? 0))) return false;
  if (value.relationsTruncated !== undefined && value.relationsTruncated !== ((value.relationsTotal ?? 0) as number > (value.relations?.length ?? 0))) return false;
  return true;
}

/** Only the narrow management snapshot endpoint is used; never fall back to source APIs. */
async function connectionDirectory(query: ConnectionDirectoryQuery = {}, signal?: AbortSignal): Promise<ConnectionDirectoryPage> {
  const params = new URLSearchParams();
  for (const key of ["search", "kind", "sourceKind", "offset", "limit", "cursor"] as const) {
    const value = query[key];
    if (value !== undefined && value !== "") params.set(key, String(value));
  }
  // Read the response here rather than through req so 404/405/501 remain distinguishable.
  // Source error bodies are deliberately not echoed into a management directory.
  const response = await fetch(`${serverBase()}/api/connections${params.size ? `?${params}` : ""}`, {
    method: "GET",
    redirect: "error",
    headers: { "Content-Type": "application/json", ...authHeaders() },
    signal,
  });
  if (response.status !== 200) {
    const code = [404, 405, 501].includes(response.status) ? "unsupported"
      : [401, 403].includes(response.status) ? "forbidden"
        : response.status === 409 ? "cursor_expired" : "unavailable";
    throw new ConnectionDirectoryError(response.status, code);
  }
  let page: ConnectionDirectoryPage;
  try {
    page = await response.json() as ConnectionDirectoryPage;
  } catch {
    throw new ConnectionDirectoryError(response.status, "invalid_response");
  }
  if (!page || !Array.isArray(page.records) || page.records.length > 200 || !page.records.every(isDirectoryRecord)
    || page.records.some((item) => (query.kind && item.kind !== query.kind) || (query.sourceKind && item.sourceRef.kind !== query.sourceKind)
      || item.sourceRef.scope.instanceId !== page.records[0].sourceRef.scope.instanceId)
    || !Array.isArray(page.issues) || !page.issues.every((issue) => isObject(issue)
      && isNonEmptyString(issue.source) && isNonEmptyString(issue.reason))
    || page.managementOnly !== true || page.executionAuthorization !== "unknown"
    || !Number.isSafeInteger(page.total) || page.total < 0
    || !Number.isSafeInteger(page.limit) || page.limit < 1 || page.limit > 200
    || !Number.isSafeInteger(page.offset) || page.offset < 0
    || (query.limit !== undefined && page.limit !== query.limit)
    || page.offset > page.total || page.records.length !== Math.min(page.total - page.offset, page.limit)
    || page.truncated !== (page.offset + page.records.length < page.total)
    || typeof page.truncated !== "boolean"
    || !(page.nextOffset === null || (Number.isSafeInteger(page.nextOffset) && page.nextOffset >= 0))
    || !(page.nextCursor === null || uuid(page.nextCursor))
    || page.offset !== (query.offset ?? 0)
    || (page.truncated && (page.nextOffset !== page.offset + page.records.length
      || page.nextOffset >= page.total || page.nextCursor === null))
    || (!page.truncated && (page.nextOffset !== null || page.nextCursor !== null))
    || (page.managementCapabilities !== undefined && (!isObject(page.managementCapabilities)
      || page.managementCapabilities.version !== 1 || typeof page.managementCapabilities.relations !== "boolean"
      || typeof page.managementCapabilities.enrollment !== "boolean" || typeof page.managementCapabilities.probe !== "boolean"))) {
    throw new ConnectionDirectoryError(response.status, "invalid_response");
  }
  const registered = page.records.flatMap((record) => record.reference ? [record.reference.connectionId] : []);
  if (new Set(registered).size !== registered.length) throw new ConnectionDirectoryError(response.status, "invalid_response");
  return page;
}

/** A management-only display mutation. Never retry or fall back after an uncertain write. */
async function mutateConnectionRelation(input: ConnectionRelationMutation): Promise<ConnectionRelationReceipt> {
  const request = structuredClone(input);
  if (!only(request, ["action", "connection", "relation", "expectedRevision"]) || !isConnectionReference(request.connection)
    || !isObject(request.relation) || !only(request.relation, ["id", "kind", "from", "to", "revision"])
    || !boundRelation(request.connection, request.relation) || !["upsert", "remove"].includes(request.action)
    || !Number.isSafeInteger(request.expectedRevision) || request.expectedRevision < 0 || !Number.isSafeInteger(request.expectedRevision + 1)
    || request.relation.revision !== request.expectedRevision + (request.action === "remove" ? 0 : 1)) {
    throw new ConnectionManagementError("invalid_response");
  }
  let response: Response;
  try {
    response = await fetch(`${serverBase()}/api/connections/${encodeURIComponent(request.connection.connectionId)}/relations`, {
      method: "PUT",
      redirect: "error",
      headers: { "Content-Type": "application/json", ...authHeaders() },
      body: JSON.stringify(request),
    });
  } catch {
    throw new ConnectionManagementError("unconfirmed");
  }
  if (response.status !== 200) {
    // A failed completion audit is distinct from an unknown commit. Never render server error text.
    if (response.status === 503) {
      const error: unknown = await response.json().catch(() => null);
      if (isObject(error) && error.code === "audit_unconfirmed" && error.committed === true) {
        throw new ConnectionManagementError("audit_unconfirmed");
      }
    }
    throw new ConnectionManagementError([405, 501].includes(response.status) ? "unsupported"
      : [401, 403].includes(response.status) ? "forbidden"
        : response.status === 409 ? "conflict" : response.status === 404 ? "not_found" : "unconfirmed");
  }
  let receipt: ConnectionRelationReceipt;
  try { receipt = await response.json() as ConnectionRelationReceipt; }
  catch { throw new ConnectionManagementError("invalid_response"); }
  const expectedRevision = request.action === "remove" ? request.expectedRevision + 1 : request.relation.revision;
  if (!isObject(receipt) || !only(receipt, ["relationId", "revision", "removed", "managementOnly", "executionAuthorization"])
    || receipt.relationId !== request.relation.id || receipt.revision !== expectedRevision
    || receipt.removed !== (request.action === "remove") || receipt.managementOnly !== true
    || receipt.executionAuthorization !== "unknown") throw new ConnectionManagementError("invalid_response");
  return receipt;
}

// 旧图用 kind 表示远程连结类型。拒绝混入设备投影，不能按同名 id 推导一个远程操作目标。
function remoteLinks(value: unknown): NexusLink[] {
  if (!Array.isArray(value) || !value.every((link) => isObject(link) && isNonEmptyString(link.id) && isNonEmptyString(link.name)
    && typeof link.enabled === "boolean" && typeof link.kind === "string" && ["exmachina", "opencode", "codex", "claude", "custom"].includes(link.kind)
    && !("deviceId" in link) && !("nodeType" in link) && !("grants" in link)) || new Set(value.map((link) => link.id)).size !== value.length) {
    throw new Error("invalid_nexus_links");
  }
  // 只取白名单展示字段，永不把返回的密钥装入表单或草稿快照。
  return value.map((link) => {
    const { id, name, enabled, kind, apiKeyConfigured } = link;
    const result: NexusLink = { id, name, enabled, kind };
    for (const key of ["endpoint", "command", "cliModel", "cliProfile", "cliEffort", "cliProvider", "cliBaseUrl"] as const) {
      if (link[key] != null && typeof link[key] !== "string") throw new Error("invalid_nexus_links");
      if (link[key]) result[key] = link[key];
    }
    if (typeof apiKeyConfigured === "boolean") result.apiKeyConfigured = apiKeyConfigured;
    else if (typeof link.apiKey === "string") result.apiKeyConfigured = !!link.apiKey.trim();
    return result;
  });
}

export const apiNexus = {
  nexusLinks: async () => {
    const result = await req<{ links: unknown; cliAgentBackend?: unknown }>("/nexus/links");
    return { links: remoteLinks(result.links), cliAgentBackend: result.cliAgentBackend === true };
  },
  connectionDirectory,
  mutateConnectionRelation,
  /** 拓扑聚合视图（nexus-topology-admin）：节点（连结体）+ 边（个体绑定） */

  nexusGraph: async (workspace?: string) => {
    const graph = await req<{ nodes: unknown; edges: NexusEdge[]; deviceNodesAvailable?: unknown; deviceNodes?: unknown }>("/nexus/graph",
      workspace ? { headers: { "X-Exm-Workspace": encodeURIComponent(workspace) }, redirect: "error" } : undefined);
    const nodes = remoteLinks(graph.nodes).map(({ id, name, enabled, kind }) => ({ id, name, enabled, kind }));
    if (!Array.isArray(graph.edges) || !graph.edges.every((edge) => isObject(edge) && isNonEmptyString(edge.agentId)
      && typeof edge.agentName === "string" && isNonEmptyString(edge.linkId) && !("deviceId" in edge) && !("nodeType" in edge)
      && (edge.target === undefined || (isNonEmptyString(edge.target) && edge.target.trim() === edge.target
        && (!edge.target.includes(":") || edge.target === "single:" + edge.agentId)))
      && (edge.linkMode == null || ["delegate", "subagent", "backend"].includes(edge.linkMode)))) throw new Error("invalid_nexus_edges");
    const legacy = !("deviceNodesAvailable" in graph) && !("deviceNodes" in graph);
    return { nodes, edges: graph.edges, deviceNodes: legacy ? undefined : workspace ? parseDeviceNodes(graph) : null };
  },
  /** 连边编辑：bind / unbind（重复边与状态冲突 409，连结体不存在 404） */

  editNexusEdge: async (action: "bind" | "unbind", agentId: string, linkId: string, linkMode?: NexusLinkMode, target?: string) => {
    const result = await req<{ ok: boolean; agentId: string; linkId: string | null; linkMode?: NexusLinkMode; target?: string }>("/nexus/edges", {
      method: "PUT",
      redirect: "error",
      body: JSON.stringify({ action, agentId, linkId, linkMode, target }),
    });
    if (result?.ok !== true || result.agentId !== agentId || result.linkId !== (action === "unbind" ? null : linkId)
      || (target !== undefined && result.target !== target)
      || (linkMode !== undefined && result.linkMode !== (action === "unbind" ? "delegate" : linkMode))) {
      throw new Error("invalid_nexus_edge_receipt");
    }
    return result;
  },

  saveNexusLink: async (body: NexusLinkInput) => {
    const result = await req<{ ok: boolean; link: unknown }>("/nexus/links", { method: "POST", body: JSON.stringify(body), redirect: "error" })
      .catch((error: unknown) => {
        // Error bodies may echo a fragment or escaped copy of a write-only key.
        if (body.apiKey) throw new Error("nexus_private_save_failed");
        throw error;
      });
    const link = remoteLinks([result?.link])[0];
    if (result.ok !== true || !matchesNexusLink(body, link)) throw new Error("invalid_nexus_link_receipt");
    return { ok: true, link };
  },

  deleteNexusLink: (id: string) => req<{ ok: boolean }>(`/nexus/links/${id}`, { method: "DELETE" }),
  /** 连通性测试：地址可达 / 鉴权通过 / 命令存在（秒级，不做任务级执行） */

  probeNexusLink: (id: string) =>
    req<NexusProbeResult>(`/nexus/links/${id}/probe`, { method: "POST" }),
};
