#!/usr/bin/env -S npx tsx
/** 只定义本地契约用例；开发批次不运行，最终统一门禁再执行。 */
import assert from "node:assert/strict";
import { createPeerApi, parsePeerRun } from "../client/src/api/peer";
import type { RequestJson } from "../client/src/api/core";
import { peerFixture } from "./fixtures/peer";
import { createClient } from "../client/src/api/client";

const valid = peerFixture();
assert.equal(parsePeerRun(valid, "a", "peer-a").instances.length, 2);
assert.throws(() => parsePeerRun(valid, "b", "peer-a"));
assert.throws(() => parsePeerRun({ ...valid, revision: Number.MAX_SAFE_INTEGER + 1 }, "a", "peer-a"));
assert.throws(() => parsePeerRun({ ...valid, tasks: [{ ...valid.tasks[0], transfer: { to: "outside-root", proposedAtRevision: 3 } }] }, "a", "peer-a"));
assert.throws(() => parsePeerRun({ ...valid, tasks: [{ ...valid.tasks[0], status: "done", userAccepted: false }] }, "a", "peer-a"));
assert.throws(() => parsePeerRun({ ...valid, messages: [{ ...valid.messages[0], causalRef: "future-message" }] }, "a", "peer-a"));
assert.throws(() => parsePeerRun({ ...valid, instances: [valid.instances[0], { ...valid.instances[1], evidenceSession: valid.instances[0].evidenceSession }] }, "a", "peer-a"));
assert.throws(() => parsePeerRun({ ...valid, instances: [valid.instances[0], { ...valid.instances[1], evidenceSession: "a" }] }, "a", "peer-a"));
assert.throws(() => parsePeerRun({ ...valid, modelCalls: 4 }, "a", "peer-a"));
assert.throws(() => parsePeerRun({ ...valid, taskCount: 0, tasks: [] }, "a", "peer-a"));
assert.throws(() => parsePeerRun({ ...valid, status: "completed" }, "a", "peer-a"));
assert.throws(() => parsePeerRun({ ...valid, deadlineAtMs: valid.startedAtMs + 600001 }, "a", "peer-a"));
assert.throws(() => parsePeerRun({ ...valid, tasks: [{ ...valid.tasks[0], completionReason: "invented-success" }] }, "a", "peer-a"));
assert.throws(() => parsePeerRun({ ...valid, tasks: [{ ...valid.tasks[0], status: "done", userAccepted: true, evidence: [] }] }, "a", "peer-a"));
const cycle = structuredClone(valid); cycle.taskCount = 2; cycle.tasks[0].dependencies = ["task-2"];
cycle.tasks.push({ ...cycle.tasks[0], id: "task-2", dependencies: ["task-1"] });
assert.throws(() => parsePeerRun(cycle, "a", "peer-a"));

const calls: { path: string; init?: RequestInit }[] = [];
const req: RequestJson = async <T>(path: string, init?: RequestInit): Promise<T> => {
  calls.push({ path, init }); if (path === "/health") return { features: ["peer-agent-groups-v1"] } as T;
  throw new Error("503 peer_commit_unconfirmed");
};
const api = createPeerApi(req);
await assert.rejects(api.control("a", "peer-a", "/fixture/original-project", 7, { action: "stop_run" }));
assert.equal(calls.filter((call) => call.init?.method === "POST").length, 1, "Uncertain writes are not replayed");
assert.equal(new Headers(calls.at(-1)?.init?.headers).get("X-Exm-Workspace"), encodeURIComponent("/fixture/original-project"));
assert.deepEqual(JSON.parse(String(calls.at(-1)?.init?.body)), { expectedRevision: 7, command: { action: "stop_run" } });
const before = calls.length;
await assert.rejects(api.control("a", "peer-a", "/fixture/original-project", Number.MAX_SAFE_INTEGER + 1, { action: "stop_run" }));
assert.equal(calls.length, before, "Unsafe versions are rejected before network access");
let unsupportedCalls = 0;
const unsupported: RequestJson = async <T>(): Promise<T> => { unsupportedCalls += 1; return { features: [] } as T; };
await assert.rejects(createPeerApi(unsupported).detail("a", "peer-a", "/fixture/original-project"));
assert.equal(unsupportedCalls, 1, "Unsupported gateway never receives a peer control or hierarchical fallback");

