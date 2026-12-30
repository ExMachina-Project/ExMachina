import assert from "node:assert/strict";
import { test } from "node:test";
import { createOperationContext, operationStorageKey, targetAvailability, type OperationTarget } from "../client/src/operationContext";
import { resolveOperationScope } from "../client/src/operationScope";
import { createSessionsApi } from "../client/src/api/sessions";
import type { RequestJson } from "../client/src/api/core";
import { beginOperationTargetDraft, overrideOperationTargetDraft, resetOperationTargetDraft } from "../webui/src/operationTargetDraft";
import { createOperationRequestGuard, type OperationRequestScope } from "../webui/src/operationRequestScope";
import { createOperationRequestGuard as createSharedGuard } from "../client/src/operationRequestScope";
import { pluginSourceFromHash, pluginSourceRoute } from "../webui/src/views/channels/sourceNavigation";
import { nonAuthenticationWrites } from "./fixtures/request-oracle";

const agent: OperationTarget = { kind: "single", id: "a", name: "Same name" };
const group: OperationTarget = { kind: "group", id: "a", name: "Same name" };
test("read-only UI request oracle excludes only exact synthetic authentication, never execution or auth mutations", () => {
  const request = (path: string, method = "POST", body: unknown = { key: "fixture" }) => ({ path, method, body });
  assert.deepEqual(nonAuthenticationWrites([request("/health", "GET"), request("/health", "HEAD"), request("/auth/verify")]), []);
  for (const path of ["/auth/key", "/auth/verify/extra", "/sessions/a/chat", "/sessions/a/peer-runs/root/control", "/config", "/target", "/nexus/links"]) {
    const action = request(path); assert.deepEqual(nonAuthenticationWrites([action]), [action]);
  }
  const wrongMethod = request("/auth/verify", "PUT"); assert.deepEqual(nonAuthenticationWrites([wrongMethod]), [wrongMethod]);
  assert.throws(() => nonAuthenticationWrites([request("/auth/verify", "POST", { key: "other" })]));
  assert.throws(() => nonAuthenticationWrites([request("/auth/verify", "POST", { key: "fixture", action: "write" })]));
});
test("local source navigation rejects every C0/DEL and path delimiter without weakening the allowlisted route", () => {
  assert.equal(pluginSourceFromHash(pluginSourceRoute("插件-a")), "插件-a");
  for (const code of [...Array.from({ length: 32 }, (_, index) => index), 127]) {
    assert.equal(pluginSourceFromHash(pluginSourceRoute(`a${String.fromCharCode(code)}b`)), null);
  }
  for (const id of ["", ".", "..", "a/b", "a\\b", "a?b", "a#b", "a".repeat(257)]) {
    assert.equal(pluginSourceFromHash(pluginSourceRoute(id)), null);
  }
  assert.equal(pluginSourceFromHash("#/plugins/source/%invalid"), null);
  assert.equal(pluginSourceFromHash("https://external.invalid/source/plugin"), null);
});
function storage() {
  const values = new Map<string, string>();
  return { getItem: (key: string) => values.get(key) ?? null, setItem: (key: string, value: string) => { values.set(key, value); } };
}
function ready(store: ReturnType<typeof createOperationContext>, targets = [agent, group]) {
  store.getState().receiveDirectory(store.getState().beginDirectory(), targets);
}

test("operation selection has no execution/network dependencies and restores only after validation", () => {
  const sessionStorage = storage();
  const options = { instance: "https://example.test/api/", storage: sessionStorage };
  const store = createOperationContext(options);
  assert.equal(store.getState().select(agent), false);
  ready(store);
  assert.equal(store.getState().select(agent), true);
  assert.deepEqual(store.getState().target, agent);
  const restored = createOperationContext(options);
  assert.deepEqual(restored.getState().target, agent);
  assert.equal(targetAvailability(restored.getState()), "checking");
  ready(restored);
  assert.equal(targetAvailability(restored.getState()), "available");
  assert.equal(restored.getState().select(group), true);
  assert.equal(restored.getState().target?.kind, "group");
});

