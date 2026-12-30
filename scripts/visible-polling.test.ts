import assert from "node:assert/strict";
import { test } from "node:test";
import { pollWhileVisible } from "../webui/src/hooks/pollWhileVisible";

class Visibility {
  visibilityState: DocumentVisibilityState = "visible";
  listeners = new Set<() => void>();
  addEventListener(_: "visibilitychange", listener: () => void) { this.listeners.add(listener); }
  removeEventListener(_: "visibilitychange", listener: () => void) { this.listeners.delete(listener); }
  change(value: DocumentVisibilityState) {
    this.visibilityState = value;
    this.listeners.forEach((listener) => listener());
  }
}
function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}
const flush = async () => { await Promise.resolve(); await Promise.resolve(); };

test("慢状态读取不重叠，完成后才开始下一段间隔", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const visibility = new Visibility();
  const values: number[] = [];
  const reads = Array.from({ length: 2 }, () => deferred<number>());
  const signals: AbortSignal[] = [];
  const stop = pollWhileVisible({ intervalMs: 5000, read: (signal) => {
    signals.push(signal); return reads[signals.length - 1].promise;
  }, onData: (value) => values.push(value), onError: (error) => assert.fail(String(error)) }, visibility);
  try {
    await flush();
    assert.equal(signals.length, 1);
    t.mock.timers.tick(60_000); await flush();
    assert.equal(signals.length, 1);
    reads[0].resolve(1); await flush();
    assert.deepEqual(values, [1]);
    t.mock.timers.tick(4999); await flush(); assert.equal(signals.length, 1);
    t.mock.timers.tick(1); await flush(); assert.equal(signals.length, 2);
  } finally { stop(); reads[1].resolve(2); await flush(); }
  assert.equal(signals[1].aborted, true);
  assert.deepEqual(values, [1]);
});

test("初始隐藏不读取，恢复仅发一次，重复可见事件不造成额外读取", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const visibility = new Visibility(); visibility.visibilityState = "hidden";
  let calls = 0;
  const stop = pollWhileVisible({ intervalMs: 5000, read: async () => ++calls, onData: () => {}, onError: (error) => assert.fail(String(error)) }, visibility);
  try {
    t.mock.timers.tick(60_000); await flush(); assert.equal(calls, 0);
    visibility.change("visible"); await flush(); assert.equal(calls, 1);
    visibility.change("visible"); await flush(); assert.equal(calls, 1);
    visibility.change("hidden"); t.mock.timers.tick(60_000); await flush(); assert.equal(calls, 1);
    visibility.change("visible"); await flush(); assert.equal(calls, 2);
  } finally { stop(); }
  assert.equal(visibility.listeners.size, 0);
});

for (const outcome of ["success", "failure"] as const) test(`隐藏期间的迟到${outcome}不发布，忽略abort也不并发恢复读取`, async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const visibility = new Visibility(); const original = deferred<number>(); const next = deferred<number>();
  const values: number[] = []; const errors: unknown[] = []; const signals: AbortSignal[] = [];
  const stop = pollWhileVisible({ intervalMs: 5000, read: (signal) => {
    signals.push(signal); return signals.length === 1 ? original.promise : next.promise;
  }, onData: (value) => values.push(value), onError: (error) => errors.push(error) }, visibility);
  try {
    await flush();
    visibility.change("hidden"); assert.equal(signals[0].aborted, true);
    visibility.change("visible"); visibility.change("hidden"); visibility.change("visible");
    t.mock.timers.tick(60_000); await flush(); assert.equal(signals.length, 1);
    if (outcome === "success") original.resolve(1); else original.reject(new Error("stale error"));
    await flush(); assert.equal(signals.length, 2);
    assert.deepEqual(values, []); assert.deepEqual(errors, []);
    next.resolve(2); await flush(); assert.deepEqual(values, [2]);
  } finally { stop(); }
});

test("可见时失败按原间隔等待，不立即重试或伪造成功", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const visibility = new Visibility(); const failure = new Error("fixture status failed");
  let calls = 0; const errors: unknown[] = []; const values: string[] = [];
  const stop = pollWhileVisible({ intervalMs: 5000, read: async () => {
    if (++calls === 1) throw failure;
    return "fresh";
  }, onData: (value) => values.push(value), onError: (error) => errors.push(error) }, visibility);
  try {
    await flush(); assert.deepEqual(errors, [failure]); assert.deepEqual(values, []);
    t.mock.timers.tick(4999); await flush(); assert.equal(calls, 1);
    t.mock.timers.tick(1); await flush(); assert.equal(calls, 2); assert.deepEqual(values, ["fresh"]);
  } finally { stop(); }
});

test("卸载中止读取并移除监听和定时器，迟到错误不会写回或重启", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const visibility = new Visibility(); const reading = deferred<number>();
  const signals: AbortSignal[] = [];
  const stop = pollWhileVisible({ intervalMs: 5000, read: (signal) => {
    signals.push(signal); return reading.promise;
  }, onData: () => assert.fail("retired read published"), onError: (error) => assert.fail(String(error)) }, visibility);
  await flush();
  stop(); stop();
  assert.equal(signals[0].aborted, true); assert.equal(visibility.listeners.size, 0);
  visibility.change("hidden"); visibility.change("visible"); reading.reject(new Error("retired"));
  await flush(); t.mock.timers.tick(60_000); await flush(); assert.equal(signals.length, 1);
});

test("同轮挂载清理再挂载只让仍存活实例发起首读", async () => {
  const visibility = new Visibility(); let reads = 0; const values: number[] = [];
  const options = { intervalMs: 5000, read: async () => ++reads,
    onData: (value: number) => values.push(value), onError: (error: unknown) => assert.fail(String(error)) };
  const retired = pollWhileVisible(options, visibility);
  retired();
  const stop = pollWhileVisible(options, visibility);
  try {
    await flush();
    assert.equal(reads, 1);
    assert.deepEqual(values, [1]);
    assert.equal(visibility.listeners.size, 1);
  } finally { stop(); }
  assert.equal(visibility.listeners.size, 0);
});
