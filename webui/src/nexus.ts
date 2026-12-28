import type { NexusLink, NexusLinkInput, NexusLinkMode } from "./api/core";

export const CLI_PROVIDERS: Record<string, string[]> = {
  codex: ["responses"],
  claude: ["anthropic", "anthropic-bearer"],
  opencode: ["openai-compatible", "anthropic"],
};

export const CODEX_EFFORTS = ["minimal", "low", "medium", "high", "xhigh"];
export const CLI_MODEL = /^[A-Za-z0-9_][A-Za-z0-9._:/@+#-]{0,255}$/;
export const CODEX_PROFILE = /^[A-Za-z0-9_][A-Za-z0-9_.-]{0,63}$/;

// The gateway host can run Windows or Unix regardless of the browser platform.
export function nativeCli(kind: string, command = ""): boolean {
  if (!Object.hasOwn(CLI_PROVIDERS, kind)) return false;
  const value = command.trim();
  const exe = kind + ".exe";
  if (!value || value === kind || value.toLowerCase() === exe) return true;
  if (/\p{Cc}/u.test(value)) return false;
  if (value.startsWith("/") && value.endsWith("/" + kind)) return true;
  return /^(?:[A-Za-z]:[\\/]|[\\/]{2})/.test(value) && value.split(/[\\/]/).at(-1)?.toLowerCase() === exe;
}

export function validCliBaseUrl(input: string): boolean {
  const value = input.trim();
  if (!/^https?:\/\/[^/]/i.test(value) || /[\s\p{Cc}\\{}"?#]/u.test(value) || value.split("/")[2].includes("@")) return false;
  try {
    const url = new URL(value);
    return url.protocol === "https:" || url.hostname === "localhost" || url.hostname === "[::1]"
      || /^127(?:\.\d{1,3}){3}$/.test(url.hostname);
  } catch { return false; }
}

export function retainCliKey(saved: NexusLink | null, draft: Partial<NexusLinkInput>): boolean {
  return !!saved?.apiKeyConfigured && !!draft.cliProvider && saved.id === draft.id && saved.kind === draft.kind
    && saved.cliProvider === draft.cliProvider && saved.cliBaseUrl?.trim() === draft.cliBaseUrl?.trim()
    && (saved.command || "").trim() === (draft.command || "").trim();
}

/** Old gateways retain a key by link ID alone, even after the destination changes. */
export function needsLegacyRemoteKey(saved: NexusLink | null, endpoint: string | undefined, cliAgentBackend: boolean): boolean {
  return !cliAgentBackend && !!saved && saved.apiKeyConfigured !== false
    && (saved.kind !== "exmachina" || saved.endpoint?.trim() !== endpoint?.trim());
}

/** Ant keeps unmounted fields by default. Clear a draft key as soon as its destination changes. */
export function resetNexusTargetFields(changed: Partial<NexusLinkInput>): Partial<NexusLinkInput> | undefined {
  if ("kind" in changed) return { endpoint: "", command: "", cliProvider: "", cliModel: "", cliProfile: "", cliEffort: "", cliBaseUrl: "", apiKey: "" };
  if ("cliProvider" in changed) return { cliBaseUrl: "", cliProfile: "", apiKey: "" };
  if ("id" in changed || "command" in changed || "cliBaseUrl" in changed || "endpoint" in changed) return { apiKey: "" };
}

/** Omitted fields preserve old settings. Clear inactive CLI overrides explicitly. */
export function nexusLinkInput(draft: NexusLinkInput, cliAgentBackend: boolean): NexusLinkInput {
  const { id, kind, enabled } = draft;
  const input: NexusLinkInput = { id, name: draft.name.trim(), kind, enabled };
  if (kind === "exmachina") {
    input.endpoint = draft.endpoint?.trim();
    if (draft.apiKey?.trim()) input.apiKey = draft.apiKey.trim();
    return input;
  }
  input.command = draft.command?.trim() ?? "";
  if (!cliAgentBackend || !nativeCli(kind, draft.command)) return input;
  input.cliModel = draft.cliModel?.trim() ?? "";
  input.cliProvider = draft.cliProvider ?? "";
  input.cliBaseUrl = draft.cliProvider ? draft.cliBaseUrl?.trim() ?? "" : "";
  if (kind === "codex") {
    input.cliEffort = draft.cliEffort ?? "";
    input.cliProfile = draft.cliProvider ? "" : draft.cliProfile?.trim() ?? "";
  }
  if (draft.cliProvider && draft.apiKey?.trim()) input.apiKey = draft.apiKey.trim();
  return input;
}

/** The API omits empty strings on read. A gateway that drops CLI overrides cannot confirm the write. */
export function matchesNexusLink(input: NexusLinkInput, saved: NexusLink): boolean {
  if (input.id !== saved.id || input.kind !== saved.kind || input.enabled !== saved.enabled || input.name !== saved.name) return false;
  for (const key of ["endpoint", "command", "cliModel", "cliProfile", "cliEffort", "cliProvider", "cliBaseUrl"] as const) {
    if (input[key] !== undefined && input[key] !== (saved[key] ?? "")) return false;
  }
  return input.cliProvider === undefined || saved.apiKeyConfigured === !!input.cliProvider;
}

export type NexusDirectory = { links: NexusLink[]; cliAgentBackend: boolean };
export type NexusBinding = { link: string; linkMode?: NexusLinkMode };

export function canUseCli(directory: NexusDirectory | undefined, linkId: string): boolean {
  const link = directory?.links.find((item) => item.id === linkId);
  return !!directory?.cliAgentBackend && !!link?.enabled && nativeCli(link.kind, link.command);
}