test("missing/deleted entries remain invalid, preserving their name without a fallback", () => {
  const store = createOperationContext({ instance: "https://example.test", storage: storage() });
  ready(store);
  store.getState().select(agent);
  ready(store, [group]);
  assert.deepEqual(store.getState().target, agent);
  assert.equal(targetAvailability(store.getState()), "unavailable");
  store.getState().suggest(group);
  assert.deepEqual(store.getState().target, agent);
});

test("connections, projects and tabs do not share mutable selection", () => {
  const tab = storage();
  const first = createOperationContext({ instance: "https://a.test", project: "/one", storage: tab });
  ready(first); first.getState().select(agent);
  for (const options of [{ instance: "https://b.test", project: "/one", storage: tab },
    { instance: "https://a.test", project: "/two", storage: tab },
    { instance: "https://a.test", project: "/one", storage: storage() }]) {
    const next = createOperationContext(options);
    assert.equal(next.getState().target, null);
  }
  const independent = createOperationContext({ instance: "https://a.test", project: "/one", storage: tab });
  ready(independent); independent.getState().select(group);
  assert.deepEqual(first.getState().target, agent, "another store does not live-update this tab");
  assert.equal(operationStorageKey("https://user:password@a.test/api/?key=secret#hash", "/one"), operationStorageKey("https://a.test/api", "/one"));
});

test("stale directory responses and read failures cannot change the selected target", () => {
  const store = createOperationContext({ instance: "https://example.test" });
  ready(store); store.getState().select(agent);
  const old = store.getState().beginDirectory();
  const current = store.getState().beginDirectory();
  store.getState().receiveDirectory(current, [agent, group]);
  store.getState().select(group);
  store.getState().receiveDirectory(old, [agent]);
  store.getState().failDirectory(old, "old failure");
  assert.equal(store.getState().status, "ready");
  assert.deepEqual(store.getState().target, group);
  const failed = store.getState().beginDirectory();
  store.getState().failDirectory(failed, "unavailable");
  assert.equal(store.getState().select(agent), false);
  assert.deepEqual(store.getState().target, group);
});

test("an explicit none survives initialization and malformed/unavailable storage is safe", () => {
  const tab = storage();
  const options = { instance: "https://example.test", storage: tab };
  const store = createOperationContext(options); ready(store);
  store.getState().select(null); store.getState().suggest(agent);
  assert.equal(store.getState().target, null);
  const restored = createOperationContext(options); ready(restored); restored.getState().suggest(agent);
  assert.equal(restored.getState().target, null);
  for (const badStorage of [{ getItem: () => "{", setItem: () => {} },
    { getItem: () => { throw new Error("denied"); }, setItem: () => { throw new Error("denied"); } }]) {
    const next = createOperationContext({ instance: options.instance, storage: badStorage }); ready(next);
    next.getState().select(agent);
    assert.deepEqual(next.getState().target, agent);
  }
});

test("scope precedence is bound > explicit override > compatible default; it never infers a primary", () => {
  const state = { target: group, directory: [agent, group], status: "ready" as const };
  const cases = [
    { input: { requirement: "target" as const, bound: agent, override: group }, source: "bound", target: agent, issue: null },
    { input: { requirement: "target" as const, override: agent }, source: "override", target: agent, issue: null },
    { input: { requirement: "target" as const }, source: "default", target: group, issue: null },
    { input: { requirement: "agent" as const }, source: "default", target: group, issue: "member-required" },
    { input: { requirement: "group" as const, override: agent }, source: "override", target: agent, issue: "group-required" },
    { input: { requirement: "instance" as const, bound: agent }, source: "instance", target: null, issue: null },
    { input: { requirement: "target" as const, bound: null }, source: "bound", target: null, issue: "none" },
    { input: { requirement: "target" as const, override: null, allowNone: true }, source: "override", target: null, issue: null },
  ];
  for (const entry of cases) {
    const result = resolveOperationScope({ ...entry.input, state });
    assert.equal(result.source, entry.source);
    assert.deepEqual(result.target, entry.target);
    assert.equal(result.issue, entry.issue);
    assert.equal(result.available, entry.issue === null);
  }
});

