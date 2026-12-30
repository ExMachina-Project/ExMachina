import type { PruneOriginal, PruneSnapshot } from "../../client/src/api/contextPruning";

/** 隔离协议/DOM夹具；不是生产来源或模型正确性证据。 */
export function contextPruningFixture(sessionId = "a"): PruneSnapshot {
  const first = `h-${"a".repeat(64)}`; const replacement = `h-${"b".repeat(64)}`;
  const before = { decision: null, pinned: false, restored: false };
  const after = { decision: { sourceVersion: "a".repeat(64), reason: "宿主核验逐字重复；完整替代原文仍受保护", action: { action: "summarize" as const, summary: "仅选中重复观察的局部摘要；不代表用户要求。" } }, pinned: false, restored: false };
  return {
    sessionId, revision: 7, enabled: true, storageUnconfirmed: false,
    fragments: [
      { source: { fragmentId: first, sourceRef: "message-original", sourceVersion: "a".repeat(64), role: "assistant", order: 0, chars: 20000,
        protection: [], supersededBy: replacement, toolEnvelope: false, taskRefs: [], protectionVersion: "c".repeat(64) }, state: after, applied: true, originalAvailable: true },
      { source: { fragmentId: replacement, sourceRef: "message-replacement", sourceVersion: "b".repeat(64), role: "assistant", order: 1, chars: 20000,
        protection: ["recent_window"], supersededBy: null, toolEnvelope: false, taskRefs: [], protectionVersion: "c".repeat(64) }, state: before, applied: false, originalAvailable: true },
    ],
    history: [{ id: "governance-batch", revision: 7, origin: "automatic", changes: [{ fragmentId: first, before, after }], beforeChars: 40000, afterChars: 20500 }],
    attempts: [{ id: "governance-attempt", rootExecution: "root-execution", candidateDigest: "d".repeat(64), model: "fixture/summary-model",
      startedAtMs: 1796256000000, reservedTokens: 12000, actualTokens: null, status: "receipt_unknown" }],
  };
}
export function contextPruningOriginal(snapshot = contextPruningFixture()): PruneOriginal {
  return { sessionId: snapshot.sessionId, revision: snapshot.revision, fragment: snapshot.fragments[0].source, originalAvailable: true,
    messages: [{ role: "assistant", content: `ORIGINAL-ONLY-AFTER-EXPAND\n${"完整原始观察；没有截短。".repeat(900)}` }] };
}

/** 旧摘要仍可单独读；另一个有审计记录的轮内来源已丢失。 */
export function contextRecoveryFixture() {
  const snapshot = contextPruningFixture();
  const [missing, kept] = snapshot.fragments;
  snapshot.enabled = false;
  missing.source.fragmentId = `w-${"1".repeat(64)}-0`;
  missing.source.sourceRef = missing.source.fragmentId;
  missing.applied = false;
  missing.originalAvailable = false;
  snapshot.history[0].changes[0].fragmentId = missing.source.fragmentId;
  const legacy = { ...kept, source: { ...kept.source, fragmentId: `legacy-${"e".repeat(64)}`, sourceRef: "legacy-summary",
    sourceVersion: "e".repeat(64), protection: ["legacy_original_unavailable"], role: "user", order: 0 }, originalAvailable: false };
  snapshot.fragments.unshift(legacy);
  const detail: PruneOriginal = { sessionId: snapshot.sessionId, revision: snapshot.revision, fragment: legacy.source,
    originalAvailable: false, messages: [{ role: "user", content: "【legacy-summary：旧摘要，缺失原文不可恢复】\nEARLY-SUMMARY-ONLY" }] };
  return { snapshot, legacy, missing, kept, detail };
}
