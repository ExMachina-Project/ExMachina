import type { RequestJson } from "./core";

export const MEDIA_DELIVERY_VERSION = 1;
export type MediaAction = "send" | "publish" | "comment" | "reply" | "modify_public_state";
export type MediaState = "awaiting_user_confirmation" | "approved" | "rejected" | "blocked" | "dispatching" | "published" | "needs_verification" | "revoked";
export type MediaDecision = "approve" | "waive_for_this_task" | "reject";
export interface MediaArtifact {
  schemaVersion: 1; id: string; sourceSession: string; taskId: string | null; projectRoot: string; path: string;
  kind: "image" | "audio" | "video" | "document" | "file"; mimeType: string; bytes: number; sha256: string;
  validation: string; previewCapability: string; durationMs: number | null;
}
export interface MediaReceipt {
  deliveryId: string; requestId: string; requestFingerprint: string; connectorId: string; accountRef: string;
  targetRef: string; action: MediaAction; artifactSha256: string; remoteId: string; activityComplete: true;
}
export interface MediaRecord {
  id: string; revision: number; sourceSession: string; projectRoot: string; taskId: string; taskGeneration: number;
  requestId: string; artifact: MediaArtifact; connectorId: string; connectorRevision: number; connectorFingerprint: string;
  accountRef: string; targetRef: string; action: MediaAction; caption: string; fingerprint: string;
  decision: null | { actor: string; decision: MediaDecision; taskId: string; fingerprint: string; at: string };
  state: MediaState; attempts: 0 | 1; remoteId: string | null; receipt: MediaReceipt | null; obstacle: string | null; updatedAt: string;
}
export interface MediaProposal {
  requestId: string; taskId: string; path: string; connectorId: string; accountRef: string; targetRef: string; action: MediaAction; caption: string;
}
export type MediaCommand = { op: "propose"; request: MediaProposal }
  | { op: "decide"; id: string; revision: number; fingerprint: string; decision: MediaDecision }
  | { op: "dispatch"; id: string; revision: number } | { op: "verify"; id: string };
export interface MediaConnector {
  id: string; projectRoot: string; sessions: string[]; bindingFingerprint: string; displayName: string; actions: MediaAction[];
  targets: Array<{ accountRef: string; targetRef: string }>; status: string;
}
export type MediaInventoryItem = { status: "registered_not_revalidated"; artifact: MediaArtifact; observed: false; played: false; published: false }
  | { status: "unverified"; path: string; reason: string };
export interface MediaInventory {
  schemaVersion: 1; status: { schemaVersion: 1; admissionClosed: boolean; readable: boolean; exclusiveOwner: boolean; taskId: string | null; taskStopped: boolean; retryAutomatically: false };
  artifacts: MediaInventoryItem[]; deliveries: MediaRecord[]; connectors: MediaConnector[];
}
export class MediaApiError extends Error {
  readonly replayAllowed = false;
  readonly retryAutomatically = false;
  constructor(public readonly code: string, public readonly requestId: string | null, public readonly commitUnconfirmed: boolean, message: string,
    public readonly deliveryUnconfirmed = false, public readonly actionMayHaveCompleted = commitUnconfirmed) {
    super(message); this.name = "MediaApiError";
  }
}
const object = (value: unknown): value is Record<string, unknown> => !!value && typeof value === "object" && !Array.isArray(value);
const fields = (value: Record<string, unknown>, names: readonly string[]) => Object.keys(value).length === names.length && names.every((name) => Object.hasOwn(value, name));
const utf8 = new TextEncoder();
// Core bounds UTF-8 bytes and excludes every Unicode Cc control, not only C0.
const boundedText = (value: unknown, max: number): value is string => typeof value === "string" && value.length <= max
  && !/[\u0000-\u001f\u007f-\u009f]/.test(value) && !/[\ud800-\udfff]/u.test(value) && utf8.encode(value).byteLength <= max;