test("an invalid/stale default cannot fall back, and a directory failure cannot change a fixed resource", () => {
  const state = { target: agent, directory: [group], status: "ready" as const };
  assert.equal(resolveOperationScope({ requirement: "target", state }).issue, "target-unavailable");
  assert.equal(resolveOperationScope({ requirement: "target", state: { ...state, status: "error" } }).issue, "directory-unavailable");
  const fixed = resolveOperationScope({ requirement: "target", bound: agent, state: { ...state, status: "error" } });
  assert.equal(fixed.source, "bound");
  assert.deepEqual(fixed.target, agent);
  assert.equal(fixed.available, true, "Stopping/inspecting a bound resource must not depend on a UI default directory");
});

test("explicit-target session APIs refuse old gateways before querying or writing", async () => {
  const requests: string[] = [];
  const req: RequestJson = async <T,>(path: string) => { requests.push(path); return { features: ["session-workspace-v1"] } as T; };
  const api = createSessionsApi({ req, serverBase: () => "", authHeaders: () => ({}) }, (key) => key);
  await assert.rejects(api.createSessionForTarget("new", "single:a"), /operation.unsupported/);
  await assert.rejects(api.listSessionsForTarget("single:a"), /operation.unsupported/);
  assert.deepEqual(requests, ["/health", "/health"]);
});

test("explicit-target APIs carry the project and validate returned binding instead of trusting global active", async () => {
  const calls: { path: string; body?: unknown }[] = [];
  let returnedTarget = "single:a";
  let returnedWorkspace = "/project";
  const req: RequestJson = async <T,>(path: string, init?: RequestInit) => {
    calls.push({ path, body: init?.body ? JSON.parse(String(init.body)) : undefined });
    if (path === "/health") return { features: ["session-target-v1"] } as T;
    const session = { id: "fixed", groupId: returnedTarget, workspace: returnedWorkspace };
    return (init?.method === "POST" ? session : [session]) as T;
  };
  const api = createSessionsApi({ req, serverBase: () => "", authHeaders: () => ({}), workspace: "/project" }, (key) => key);
  assert.equal((await api.createSessionForTarget("new", "single:a")).id, "fixed");
  assert.deepEqual(calls.at(-1)?.body, { title: "new", target: "single:a", workspace: "/project" });
  await api.listSessionsForTarget("single:a");
  assert.equal(calls.at(-1)?.path, "/sessions?target=single%3Aa&workspace=%2Fproject");
  returnedTarget = "other";
  await assert.rejects(api.listSessionsForTarget("single:a"), /operation.scopeMismatch/);
  returnedTarget = "single:a"; returnedWorkspace = "/other-project";
  await assert.rejects(api.createSessionForTarget("new", "single:a"), /operation.scopeMismatch/);
  assert.equal(calls.some(({ path }) => path === "/target"), false);
});

test("operation-target form drafts freeze the initial default and only change on explicit override/reset", () => {
  const a = { kind: "group", id: "group-a", name: "Group A" } as const;
  const b = { kind: "group", id: "group-b", name: "Group B" } as const;
  const c = { kind: "group", id: "group-c", name: "Group C" } as const;
  const draft = beginOperationTargetDraft(a);
  assert.deepEqual(draft.target, a);
  assert.deepEqual(overrideOperationTargetDraft(draft, c), { target: c, source: "override" });
  assert.deepEqual(draft.target, a, "overriding does not mutate the captured target");
  assert.deepEqual(resetOperationTargetDraft(overrideOperationTargetDraft(draft, c), b), { target: b, source: "default" });
  assert.deepEqual(beginOperationTargetDraft(null), { target: null, source: "default" });
});

