import assert from "node:assert/strict";
import { test } from "node:test";
import { initialTrigger, policyUpdate, prepareCatalog, readTrigger, type TriggerDraft } from "../client/src/modelCompactionDraft";
import { createModelsApi } from "../client/src/api/models";
import type { LlmProfile } from "../client/src/api/core";
import {
  CompactionTriggerError,
  parseCompactionTrigger,
  validateCompactionModels,
  type CompactionTriggerErrorCode,
} from "../client/src/modelCompaction";

function rejects(value: unknown, code: CompactionTriggerErrorCode, window?: number) {
  assert.throws(() => parseCompactionTrigger(value, window), (error) =>
    error instanceof CompactionTriggerError && error.code === code);
}

test("逐模型压缩：省略与显式继承保持不同的提交意图", () => {
  assert.equal(parseCompactionTrigger(undefined), undefined);
  assert.deepEqual(parseCompactionTrigger({ mode: "inherit" }), { mode: "inherit" });
  assert.deepEqual(JSON.parse(JSON.stringify({ compactionTrigger: parseCompactionTrigger(undefined) })), {});
  assert.deepEqual(JSON.parse(JSON.stringify({ compactionTrigger: parseCompactionTrigger({ mode: "inherit" }) })), {
    compactionTrigger: { mode: "inherit" },
  });
});

test("逐模型压缩：占比两端边界按比例而非百分数保存", () => {
  for (const ratio of [0.10, 0.65, 0.95]) {
    assert.deepEqual(parseCompactionTrigger({ mode: "context", ratio }, 10_000), { mode: "context", ratio });
  }
  for (const ratio of [0, 0.09999, 0.95001, 65, NaN, Infinity, -Infinity, "0.65", null]) {
    rejects({ mode: "context", ratio }, "invalid-ratio", 10_000);
  }
});

test("逐模型压缩：按上下文只接受可核验的正数模型窗口", () => {
  for (const window of [undefined, 0, -1, 1.5, NaN, Infinity, 2 ** 64, Number.MAX_VALUE]) {
    rejects({ mode: "context", ratio: 0.65 }, "unknown-window", window);
  }
  assert.deepEqual(parseCompactionTrigger({ mode: "context", ratio: 0.65 }, 1), { mode: "context", ratio: 0.65 });
  assert.deepEqual(parseCompactionTrigger({ mode: "context", ratio: 0.65 }, Number.MAX_SAFE_INTEGER + 1), { mode: "context", ratio: 0.65 });
});

test("逐模型压缩：按轮使用精确正整数且不借窗口估算轮数", () => {
  for (const every of [1, 8, Number.MAX_SAFE_INTEGER]) {
    assert.deepEqual(parseCompactionTrigger({ mode: "turns", every }), { mode: "turns", every });
  }
  for (const every of [0, -1, 0.5, NaN, Infinity, -Infinity, Number.MAX_SAFE_INTEGER + 1, "8", null]) {
    rejects({ mode: "turns", every }, "invalid-turns");
  }
});

test("逐模型压缩：空值与不支持的模式均拒绝，不静默继承", () => {
  for (const value of [null, [], "inherit", 1, true]) rejects(value, "invalid-shape");
  for (const value of [{}, { mode: "other" }, { mode: null }]) rejects(value, "unknown-mode");
});

test("逐模型压缩：混合参数、未知字段和缺失参数不会被悄悄丢弃", () => {
  for (const value of [
    { mode: "inherit", ratio: 0.6 },
    { mode: "context", ratio: 0.6, every: 8 },
    { mode: "turns", every: 8, ratio: 0.6 },
    { mode: "turns", every: 8, extra: true },
    { mode: "context" },
    { mode: "turns" },
  ]) rejects(value, "unexpected-fields", 10_000);
});

test("逐模型压缩：只读校验不改原对象或冻结草稿", () => {
  const trigger = Object.freeze({ mode: "context", ratio: 0.65 });
  const models = Object.freeze([{ model: "team/chat", contextWindow: 10_000, compactionTrigger: trigger }] as const);
  validateCompactionModels(models);
  const parsed = parseCompactionTrigger(trigger, 10_000);
  assert.notEqual(parsed, trigger);
  assert.deepEqual(trigger, { mode: "context", ratio: 0.65 });
});