// HTTP 成功只说明有回执。旧版本、停错实例、未替换汇报者都不能变成已确认的 UI 状态。
const stale = structuredClone(valid); stale.instances[0].status = "stopped";
const wrong = structuredClone(valid); wrong.revision++; wrong.instances[1].status = "stopped";
for (const response of [stale, wrong]) {
  let writes = 0;
  const send: RequestJson = async <T>(path: string): Promise<T> => {
    if (path === "/health") return { features: ["peer-agent-groups-v1"] } as T;
    writes++; return response as T;
  };
  const scoped = createPeerApi(send);
  await assert.rejects(scoped.control("a", "peer-a", "/fixture/project", 7, { action: "stop_instance", instanceId: "instance-0" }), /回执版本或目标不符/);
  await assert.rejects(scoped.control("a", "peer-a", "/fixture/project", 7, { action: "set_reporter", instanceId: "instance-1" }), /回执版本或目标不符/);
  assert.equal(writes, 2, "Each decision was sent once");
}

// 原面板卸载、断线或事件失效发生在health等待期间，不能再发送旧裁决/读取。
for (const operation of ["list", "detail", "control", "recover"] as const) {
  const abort = new AbortController(); let feature = 0; let sends = 0;
  const cancelled: RequestJson = async <T>(path: string, init?: RequestInit): Promise<T> => {
    assert.equal(init?.signal, abort.signal);
    if (path === "/health") { feature += 1; abort.abort(); return { features: ["peer-agent-groups-v1"] } as T; }
    sends += 1; return (operation === "list" ? [valid] : valid) as T;
  };
  const scoped = createPeerApi(cancelled);
  const pending = operation === "list" ? scoped.list("a", "/fixture/project", abort.signal)
    : operation === "detail" ? scoped.detail("a", "peer-a", "/fixture/project", abort.signal)
    : operation === "control" ? scoped.control("a", "peer-a", "/fixture/project", 7, { action: "stop_run" }, abort.signal)
    : scoped.recover("a", "peer-a", "/fixture/project", 7, abort.signal);
  await assert.rejects(pending); assert.equal(feature, 1); assert.equal(sends, 0);
}
for (const operation of ["control", "recover"] as const) {
  const abort = new AbortController(); let sends = 0;
  const late: RequestJson = async <T>(path: string): Promise<T> => {
    if (path === "/health") return { features: ["peer-agent-groups-v1"] } as T;
    sends += 1; abort.abort(); return valid as T; // 传输已发生，不声称撤回或零副作用。
  };
  const scoped = createPeerApi(late);
  await assert.rejects(operation === "control" ? scoped.control("a", "peer-a", "/fixture/project", 7, { action: "stop_run" }, abort.signal)
    : scoped.recover("a", "peer-a", "/fixture/project", 7, abort.signal));
  assert.equal(sends, 1, "Late response is withheld without replaying or pretending the original send was undone");
}

// 实际桌面transport不能把显式原工作区覆盖成不可变client默认值；替身仅拦截fetch，不启动网络。
const originalFetch = globalThis.fetch; const sent: { path: string; method: string; workspace: string | null }[] = [];
try {
  globalThis.fetch = async (input, init) => {
    sent.push({ path: String(input), method: init?.method ?? "GET", workspace: new Headers(init?.headers).get("X-Exm-Workspace") });
    return new Response(JSON.stringify({ features: ["peer-agent-groups-v1", "context-pruning-v1", "instruction-memory-v1"] }),
      { status: 200, headers: { "Content-Type": "application/json" } });
  };
  const transport = createClient({ url: "https://isolated.invalid", accessKey: () => "synthetic-key", workspace: "/fixture/client-project" }, (key) => key);
  await assert.rejects(transport.peer.control("a", "peer-a", "/fixture/original-project", 7, { action: "stop_run" }), /原会话工作区/);
  await assert.rejects(transport.contextPruning.control("a", "/fixture/original-project", 7, { action: "pin", fragmentId: "fragment-a" }), /原会话工作区/);
  await assert.rejects(transport.instructions.control("a", "/fixture/original-project", 7, { action: "pin", id: "i-rule" }), /原会话工作区/);
  assert.equal(sent.filter((request) => request.method !== "GET").length, 0);
  assert.ok(sent.every((request) => request.path.endsWith("/api/health")), "A mismatched original scope never reaches business reads or writes under the client default");
  const count = sent.length;
  await assert.rejects(transport.req("/sessions/a/peer-runs/peer-a/control", { method: "POST", body: "{}",
    headers: { "X-Exm-Workspace": encodeURIComponent("/fixture/original-project") } }), /原会话工作区/);
  assert.equal(sent.length, count, "The transport itself rejects an explicit mismatch before fetch");
  await transport.req("/health", { headers: { "X-Exm-Workspace": encodeURIComponent("/fixture/client-project") } });
  assert.equal(sent.at(-1)?.workspace, encodeURIComponent("/fixture/client-project"));
} finally { globalThis.fetch = originalFetch; }
