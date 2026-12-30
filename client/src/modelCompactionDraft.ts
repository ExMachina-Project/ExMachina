import type { LlmProfile, ProfileModelInput } from "./api/core";
import {
  CompactionTriggerError, parseCompactionTrigger, type CompactionTrigger, type CompactionTriggerErrorCode,
} from "./modelCompaction";

/** 输入原样保留到提交前，避免数值控件在失焦时把错误参数自动修正。 */
export type TriggerDraft = { mode: CompactionTrigger["mode"]; value: string };
export type TriggerDrafts = ReadonlyMap<string, TriggerDraft>;
export type TriggerIssue = { index: number; code: CompactionTriggerErrorCode };

export function percent(ratio: number): string {
  return String(Number((ratio * 100).toPrecision(15)));
}

export function initialTrigger(trigger?: CompactionTrigger): TriggerDraft {
  if (trigger?.mode === "context") return { mode: "context", value: percent(trigger.ratio) };
  if (trigger?.mode === "turns") return { mode: "turns", value: String(trigger.every) };
  return { mode: "inherit", value: "" };
}

export function readTrigger(draft: TriggerDraft, contextWindow?: number): CompactionTrigger {
  const { mode, value } = draft;
  if (mode === "inherit") return { mode };
  if (mode === "turns" && !/^\d+$/.test(value)) throw new CompactionTriggerError("invalid-turns");
  if (mode === "context" && !/^\d+(?:\.\d+)?$/.test(value)) throw new CompactionTriggerError("invalid-ratio");
  return parseCompactionTrigger(mode === "turns" ? { mode, every: Number(value) }
    : { mode, ratio: Number(value) / 100 }, contextWindow)!;
}

/** 目录仍是全量替换。只为实际编辑过的完整模型名发送覆盖，其他模型省略该字段。 */
export function prepareCatalog(rows: readonly ProfileModelInput[], original: ReadonlyMap<string, CompactionTrigger | undefined>, drafts: TriggerDrafts) {
  const models: ProfileModelInput[] = [];
  const issues = new Map<number, TriggerIssue>();
  const seen = new Set<string>();
  for (const [index, row] of rows.entries()) {
    const model = row.model?.trim() ?? "";
    const draft = drafts.get(model);
    try {
      if (!model || (draft && row.model !== model)) throw new CompactionTriggerError("invalid-model");
      if (seen.has(model)) throw new CompactionTriggerError("duplicate-model");
      seen.add(model);
      const updated = { ...row, model };
      delete updated.compactionTrigger;
      if (draft) updated.compactionTrigger = readTrigger(draft, row.contextWindow);
      else parseCompactionTrigger(original.get(model), row.contextWindow);
      models.push(updated);
    } catch (error) {
      if (!(error instanceof CompactionTriggerError)) throw error;
      issues.set(index, { index, code: error.code });
    }
  }
  return { models, issues };
}

/** 仅改策略的保存不发送密钥、默认模型、连接或目录元数据，版本取自打开编辑器时的档案。 */
export function policyUpdate(profile: LlmProfile, models: readonly ProfileModelInput[]) {
  if (!profile.revision?.trim() || profile.models.length !== models.length ||
      models.some((item, i) => item.model !== profile.models[i].model)) throw new CompactionTriggerError("invalid-model");
  return {
    id: profile.id, expectedRevision: profile.revision,
    models: models.map(({ model, compactionTrigger }) => compactionTrigger ? { model, compactionTrigger } : { model }),
  };
}