const text = (value: unknown, max = 4096): value is string => boundedText(value, max) && value.length > 0;
const hash = (value: unknown): value is string => typeof value === "string" && value.length === 64 && !/[^0-9a-f]/.test(value);
const reference = (value: unknown): value is string => typeof value === "string" && value.length > 0 && value.length <= 128 && !/[^a-zA-Z0-9_.:-]/.test(value);
const integer = (value: unknown, min = 0): value is number => Number.isSafeInteger(value) && (value as number) >= min;
const actions = ["send", "publish", "comment", "reply", "modify_public_state"];
const states = ["awaiting_user_confirmation", "approved", "rejected", "blocked", "dispatching", "published", "needs_verification", "revoked"];
const decisions = ["approve", "waive_for_this_task", "reject"];
const artifactKindMime = (kind: unknown, mime: unknown) =>
  kind === "image" ? ["image/png", "image/jpeg"].includes(String(mime))
    : kind === "audio" ? ["audio/wav", "audio/mpeg"].includes(String(mime))
      : kind === "video" ? mime === "video/mp4"
        : kind === "document" ? ["application/pdf", "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
          "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", "application/vnd.openxmlformats-officedocument.presentationml.presentation",
          "text/plain; charset=utf-8"].includes(String(mime))
          : kind === "file" && ["application/octet-stream", "application/zip"].includes(String(mime));
const fail = (): never => { throw new MediaApiError("invalid_response", null, true, "媒体协议或来源无效；保留草稿，不发布或自动重试"); };

