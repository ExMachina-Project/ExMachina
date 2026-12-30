import assert from "node:assert/strict";
import { test } from "node:test";
import { retireFixturePage, runIsolatedUiCase, within } from "./ui-runner-lifecycle";

const deferred = () => {
  let resolve!: () => void;
  const promise = new Promise<void>((done) => { resolve = done; });
  return { promise, resolve };
};
const never = () => new Promise<void>(() => {});
const noop = async () => {};
const defaults = {
  cleanup: noop, diagnose: noop, onTimeout: () => {}, timeoutMessage: () => "case deadline",
  testMs: 25, cleanupMs: 25, diagnosticMs: 25, settleMs: 25,
};

test("正常结果也要等待实际拆卸，拆卸完成前不能算通过", async (t) => {
  // 只推进本例的截止时钟。真实事件循环即使繁忙，也不会把观察点推到拆卸超时之后。
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const entered = deferred();
  const cleanup = deferred();
  let finished = false;
  const running = runIsolatedUiCase({ ...defaults, run: noop, cleanup: () => { entered.resolve(); return cleanup.promise; } })
    .then((result) => { finished = true; return result; });
  await entered.promise;
  t.mock.timers.tick(defaults.cleanupMs - 1);
  await new Promise((done) => setImmediate(done));
  try { assert.equal(finished, false); }
  finally { cleanup.resolve(); }
  assert.deepEqual(await running, { errors: [], reusable: true });
});

test("拆卸到期时必须失败，迟到的实际拆卸不能把结果改为可复用", async (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const entered = deferred();
  const cleanup = deferred();
  const running = runIsolatedUiCase({ ...defaults, run: noop, cleanup: () => { entered.resolve(); return cleanup.promise; } });
  await entered.promise;
  t.mock.timers.tick(defaults.cleanupMs);
  const result = await running;
  assert.equal(result.reusable, false);
  assert.equal(result.errors.length, 1);
  assert.match(String(result.errors[0]), /cleanup did not finish/);
  cleanup.resolve();
  await new Promise((done) => setImmediate(done));
  assert.equal(result.reusable, false);
  assert.equal(result.errors.length, 1);
});

test("卡住的用例在截止后失败，即使context关闭也不伪装原用例已取消", async () => {
  let expired = 0;
  let cleaned = 0;
  const result = await runIsolatedUiCase({ ...defaults, run: never,
    onTimeout: () => { expired += 1; }, cleanup: async () => { cleaned += 1; } });
  assert.equal(expired, 1);
  assert.equal(cleaned, 1);
  assert.equal(result.reusable, false);
  assert.match(String(result.errors[0]), /case deadline/);
  assert.ok(result.errors.some((error) => String(error).includes("still running")));
});

test("截止后原用例被真实关闭解除，保留超时和迟到错误，但允许下个独立用例", async () => {
  const closed = deferred();
  const cause = new Error("original page closed");
  const result = await runIsolatedUiCase({ ...defaults,
    run: async () => { await closed.promise; throw cause; }, cleanup: async () => { closed.resolve(); } });
  assert.equal(result.reusable, true);
  assert.match(String(result.errors[0]), /case deadline/);
  assert.ok(result.errors.includes(cause));
});

test("拆卸卡住独立失败且禁止后续复用，不会让成功正文计为通过", async () => {
  const result = await runIsolatedUiCase({ ...defaults, run: noop, cleanup: never });
  assert.equal(result.reusable, false);
  assert.equal(result.errors.length, 1);
  assert.match(String(result.errors[0]), /cleanup did not finish/);
});

test("原断言、诊断和拆卸错误全部保留，不被finally覆盖", async () => {
  const original = new Error("original assertion");
  const diagnostic = new Error("diagnostic error");
  const cleanup = new Error("cleanup error");
  const result = await runIsolatedUiCase({ ...defaults,
    run: async () => { throw original; }, diagnose: async () => { throw diagnostic; }, cleanup: async () => { throw cleanup; } });
  assert.deepEqual(result.errors, [original, diagnostic, cleanup]);
  assert.equal(result.reusable, false);
});

test("失败诊断也有界，卡住的诊断不阻止资源回收", async () => {
  const original = new Error("assertion");
  let cleaned = false;
  const result = await runIsolatedUiCase({ ...defaults, run: async () => { throw original; }, diagnose: never,
    cleanup: async () => { cleaned = true; } });
  assert.equal(cleaned, true);
  assert.equal(result.reusable, true);
  assert.equal(result.errors[0], original);
  assert.match(String(result.errors[1]), /diagnostics did not finish/);
});

test("有界等待保留原拒绝，不会在计时器过期前执行超时回调", async () => {
  const original = new Error("original rejection");
  let expired = false;
  await assert.rejects(within(Promise.reject(original), 25, () => "deadline", () => { expired = true; }), (error) => error === original);
  assert.equal(expired, false);
});

test("退休页面必须等待空白文档load，不能把commit当加载完成", async () => {
  const loaded = deferred();
  const phases: string[] = [];
  let closed = false;
  const running = retireFixturePage({
    isClosed: () => false,
    goto: async (url, options) => {
      assert.equal(url, "about:blank");
      assert.deepEqual(options, { waitUntil: "load", timeout: 5_000 });
      await loaded.promise;
    },
    close: async () => { closed = true; },
  }, (phase) => phases.push(phase));
  await new Promise((done) => setImmediate(done));
  assert.equal(closed, false);
  assert.deepEqual(phases, ["teardown: retire document"]);
  loaded.resolve(); await running;
  assert.equal(closed, true);
  assert.deepEqual(phases, ["teardown: retire document", "teardown: close page"]);
});

test("退休导航失败不得继续关闭target掩盖原失败", async () => {
  const original = new Error("retirement navigation failed");
  let closed = false;
  await assert.rejects(retireFixturePage({ isClosed: () => false,
    goto: async () => { throw original; }, close: async () => { closed = true; } }, () => {}), (error) => error === original);
  assert.equal(closed, false);
});
