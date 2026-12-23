/** 隔离REST夹具：来源、实体、事实、类型关系各自独立，不由旧entry气泡伪造。 */
import { createHash } from "node:crypto";
import type { MemoryGraphEvidence, MemoryGraphNeighborhood, MemoryGraphResponse, MemoryGraphScopeRepairPrepared,
  MemoryGraphScopeRepairCommitted, MemoryGraphScopeRepairPlanInput } from "../../webui/src/api/memory";

export const MEMORY_GRAPH_SCOPE_REPAIR_FEATURE = "memory-graph-scope-repair-v1";
export interface MemoryGraphFixtureOptions { scopeRepair?: boolean }

export function memoryGraphFixture(label = "项目A", revision = 7, options: MemoryGraphFixtureOptions = {}): MemoryGraphResponse {
  const evidence = (sourceId: string, sourceVersion: number, quote: string): MemoryGraphEvidence => ({
    sourceId, sourceVersion, field: "body", startByte: 0, endByte: Buffer.byteLength(quote, "utf8"), quote, confidence: 0.8, stance: "supports",
  });
  const first = evidence("source-a", 2, `${label}使用数据库B。`);
  const second = evidence("source-b", 1, `${label}使用数据库C。`);
  const neighborhood: MemoryGraphNeighborhood = {
    entities: [
      { id: "project-a", revision: 3, kind: "project", label, aliases: [], status: "active", evidence: [first, second] },
      { id: "database-b", revision: 1, kind: "software", label: "数据库B", aliases: [], status: "active", evidence: [first] },
      { id: "database-c", revision: 1, kind: "software", label: "数据库C", aliases: [], status: "active", evidence: [second] },
    ],
    assertions: [
      { id: "uses-b", revision: 2, subject: "project-a", predicate: "使用", object: { kind: "entity", entityId: "database-b" },
        status: "disputed", confidence: 0.8, supportCount: 1, refuteCount: 0, evidence: [first], validTime: null },
      { id: "uses-c", revision: 1, subject: "project-a", predicate: "使用", object: { kind: "entity", entityId: "database-c" },
        status: "disputed", confidence: 0.8, supportCount: 1, refuteCount: 0, evidence: [second],
        validTime: { fromMs: 1_790_000_000_000, untilMs: null } },
    ],
    relations: [{ id: "conflict-b-c", revision: 1, kind: "contradicts", from: { kind: "assertion", id: "uses-b" },
      to: { kind: "assertion", id: "uses-c" }, status: "active", evidence: [first, second] }],
    sources: [{ id: "source-a", entryVersion: 2, title: `${label}经批准的来源材料` }, { id: "source-b", entryVersion: 1, title: `${label}不同结论的来源材料` }],
    paths: [{ seed: { kind: "entity", id: "project-a" }, via: [{ kind: "entity", id: "project-a" }], score: 1, reason: "可见实体名称种子" }],
    truncated: false, sourceOnly: false,
  };
  return { state: "ready", managementOnly: true, readOnly: false,
    managementCapabilities: { edit: true, migration: false, ...(options.scopeRepair === true ? { scopeRepair: true } : {}) }, graph: { revision, neighborhood } };
}

export function emptyMemoryGraphFixture(revision = 7, options: MemoryGraphFixtureOptions = {}): MemoryGraphResponse {
  const value = memoryGraphFixture("项目A", revision, options);
  value.graph!.neighborhood = { entities: [], assertions: [], relations: [], sources: [], paths: [], truncated: false, sourceOnly: true };
  return value;
}

/** 仅专用用例显式接纳本夹具；隔离来源不出现在普通项目邻域，不据连通性猜项目。
 * fingerprint 只是离线 CAS 数据，绝不是生产 repair owner 或本地目录授权。
 */
export function memoryGraphScopeRepairFixture(target = "scope-a", workspace = "/fixture/明确批准 项目", revision = 7) {
  const projectId = `workspace-${createHash("sha256").update(workspace).digest("hex")}`;
  const input: MemoryGraphScopeRepairPlanInput = { expectedRevision: revision, targets: [
    { id: "legacy-source-a", expectedRevision: 3 }, { id: "legacy-source-b", expectedRevision: 2 },
    { id: "legacy-project", expectedRevision: 1 }, { id: "legacy-database", expectedRevision: 4 },
    { id: "legacy-uses", expectedRevision: 2 }, { id: "legacy-material-support", expectedRevision: 1 },
  ] };
  const sourceVersions = [{ id: "legacy-source-a", expectedVersion: 2 }, { id: "legacy-source-b", expectedVersion: 5 }];
  const prepared: MemoryGraphScopeRepairPrepared = { target, projectId, committed: false, replayAllowed: false,
    plan: { ...structuredClone(input), projectId, sourceVersions,
      fingerprint: createHash("sha256").update(JSON.stringify([target, workspace, input, sourceVersions])).digest("hex") } };
  const committed: MemoryGraphScopeRepairCommitted = { target, projectId, committed: true, replayAllowed: false,
    receipt: { changeId: "fixture-explicit-scope-repair", revision: revision + 1, recordsChanged: input.targets.length } };
  return { workspace, input, prepared, committed };
}
