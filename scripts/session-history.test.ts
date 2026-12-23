// 仅编写的隔离状态回归；不访问网关、真实会话、浏览器或模型，留待父代理统一接线运行。
import assert from "node:assert/strict";
import { test, type TestContext } from "node:test";
import type { ExmStore } from "../client/src/store";
import type { ChatMessage, Session } from "../client/src/types";

type Api = Parameters<typeof import("../client/src/store").createExmStore>[0]["api"];
type Read = (...args: unknown[]) => unknown;
const ledger = { task: { goal: "fixture", acceptance: [], constraints: [], forbidden: [], priorities: [] },
  evidence: { confirmed: [], gaps: [] }, risk: { openAssertions: [], impact: [], revertPaths: [], blockers: [] } };
const session = (id: string, workspace = "/fixture/project"): Session => ({ id, workspace, title: `channel:fixture:${id}`,
  groupId: "single:fixture", status: "active", running: false, ledger, createdAt: "2026-12-12T00:00:00Z", updatedAt: "2026-12-12T00:00:00Z" });
const row = (sessionId: string, text: string): ChatMessage => ({ id: `msg-${text}`, sessionId, role: "user",
  statements: [{ tag: "要求", text }], createdAt: "2026-12-12T00:00:00Z" });
function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<T>((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}
async function drain() { for (let i = 0; i < 20; i++) await Promise.resolve(); }

async function stubStore(t: TestContext, project?: { id: string; workspace: string }, scope?: Pick<Parameters<typeof import("../client/src/store").createExmStore>[0], "sessionTarget" | "sessionTargetRevision">) {
  const restore: (() => void)[] = [];
  const replace = (key: string, value: unknown) => {
    const previous = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
    restore.push(() => { if (previous) Object.defineProperty(globalThis, key, previous); else Reflect.deleteProperty(globalThis, key); });
  };
  const sockets: FakeSocket[] = [];
  class FakeSocket {
    static CONNECTING = 0;
    static OPEN = 1;
    static CLOSED = 3;
    readyState = FakeSocket.CONNECTING;
    onopen: (() => void) | null = null;
    onclose: (() => void) | null = null;
    onmessage: ((event: { data: string }) => void) | null = null;
    constructor(readonly url: string) { sockets.push(this); }
    close() { this.readyState = FakeSocket.CLOSED; this.onclose?.(); }
    send(text: string) { assert.equal(text, "ping", "隔离 socket 不准发送业务动作"); }
    open() { this.readyState = FakeSocket.OPEN; this.onopen?.(); }
    emit(type: string, payload: Record<string, unknown> = {}, sessionId = "a") {
      this.onmessage?.({ data: JSON.stringify({ type, payload, sessionId }) });
    }
  }
  const storage = new Map<string, string>();
  replace("sessionStorage", { getItem: (key: string) => storage.get(key) ?? null,
    setItem: (key: string, value: string) => storage.set(key, value), removeItem: (key: string) => storage.delete(key) });
  replace("window", new EventTarget());
  replace("document", Object.assign(new EventTarget(), { visibilityState: "visible" }));
  replace("location", { protocol: "https:", host: "fixture.invalid" });
  replace("WebSocket", FakeSocket);
  replace("fetch", () => { throw new Error("隔离状态回归禁止真实HTTP请求"); });
  // 不跑心跳、重试或计划防抖，不留下真实计时器；本夹具只显式驱动 socket/API。
  let timer = 0;
  replace("setTimeout", () => ++timer); replace("setInterval", () => ++timer);
  replace("clearTimeout", () => undefined); replace("clearInterval", () => undefined);
  let store: ExmStore | undefined;
  t.after(() => { store?.dispose(); for (const reset of restore.reverse()) reset(); });
  const calls: { method: string; id: unknown }[] = [];
  const handlers = new Map<string, Read>();
  const data = { a: [row("a", "initial-a")], b: [row("b", "initial-b")] } as Record<string, ChatMessage[]>;
  const defaults: Record<string, Read> = {
    messages: (id) => data[String(id)] ?? [], getSession: (id) => session(String(id)), graph: () => ({ nodes: [] }), agents: () => [],
    sessionEvents: () => [], listApprovals: () => [], getWorkflow: () => null,
    getContextSources: () => ({ sources: [], gaps: [] }), getPlan: (id) => ({ sessionId: id, mode: "execute", items: [], count: 0 }),
  };
  const api = new Proxy({}, { get: (_, property) => async (...args: unknown[]) => {
    const method = String(property); calls.push({ method, id: args[0] });
    const read = handlers.get(`${method}:${String(args[0])}`) ?? defaults[method];
    assert.ok(read, `隔离历史读取不准调用未声明方法/写操作：${method}`);
    return read(...args);
  } }) as Api;
  const { createExmStore } = await import("../client/src/store");
  store = createExmStore({ api, serverBase: () => "https://fixture.invalid", accessKey: () => "not-a-real-key",
    tr: (key) => key, project, autoCreateSession: false, initializeSessions: false, ...scope });
  return { store, calls, sockets, data,
    read: (method: string, id: string, handler: Read) => handlers.set(`${method}:${id}`, handler),
    select: (id: string) => store!.getState().selectSession(id),
    refresh: (id = "a") => store!.getState().refreshSessionMessages(id) };
}

test("成功空历史有快照；同域失败保留空快照，重试只在成功应用后清错", async (t) => {
  const f = await stubStore(t); f.data.a = []; await f.select("a");
  const before = f.store.getState();
  assert.equal(before.sessionHistory.sessionId, "a"); assert.equal(before.sessionHistory.hasData, true);
  assert.equal(before.sessionHistory.selectionRevision, before.sessionSelectionRevision);
  const failed = deferred<ChatMessage[]>(); f.read("messages", "a", () => failed.promise);
  const refreshing = f.refresh();
  assert.equal(f.store.getState().sessionHistory.loading, true);
  failed.reject(new Error("history offline")); await refreshing;
  assert.equal(f.store.getState().sessionHistory.hasData, true); assert.deepEqual(f.store.getState().messages, []);
  assert.match(f.store.getState().sessionHistory.error ?? "", /history offline/);
  const recovered = deferred<ChatMessage[]>(); f.read("messages", "a", () => recovered.promise);
  const retry = f.refresh(); assert.match(f.store.getState().sessionHistory.error ?? "", /history offline/);
  recovered.resolve([]); await retry;
  assert.equal(f.store.getState().sessionHistory.error, null); assert.equal(f.store.getState().sessionHistory.hasData, true);
  assert.equal(f.sockets.length, 1, "只读重试不重选或重连");
});

test("当前读取失败保留消息、草稿、WS及实时活动；失效成功不假清错误", async (t) => {
  const f = await stubStore(t); await f.select("a"); f.sockets[0].open(); await drain();
  f.store.getState().setDraft("a", "draft-a");
  f.read("messages", "a", () => { throw new Error("read failed"); }); await f.refresh();
  const pending = deferred<ChatMessage[]>(); f.read("messages", "a", () => pending.promise);
  const refresh = f.refresh();
  f.sockets[0].emit("orchestrator.token", { delta: "new live text" });
  pending.resolve([row("a", "stale snapshot")]); await refresh;
  const current = f.store.getState();
  assert.equal(current.messages[0].statements[0].text, "initial-a"); assert.equal(current.liveOrch, "new live text");
  assert.equal(current.running, true); assert.equal(current.wsConnected, true); assert.equal(current.drafts.a, "draft-a");
  assert.equal(current.sessionHistory.loading, false); assert.match(current.sessionHistory.error ?? "", /read failed/);
  assert.equal(current.sessionHistory.hasData, true);
});

test("同域请求乱序与旧失败不能覆盖较新结果或较新错误", async (t) => {
  const f = await stubStore(t); await f.select("a");
  const first = deferred<ChatMessage[]>(); f.read("messages", "a", () => first.promise); const old = f.refresh();
  const second = deferred<ChatMessage[]>(); f.read("messages", "a", () => second.promise); const fresh = f.refresh();
  const requestRevision = f.store.getState().sessionHistory.requestRevision;
  second.reject(new Error("newest failure")); await fresh; first.resolve([row("a", "old success")]); await old;
  assert.match(f.store.getState().sessionHistory.error ?? "", /newest failure/);
  assert.equal(f.store.getState().messages[0].statements[0].text, "initial-a");
  assert.equal(f.store.getState().sessionHistory.requestRevision, requestRevision);
  const third = deferred<ChatMessage[]>(); f.read("messages", "a", () => third.promise); const lateFailure = f.refresh();
  f.read("messages", "a", () => [row("a", "newest success")]); await f.refresh();
  third.reject(new Error("old failure")); await lateFailure;
  assert.equal(f.store.getState().sessionHistory.error, null);
  assert.equal(f.store.getState().messages[0].statements[0].text, "newest success");
});

test("A到B再到A、清选择和释放store都隔离旧历史与旧失败", async (t) => {
  const f = await stubStore(t); await f.select("a");
  const pending = deferred<ChatMessage[]>(); f.read("messages", "a", () => pending.promise); const old = f.refresh();
  const oldSelection = f.store.getState().sessionSelectionRevision;
  await f.select("b"); f.read("messages", "a", () => [row("a", "new selection-a")]); await f.select("a");
  pending.reject(new Error("old selection failed")); await old;
  assert.ok(f.store.getState().sessionSelectionRevision > oldSelection);
  assert.equal(f.store.getState().sessionHistory.selectionRevision, f.store.getState().sessionSelectionRevision);
  assert.equal(f.store.getState().sessionHistory.error, null); assert.equal(f.store.getState().messages[0].statements[0].text, "new selection-a");
  const detached = deferred<ChatMessage[]>(); f.read("messages", "a", () => detached.promise); const stale = f.refresh();
  f.store.getState().clearSession(); detached.resolve([row("a", "detached")]); await stale;
  assert.deepEqual(f.store.getState().messages, []); assert.equal(f.store.getState().sessionHistory.sessionId, null);
  assert.equal(f.store.getState().sessionHistory.hasData, false);
  f.read("messages", "a", () => [row("a", "before dispose")]); await f.select("a");
  const disposed = deferred<ChatMessage[]>(); f.read("messages", "a", () => disposed.promise); const last = f.refresh();
  f.store.dispose(); const state = f.store.getState(); disposed.reject(new Error("after dispose")); await last;
  assert.equal(f.store.getState(), state);
});

test("每行历史及会话详情须精确归属；坏回执不替换已成功消息", async (t) => {
  const f = await stubStore(t, { id: "project", workspace: "/fixture/project" }); await f.select("a");
  for (const invalid of [[row("b", "wrong session")], [{ ...row("a", "missing"), sessionId: undefined }], null]) {
    f.read("messages", "a", () => invalid); await f.refresh();
    assert.match(f.store.getState().sessionHistory.error ?? "", /历史消息不属于请求会话/);
    assert.equal(f.store.getState().messages[0].statements[0].text, "initial-a");
  }
  f.read("getSession", "b", () => session("a")); await assert.rejects(f.select("b"), /会话标识与请求不一致/);
  assert.equal(f.store.getState().sessionId, "a"); assert.equal(f.store.getState().sessionHistory.sessionId, "a");
  assert.ok(!f.calls.some((call) => call.method === "messages" && call.id === "b"), "验证新会话归属之前不读取其历史");
  f.read("getSession", "b", () => session("b", "/other/project")); await assert.rejects(f.select("b"), /不属于当前项目/);
  assert.equal(f.store.getState().sessionId, "a");
});

test("重连历史独立于元数据失败；旧连接读取不能覆盖新连接结果", async (t) => {
  const f = await stubStore(t); await f.select("a");
  const oldRead = deferred<ChatMessage[]>(); f.read("messages", "a", () => oldRead.promise);
  f.read("graph", "a", () => { throw new Error("graph offline"); });
  f.sockets[0].open(); await drain();
  assert.equal(f.store.getState().sessionHistory.loading, true);
  f.store.reconnect(); f.read("messages", "a", () => [row("a", "reconnected history")]);
  oldRead.reject(new Error("old socket failure before open")); await drain();
  assert.equal(f.store.getState().sessionHistory.error, null, "重连开始即作废旧读取，不等待新onopen");
  assert.equal(f.store.getState().sessionHistory.loading, false);
  f.read("graph", "a", () => ({ nodes: [] }));
  f.read("getSession", "a", () => ({ ...session("wrong-id"), running: true, ledger: { ...ledger, task: { ...ledger.task, goal: "wrong scope" } } }));
  f.sockets[1].open(); await drain();
  assert.equal(f.store.getState().messages[0].statements[0].text, "reconnected history");
  assert.equal(f.store.getState().sessionHistory.error, null); assert.equal(f.store.getState().wsConnected, true);
  assert.equal(f.store.getState().running, false); assert.equal(f.store.getState().ledger?.task.goal, "fixture");
  assert.equal(f.store.getState().messages[0].statements[0].text, "reconnected history");
  assert.equal(f.store.getState().sessionHistory.error, null);
});

test("单体和根完成回填共用历史状态，失败保留本轮文本，重试不派发动作", async (t) => {
  const f = await stubStore(t); await f.select("a"); f.sockets[0].open(); await drain();
  f.sockets[0].emit("unit.token", { agentId: "unit", delta: "unit result", direct: true });
  f.read("messages", "a", () => { throw new Error("unit history failed"); });
  f.sockets[0].emit("unit.finished", { agentId: "unit", direct: true }); await drain();
  assert.equal(f.store.getState().liveParts.unit[0].text, "unit result");
  assert.match(f.store.getState().sessionHistory.error ?? "", /unit history failed/);
  f.read("messages", "a", () => [row("a", "persisted unit result")]); await f.refresh();
  assert.equal(f.store.getState().liveParts.unit, undefined);
  f.read("messages", "a", () => { throw new Error("run history failed"); });
  f.sockets[0].emit("run.finished", { statements: [{ tag: "报告", text: "live final result" }] }); await drain();
  assert.equal(f.store.getState().messages.at(-1)?.statements[0].text, "live final result");
  assert.match(f.store.getState().sessionHistory.error ?? "", /run history failed/);
  assert.equal(f.store.getState().sessionHistory.hasData, true); assert.equal(f.sockets.length, 1);
});

test("初次历史失败不冒充空快照；独立项目store不共享同名会话状态", async (t) => {
  const f = await stubStore(t, { id: "first", workspace: "/fixture/project" });
  f.read("messages", "a", () => { throw new Error("initial history failed"); }); await f.select("a");
  assert.equal(f.store.getState().sessionId, "a"); assert.equal(f.store.getState().sessionHistory.hasData, false);
  assert.equal(f.store.getState().sessionHistory.loading, false); assert.match(f.store.getState().sessionHistory.error ?? "", /initial history failed/);
  const { createExmStore } = await import("../client/src/store");
  const otherApi = new Proxy({}, { get: (_, name) => async (id: string) => name === "getSession" ? session(id, "/fixture/second")
    : name === "messages" ? [] : name === "graph" ? { nodes: [] } : name === "getContextSources" ? { sources: [] } : [] }) as Api;
  const other = createExmStore({ api: otherApi, serverBase: () => "https://second.invalid", accessKey: () => "fixture",
    tr: (key) => key, project: { id: "second", workspace: "/fixture/second" }, autoCreateSession: false });
  try {
    await other.getState().selectSession("a");
    assert.equal(other.getState().sessionHistory.hasData, true); assert.equal(other.getState().sessionHistory.error, null);
    assert.match(f.store.getState().sessionHistory.error ?? "", /initial history failed/);
  } finally { other.dispose(); }
});

test("同一已绑定会话的元数据读取失败不能屏蔽独立历史成功", async (t) => {
  const f = await stubStore(t); await f.select("a"); f.sockets[0].open(); await drain();
  f.read("graph", "a", () => { throw new Error("metadata offline"); });
  f.read("messages", "a", () => [row("a", "independent history")]);
  await assert.rejects(f.select("a"), /metadata offline/); await drain();
  assert.equal(f.store.getState().messages[0].statements[0].text, "independent history");
  assert.equal(f.store.getState().sessionHistory.error, null); assert.equal(f.store.getState().sessionHistory.hasData, true);
  assert.equal(f.store.getState().wsConnected, true); assert.equal(f.sockets.length, 1);
});

test("初次历史被更新WS取代时不冒充成功空快照，也不丢实时文本", async (t) => {
  const f = await stubStore(t); const pending = deferred<ChatMessage[]>();
  f.read("messages", "a", () => pending.promise); const selecting = f.select("a"); await drain();
  assert.equal(f.store.getState().sessionHistory.loading, true);
  f.store.getState().handleEvent({ sessionId: "a", type: "orchestrator.token", payload: { delta: "new activity" } });
  pending.resolve([]); await selecting;
  assert.equal(f.store.getState().sessionHistory.hasData, false); assert.equal(f.store.getState().sessionHistory.loading, false);
  assert.equal(f.store.getState().liveOrch, "new activity"); assert.equal(f.store.getState().running, true);
  f.read("messages", "a", () => []); await f.refresh();
  assert.equal(f.store.getState().sessionHistory.hasData, true); assert.equal(f.store.getState().liveOrch, "new activity");
});

test("旧选择失败晚于新选择成功时不改变新范围的历史或元数据错误", async (t) => {
  const f = await stubStore(t); await f.select("a");
  const oldDetails = deferred<Session>(); f.read("getSession", "b", () => oldDetails.promise);
  const oldSelection = f.select("b");
  f.read("messages", "a", () => [row("a", "selected-a-again")]); await f.select("a");
  oldDetails.reject(new Error("old b failed")); await assert.rejects(oldSelection, /old b failed/);
  assert.equal(f.store.getState().sessionId, "a"); assert.equal(f.store.getState().sessionError, null);
  assert.equal(f.store.getState().sessionHistory.error, null); assert.equal(f.store.getState().sessionHistory.loading, false);
  assert.equal(f.store.getState().messages[0].statements[0].text, "selected-a-again");
});

test("内联审批恢复与托盘使用同一个有界快照_第150条原审批可定位", async (t) => {
  const f = await stubStore(t); await f.select("a");
  const { PENDING_APPROVAL_SNAPSHOT_LIMIT } = await import("../client/src/api/approvals");
  f.read("listApprovals", "pending", (_status, limit) => {
    assert.equal(limit, PENDING_APPROVAL_SNAPSHOT_LIMIT); assert.equal(limit, 1000);
    return Array.from({ length: 150 }, (_, index) => ({ id: `approval-${index}`, sessionId: index === 149 ? "a" : "other",
      agentId: "fixture-unit", command: "fixture command", status: "pending" }));
  });
  await f.store.getState().refreshPendingApprovals();
  assert.equal(f.store.getState().pendingApprovals, 150);
  assert.equal(f.store.getState().approvals.find((item) => item.approvalId === "approval-149")?.sessionId, "a");
  assert.ok(!f.calls.some((call) => call.method === "decideApproval"), "定位和恢复不代裁决");
});

test("停机预览只在本轮即时终态合并一次_历史展示和上一终态不是后续调用凭证", async (t) => {
  const f = await stubStore(t); await f.select("a");
  const emit = (type: string, payload: Record<string, unknown> = {}, sessionId = "a") => f.store.getState().handleEvent({ type, payload, sessionId });
  const halt = (preview: string) => emit("super.halt", { haltKind: "blocked", preview });
  for (const terminal of ["run.finished", "run.error", "unit.finished"]) {
    emit("run.started"); halt("本轮缺少授权"); emit(terminal, { haltKind: "blocked", direct: true });
    assert.equal(f.store.getState().superHalt?.preview, "本轮缺少授权", terminal);
    emit(terminal, { haltKind: "blocked", direct: true });
    assert.equal(f.store.getState().superHalt?.preview, "", "第二个终态不能再次借用已消费预览");
  }
  for (const type of ["run.started", "run.progress", "user.message", "orchestrator.token", "unit.token"]) {
    halt("上一检查点"); emit(type, { stage: "working", direct: true, agentId: "unit", delta: "new work" });
    emit("run.finished", { haltKind: "blocked" }); assert.equal(f.store.getState().superHalt?.preview, "", type);
  }
  halt("只属A"); emit("run.finished", { haltKind: "blocked" }, "b");
  assert.equal(f.store.getState().superHalt?.preview, "只属A", "别的会话不能消费当前轮凭证");
  emit("run.finished", { haltKind: "blocked" }); assert.equal(f.store.getState().superHalt?.preview, "只属A");
  f.store.setState({ superHalt: { sessionId: "a", kind: "blocked", preview: "历史回放展示" } });
  emit("run.finished", {}); assert.equal(f.store.getState().superHalt, null, "不能用展示态兼容无标签终态");
  halt("切换前"); await f.select("b"); await f.select("a"); emit("run.finished", { haltKind: "blocked" });
  assert.equal(f.store.getState().superHalt?.preview, "", "同名会话的新选择不复用旧凭证");
});

for (const aba of [false, true]) test(`派发列表补读拒绝旧默认代际${aba ? "_A到B到A" : "_A到B"}且保留原会话`, async (t) => {
  let target = "scope-a"; let revision = 1;
  const f = await stubStore(t, undefined, { sessionTarget: () => target, sessionTargetRevision: () => revision });
  await f.select("a");
  const pending = deferred<Session[]>(); f.read("listSessions", "undefined", () => pending.promise);
  f.store.getState().handleEvent({ type: "dispatch.sent", sessionId: "a", payload: { agentIdentifier: "unit", nodeId: "node", childSessionId: "new-child" } });
  assert.equal(f.calls.filter((call) => call.method === "listSessions").length, 1);
  target = "scope-b"; revision += 1;
  if (aba) { target = "scope-a"; revision += 1; }
  f.store.setState({ sessions: [session("a"), { ...session("fresh-candidate"), title: "fresh" }] });
  const current = f.store.getState().sessions;
  pending.resolve([{ ...session("stale"), title: "stale-dispatch-candidate" }]); await drain();
  assert.equal(f.store.getState().sessions, current);
  assert.equal(f.store.getState().sessionId, "a");
  assert.equal(f.store.getState().selectedSession?.id, "a");
});

test("派发列表同代补读保留当前已绑定资源_不因候选过滤自动脱离", async (t) => {
  const f = await stubStore(t, undefined, { sessionTarget: () => "scope-b", sessionTargetRevision: () => 5 }); await f.select("a");
  const original = f.store.getState().selectedSession;
  f.read("listSessions", "undefined", () => [session("candidate-b")]);
  f.store.getState().handleEvent({ type: "dispatch.sent", sessionId: "a", payload: { agentIdentifier: "unit", nodeId: "node", childSessionId: "new-child" } }); await drain();
  assert.deepEqual(f.store.getState().sessions.map((item) => item.id), ["a", "candidate-b"]);
  assert.equal(f.store.getState().selectedSession, original); assert.equal(f.sockets.length, 1);
});

test("活跃快照回放清已结束子执行且不读取历史_实时完成仍等历史证据", async (t) => {
  const f = await stubStore(t); await f.select("a"); const baseline = f.calls.length;
  f.store.getState().applyActivitySnapshot("a", [
    { type: "unit.token", sessionId: "a", payload: { agentId: "done-child", delta: "finished snapshot" } },
    { type: "unit.finished", sessionId: "a", payload: { agentId: "done-child", direct: false } },
    { type: "unit.token", sessionId: "a", payload: { agentId: "live-child", delta: "active snapshot" } },
  ], [], true);
  assert.equal(f.store.getState().liveParts["done-child"], undefined);
  assert.equal(f.store.getState().liveParts["live-child"][0].text, "active snapshot");
  assert.equal(f.calls.length, baseline, "回放是状态恢复，不触发历史或派发副作用");
  const history = deferred<ChatMessage[]>(); f.read("messages", "a", () => history.promise);
  f.store.getState().handleEvent({ type: "unit.finished", sessionId: "a", payload: { agentId: "live-child", direct: false } });
  assert.equal(f.store.getState().liveParts["live-child"][0].text, "active snapshot");
  history.resolve([row("a", "persisted child")]); await drain();
  assert.equal(f.store.getState().liveParts["live-child"], undefined);
});
