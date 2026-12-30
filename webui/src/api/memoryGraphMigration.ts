/** 只接受宿主已经登记的不透明副本ID，绝不发送/探测任意文件路径。 */
import { req, requireFeature } from "./core";
import { targetQuery } from "../operationState";
import { tr } from "../i18n/core";

export interface GraphMigrationWorkspace {
  copyId: string; revision: number;
  preflight: { fingerprint: string; sourceCount: number; forgottenCount: number; unresolvedCount: number;
    historyVersions: number; materialLinks: number; orphanLinks: number; unsupportedLinks: number };
  checkpoint: { id: string; fingerprint: string; state: "running" | "paused" | "complete";
    acceptedSources: number; totalSources: number; acceptedLinks: number; totalLinks: number; lastSourceId: string | null } | null;
}
export type GraphMigrationCommand = { action: "accept"; expectedRevision: number; fingerprint: string; batchSize: number; resume: boolean }
  | { action: "pause"; expectedRevision: number } | { action: "reopen" };
const integer = (value: unknown, max = 16_384): value is number => typeof value === "number" && Number.isSafeInteger(value) && value >= 0 && value <= max;
function workspace(value: GraphMigrationWorkspace): GraphMigrationWorkspace {
  const p = value?.preflight; const c = value?.checkpoint;
  if (!value || typeof value.copyId !== "string" || !/^copy-[a-zA-Z0-9-]{1,100}$/.test(value.copyId) || !integer(value.revision, Number.MAX_SAFE_INTEGER - 1)
    || !p || !/^[a-f0-9]{64}$/.test(p.fingerprint) || ![p.sourceCount, p.forgottenCount, p.unresolvedCount, p.materialLinks].every((entry) => integer(entry))
    || ![p.orphanLinks,p.unsupportedLinks].every((entry) => integer(entry,65_536))
    || !integer(p.historyVersions, 1_000_000) || p.forgottenCount > p.sourceCount || p.unresolvedCount > p.sourceCount || p.sourceCount + p.materialLinks > 16_384
    || (c !== null && (!c || typeof c.id !== "string" || !/^[a-zA-Z0-9_.:-]{1,128}$/.test(c.id) || !/^[a-f0-9]{64}$/.test(c.fingerprint)
      || !["running", "paused", "complete"].includes(c.state) || ![c.acceptedSources, c.totalSources, c.acceptedLinks, c.totalLinks].every((entry) => integer(entry))
      || c.acceptedSources > c.totalSources || c.acceptedLinks > c.totalLinks || c.totalSources + c.totalLinks > 16_384
      || ((c.acceptedSources === 0) !== (c.lastSourceId === null)) || (c.lastSourceId !== null && (typeof c.lastSourceId !== "string" || !/^[a-zA-Z0-9_.:-]{1,128}$/.test(c.lastSourceId)))
      || (c.fingerprint === p.fingerprint && (c.totalSources !== p.sourceCount || c.totalLinks !== p.materialLinks))
      || (c.state === "complete" && (c.acceptedSources !== c.totalSources || c.acceptedLinks !== c.totalLinks))))) throw new Error(tr("memoryGraph.invalidResponse"));
  return value;
}

export function graphMigrationForTarget(target: string) {
  const path = targetQuery("/memory/graph/migration", target);
  const read = async (): Promise<GraphMigrationWorkspace> => {
    await requireFeature("memory-graph-migration-v1");
    const value = await req<{ target: string; managementOnly: boolean; readOnly: boolean; migrationTriggered: boolean; extractionTriggered: boolean;
      workspace: GraphMigrationWorkspace }>(path, { redirect: "error" });
    if (!value || value.target !== target || value.managementOnly !== true || value.readOnly !== true || value.migrationTriggered !== false
      || value.extractionTriggered !== false) throw new Error(tr("memoryGraph.invalidResponse"));
    return workspace(value.workspace);
  };
  const apply = async (copyId: string, command: GraphMigrationCommand): Promise<GraphMigrationWorkspace> => {
    await requireFeature("memory-graph-migration-v1");
    const controller = new AbortController(); const timer = window.setTimeout(() => controller.abort(), 30_000);
    try {
      const value = await req<{ applied: boolean; target: string; copyId: string; replayed: boolean; extractionTriggered: boolean;
        workspace: GraphMigrationWorkspace }>(path, { method: "POST", redirect: "error", signal: controller.signal,
        body: JSON.stringify({ copyId, confirm: true, command }) });
      if (!value || value.applied !== true || value.target !== target || value.copyId !== copyId || value.replayed !== false || value.extractionTriggered !== false) {
        throw new Error(tr("memoryGraph.invalidReceipt"));
      }
      const next = workspace(value.workspace);
      if (next.copyId !== copyId || (command.action !== "reopen" && (next.revision < command.expectedRevision || next.revision > command.expectedRevision + 1))) {
        throw new Error(tr("memoryGraph.invalidReceipt"));
      }
      return next;
    } finally { window.clearTimeout(timer); }
  };
  return { read, apply };
}
