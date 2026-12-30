// 仅离线调度夹具：从实际壳源码提取无 UI 依赖的函数，不启动 WebView 或原生事件桥。
// 留待所有开发完成后的统一门禁执行；不能替代安装包中的托盘/菜单人工验证。
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { runInNewContext } from "node:vm";
import * as ts from "typescript";

type Runtime = { project: { id: string; connectionId: string }; store: { reconnect: () => void }; key: string };
interface Helpers {
  createActiveEventGatewayBridge<T>(active: () => T | undefined, apply: (runtime: T, scopeRevision: number) => Promise<unknown>, clear: () => Promise<number>, onError: (error: unknown) => void): (clearOnly?: boolean) => Promise<void>;
  reconnectProjectRuntimes(runtimes: readonly Runtime[], connectionId: string, activeId: string, syncActive: () => unknown): void;
}

const source = readFileSync(new URL("../desktop/src/DesktopShell.tsx", import.meta.url), "utf8");
const native = readFileSync(new URL("../desktop/src-tauri/src/main.rs", import.meta.url), "utf8");
const parsed = ts.createSourceFile("DesktopShell.tsx", source, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
const names = ["createActiveEventGatewayBridge", "reconnectProjectRuntimes"];
const functions = parsed.statements.filter((node): node is ts.FunctionDeclaration => ts.isFunctionDeclaration(node) && names.includes(node.name?.text ?? ""));
assert.equal(functions.length, names.length, "必须测试实际用于壳的函数，不能维护平行实现");
const compiled = ts.transpileModule(functions.map((node) => node.getText(parsed)).join("\n") + `\nexport { ${names.join(", ")} };`, {
  compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.CommonJS },
}).outputText;
const exports: Record<string, unknown> = {};
runInNewContext(compiled, { exports });
const helpers = exports as unknown as Helpers;

function deferred() {
  let resolve!: () => void;
  const promise = new Promise<void>((done) => { resolve = done; });
  return { promise, resolve };
}

function runtime(id: string, connectionId: string, reconnected: string[]): Runtime {
  return { project: { id, connectionId }, store: { reconnect: () => { reconnected.push(id); } }, key: "synthetic-key" };
}

function fences() {
  let revision = 0;
  return async () => ++revision;
}

test("activation and credential refresh share the shell's only native binding call site", () => {
  let bridgeCalls = 0;
  let clearCalls = 0;
  const visit = (node: ts.Node) => {
    if (ts.isCallExpression(node) && ts.isIdentifier(node.expression) && node.expression.text === "desktopInvoke") {
      const command = node.arguments[0];
      if (command && ts.isStringLiteral(command) && command.text === "set_event_gateway") bridgeCalls++;
      if (command && ts.isStringLiteral(command) && command.text === "clear_event_gateway") clearCalls++;
    }
    ts.forEachChild(node, visit);
  };
  visit(parsed);
  assert.equal(bridgeCalls, 1, "不能在非活动 runtime 的重连循环中另发原生命令");
  assert.equal(clearCalls, 1, "清空必须走统一代际栅栏");
  assert.match(source, /expectedScopeRevision: scopeRevision/);
  assert.match(source, /reconnectProjectRuntimes\(runtimeRef\.current, id, activeIdRef\.current, syncEventGateway\)/);
  assert.match(source, /activeIdRef\.current = project\.id/);
});