test("empty successful operation directories remain an observed snapshot after a failed reread", () => {
  const context = createOperationContext({ instance: "https://empty.example/" });
  assert.equal(context.getState().hasDirectory, false);
  const first = context.getState().beginDirectory(); context.getState().receiveDirectory(first, []);
  assert.equal(context.getState().hasDirectory, true); assert.deepEqual(context.getState().directory, []);
  const failed = context.getState().beginDirectory(); context.getState().failDirectory(failed, "fixture unavailable");
  assert.equal(context.getState().hasDirectory, true); assert.equal(context.getState().status, "error");
  assert.deepEqual(context.getState().directory, []);
});

test("operation request generations isolate stale defaults without detaching pinned resources", () => {
  let scope: OperationRequestScope = {
    instance: "https://console.example/",
    project: "/project-a",
    target: "group:a",
    targetGeneration: 4,
  };
  const defaultRequestGuard = createOperationRequestGuard(() => scope);
  const lateAResponse = defaultRequestGuard.begin();
  const draft = beginOperationTargetDraft(agent);
  const pinned = { sessionId: "session-a", wsConnected: true };

  scope = { ...scope, target: "group:b", targetGeneration: 5 };
  const shouldApplyToDefault = defaultRequestGuard.isCurrent(lateAResponse);
  if (shouldApplyToDefault) scope = { ...scope, target: "group:a" };
  assert.equal(shouldApplyToDefault, false, "A's late target-scoped response cannot replace B");
  assert.equal(scope.target, "group:b");
  assert.deepEqual(draft.target, agent, "an in-progress A draft remains frozen");
  assert.deepEqual(pinned, { sessionId: "session-a", wsConnected: true }, "default guards do not clear A's pinned resource or live connection");

  const pinnedResourceGuard = createOperationRequestGuard(() => scope);
  const pinnedAResponse = pinnedResourceGuard.begin({ targetSensitive: false });
  scope = { ...scope, target: "group:c", targetGeneration: 6 };
  assert.equal(pinnedResourceGuard.isCurrent(pinnedAResponse), true, "A resource reads remain valid when only the default changes");

  const staleProjectRequest = pinnedResourceGuard.begin({ targetSensitive: false });
  scope = { ...scope, project: "/project-b" };
  assert.equal(pinnedResourceGuard.isCurrent(staleProjectRequest), false, "a response from another project cannot update this scope");

  const staleInstanceRequest = pinnedResourceGuard.begin({ targetSensitive: false });
  scope = { ...scope, instance: "https://other.example/" };
  assert.equal(pinnedResourceGuard.isCurrent(staleInstanceRequest), false, "a response from another instance cannot update this scope");
});

test("directory, candidate and command receipts stay in their own client lane and project generation", () => {
  let scope = { instance: "https://console.example", project: "/a", projectGeneration: 1, target: "single:a", targetGeneration: 1 };
  const page = createSharedGuard(() => scope);
  const candidates = createOperationRequestGuard(() => scope);
  const original = page.begin({ targetSensitive: false });
  const previous = candidates.begin({ targetSensitive: false });
  assert.equal(page.isCurrent(previous), false, "Two first requests with identical fields are not interchangeable");
  assert.equal(page.isCurrent({ ...original }), false);
  const latest = candidates.begin({ targetSensitive: false });
  scope = { ...scope, target: "group:b", targetGeneration: 2 };
  assert.ok(page.isCurrent(original) && candidates.isCurrent(latest));
  assert.equal(candidates.isCurrent(previous), false);
  scope = { ...scope, project: "/b", projectGeneration: 2 };
  scope = { ...scope, project: "/a", projectGeneration: 3 };
  assert.equal(page.isCurrent(original), false, "A → B → A invalidates the original directory, even without a read under B");
  assert.equal(candidates.isCurrent(latest), false);
  const next = page.begin(); page.invalidate();
  assert.equal(page.isCurrent(next), false);
});
