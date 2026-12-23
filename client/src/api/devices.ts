import type { RequestJson } from "./core";

export type DeviceTransport = "bluetooth" | "system_audio" | "wifi_http_jpeg" | "onvif_snapshot";
export type DeviceCapability = "audio_output" | "image_capture";
export type DeviceStatus = "unknown" | "discovered" | "unpaired" | "connecting" | "connected" | "disconnecting" | "disconnected" | "unavailable" | "unsupported" | "error";
export interface DeviceGrant { id: string; deviceId: string; capabilities: DeviceCapability[]; agentId?: string; sessionId?: string; grantedAt: string; revokedAt?: string }
export interface PhysicalDevice { id: string; name: string; adapterId?: string; transport: DeviceTransport; kind: "speaker" | "camera" | "other"; capabilities: DeviceCapability[]; grants: DeviceGrant[]; enabled: boolean }
export interface DeviceCandidate { id: string; name: string; transport: DeviceTransport; kind: PhysicalDevice["kind"]; capabilities: DeviceCapability[] }
export interface DeviceSnapshot { record: PhysicalDevice; runtime: { status: DeviceStatus; updatedAt: string; requestId?: string; lastError?: { category: string; message: string } } }
export interface DeviceActiveRequest { requestId: string; deviceId: string; agentId: string; sessionId?: string | null; capability: DeviceCapability; cancellationRequested: boolean }
export interface PhysicalDeviceNode {
  nodeType: "physical_device"; experimental: true; deviceId: string; name: string; deviceKind: PhysicalDevice["kind"];
  capabilities: DeviceCapability[]; status: DeviceStatus; enabled: boolean; grants: DeviceGrant[];
}
export interface DeviceDirectory {
  experimental: true; enabled: boolean; admissionClosed: boolean; devices: DeviceSnapshot[]; candidates: DeviceCandidate[];
  adapters: Array<{ id: string; apiVersion: 1; available: boolean; status: DeviceStatus; transports: DeviceTransport[]; capabilities: DeviceCapability[] }>;
  activeRequests: DeviceActiveRequest[];
}
export interface DeviceSubject { agentId: string; sessionId: string }
export type DeviceCommand = { kind: "discover"; request: { transport: DeviceTransport; scope: string; durationSecs: number; maxResults: number }; confirmed: true }
  | { kind: "pair" | "grant"; deviceId: string; subject: DeviceSubject; capabilities: DeviceCapability[]; confirmed: true }
  | { kind: "unpair" | "revoke" | "connect" | "disconnect"; deviceId: string }
  | { kind: "confirm_camera"; deviceId: string; subject: DeviceSubject; confirmed: true }
  | { kind: "audio_play"; deviceId: string; subject: DeviceSubject; asset: string }
  | { kind: "camera_capture"; deviceId: string; subject: DeviceSubject }
  | { kind: "cancel"; deviceId: string; subject: DeviceSubject; requestId: string };