test("local gateway discovery returns only its descriptor and native binding requires a fresh clear fence", () => {
  const discover = native.slice(native.indexOf("async fn get_local_gateway("), native.indexOf("fn set_event_gateway("));
  assert.match(discover, /spawn_local_gateway/);
  assert.doesNotMatch(discover, /ActiveGatewayInfo|__EXM_GATEWAY__|set_event_gateway|clear_event_gateway/);
  const restart = native.slice(native.indexOf("fn gateway_restart("), native.indexOf("fn spawn_local_gateway("));
  assert.match(restart, /LocalGatewayInfo/);
  assert.doesNotMatch(restart, /ActiveGatewayInfo/);
  assert.match(native, /expected_scope_revision: u64/);
  assert.match(native, /\.bind\(expected_scope_revision, GatewayInfo/);
  assert.match(native, /fn clear_event_gateway\(/);
});

test("credentials reconnect every matching store but bind only the active runtime once", async () => {
  const reconnected: string[] = [];
  const a = runtime("a", "shared", reconnected), b = runtime("b", "shared", reconnected), c = runtime("c", "other", reconnected);
  const applied: string[] = [];
  const sync = helpers.createActiveEventGatewayBridge(() => a, async (current) => { applied.push(current.project.id); }, fences(), (error) => assert.fail(String(error)));
  helpers.reconnectProjectRuntimes([a, b, c], "shared", "a", sync);
  // 等待同一队列；后一次请求会合并尚未派发的重复绑定，而不是增加 B 的绑定。
  await sync();
  assert.deepEqual(reconnected, ["a", "b"]);
  assert.deepEqual(applied, ["a"]);
  let requests = 0;
  helpers.reconnectProjectRuntimes([a, b, c], "other", "a", () => { requests++; });
  assert.deepEqual(reconnected, ["a", "b", "c"]);
  assert.equal(requests, 0);
});

test("a late in-flight binding settles before the later project can be bound", async () => {
  const a = runtime("a", "shared", []), b = runtime("b", "shared", []);
  let active = a;
  const started = deferred(), release = deferred();
  const dispatched: string[] = [], applied: string[] = [];
  const sync = helpers.createActiveEventGatewayBridge(() => active, async (current) => {
    dispatched.push(current.project.id);
    if (current === a) { started.resolve(); await release.promise; }
    applied.push(current.project.id);
  }, fences(), (error) => assert.fail(String(error)));
  const first = sync();
  await started.promise;
  active = b;
  const second = sync();
  assert.deepEqual(dispatched, ["a"], "不并发派发会乱序覆盖的新旧原生命令");
  release.resolve();
  await Promise.all([first, second]);
  assert.deepEqual(dispatched, ["a", "b"]);
  assert.equal(applied.at(-1), "b");
});

test("queued intermediate selections are coalesced and credentials are read only at dispatch", async () => {
  const a = runtime("a", "shared", []), b = runtime("b", "shared", []), c = runtime("c", "other", []);
  let active = a;
  const started = deferred(), release = deferred();
  const applied: string[] = [];
  const sync = helpers.createActiveEventGatewayBridge(() => active, async (current) => {
    if (current === a) { started.resolve(); await release.promise; }
    applied.push(`${current.project.id}:${current.key}`);
  }, fences(), (error) => assert.fail(String(error)));
  const first = sync();
  await started.promise;
  active = b;
  const middle = sync();
  active = c;
  const last = sync();
  c.key = "synthetic-new-key";
  release.resolve();
  await Promise.all([first, middle, last]);
  assert.deepEqual(applied, ["a:synthetic-key", "c:synthetic-new-key"]);
});

test("stale failures do not report against the later project and do not stall its binding", async () => {
  const a = runtime("a", "shared", []), b = runtime("b", "shared", []);
  let active = a;
  const started = deferred(), release = deferred();
  const errors: unknown[] = [], applied: string[] = [];
  const sync = helpers.createActiveEventGatewayBridge(() => active, async (current) => {
    if (current === a) { started.resolve(); await release.promise; throw new Error("旧调用失败"); }
    applied.push(current.project.id);
  }, fences(), (error) => { errors.push(error); });
  const first = sync();
  await started.promise;
  active = b;
  const second = sync();
  release.resolve();
  await Promise.all([first, second]);
  assert.deepEqual(errors, []);
  assert.deepEqual(applied, ["b"]);
});

test("no active runtime explicitly clears the native bridge, while a current bind failure is surfaced", async () => {
  let active: Runtime | undefined;
  let calls = 0;
  let clears = 0;
  const errors: unknown[] = [];
  const sync = helpers.createActiveEventGatewayBridge(() => active, async () => { calls++; throw new Error("当前绑定失败"); }, async () => ++clears, (error) => { errors.push(error); });
  await sync();
  assert.equal(calls, 0);
  assert.equal(clears, 1);
  active = runtime("a", "shared", []);
  await sync();
  assert.equal(calls, 1);
  assert.equal(errors.length, 1);
});

test("explicit clear invalidates pending and in-flight binds without waiting for their response", async () => {
  const a = runtime("a", "shared", []), b = runtime("b", "shared", []);
  let active = a;
  let nativeRevision = 0;
  let nativeActive: string | null = null;
  const started = deferred(), release = deferred();
  const dispatched: string[] = [], errors: unknown[] = [];
  const sync = helpers.createActiveEventGatewayBridge(() => active, async (current, expected) => {
    dispatched.push(current.project.id);
    if (current === a) { started.resolve(); await release.promise; }
    if (expected !== nativeRevision) throw new Error("原生代际已被清空作废");
    nativeRevision++;
    nativeActive = current.project.id;
  }, async () => { nativeActive = null; return ++nativeRevision; }, (error) => { errors.push(error); });
  const first = sync();
  await started.promise;
  active = b;
  const pending = sync();
  await sync(true);
  assert.equal(nativeActive, null);
  release.resolve();
  await Promise.all([first, pending]);
  assert.equal(nativeActive, null, "旧 IPC 即使迟到，也不能恢复已清空的原生范围");
  assert.deepEqual(dispatched, ["a"], "排队的 B 绑定也已作废");
  assert.deepEqual(errors, []);
  await sync();
  assert.equal(nativeActive, "b");
});

test("clear fences complete in selection order even while native binds are waiting", async () => {
  const active = runtime("a", "shared", []);
  const started = deferred(), release = deferred();
  const order: string[] = [];
  let clears = 0;
  const sync = helpers.createActiveEventGatewayBridge(() => active, async () => { order.push("bind"); }, async () => {
    const revision = ++clears;
    order.push(`clear-${revision}`);
    if (revision === 1) { started.resolve(); await release.promise; }
    return revision;
  }, (error) => assert.fail(String(error)));
  const old = sync();
  await started.promise;
  const cleared = sync(true);
  assert.equal(clears, 1, "尚未完成的 clear 不能被另一个 clear 乱序越过");
  release.resolve();
  await Promise.all([old, cleared]);
  assert.deepEqual(order, ["clear-1", "clear-2"]);
});

test("failed clear never dispatches an unfenced bind and later refresh can recover", async () => {
  let fail = true;
  let binds = 0;
  const errors: unknown[] = [];
  const sync = helpers.createActiveEventGatewayBridge(() => runtime("a", "shared", []), async () => { binds++; }, async () => {
    if (fail) throw new Error("清空失败");
    return 1;
  }, (error) => { errors.push(error); });
  await sync();
  assert.equal(binds, 0);
  assert.equal(errors.length, 1);
  fail = false;
  await sync();
  assert.equal(binds, 1);
});

test("missing or unsafe native revision cannot be used to bind a project", async () => {
  for (const revision of [0, -1, Number.NaN, Number.MAX_SAFE_INTEGER + 1]) {
    let binds = 0;
    const errors: unknown[] = [];
    const sync = helpers.createActiveEventGatewayBridge(() => runtime("a", "shared", []), async () => { binds++; },
      async () => revision, (error) => { errors.push(error); });
    await sync();
    assert.equal(binds, 0);
    assert.equal(errors.length, 1);
  }
});