test("逐模型压缩：完整身份含斜杠，同名条目只在各自档案内判重", () => {
  validateCompactionModels([
    { model: "team/chat", contextWindow: 10_000, compactionTrigger: { mode: "context", ratio: 0.65 } },
    { model: "other/chat", compactionTrigger: { mode: "turns", every: 8 } },
  ]);
  validateCompactionModels([{ model: "team/chat", compactionTrigger: { mode: "turns", every: 8 } }]);
  assert.throws(() => validateCompactionModels([{ model: "team/chat" }, { model: " team/chat " }]), (error) =>
    error instanceof CompactionTriggerError && error.code === "duplicate-model" && error.model === "team/chat");
});

test("逐模型压缩：空白占位行不能携带策略后被静默过滤", () => {
  for (const compactionTrigger of [{ mode: "inherit" }, { mode: "turns", every: 8 }] as const) {
    assert.throws(() => validateCompactionModels([{ model: "  ", compactionTrigger }]), (error) =>
      error instanceof CompactionTriggerError && error.code === "invalid-model");
  }
  validateCompactionModels([{ model: "  " }]);
});

test("编辑器保留文本输入，比例换算与继承不夹带隐藏参数", () => {
  assert.deepEqual(initialTrigger({ mode: "context", ratio: 0.29 }), { mode: "context", value: "29" });
  for (const value of ["10", "65", "95", "12.5"]) {
    assert.deepEqual(readTrigger({ mode: "context", value }, 1000), { mode: "context", ratio: Number(value) / 100 });
  }
  for (const value of ["", "9", "95.1", "1e1", "0x14"]) assert.throws(() => readTrigger({ mode: "context", value }, 1000), /invalid-ratio/);
  for (const value of ["", "0", "-1", "2.5", "1e1", "9007199254740992"]) assert.throws(() => readTrigger({ mode: "turns", value }), /invalid-turns/);
  assert.deepEqual(readTrigger({ mode: "inherit", value: "65" }), { mode: "inherit" });
});

test("编辑器按完整模型名找草稿，重排和命名冲突均不会移植策略", () => {
  const drafts = new Map<string, TriggerDraft>([["team/chat", { mode: "turns", value: "8" }], ["other/chat", { mode: "context", value: "65" }]]);
  const rows = [{ model: "other/chat", contextWindow: 1000 }, { model: "team/chat" }, { model: "third" }];
  const { models, issues } = prepareCatalog(rows, new Map(), drafts);
  assert.equal(issues.size, 0);
  assert.deepEqual(models.map(m => m.compactionTrigger), [{ mode: "context", ratio: 0.65 }, { mode: "turns", every: 8 }, undefined]);
  const invalid = prepareCatalog([{ model: "team/chat" }, { model: "other/chat" }, { model: "team/chat" }], new Map(), drafts);
  assert.equal(invalid.issues.get(1)?.code, "unknown-window");
  assert.equal(invalid.issues.get(2)?.code, "duplicate-model");
  const renamed = prepareCatalog([{ ...models[1], model: "renamed" }], new Map(), drafts);
  assert.deepEqual(renamed.models, [{ model: "renamed" }]);
});

test("仅保存策略保留原始版本、完整目录，省略连接密钥、未改元数据与默认项", () => {
  const profile: LlmProfile = { id: "B", revision: "original", model: "team/chat", name: "other", apiKey: "mask", baseUrl: "fixture",
    models: [{ model: "team/chat", vision: true, audio: false, compactionTrigger: { mode: "turns", every: 8 } }, { model: "other", vision: false, audio: true }] };
  const { models } = prepareCatalog(profile.models, new Map(), new Map([["team/chat", { mode: "inherit", value: "" }]]));
  assert.deepEqual(policyUpdate(profile, models), { id: "B", expectedRevision: "original", models: [
    { model: "team/chat", compactionTrigger: { mode: "inherit" } }, { model: "other" },
  ] });
  assert.throws(() => policyUpdate({ ...profile, revision: undefined }, models));
  assert.throws(() => policyUpdate(profile, models.slice(0, 1)));
  assert.equal(profile.models[0].compactionTrigger?.mode, "turns");
});

test("能力探测只接受精确的运行时声明，不能从字符串或相似特性推断", async () => {
  const feature = "model-compaction-trigger-v1";
  for (const features of [undefined, feature, [], [feature + "-preview"], [feature]]) {
    const api = createModelsApi(async <T>(path: string) => { assert.equal(path, "/health"); return { features } as T; });
    assert.equal(await api.supportsModelCompaction(), Array.isArray(features) && features[0] === feature);
  }
});
