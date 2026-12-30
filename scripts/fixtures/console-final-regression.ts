/** 剩余控制台范围/空快照条件；真实App+合成REST/WS，无生产材料/模型/设备。 */
import assert from "node:assert/strict";
import type { Page } from "playwright-core";
import type { AgentDefinition } from "../../client/src/types";
import type { MemoryEntry, MemoryHistoryRow, SkillDef, SkillHistoryRow } from "../../client/src/api/core";
import { changeDefault, chooseVisibleDefault, currentState, writes, type ConsoleFixture, type ConsoleRunner } from "./console-detail-regression";

const deferred = () => {
  let release = () => {};
  const promise = new Promise<void>((resolve) => { release = resolve; });
  return { promise, release };
};
const route = async (page: Page, name: string) => {
  await page.evaluate((name) => { location.hash = `#/${name}`; }, name);
  await page.locator(`.app-shell[data-view="${name}"]`).waitFor();
};
async function waitForEmptyCandidateSnapshot(runner: ConsoleRunner, page: Page) {
  await page.getByRole("dialog", { name: "当前操作对象", exact: true }).waitFor({ state: "hidden" });
  // 在Node侧等待异步读取的实际布尔结果；页面异步谓词本身是一个真值Promise。
  await runner.eventually(() => page.evaluate(async (url) => {
    const { useOperationScope, operationContext } = await import(url) as typeof import("../../webui/src/operationContext");
    const scope = useOperationScope.getState(); const selection = operationContext.getState();
    return selection.status === "ready" && selection.target?.kind === "group" && selection.target.id === "scope-empty"
      && scope.key === "group:scope-empty" && scope.hasData && !scope.loading && !scope.error;
  }, `${new URL(page.url()).origin}/src/operationContext.ts`), "The empty target's own candidate snapshot was successfully applied");
}
const member = (id: string): AgentDefinition => ({ id: `fixture-${id}`, identifier: id, name: `Member ${id}`, domain: "fixture", tier: "unit",
  description: `Fixture duties ${id}`, whenToCall: "Fixture only", capabilities: [], tools: [] });
const memoryEntry = (id: string, title = `Original memory ${id}`): MemoryEntry => ({ id, title, body: `Original body ${id} ${"long-source-".repeat(40)}END-OF-MEMORY`,
  kind: "fact", scope: "group", groupId: "scope-a", tags: [], pinned: false, importance: 0.8, confidence: 0.9, accessCount: 0,
  sourceRef: "fixture-source", createdAt: "2026-12-13T00:00:00Z", updatedAt: "2026-12-13T00:00:00Z", version: 2 });
async function enableMemory(f: ConsoleFixture) {
  const config = await f.page.evaluate(async (url) => {
    const { useExm } = await import(url) as typeof import("../../webui/src/store"); return useExm.getState().config!;
  }, `${new URL(f.page.url()).origin}/src/store.ts`);
  const next = { ...config, memory: { ...config.memory, enabled: true } };
  f.state.overrides.set("/config", (_, fulfill) => fulfill(next));
  await f.page.evaluate(async ({ url, next }) => {
    const { useExm } = await import(url) as typeof import("../../webui/src/store"); useExm.setState({ config: next });
  }, { url: `${new URL(f.page.url()).origin}/src/store.ts`, next });
}
function seedMemory(f: ConsoleFixture, records: MemoryEntry[]) {
  f.state.overrides.set("/memory", (request, fulfill) => {
    const query = new URL(request.request().url()).searchParams;
    return fulfill(query.get("target") === "scope-a" ? records.filter((entry) => !query.get("agent") || entry.agentId === query.get("agent")) : []);
  });
  f.state.overrides.set("/agents", (request, fulfill) => {
    const target = new URL(request.request().url()).searchParams.get("target");
    return fulfill(target === "scope-a" ? [member("chief"), member("reviewer")] : target === "single:unused" ? [member("unused")] : []);
  });
}

