import assert from "node:assert/strict";
import { test } from "node:test";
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