export interface DeviceReceipt { experimental: true; requestId: string; status: "succeeded"; result?: unknown; imageCount?: number; stagedForSession?: string }
export class DeviceApiError extends Error {
  public readonly retryAutomatically = false;
  public readonly replayAllowed = false;
  constructor(public readonly code: string, public readonly requestId: string | null, public readonly commitUnconfirmed: boolean, message: string) {
    super(message); this.name = "DeviceApiError";
  }
}
const object = (value: unknown): value is Record<string, unknown> => !!value && typeof value === "object" && !Array.isArray(value);
const text = (value: unknown, max = 256): value is string => typeof value === "string" && !!value.trim() && value.length <= max && !/[\u0000-\u001f\u007f]/.test(value);
const reference = (value: unknown, max = 256): value is string => text(value, max) && value !== "." && value !== ".." && !/[/\\?#]/.test(value);
const requestId = (value: unknown): value is string => text(value, 128) && /^[A-Za-z0-9_:.-]+$/.test(value) && reference(value);
const only = (value: object, keys: string[]) => Object.keys(value).every((key) => keys.includes(key));
const oneOf = (value: unknown, values: string[]): value is string => typeof value === "string" && values.includes(value);
const transports = ["bluetooth", "system_audio", "wifi_http_jpeg", "onvif_snapshot"];
const capabilities = ["audio_output", "image_capture"];
const statuses = ["unknown", "discovered", "unpaired", "connecting", "connected", "disconnecting", "disconnected", "unavailable", "unsupported", "error"];
const subset = (value: unknown, values: string[]): value is string[] => Array.isArray(value) && value.length <= values.length && value.every((item) => typeof item === "string" && values.includes(item)) && new Set(value).size === value.length;
const kinds = ["speaker", "camera", "other"];
const categories = ["unsupported", "unavailable", "forbidden", "invalid_request", "not_found", "conflict", "limit_exceeded", "invalid_media", "cancelled", "internal", "device_commit_unconfirmed"];
const baseKeys = ["id", "name", "transport", "kind", "capabilities"];
const candidate = (value: unknown): value is DeviceCandidate => object(value) && reference(value.id) && text(value.name)
  && oneOf(value.transport, transports) && oneOf(value.kind, kinds) && subset(value.capabilities, capabilities);
function candidates(value: unknown, max: number): value is DeviceCandidate[] {
  return Array.isArray(value) && value.length <= max && value.every((item) => candidate(item) && only(item, baseKeys))
    && new Set(value.map((item) => item.id)).size === value.length;
}
function grants(value: unknown, id: string, caps: string[]): value is DeviceGrant[] {
  if (!Array.isArray(value) || value.length > 256) return false;
  const ids = new Set<string>();
  for (const grant of value) {
    if (!object(grant) || !only(grant, ["id", "deviceId", "agentId", "sessionId", "capabilities", "grantedAt", "revokedAt"])
      || !text(grant.id) || ids.has(grant.id) || grant.deviceId !== id || !subset(grant.capabilities, caps)
      || !(grant.agentId === undefined || text(grant.agentId, 128)) || !(grant.sessionId === undefined || text(grant.sessionId))
      || !text(grant.grantedAt) || !(grant.revokedAt === undefined || text(grant.revokedAt))) return false;
    ids.add(grant.id);
  }
  return true;
}
function snapshot(value: unknown): value is DeviceSnapshot {
  if (!object(value) || !only(value, ["record", "runtime"])) return false;
  const { record, runtime } = value;
  if (!object(record) || !candidate(record) || !only(record, [...baseKeys, "enabled", "adapterId", "grants"])
    || typeof record.enabled !== "boolean" || !(record.adapterId === undefined || text(record.adapterId, 128))
    || !grants(record.grants, record.id, record.capabilities)
    || !object(runtime) || !only(runtime, ["status", "requestId", "updatedAt", "lastError"])
    || !oneOf(runtime.status, statuses) || !text(runtime.updatedAt) || !(runtime.requestId === undefined || requestId(runtime.requestId))) return false;
  const error = runtime.lastError;
  return error === undefined || object(error) && only(error, ["category", "message", "requestId"]) && oneOf(error.category, categories)
    && text(error.message, 1024) && (error.requestId === undefined || requestId(error.requestId));
}

/** 旧网关或无项目权限时没有设备分区。只有显式可用的空清单才代表零台设备。 */
export function parseDeviceNodes(value: unknown): PhysicalDeviceNode[] | null {
  if (!object(value) || value.deviceNodesAvailable !== true) return null;
  const nodes = value.deviceNodes;
  if (!Array.isArray(nodes) || nodes.length > 256) return null;
  const ids = new Set<string>();
  for (const node of nodes) {
    if (!object(node) || !only(node, ["nodeType", "experimental", "deviceId", "name", "deviceKind", "capabilities", "status", "enabled", "grants"])
      || node.nodeType !== "physical_device" || node.experimental !== true || !reference(node.deviceId) || ids.has(node.deviceId)
      || !text(node.name) || !oneOf(node.deviceKind, kinds) || !oneOf(node.status, statuses) || typeof node.enabled !== "boolean"
      || !subset(node.capabilities, capabilities) || !grants(node.grants, node.deviceId, node.capabilities)) return null;
    ids.add(node.deviceId);
  }
  return nodes as PhysicalDeviceNode[];
}
export function parseDeviceDirectory(value: unknown): DeviceDirectory {
  const fail = (): never => { throw new DeviceApiError("invalid_response", null, false, "设备目录协议无效；不使用旧数据执行动作"); };
  if (!object(value) || !only(value, ["experimental", "enabled", "admissionClosed", "devices", "candidates", "adapters", "activeRequests"])
    || value.experimental !== true || typeof value.enabled !== "boolean" || typeof value.admissionClosed !== "boolean"
    || !Array.isArray(value.devices) || value.devices.length > 256 || !candidates(value.candidates, 256)
    || !Array.isArray(value.adapters) || value.adapters.length > 64 || !Array.isArray(value.activeRequests) || value.activeRequests.length > 256) return fail();
  const ids = new Set<string>();
  for (const item of value.devices) {
    if (!snapshot(item) || ids.has(item.record.id)) return fail();
    ids.add(item.record.id);
  }
  if (value.candidates.some((item) => ids.has(item.id))) return fail();
  const adapterIds = new Set<string>();
  for (const adapter of value.adapters) {
    if (!object(adapter) || !only(adapter, ["id", "apiVersion", "available", "status", "transports", "capabilities"])
      || !text(adapter.id,128) || adapterIds.has(adapter.id) || adapter.apiVersion !== 1 || typeof adapter.available !== "boolean" || !oneOf(adapter.status, statuses)
      || !subset(adapter.transports, transports) || !subset(adapter.capabilities, capabilities)) return fail();
    adapterIds.add(adapter.id);
  }
  const requests = new Set<string>();
  for (const active of value.activeRequests) {
    if (!object(active) || !only(active, ["requestId", "deviceId", "agentId", "sessionId", "capability", "cancellationRequested"])
      || !requestId(active.requestId) || requests.has(active.requestId) || !reference(active.deviceId) || !text(active.agentId, 128)
      || !(active.sessionId == null || text(active.sessionId)) || !oneOf(active.capability, capabilities) || typeof active.cancellationRequested !== "boolean") return fail();
    requests.add(active.requestId);
  }
  const directory = value as unknown as DeviceDirectory;
  return { ...directory, devices: directory.devices.map(safeSnapshot) };
}
function safeSnapshot(item: DeviceSnapshot): DeviceSnapshot {
  const error = item.runtime.lastError;
  return error ? { ...item, runtime: { ...item.runtime, lastError: { category: error.category, message: error.category } } } : item;
}
export function deviceError(value: unknown, status: number): DeviceApiError {
  const failure = object(value) ? value : {};
  const code = oneOf(failure.code, [...categories, "device_auth_required"]) ? failure.code : `http_${status}`;
  const unknown = status < 400 || code === "device_commit_unconfirmed" || code.startsWith("http_")
    || [failure.commitUnconfirmed, failure.replayAllowed, failure.retryAutomatically].some((flag) => flag !== undefined && flag !== false)
    || (failure.status !== undefined && failure.status !== (code === "unsupported" ? "unsupported" : "failed"))
    || (failure.experimental !== undefined && failure.experimental !== true)
    || (failure.requestId !== undefined && !requestId(failure.requestId))
    || code === "unsupported" && status !== 501
    || status >= 500 && !(code === "unsupported" && status === 501) && failure.commitUnconfirmed !== false;
  return new DeviceApiError(code, requestId(failure.requestId) ? failure.requestId : null, unknown, `${code} (HTTP ${status})`);
}

function completePlayback(summary: string, device: string, request: string): boolean {
  let receipt: unknown;
  try { receipt = JSON.parse(summary); } catch { return false; }
  return object(receipt) && only(receipt, ["requestId", "deviceId", "status", "activityComplete", "summary", "bytes"])
    && receipt.requestId === request && receipt.deviceId === device && receipt.status === "connected" && receipt.activityComplete === true
    && text(receipt.summary, 1024) && typeof receipt.bytes === "number" && Number.isSafeInteger(receipt.bytes) && receipt.bytes > 0;
}
function managementResult(command: DeviceCommand, result: unknown, request: string): boolean {
  if (!object(result)) return false;
  switch (command.kind) {
    case "confirm_camera": return only(result, ["confirmationPending", "expiresInSecs", "oneUse"]) && result.confirmationPending === true && result.oneUse === true && result.expiresInSecs === 60;
    case "cancel": return only(result, ["cancellationRequested", "stopped"]) && result.cancellationRequested === true && result.stopped === false;
    case "unpair": return only(result, ["removed"]) && result.removed === true;
    case "discover": return only(result, ["candidates"]) && candidates(result.candidates, command.request.maxResults)
      && result.candidates.every((item) => item.transport === command.request.transport);
    case "camera_capture": case "audio_play": return false;
  }
  if (!snapshot(result) || result.record.id !== command.deviceId) return false;
  const { record, runtime } = result;
  // grant/revoke 只改授权，不能将上一次连接的 requestId 或 lastError 当作本次授权的结果。
  if (command.kind === "revoke") return record.grants.length > 0 && record.grants.every((grant) => !!grant.revokedAt);
  if (command.kind !== "grant" && (runtime.requestId !== request || runtime.lastError
    || runtime.status !== (command.kind === "connect" ? "connected" : "disconnected"))) return false;
  if (command.kind === "pair" || command.kind === "grant") {
    if (command.kind === "pair" && (!record.enabled || !record.adapterId || record.grants.length !== Number(command.capabilities.length > 0))) return false;
    if (!command.capabilities.length) return command.kind === "pair";
    const grant = record.grants.at(-1);
    return !!grant && !grant.revokedAt && grant.agentId === command.subject.agentId && grant.sessionId === command.subject.sessionId
      && grant.capabilities.length === command.capabilities.length && command.capabilities.every((cap) => grant.capabilities.includes(cap));
  }
  return command.kind === "disconnect" || record.enabled;
}
function parseReceipt(value: unknown, command: DeviceCommand): DeviceReceipt {
  const id = object(value) && requestId(value.requestId) ? value.requestId : null;
  const invalid = (): never => { throw new DeviceApiError("invalid_response", id, true, "设备动作回执未知；请显式重读，不重发"); };
  if (!id || !object(value) || value.experimental !== true || value.status !== "succeeded") return invalid();
  const fields = ["experimental", "requestId", "status"];
  const receipt: DeviceReceipt = { experimental: true, requestId: id, status: "succeeded" };
  if (command.kind === "camera_capture" || command.kind === "audio_play") {
    const imageCount = command.kind === "camera_capture" ? 1 : 0;
    if (!only(value, [...fields, "summary", "imageCount", "stagedForSession"]) || !text(value.summary, 4096)
      || value.stagedForSession !== command.subject.sessionId || value.imageCount !== imageCount
      || command.kind === "audio_play" && !completePlayback(value.summary, command.deviceId, id)) return invalid();
    if (command.kind === "camera_capture") {
      // v1 单帧结果包含一条独立的 requestId 标记。拒绝前缀命中及多个互相冲突的编号。
      const markers = value.summary.match(/(?:^|[\s，,])requestId=[^\s，,]*/g);
      if (markers?.length !== 1 || !markers[0].endsWith(`requestId=${id}`)) return invalid();
    }
    return { ...receipt, imageCount, stagedForSession: command.subject.sessionId };
  }
  if (!only(value, [...fields, "result"]) || !managementResult(command, value.result, id)) return invalid();
  return { ...receipt, result: snapshot(value.result) ? safeSnapshot(value.result) : value.result };
}
export function createDevicesApi(req: RequestJson) {
  const scoped = (workspace: string, init?: RequestInit) => {
    if (!text(workspace, 4096)) throw new Error("设备请求需要冻结的原项目");
    const headers = new Headers(init?.headers); headers.set("X-Exm-Workspace", encodeURIComponent(workspace)); return { ...init, headers, redirect: "error" as const };
  };
  const feature = async (signal?: AbortSignal) => {
    signal?.throwIfAborted();
    const health = await req<{ features?: unknown }>("/health", { signal, redirect: "error" }); signal?.throwIfAborted();
    if (!Array.isArray(health.features) || !health.features.includes("device-connectivity-v1")) throw new DeviceApiError("unsupported", null, false, "网关不支持实验性设备协议，不回退到远程Agent或任意HTTP执行");
  };
  return {
    list: async (workspace: string, signal?: AbortSignal) => {
      const init = scoped(workspace, { signal }); await feature(signal);
      const value = await req<unknown>("/nexus/devices", init); signal?.throwIfAborted(); return parseDeviceDirectory(value);
    },
    command: async (workspace: string, input: DeviceCommand, signal?: AbortSignal, beforeSend?: () => void): Promise<DeviceReceipt> => {
      // 请求与回执核对使用同一份快照，包括等待协议协商期间的嵌套主体、能力和发现范围。
      const command = structuredClone(input);
      let path = "/nexus/devices"; let method = "POST"; let body: unknown;
      if (command.kind === "discover") {
        if (!transports.includes(command.request.transport) || !text(command.request.scope) || !Number.isSafeInteger(command.request.durationSecs) || command.request.durationSecs < 1 || command.request.durationSecs > 300
          || !Number.isSafeInteger(command.request.maxResults) || command.request.maxResults < 1 || command.request.maxResults > 256 || command.confirmed !== true) throw new Error("设备发现范围/时长无效");
        const { transport, scope, durationSecs, maxResults } = command.request;
        path += "/discover"; body = { request:{ transport, scope, durationSecs, maxResults }, confirmed:true };
      } else {
        if (!reference(command.deviceId)) throw new Error("设备标识无效");
        path += `/${encodeURIComponent(command.deviceId)}`;
        const subject = "subject" in command ? { agentId: command.subject.agentId, sessionId: command.subject.sessionId } : undefined;
        if (subject && (!text(subject.agentId,128) || !text(subject.sessionId))) throw new Error("必须明确原会话及Agent");
        switch (command.kind) {
          case "pair": case "grant":
            if (!subject || !subset(command.capabilities, capabilities) || command.kind === "grant" && !command.capabilities.length || command.confirmed !== true) throw new Error("设备能力确认无效");
            path += command.kind === "pair" ? "/pair" : "/grants"; body = { ...subject, capabilities:command.capabilities, confirmed:true }; break;
          case "unpair": method = "DELETE"; break;
          case "connect": case "disconnect": case "revoke": path += `/${command.kind}`; break;
          case "confirm_camera": if (!subject || command.confirmed !== true) throw new Error("缺少逐次确认"); path += "/camera-confirmation"; body = {...subject,confirmed:true}; break;
          case "audio_play":
            if (!subject || !text(command.asset,512) || /[:\\?#]/.test(command.asset) || command.asset.split("/").some((part) => !part || part === "." || part === "..")) throw new Error("音频产物引用无效");
            path += "/actions/audio-play"; body = {...subject,asset:command.asset}; break;
          case "camera_capture": if (!subject) throw new Error("缺少采集主体"); path += "/actions/camera-capture"; body = subject; break;
          case "cancel": if (!subject || !requestId(command.requestId)) throw new Error("设备请求标识无效"); path += `/actions/${encodeURIComponent(command.requestId)}/cancel`; body=subject; break;
          default: throw new Error("未知设备操作");
        }
      }
      const init = scoped(workspace, {method,body:body===undefined ? undefined : JSON.stringify(body),signal});
      await feature(signal); signal?.throwIfAborted(); beforeSend?.(); signal?.throwIfAborted();
      const value = await req<unknown>(path, init); // 只发一次；任何断线/未知提交均不自动重放。
      signal?.throwIfAborted();
      return parseReceipt(value, command);
    },
  };
}
export type DevicesApi = ReturnType<typeof createDevicesApi>;