export async function registerConsoleFinalRegressions(runner: ConsoleRunner): Promise<void> {
  await runner.test("WebUI console missing default disables directory locate without hiding an original settings draft", async () => {
    const f = await runner.fixture();
    try {
      await runner.configureBrowsingScopes(f); await route(f.page, "agent");
      const pane = f.page.locator(".agents-settings-page");
      await pane.locator("#directory-group-scope-a").getByRole("button", { name: /^setting 组设置$/ }).click();
      const dialog = f.page.locator(".settings-dialog"); await dialog.getByRole("textbox", { name: "组名", exact: true }).fill("Original group draft A");
      const before = f.state.requests.length;
      f.state.overrides.set("/groups", (_, fulfill) => fulfill({ active: "scope-b", groups: [{ id: "scope-b", name: "Scope B", primary: "chief", builtin: false, createdAt: "" }] }));
      await f.page.evaluate(async (url) => {
        const { refreshOperationDirectory } = await import(url) as typeof import("../../webui/src/operationContext"); await refreshOperationDirectory();
      }, `${new URL(f.page.url()).origin}/src/operationContext.ts`);
      assert.equal(await pane.getByRole("button", { name: "定位此对象", exact: true }).isDisabled(), true);
      assert.equal(await f.page.locator(".operation-target-trigger strong").innerText(), "Scope A");
      assert.equal(await dialog.getByRole("textbox", { name: "组名", exact: true }).inputValue(), "Original group draft A");
      await dialog.locator(".ant-modal-close").click(); await f.page.getByRole("button", { name: "继续编辑", exact: true }).click();
      assert.equal(await dialog.getByRole("textbox", { name: "组名", exact: true }).inputValue(), "Original group draft A");
      assert.deepEqual(writes(f, before), []); assert.equal((await currentState(runner, f.page)).id, "chat-a");
    } finally { await f.close(); }
  });

  await runner.test("WebUI console peer group displays no invented primary and preserves original group and member editing 390px", async () => {
    const f = await runner.fixture(false, { width: 390, height: 844 });
    try {
      await runner.configureBrowsingScopes(f);
      const groups = [{ id: "scope-a", name: "Scope A", groupType: "peer", createdAt: "" }, { id: "scope-b", name: "Scope B", primary: "chief", createdAt: "" }];
      f.state.overrides.set("/groups", (_, fulfill) => fulfill({ active: "scope-a", groups }));
      f.state.overrides.set("/groups/scope-a/agents", (_, fulfill) => fulfill([member("reviewer"), member("writer")]));
      f.state.overrides.set("/groups/scope-a/overview", (_, fulfill) => fulfill({ agents: 2, sessions: 0, playbooks: 0, memory: {}, agentStats: [] }));
      f.state.overrides.set("/groups/scope-a/agents/reviewer/prompt", (_, fulfill) => fulfill({ prompt: "Reviewer prompt" }));
      f.state.overrides.set("/agents/reviewer/persona", (_, fulfill) => fulfill({ identifier: "reviewer", persona: "Reviewer persona", custom: false }));
      await route(f.page, "agent");
      await f.page.locator("#directory-group-scope-a").getByText("平级组 · 无固定主智能体", { exact: true }).waitFor();
      await f.page.locator("#directory-group-scope-a").getByRole("button", { name: /管理成员/ }).click();
      const pane = f.page.locator(".group-settings-page"); await pane.locator(".group-member-row").last().waitFor();
      assert.equal(await pane.locator(".group-member-row").count(), 2); assert.equal(await pane.locator(".group-primary-card").count(), 0);
      await pane.locator(".page-actions").getByRole("button", { name: /^setting 组设置$/ }).click();
      let dialog = f.page.locator(".settings-dialog");
      const control = dialog.getByTestId("group-type-control"); await control.getByRole("combobox").waitFor();
      assert.equal(await control.getByRole("button", { name: "显式转换组类型", exact: true }).isDisabled(), true, "Peer to hierarchical cannot silently choose the first member");
      await dialog.getByRole("textbox", { name: "组名", exact: true }).fill("Unsent peer group draft A");
      const before = f.state.requests.length; await changeDefault(f.page, "scope-b");
      assert.equal(await dialog.getByRole("textbox", { name: "组名", exact: true }).inputValue(), "Unsent peer group draft A");
      await dialog.locator(".ant-modal-close").click(); await f.page.getByRole("button", { name: "放弃修改", exact: true }).click(); await dialog.waitFor({ state: "hidden" });
      await pane.getByRole("textbox", { name: "搜索成员名称、职责或标识…", exact: true }).fill("reviewer");
      await pane.locator(".group-member-row").getByRole("button", { name: /配置智能体/ }).click();
      dialog = f.page.locator(".settings-dialog"); await dialog.getByRole("textbox", { name: "名称", exact: true }).fill("Unsent peer reviewer");
      await changeDefault(f.page, "scope-a");
      assert.equal(await dialog.getByRole("textbox", { name: "名称", exact: true }).inputValue(), "Unsent peer reviewer");
      assert.equal(await pane.locator(".group-primary-card").count(), 0); assert.deepEqual(writes(f, before), []);
      assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1), false); await f.screenshot("console-peer-no-primary-original-edit-390");
    } finally { await f.close(); }
  });

  await runner.test("WebUI console candidate empty snapshot and first read failure are independent from a retained original session", async () => {
    const f = await runner.fixture(); const gate = deferred();
    let refreshing: Promise<{ ok: true } | { ok: false; error: unknown }> | undefined;
    try {
      await runner.configureBrowsingScopes(f);
      await runner.chooseOperationScope(f.page, "group:scope-empty");
      await waitForEmptyCandidateSnapshot(runner, f.page);
      const rail = f.page.locator(".chat-rail"); let held = false;
      f.state.overrides.set("/sessions", async (request, fulfill) => {
        const target = new URL(request.request().url()).searchParams.get("target");
        if (target === "scope-empty") { held = true; await gate.promise; return fulfill({ error: "fixture empty candidates refresh failed" }, 503); }
        return target === "scope-b" ? fulfill({ error: "fixture B first candidates failed" }, 503) : fulfill(f.state.sessions.filter((item) => item.groupId === target));
      });
      const before = f.state.requests.length;
      refreshing = f.page.evaluate(async (url) => {
        const { refreshOperationScope } = await import(url) as typeof import("../../webui/src/operationContext"); await refreshOperationScope();
      }, `${new URL(f.page.url()).origin}/src/operationContext.ts`).then(() => ({ ok: true as const }), (error: unknown) => ({ ok: false as const, error }));
      await runner.eventually(() => held, "The successful empty candidate snapshot is actually refreshed");
      await rail.locator('[data-read-state="refreshing"]').waitFor(); gate.release();
      const result = await refreshing; if (!result.ok) throw result.error;
      await rail.locator('[data-read-state="stale"]').getByText(/fixture empty candidates refresh failed/).waitFor();
      await runner.chooseOperationScope(f.page, "group:scope-b");
      await rail.locator('[data-read-state="failed"]').getByText(/fixture B first candidates failed/).waitFor();
      assert.equal(await rail.locator('[data-read-state="stale"]').count(), 0, "Retaining chat-a does not make a first B read successful");
      assert.equal((await currentState(runner, f.page)).id, "chat-a"); assert.deepEqual(writes(f, before), []);
    } finally { gate.release(); await refreshing; await f.close(); }
  });

  await runner.test("WebUI console candidate empty success survives a held object-directory revalidation before its explicit failed reread", async () => {
    const f = await runner.fixture(); const initialGate = deferred(); const directoryGate = deferred(); const candidateGate = deferred();
    type Outcome = { ok: true } | { ok: false; error: unknown };
    let directory: Promise<Outcome> | undefined; let refreshing: Promise<Outcome> | undefined;
    try {
      await runner.configureBrowsingScopes(f);
      // 有界只读轨迹；不刷新、不改选择，仅保留失败前真实目录/候选状态顺序及写回栈。
      await f.page.evaluate(async (url) => {
        const { useOperationScope, operationContext } = await import(url) as typeof import("../../webui/src/operationContext");
        const trace: unknown[] = []; const root = window as Window & { __EXM_REGRESSION_TRACE__?: unknown[] }; root.__EXM_REGRESSION_TRACE__ = trace;
        operationContext.subscribe(() => {
          const { target, status, revision } = operationContext.getState();
          trace.push({ event: "directory/selection", target: target?.id, status, revision, scope: { ...useOperationScope.getState() }, stack: new Error().stack?.split("\n").slice(1, 8) });
          if (trace.length > 48) trace.shift();
        });
        useOperationScope.subscribe(() => {
          const { target, status, revision } = operationContext.getState();
          trace.push({ event: "candidate", target: target?.id, status, revision, scope: { ...useOperationScope.getState() }, stack: new Error().stack?.split("\n").slice(1, 8) });
          if (trace.length > 48) trace.shift();
        });
      }, `${new URL(f.page.url()).origin}/src/operationContext.ts`);
      let initialReads = 0;
      f.state.overrides.set("/sessions", async (request, fulfill) => {
        const target = new URL(request.request().url()).searchParams.get("target");
        if (target !== "scope-empty") return fulfill(f.state.sessions.filter((item) => item.groupId === target));
        initialReads += 1; await initialGate.promise; return fulfill([]);
      });
      await runner.chooseOperationScope(f.page, "group:scope-empty");
      await runner.eventually(() => initialReads === 1, "The first empty candidate request is actually pending");
      const rail = f.page.locator(".chat-rail");
      await rail.locator('[data-read-state="loading"]').waitFor();
      assert.equal(await rail.locator('[data-read-state="refreshing"]').count(), 0);
      initialGate.release(); await waitForEmptyCandidateSnapshot(runner, f.page);
      assert.equal(initialReads, 1);
      let directoryEntered = false; let candidateEntered = false;
      f.state.overrides.set("/groups", async (_, fulfill) => {
        directoryEntered = true; await directoryGate.promise;
        return fulfill({ active: "scope-a", groups: ["a", "b", "empty"].map((id) => ({ id: `scope-${id}`, name: `Scope ${id.toUpperCase()}`, primary: "chief", builtin: false, createdAt: "" })) });
      });
      f.state.overrides.set("/sessions", async (request, fulfill) => {
        const target = new URL(request.request().url()).searchParams.get("target");
        if (target === "scope-empty") { candidateEntered = true; await candidateGate.promise; return fulfill({ error: "fixture candidate reread after directory revalidation failed" }, 503); }
        return fulfill(f.state.sessions.filter((item) => item.groupId === target));
      });
      const before = f.state.requests.length;
      directory = f.page.evaluate(async (url) => {
        const { refreshOperationDirectory } = await import(url) as typeof import("../../webui/src/operationContext"); await refreshOperationDirectory();
      }, `${new URL(f.page.url()).origin}/src/operationContext.ts`).then(() => ({ ok: true as const }), (error: unknown) => ({ ok: false as const, error }));
      await runner.eventually(() => directoryEntered, "The actual object-directory GET is held independently from the candidate snapshot");
      const observed = await f.page.evaluate(async (url) => {
        const { refreshOperationScope, useOperationScope, operationContext } = await import(url) as typeof import("../../webui/src/operationContext");
        const before = { ...useOperationScope.getState() }; const directory = operationContext.getState().status;
        await refreshOperationScope(); return { before, after: { ...useOperationScope.getState() }, directory };
      }, `${new URL(f.page.url()).origin}/src/operationContext.ts`);
      assert.equal(observed.directory, "loading"); assert.equal(observed.before.hasData, true, JSON.stringify(observed));
      assert.deepEqual(observed.after, observed.before, "An unrelated in-flight directory read cannot erase the already observed empty candidate success");
      assert.equal(candidateEntered, false, "No candidate GET is sent against an unvalidated directory");
      directoryGate.release(); const directoryResult = await directory; if (!directoryResult.ok) throw directoryResult.error;
      refreshing = f.page.evaluate(async (url) => {
        const { refreshOperationScope } = await import(url) as typeof import("../../webui/src/operationContext"); await refreshOperationScope();
      }, `${new URL(f.page.url()).origin}/src/operationContext.ts`).then(() => ({ ok: true as const }), (error: unknown) => ({ ok: false as const, error }));
      await runner.eventually(() => candidateEntered, "Only the later explicit candidate reread reaches its held GET");
      await rail.locator('[data-read-state="refreshing"]').waitFor();
      candidateGate.release(); const refreshResult = await refreshing; if (!refreshResult.ok) throw refreshResult.error;
      await rail.locator('[data-read-state="stale"]').getByText(/fixture candidate reread after directory revalidation failed/).waitFor();
      assert.equal(await rail.locator('[data-read-state="failed"]').count(), 0);
      assert.equal((await currentState(runner, f.page)).id, "chat-a");
      assert.equal(f.state.requests.slice(before).filter((request) => request.path === "/sessions" && request.query.target === "scope-empty").length, 1);
      assert.deepEqual(writes(f, before), []);
    } finally { initialGate.release(); directoryGate.release(); candidateGate.release(); await directory; await refreshing; await f.close(); }
  });

  await runner.test("WebUI console empty file memory without a path is still a successful snapshot on a failed reread", async () => {
    const f = await runner.fixture(); const gate = deferred();
    try {
      await runner.configureBrowsingScopes(f); f.state.overrides.set("/memory/md", (_, fulfill) => fulfill({ content: "", path: "" }));
      await route(f.page, "memory"); const pane = f.page.locator(".memory-wrap");
      await runner.eventually(async () => await pane.locator("textarea").isEnabled(), "The empty file snapshot finishes reading");
      let held = false; f.state.overrides.set("/memory/md", async (_, fulfill) => { held = true; await gate.promise; return fulfill({ error: "fixture empty file refresh failed" }, 503); });
      await pane.locator(".page-actions").getByRole("button", { name: "刷新", exact: true }).click();
      await runner.eventually(() => held, "An empty file without a reported path can be explicitly refreshed");
      await pane.locator('[data-read-state="refreshing"]').waitFor(); gate.release();
      await pane.locator('[data-read-state="stale"]').getByText(/fixture empty file refresh failed/).waitFor();
      assert.equal(await pane.locator("textarea").inputValue(), ""); assert.equal(await pane.locator("textarea").isDisabled(), true);
      assert.deepEqual(writes(f), []);
    } finally { gate.release(); await f.close(); }
  });

  await runner.test("WebUI console structured memory explicitly filters original group members and never borrows a new default 390px", async () => {
    const f = await runner.fixture(false, { width: 390, height: 844 });
    try {
      await runner.configureBrowsingScopes(f); await enableMemory(f);
      const entries = [memoryEntry("group-a"), { ...memoryEntry("member-a"), agentId: "reviewer" }]; seedMemory(f, entries);
      await route(f.page, "memory"); const pane = f.page.locator(".memory-wrap"); const records = pane.locator(".memory-entries-card");
      await records.getByText(entries[0].title, { exact: true }).waitFor(); await records.getByText(entries[1].title, { exact: true }).waitFor();
      const summary = records.locator(".ant-table-row").filter({ hasText: entries[1].title }).locator("details > summary"); await summary.focus(); await summary.press("Enter");
      assert.equal(await records.locator("details[open] .page-full-text").innerText(), entries[1].body);
      await records.getByRole("combobox", { name: "个体范围：", exact: true }).click();
      await f.page.locator(".ant-select-dropdown:visible").getByText("Member reviewer (reviewer)", { exact: true }).click();
      await runner.eventually(async () => await records.locator(".ant-table-row").count() === 1, "Only the explicit original member filter is applied");
      assert.equal(await records.getByText(entries[0].title, { exact: true }).count(), 0);
      const before = f.state.requests.length; await chooseVisibleDefault(runner, f.page, "group:scope-b");
      await records.getByText(entries[1].title, { exact: true }).waitFor(); await pane.locator('[data-scope="bound"]').getByText(/scope-a/).waitFor();
      f.state.overrides.set("/memory", (_, fulfill) => fulfill({ error: "fixture original member refresh failed" }, 503));
      await pane.locator(".memory-search-card .ant-card-extra").getByRole("button", { name: "刷新", exact: true }).click();
      await pane.locator('[data-read-state="stale"]').getByText(/fixture original member refresh failed/).waitFor(); await records.getByText(entries[1].title, { exact: true }).waitFor();
      assert.ok(f.state.requests.slice(before).filter((request) => request.path === "/memory").every((request) => request.query.target === "scope-a" && request.query.agent === "reviewer"));
      assert.equal(await pane.locator(".memory-graph-node").count(), 0, "The source-only response cannot invent graph entities from entries");
      await chooseVisibleDefault(runner, f.page, "single:unused");
      f.state.overrides.set("/memory", (request, fulfill) => fulfill(new URL(request.request().url()).searchParams.get("target") === "single:unused" ? [] : entries));
      await f.page.getByRole("button", { name: "使用当前默认", exact: true }).click();
      await pane.locator('[data-scope="bound"]').getByText(/single:unused/).waitFor();
      await records.getByText("记忆库为空：执行任务或手动添加后写入", { exact: true }).waitFor();
      assert.ok(f.state.requests.some((request) => request.path === "/memory" && request.query.target === "single:unused" && !request.query.agent));
      assert.deepEqual(writes(f), []); assert.equal((await currentState(runner, f.page)).id, "chat-a");
      assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1), false); await f.screenshot("console-memory-original-member-and-single-390");
    } finally { await f.close(); }
  });

  await runner.test("WebUI console successful empty memory search remains stale on failure and a new query resets that fact", async () => {
    const f = await runner.fixture(); const gate = deferred();
    try {
      await runner.configureBrowsingScopes(f); await enableMemory(f); seedMemory(f, []);
      f.state.overrides.set("/memory/search", (_, fulfill) => fulfill({ query: "same", hits: [] }));
      await route(f.page, "memory"); const card = f.page.locator(".memory-search-card");
      const input = card.getByRole("textbox", { name: "输入关键词（支持中文，按二元切分匹配）", exact: true });
      await input.fill("same"); await input.press("Enter"); await card.locator(".memory-hits").getByText("无命中", { exact: true }).waitFor();
      let held = false; f.state.overrides.set("/memory/search", async (_, fulfill) => { held = true; await gate.promise; return fulfill({ error: "fixture search unavailable" }, 503); });
      await input.press("Enter"); await runner.eventually(() => held, "The same successful empty search is reread");
      await card.locator('[data-read-state="refreshing"]').waitFor(); gate.release();
      await card.locator('[data-read-state="stale"]').getByText(/fixture search unavailable/).waitFor();
      await input.fill("different"); await input.press("Enter");
      await card.locator('[data-read-state="failed"]').getByText(/fixture search unavailable/).waitFor();
      assert.equal(await card.locator(".memory-hits").count(), 0, "A different query cannot inherit a prior empty success");
      assert.ok(writes(f).every((request) => request.path === "/memory/search" && request.method === "POST"
        && request.query.target === "scope-a" && (request.body as { limit: number }).limit === 8));
    } finally { gate.release(); await f.close(); }
  });

  await runner.test("WebUI console file refresh failure keeps unsaved draft protection on the error retry action", async () => {
    const f = await runner.fixture();
    try {
      await runner.configureBrowsingScopes(f); await route(f.page, "memory");
      const pane = f.page.locator(".memory-wrap"); const editor = pane.locator("textarea");
      await runner.eventually(async () => await editor.isEnabled(), "The original file snapshot is editable");
      await editor.fill("Unsent original A file draft");
      f.state.overrides.set("/memory/md", (_, fulfill) => fulfill({ error: "fixture file refresh unknown" }, 503));
      await pane.locator(".page-actions").getByRole("button", { name: "刷新", exact: true }).click();
      await f.page.getByRole("button", { name: "放弃修改", exact: true }).click();
      await pane.locator('[data-read-state="stale"]').getByText(/fixture file refresh unknown/).waitFor();
      assert.equal(await editor.inputValue(), "Unsent original A file draft");
      f.state.overrides.set("/memory/md", (_, fulfill) => fulfill({ content: "Fresh original A file", path: "/fixture/scope-a/MEMORY.md" }));
      const before = f.state.requests.length;
      await pane.locator('[data-read-state="stale"]').getByRole("button", { name: "刷新", exact: true }).click();
      await f.page.getByRole("button", { name: "继续编辑", exact: true }).click();
      assert.equal(await editor.inputValue(), "Unsent original A file draft");
      assert.equal(f.state.requests.slice(before).filter((request) => request.path === "/memory/md").length, 0);
      await pane.locator('[data-read-state="stale"]').getByRole("button", { name: "刷新", exact: true }).click();
      await f.page.getByRole("button", { name: "放弃修改", exact: true }).click();
      await runner.eventually(async () => await editor.isEnabled() && await editor.inputValue() === "Fresh original A file", "Only the explicitly confirmed successful snapshot replaces the old draft");
      assert.deepEqual(writes(f), []);
    } finally { await f.close(); }
  });

  for (const kind of ["memory", "skill"] as const) for (const empty of [false, true]) {
    await runner.test(`WebUI console ${kind} ${empty ? "empty" : "populated"} version snapshot survives same-object reread failure and never leaks into another object`, async () => {
      const f = await runner.fixture(); const gate = deferred();
      try {
        await runner.configureBrowsingScopes(f);
        const entries = [memoryEntry("history-a", "Original history A"), memoryEntry("history-b", "Original history B")];
        const skills: SkillDef[] = ["a", "b"].map((id) => ({ id: `history-${id}`, name: `Original history ${id.toUpperCase()}`, description: "Fixture only", instructions: "Original instructions", triggers: [], agents: [], createdAt: "", version: 2 }));
        const versions: (MemoryHistoryRow | SkillHistoryRow)[] = empty ? [] : kind === "memory" ? [
          { version: 1, title: "Retained original version A", body: "Original version body A", kind: "fact", tags: [], change: "created", changedAt: "" },
        ] : [{ version: 1, name: "Retained original version A", description: "Fixture version", instructions: "Original version instructions", source: "manual", visibility: null,
          agents: [], triggers: [], requiredTools: [], dependencies: [], createdAt: "", updatedAt: "" }];
        if (kind === "memory") { await enableMemory(f); seedMemory(f, entries); }
        else f.state.overrides.set("/skills", (_, fulfill) => fulfill(skills));
        const base = kind === "memory" ? "/memory" : "/skills";
        f.state.overrides.set(`${base}/history-a/versions`, (_, fulfill) => fulfill({ id: "history-a", versions, current: empty ? null : 2, forgotten: false, deleted: false }));
        f.state.overrides.set(`${base}/history-b/versions`, (_, fulfill) => fulfill({ error: "fixture B history failed" }, 503));
        await route(f.page, kind === "memory" ? "memory" : "skills");
        const entry = (name: string) => f.page.locator(kind === "memory" ? ".memory-entries-card .ant-table-row" : ".skill-card").filter({ hasText: name });
        const history = (name: string) => entry(name).getByRole("button", { name: /版本历史/ });
        await history("Original history A").click(); let dialog = f.page.getByRole("dialog", { name: /版本历史/ });
        if (empty) await dialog.getByText("没有版本记录", { exact: true }).waitFor();
        else await dialog.getByText("Retained original version A", { exact: true }).waitFor();
        let held = false; f.state.overrides.set(`${base}/history-a/versions`, async (_, fulfill) => { held = true; await gate.promise; return fulfill({ error: "fixture A history refresh failed" }, 503); });
        await dialog.locator(".page-toolbar").getByRole("button", { name: "刷新", exact: true }).click();
        await runner.eventually(() => held, "The original version snapshot is refreshed while retained");
        await dialog.locator('[data-read-state="refreshing"]').waitFor();
        if (!empty) await dialog.getByText("Retained original version A", { exact: true }).waitFor();
        gate.release(); await dialog.locator('[data-read-state="stale"]').getByText(/fixture A history refresh failed/).waitFor();
        if (!empty) {
          await dialog.getByText("Retained original version A", { exact: true }).waitFor();
          assert.equal(await dialog.getByRole("button", { name: /回滚/ }).isDisabled(), true, "Stale read evidence cannot enable a rollback");
        }
        await dialog.locator(".ant-modal-close").click(); await dialog.waitFor({ state: "hidden" });
        await history("Original history B").click(); dialog = f.page.getByRole("dialog", { name: /版本历史/ });
        await dialog.locator('[data-read-state="failed"]').getByText(/fixture B history failed/).waitFor();
        assert.equal(await dialog.getByText("Retained original version A", { exact: true }).count(), 0);
        assert.equal(await dialog.locator('[data-read-state="stale"]').count(), 0); assert.deepEqual(writes(f), []);
      } finally { gate.release(); await f.close(); }
    });
  }
}
