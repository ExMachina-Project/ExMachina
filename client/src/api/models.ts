//! Model profiles, provider catalogs, and capability APIs.

import type { RequestJson } from "./core";
import type { ClientIdentity, ClientIdentityPreview, LlmCapabilities, LlmProfilesInfo, ProfileModelInput } from "./core";
export function createModelsApi(req: RequestJson) { return {
  llmProfiles: () => req<LlmProfilesInfo>("/llm/profiles"),
  supportsModelCompaction: async (signal?: AbortSignal) => {
    const health = await req<{ features?: unknown }>("/health", { signal, cache: "no-store", redirect: "error" });
    return Array.isArray(health.features) && health.features.includes("model-compaction-trigger-v1");
  },
  previewClientIdentity: (body: { id?: string; baseUrl?: string; apiFormat?: string; model?: string; clientIdentity: ClientIdentity }) =>
    req<ClientIdentityPreview>("/llm/identity", { method: "POST", body: JSON.stringify(body) }),

  saveLlmProfile: (body: { id?: string; expectedRevision?: string; name?: string; baseUrl?: string; apiFormat?: string; clientIdentity?: ClientIdentity; apiKey?: string; apiKeys?: (string | { keep: number })[]; clearKeys?: boolean; model?: string; models?: ProfileModelInput[]; fallback?: string }) =>
    req<{ ok: boolean; id: string; mock?: boolean; revision?: string }>("/llm/profiles", { method: "POST", body: JSON.stringify(body) }),

  deleteLlmProfile: (id: string) => req<{ ok: boolean }>(`/llm/profiles/${id}`, { method: "DELETE" }),

  activateLlmProfile: (id: string) =>
    req<{ ok: boolean; active: string; mock: boolean }>("/llm/active", { method: "PUT", body: JSON.stringify({ id }) }),

  testLlmProfile: (id?: string, overrides?: { baseUrl?: string; apiFormat?: string; model?: string; clientIdentity?: ClientIdentity }) =>
    req<{ ok: boolean; mock?: boolean; configured?: boolean; status?: number; latencyMs?: number; snippet?: string; message?: string; error?: string; identity?: ClientIdentityPreview }>("/llm/test", {
      method: "POST",
      body: JSON.stringify({ ...(id ? { id } : {}), ...overrides }),
    }),
  // 系统提示词（PROMPT）读写：组内个体按组作用域；智能体走 singles 端点,

  listProviderModels: (body: { id?: string; baseUrl?: string; apiKey?: string; apiFormat?: string; clientIdentity?: ClientIdentity }) =>
    req<{ ok: boolean; configured?: boolean; status?: number; models: string[]; message?: string; error?: string }>("/llm/models", {
      method: "POST",
      body: JSON.stringify(body),
    }),

  llmCapabilities: () => req<LlmCapabilities>("/llm/capabilities"),

  saveLlmCapabilities: (body: Partial<LlmCapabilities>) =>
    req<LlmCapabilities & { ok: boolean }>("/llm/capabilities", { method: "PUT", body: JSON.stringify(body) }),
}; }