function artifact(value: unknown, workspace: string, session: string): value is MediaArtifact {
  return object(value) && fields(value, ["schemaVersion", "id", "sourceSession", "taskId", "projectRoot", "path", "kind", "mimeType", "bytes", "sha256", "validation", "previewCapability", "durationMs"])
    && value.schemaVersion === 1 && hash(value.id) && value.sourceSession === session && value.projectRoot === workspace
    && (value.taskId === null || reference(value.taskId)) && text(value.path, 512) && !value.path.includes("\\") && !value.path.includes(":")
    && !value.path.startsWith("/") && !value.path.split("/").some((part) => !part || part === ".." || part === ".")
     && ["image", "audio", "video", "document", "file"].includes(String(value.kind)) && text(value.mimeType, 256)
     && artifactKindMime(value.kind, value.mimeType)
    && integer(value.bytes, 1) && value.bytes <= 64 * 1024 * 1024 && hash(value.sha256) && text(value.validation, 256)
    && text(value.previewCapability, 128) && (value.durationMs === null || integer(value.durationMs, 1));
}
export function parseMediaRecord(value: unknown, workspace: string, session: string): MediaRecord {
  if (!object(value) || !fields(value, ["id", "revision", "sourceSession", "projectRoot", "taskId", "taskGeneration", "requestId", "artifact", "connectorId", "connectorRevision", "connectorFingerprint", "accountRef", "targetRef", "action", "caption", "fingerprint", "decision", "state", "attempts", "remoteId", "receipt", "obstacle", "updatedAt"])
    || !reference(value.id) || !integer(value.revision, 1) || value.sourceSession !== session || value.projectRoot !== workspace
    || !reference(value.taskId) || !integer(value.taskGeneration, 1) || !reference(value.requestId) || !artifact(value.artifact, workspace, session)
    || value.artifact.taskId !== value.taskId || !reference(value.connectorId) || !integer(value.connectorRevision)
    || !(value.connectorRevision === 0 ? value.connectorFingerprint === "" : hash(value.connectorFingerprint)) || !reference(value.accountRef) || !reference(value.targetRef)
     || !actions.includes(String(value.action)) || !boundedText(value.caption, 8192) || !hash(value.fingerprint)
    || !states.includes(String(value.state)) || ![0, 1].includes(value.attempts as number)
    || !(value.remoteId === null || text(value.remoteId, 128)) || !(value.obstacle === null || text(value.obstacle, 256)) || !text(value.updatedAt, 128)) return fail();
  if (value.decision !== null && (!object(value.decision) || !fields(value.decision, ["actor", "decision", "taskId", "fingerprint", "at"]) || !text(value.decision.actor, 256) || !decisions.includes(String(value.decision.decision))
    || value.decision.taskId !== value.taskId || value.decision.fingerprint !== value.fingerprint || !text(value.decision.at, 128))) return fail();
  const sent = ["dispatching", "published", "needs_verification"].includes(String(value.state));
  if (sent !== (value.attempts === 1) || sent && value.connectorRevision === 0) return fail();
  if ((value.receipt === null) !== (value.remoteId === null) || !sent && value.receipt !== null) return fail();
  if (value.receipt !== null) {
    const receipt = value.receipt;
    if (!object(receipt) || !fields(receipt, ["deliveryId", "requestId", "requestFingerprint", "connectorId", "accountRef", "targetRef", "action", "artifactSha256", "remoteId", "activityComplete"])
      || receipt.deliveryId !== value.id || receipt.requestId !== value.requestId || receipt.requestFingerprint !== value.fingerprint
      || receipt.connectorId !== value.connectorId || receipt.accountRef !== value.accountRef || receipt.targetRef !== value.targetRef
      || receipt.action !== value.action || receipt.artifactSha256 !== value.artifact.sha256 || receipt.remoteId !== value.remoteId
      || !reference(receipt.remoteId) || receipt.activityComplete !== true) return fail();
  }
  if (value.state === "published" && value.receipt === null) return fail();
  if (["approved", "dispatching", "published", "needs_verification"].includes(String(value.state))
    && (!object(value.decision) || value.decision.decision === "reject")) return fail();
  if (value.state === "rejected" && (!object(value.decision) || value.decision.decision !== "reject")) return fail();
  return value as unknown as MediaRecord;
}
export function parseMediaInventory(value: unknown, workspace: string, session: string): MediaInventory {
  if (!object(value) || !fields(value, ["schemaVersion", "status", "artifacts", "deliveries", "connectors"])
    || value.schemaVersion !== 1 || !object(value.status) || !fields(value.status, ["schemaVersion", "admissionClosed", "readable", "exclusiveOwner", "taskId", "taskStopped", "retryAutomatically"]) || value.status.schemaVersion !== 1
    || ![value.status.admissionClosed, value.status.readable, value.status.exclusiveOwner, value.status.taskStopped].every((item) => typeof item === "boolean")
    || !(value.status.taskId === null || reference(value.status.taskId)) || value.status.retryAutomatically !== false
    || !Array.isArray(value.artifacts) || value.artifacts.length > 256 || !Array.isArray(value.deliveries) || value.deliveries.length > 256
    || !Array.isArray(value.connectors) || value.connectors.length > 64) return fail();
  const paths = new Set<string>(); const ids = new Set<string>();
  for (const item of value.artifacts) {
    if (!object(item)) return fail();
    if (item.status === "registered_not_revalidated") {
      if (!fields(item, ["status", "artifact", "observed", "played", "published"]) || !artifact(item.artifact, workspace, session) || item.observed !== false || item.played !== false || item.published !== false || paths.has(item.artifact.path)) return fail();
      paths.add(item.artifact.path);
    } else if (item.status === "unverified" && fields(item, ["status", "path", "reason"]) && text(item.path, 512) && text(item.reason, 256) && !paths.has(item.path)) paths.add(item.path);
    else return fail();
  }
  for (const delivery of value.deliveries) {
    const record = parseMediaRecord(delivery, workspace, session);
    if (ids.has(record.id)) return fail(); ids.add(record.id);
  }
  ids.clear();
  for (const connector of value.connectors) {
    if (!object(connector) || !fields(connector, ["id", "projectRoot", "sessions", "bindingFingerprint", "displayName", "actions", "targets", "status"])
      || !reference(connector.id) || ids.has(connector.id) || !hash(connector.bindingFingerprint) || !text(connector.displayName, 256)
      || connector.projectRoot !== workspace || !Array.isArray(connector.sessions) || connector.sessions.length !== 1 || connector.sessions[0] !== session
      || !Array.isArray(connector.actions) || !connector.actions.length || connector.actions.length > actions.length
      || !connector.actions.every((action) => actions.includes(action)) || new Set(connector.actions).size !== connector.actions.length
      || !Array.isArray(connector.targets) || connector.targets.length > 256
      || !connector.targets.every((target) => object(target) && fields(target, ["accountRef", "targetRef"]) && reference(target.accountRef) && reference(target.targetRef))
      || !["ready", "missing_dependency", "login_expired", "captcha", "permission_denied", "automation_prohibited", "rate_limited"].includes(String(connector.status))) return fail();
    ids.add(connector.id);
  }
  return value as unknown as MediaInventory;
}
export function mediaError(value: unknown, status: number): MediaApiError {
  const delivery = object(value) && value.code === "media_delivery_unconfirmed" && value.commitUnconfirmed === false
    && value.deliveryUnconfirmed === true && typeof value.actionMayHaveCompleted === "boolean"
    && value.retryAutomatically === false && value.replayAllowed === false;
  const commit = !object(value) || value.commitUnconfirmed === true || status >= 500 && !delivery
    && value.code !== "unsupported" && value.code !== "missing_dependency";
  return new MediaApiError(object(value) && text(value.code, 128) ? value.code : `http_${status}`,
    object(value) && text(value.requestId, 128) ? value.requestId : null,
    commit,
    object(value) && text(value.error, 2048) ? value.error : `媒体请求失败（HTTP ${status}）；请显式重读，不自动重发`,
    delivery, commit || object(value) && value.actionMayHaveCompleted === true);
}
export type MediaAssetRequest = (path: string, init: RequestInit) => Promise<Response>;
export function createMediaApi(req: RequestJson, assetRequest?: MediaAssetRequest) {
  const scoped = (workspace: string, session: string, signal?: AbortSignal) => {
    if (!text(workspace) || !text(session, 128)) throw new Error("媒体请求需要冻结的原项目与会话");
    return { headers: { "X-Exm-Workspace": encodeURIComponent(workspace) }, signal };
  };
  const root = (session: string) => `/sessions/${encodeURIComponent(session)}/media`;
  const feature = async (signal?: AbortSignal) => {
    const health = await req<{ features?: unknown }>("/health", { signal }); signal?.throwIfAborted();
    if (!Array.isArray(health.features) || !health.features.includes("media-delivery-v1")) throw new MediaApiError("unsupported", null, false, "网关不支持媒体确认协议；不回退到通用资产URL或其他平台");
  };
  return {
    list: async (workspace: string, session: string, signal?: AbortSignal) => {
      const init = scoped(workspace, session, signal); await feature(signal);
      const value = await req<unknown>(root(session), init); signal?.throwIfAborted(); return parseMediaInventory(value, workspace, session);
    },
    command: async (workspace: string, session: string, command: MediaCommand, signal?: AbortSignal): Promise<MediaRecord> => {
      if (command.op === "propose" && !boundedText(command.request.caption, 8192)) {
        throw new MediaApiError("invalid_args", reference(command.request.requestId) ? command.request.requestId : null, false,
          "媒体说明须为不含控制字符的合法文本，最多8192个UTF-8字节；尚未发送请求，草稿保留");
      }
      const init = scoped(workspace, session, signal); await feature(signal); signal?.throwIfAborted();
      try {
        const value = await req<unknown>(root(session), { ...init, method: "POST", body: JSON.stringify({ schemaVersion: 1, command }) });
        signal?.throwIfAborted();
        if (!object(value) || !fields(value, ["schemaVersion", "record", "userAccepted", "retryAutomatically"]) || value.schemaVersion !== 1 || value.userAccepted !== false || value.retryAutomatically !== false) return fail();
        const record = parseMediaRecord(value.record, workspace, session);
        if (command.op === "propose" ? record.requestId !== command.request.requestId || record.taskId !== command.request.taskId || record.artifact.path !== command.request.path
            || record.connectorId !== command.request.connectorId || record.accountRef !== command.request.accountRef || record.targetRef !== command.request.targetRef
            || record.action !== command.request.action || record.caption !== command.request.caption
          : record.id !== command.id) return fail();
        if (command.op === "decide" && (record.revision !== command.revision + 1 || record.fingerprint !== command.fingerprint || record.decision?.decision !== command.decision)) return fail();
        if (command.op === "decide" && record.state !== (command.decision === "reject" ? "rejected" : "approved")) return fail();
        // Single-send marker, durable exact receipt, then settled publication.
        if (command.op === "dispatch" && record.revision !== command.revision + 3) return fail();
        if ((command.op === "dispatch" || command.op === "verify") && record.state !== "published") return fail();
        return record;
      } catch (error) {
        if (error instanceof MediaApiError) throw error;
        throw new MediaApiError("media_commit_unconfirmed", command.op === "propose" ? command.request.requestId : null, true,
          "媒体提交回执未知；保留原请求与草稿，显式查询，不重发");
      }
    },
    preview: async (workspace: string, session: string, path: string, signal?: AbortSignal): Promise<{ artifact: MediaArtifact; blob: Blob }> => {
      const init = scoped(workspace, session, signal); await feature(signal);
      if (!assetRequest || !globalThis.crypto?.subtle) throw new MediaApiError("missing_dependency", null, false, "缺少安全的字节读取/摘要能力；未伪造预览");
      const metadata = await req<unknown>(root(session), { ...init, method: "POST", body: JSON.stringify({ schemaVersion: 1, command: { op: "preview", path } }) });
      if (!object(metadata) || !fields(metadata, ["schemaVersion", "artifact", "observed", "played", "published"]) || metadata.schemaVersion !== 1 || metadata.observed !== false || metadata.played !== false || metadata.published !== false
        || !artifact(metadata.artifact, workspace, session) || metadata.artifact.path !== path) return fail();
      const expected = metadata.artifact;
      const response = await assetRequest(`${root(session)}/asset?${new URLSearchParams({ path })}`, init);
      if (!response.ok) throw mediaError(await response.json().catch(() => null), response.status);
      const contentLength = response.headers.get("content-length");
      if (!response.body || contentLength !== null && (!/^\d+$/.test(contentLength) || !Number.isSafeInteger(Number(contentLength)) || Number(contentLength) !== expected.bytes)) return fail();
      const reader = response.body.getReader(); const chunks: Uint8Array[] = []; let length = 0;
      try {
        while (true) {
          signal?.throwIfAborted(); const part = await reader.read(); if (part.done) break;
          length += part.value.byteLength;
          if (length > expected.bytes || length > 64 * 1024 * 1024) return fail();
          chunks.push(part.value);
        }
      } finally { await reader.cancel().catch(() => undefined); reader.releaseLock(); }
      const bytes = new Uint8Array(length); let offset = 0;
      for (const chunk of chunks) { bytes.set(chunk, offset); offset += chunk.byteLength; }
      const actual = [...new Uint8Array(await crypto.subtle.digest("SHA-256", bytes))].map((byte) => byte.toString(16).padStart(2, "0")).join("");
      signal?.throwIfAborted();
      if (length !== expected.bytes || actual !== expected.sha256 || response.headers.get("x-content-sha256") !== expected.sha256) return fail();
      return { artifact: expected, blob: new Blob([bytes], { type: expected.mimeType }) };
    },
  };
}
export type MediaApi = ReturnType<typeof createMediaApi>;
