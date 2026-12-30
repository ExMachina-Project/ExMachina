/** Isolated, immutable transport for independently connected client workspaces. */
import { createGroupsApi } from "./groups";
import { createConfigApi } from "./config";
import { createApprovalsApi } from "./approvals";
import { createModelsApi } from "./models";
import { createEditorApi } from "./editor";
import { createSessionsApi } from "./sessions";
import { createCollaborationsApi } from "./collaborations";
import { createPeerApi } from "./peer";
import { createContextPruningApi } from "./contextPruning";
import { createInstructionsApi } from "./instructions";
import { createDevicesApi, deviceError } from "./devices";
import { createMediaApi, mediaError } from "./media";
import { gatewayAssetUrl, type RequestJson, type ApprovalRequest } from "./core";
import type { Session, SessionSearchHit } from "../types";
import type { WorkbenchTree } from "./workbench";
import type { Translate } from "../translate";

export interface ClientConnection { url: string; accessKey: () => string; workspace?: string }

export function createClient(connection: ClientConnection, tr: Translate) {
  const base = connection.url.replace(/\/+$/, "");
  const serverBase = () => base;
  const { accessKey, workspace } = connection;
  const authHeaders = (): Record<string, string> => {
    const key = accessKey();
    return key ? { "X-Auth-Key": key } : {};
  };
  const bindWorkspace = (headers: Headers) => {
    if (!workspace) return;
    const expected = encodeURIComponent(workspace); const explicit = headers.get("X-Exm-Workspace");
    if (explicit !== null && explicit !== expected) throw new Error("请求的原会话工作区与此隔离客户端不符；未发送，不会用默认项目改绑。");
    headers.set("X-Exm-Workspace", expected);
  };
  const req: RequestJson = async <T,>(path: string, init?: RequestInit): Promise<T> => {
    const headers = new Headers(init?.headers);
    headers.set("Content-Type", "application/json");
    Object.entries(authHeaders()).forEach(([key, value]) => headers.set(key, value));
    bindWorkspace(headers);
    const response = await fetch(`${base}/api${path}`, { ...init, headers, credentials: "omit", redirect: "error" });
    if (response.status !== 200 && path.startsWith("/nexus/devices")) throw deviceError(await response.json().catch(() => null), response.status);
    if (!response.ok) {
      if (/^\/sessions\/[^/]+\/media(?:[/?]|$)/.test(path)) throw mediaError(await response.json().catch(() => null), response.status);
      const value = await response.json().catch(() => null) as { error?: string } | null;
      throw new Error(value?.error ?? (response.status === 401 ? "连接密钥无效或已失效" : `HTTP ${response.status}`));
    }
    return response.json() as Promise<T>;
  };
  const sessions = createSessionsApi({ req, serverBase, authHeaders, workspace }, tr);
  const approvals = createApprovalsApi(req);
  const query = (extra: Record<string, string> = {}) => new URLSearchParams({ ...(workspace ? { workspace } : {}), ...extra }).toString();
  const clientApi = {
    ...sessions, ...createGroupsApi(req), ...createConfigApi(req),
    ...approvals, ...createModelsApi(req),
    listSessions: () => req<Session[]>(`/sessions?${query({ all: "true" })}`),
    listAllSessions: () => req<Session[]>(`/sessions?${query({ all: "true" })}`),
    listArchivedSessions: () => req<Session[]>(`/sessions?${query({ archived: "true" })}`),
    searchSessions: (q: string, limit = 20) => req<{ query: string; hits: SessionSearchHit[] }>(`/sessions/search?${query({ q, limit: String(limit) })}`),
    listApprovals: (status?: string, limit = 50) => req<ApprovalRequest[]>(`/approvals?${query({ limit: String(limit), ...(status ? { status } : {}) })}`),
    createSession: (title: string, options?: { target?: string }) => req<Session>(`/sessions${workspace ? `?${query()}` : ""}`, {
      method: "POST", body: JSON.stringify({ title, ...options, ...(workspace ? { workspace } : {}) }),
    }),
  };
  return {
    api: clientApi, req, serverBase, accessKey, authHeaders,
    editorApi: createEditorApi(req),
    collaborations: createCollaborationsApi(req),
    peer: createPeerApi(req),
    contextPruning: createContextPruningApi(req),
    instructions: createInstructionsApi(req),
    devices: createDevicesApi(req),
    media: createMediaApi(req, (path, init) => {
      const headers = new Headers(init.headers);
      Object.entries(authHeaders()).forEach(([key, value]) => headers.set(key, value));
      bindWorkspace(headers);
      return fetch(`${base}/api${path}`, { ...init, headers, credentials: "omit", redirect: "error" });
    }),
    assetUrl: (path: string, sessionId?: string) => gatewayAssetUrl(base, accessKey(), path, sessionId),
    downloadUrl: (path: string, sessionId?: string) => gatewayAssetUrl(base, accessKey(), path, sessionId, true),
    workbenchTree: (path = "", depth = 6) => req<WorkbenchTree>(`/workbench/tree?${new URLSearchParams({ path, depth: String(depth) })}`),
  };
}

export type ExmClient = ReturnType<typeof createClient>;
