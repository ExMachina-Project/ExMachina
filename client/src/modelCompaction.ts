/** 两端共用的模型级压缩契约；只校验数据，不调用模型、改默认或写配置。 */
export type CompactionTrigger =
  | { mode: "inherit" }
  | { mode: "context"; ratio: number }
  | { mode: "turns"; every: number };

export type CompactionTriggerErrorCode =
  | "invalid-shape"
  | "unknown-mode"
  | "unexpected-fields"
  | "invalid-ratio"
  | "unknown-window"
  | "invalid-turns"
  | "invalid-model"
  | "duplicate-model";

export class CompactionTriggerError extends Error {
  constructor(readonly code: CompactionTriggerErrorCode, readonly model?: string) {
    // 展示端按 code 使用共享词典，不把原始对象或模型正文拼进错误。
    super(code);
    this.name = "CompactionTriggerError";
  }
}

/** 省略表示保留；显式继承才表示清除覆盖。null 不能伪装成上述任一种意图。 */
export function parseCompactionTrigger(value: unknown, contextWindow?: number): CompactionTrigger | undefined {
  if (value === undefined) return undefined;
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new CompactionTriggerError("invalid-shape");
  }
  const input = value as Record<string, unknown>;
  const only = (keys: string[]) => {
    if (Object.keys(input).length !== keys.length || keys.some((key) => !Object.hasOwn(input, key))) {
      throw new CompactionTriggerError("unexpected-fields");
    }
  };
  switch (input.mode) {
    case "inherit":
      only(["mode"]);
      return { mode: "inherit" };
    case "context": {
      only(["mode", "ratio"]);
      const ratio = input.ratio;
      if (typeof ratio !== "number" || !Number.isFinite(ratio) || ratio < 0.10 || ratio > 0.95) {
        throw new CompactionTriggerError("invalid-ratio");
      }
      if (!Number.isInteger(contextWindow) || (contextWindow ?? 0) <= 0 || (contextWindow ?? 0) >= 2 ** 64) {
        throw new CompactionTriggerError("unknown-window");
      }
      return { mode: "context", ratio };
    }
    case "turns": {
      only(["mode", "every"]);
      const every = input.every;
      if (typeof every !== "number" || !Number.isSafeInteger(every) || every <= 0) {
        throw new CompactionTriggerError("invalid-turns");
      }
      return { mode: "turns", every };
    }
    default:
      throw new CompactionTriggerError("unknown-mode");
  }
}

export interface CompactionModelInput {
  model: string;
  contextWindow?: number;
  compactionTrigger?: CompactionTrigger;
}

/** 只按完整模型身份校验，不按搜索后的行号或模型名中的斜杠拆分。 */
export function validateCompactionModels(models: readonly CompactionModelInput[]): void {
  const seen = new Set<string>();
  for (const item of models) {
    const identity = item.model.trim();
    if (!identity && item.compactionTrigger !== undefined) {
      throw new CompactionTriggerError("invalid-model", identity);
    }
    if (seen.has(identity)) throw new CompactionTriggerError("duplicate-model", identity);
    seen.add(identity);
    parseCompactionTrigger(item.compactionTrigger, item.contextWindow);
  }
}
