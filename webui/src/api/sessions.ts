import { req, serverBase, authHeaders } from "./core";
import { createSessionsApi } from "../../../client/src/api/sessions";
import { tr } from "../i18n/core";
import type { Session, SessionSearchHit } from "../types";
import { operationBinding, targetQuery } from "../operationState";
const sessions = createSessionsApi({ req, serverBase, authHeaders }, tr);
const list = async (archived = false): Promise<Session[]> => {
  const binding = operationBinding();
  if (binding == null) return [];
  const result = await req<Session[]>(targetQuery(archived ? "/sessions?archived=true" : "/sessions", binding));
  if (binding && result.some((session) => session.groupId !== binding)) throw new Error(tr("operation.scopeMismatch"));
  return result;
};
export const apiSessions = {
  ...sessions,
  listSessions: () => list(),
  listAllSessions: () => list(),
  listArchivedSessions: () => list(true),
  createSession: async (title: string, options?: { workspace?: string; target?: string }) => {
    const target = options?.target ?? operationBinding();
    if (!target) throw new Error(tr("operation.none"));
    const health = await req<{ features?: string[] }>("/health");
    if (!health.features?.includes("session-target-v1")) throw new Error(tr("operation.unsupported"));
    const session = await sessions.createSession(title, { ...options, target });
    if (session.groupId !== target) throw new Error(tr("operation.scopeMismatch"));
    return session;
  },
  searchSessions: async (q: string, limit = 20) => {
    const binding = operationBinding();
    if (binding == null) return { query: q, hits: [] as SessionSearchHit[] };
    return req<{ query: string; hits: SessionSearchHit[] }>(targetQuery(`/sessions/search?${new URLSearchParams({ q, limit: String(limit) })}`, binding));
  },
};
