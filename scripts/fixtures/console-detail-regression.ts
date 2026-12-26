/** 原控制台任务的专用交互回归；复用真实App及隔离REST/WS runner，不读真实凭据。 */
import assert from "node:assert/strict";
import type { Page, Route } from "playwright-core";
import type { ChatMessage, Session } from "../../client/src/types";
import type { PluginDetail, PluginIndexEntry, SkillDef } from "../../client/src/api/core";
import { KEY_MASK } from "../../client/src/api/core";
import { nonAuthenticationWrites } from "./request-oracle";
import { settledModal } from "./settled-modal";

type Handler = (route: Route, fulfill: (body: unknown, status?: number) => Promise<void>) => void | Promise<void>;
export interface ConsoleFixture {
  page: Page;
  errors: string[];
  state: {
    sessions: Session[]; messages: Record<string, ChatMessage[]>; overrides: Map<string, Handler>;
    requests: { path: string; method: string; body: unknown; query: Record<string, string> }[];
  };
  close(): Promise<void>;
  screenshot(name: string): Promise<void>;
  newTab(): Promise<Page>;
}
export interface ConsoleRunner {
  fixture(desktop?: boolean, viewport?: { width: number; height: number }): Promise<ConsoleFixture>;
  test(name: string, run: () => Promise<void>): Promise<void>;
  eventually(check: () => boolean | Promise<boolean>, note: string): Promise<void>;
  storeUrl(page: Page): string;
  configureBrowsingScopes(fixture: ConsoleFixture): Promise<void>;
  chooseOperationScope(page: Page, key: string): Promise<void>;
}
const frames = (page: Page) => page.evaluate(() => new Promise<void>((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
// 模态框打开时模拟另一来源更新默认；不伪装成穿过遮罩的物理点击。
export async function changeDefault(page: Page, id: string) {
  await page.evaluate(async ({ url, id }) => {
    const { operationContext } = await import(url) as typeof import("../../webui/src/operationContext");
    const target = operationContext.getState().directory.find((item) => item.kind === "group" && item.id === id);
    if (!target || !operationContext.getState().select(target)) throw new Error("Missing fixture group");
  }, { url: `${new URL(page.url()).origin}/src/operationContext.ts`, id });
  await page.locator(".operation-target-trigger strong").getByText(id === "scope-a" ? "Scope A" : "Scope B", { exact: true }).waitFor();
}

function seedPlugins(f: ConsoleFixture) {
  const longError = `Fixture plugin error ${"unbroken-long-error-path-".repeat(28)} END-OF-PLUGIN-ERROR`;
  const plugin = (id: string): PluginDetail => ({ id, name: `Plugin ${id}`, version: "1.0.0", description: "Fixture only",
    form: "declarative", enabled: false, error: longError, health: "degraded", credentialsConfigured: true,
    capabilities: { tools: 0, watch: false, resources: 0, process: false },
    manifest: { channel: { credentials: [{ key: "token", label: "Fixture token", sensitive: true }, { key: "unchanged", label: "Fixture untouched", sensitive: true }] } } });
  const plugins = [plugin("plugin-a"), plugin("plugin-b")];
  f.state.overrides.set("/plugins", (_, fulfill) => fulfill({ plugins }));
  const entry: PluginIndexEntry = { id: "install-a", name: "Install A", description: "Fixture catalog only", version: "2.0.0", status: "available" };
  f.state.overrides.set("/plugins/index", (_, fulfill) => fulfill({ indexUrl: "fixture", entries: [entry] }));
  for (const item of plugins) {
    f.state.overrides.set(`/plugins/${item.id}`, (_, fulfill) => fulfill(item));
    f.state.overrides.set(`/plugins/${item.id}/credentials`, (_, fulfill) => fulfill({ id: item.id,
      credentials: { token: KEY_MASK, unchanged: KEY_MASK }, configured: true }));
  }
  return { plugins, longError };
}
export const writes = (f: ConsoleFixture, after = 0) => nonAuthenticationWrites(f.state.requests.slice(after));
async function openPlugins(f: ConsoleFixture) {
  await f.page.evaluate(() => { location.hash = "#/plugins"; });
  await f.page.locator(".plugins-pane .card-grid .ant-card").first().waitFor();
}
const pluginCard = (f: ConsoleFixture, id: string) => f.page.locator(".plugins-pane .card-grid .ant-card").filter({ hasText: `Plugin ${id}` });
export async function currentState(runner: ConsoleRunner, page: Page) {
  return page.evaluate(async (url) => {
    const { useExm } = await import(url) as typeof import("../../webui/src/store"); const state = useExm.getState();
    return { id: state.sessionId, revision: state.sessionSelectionRevision, connected: state.wsConnected,
      running: state.running, graph: state.graph?.id, ledger: state.ledger };
  }, runner.storeUrl(page));
}
export async function chooseVisibleDefault(runner: ConsoleRunner, page: Page, key: string) {
  const menu = page.getByRole("button", { name: "menu", exact: true });
  const narrow = await menu.isVisible();
  if (narrow && await menu.getAttribute("aria-expanded") !== "true") await menu.click();
  await runner.chooseOperationScope(page, key);
  if (narrow) await menu.click();
}

export async function registerConsoleDetailRegressions(runner: ConsoleRunner): Promise<void> {
  await runner.test("WebUI console palette retains its shortcut while the new default scope is loading", async () => {
    const f = await runner.fixture(); let release = () => {};
    const gate = new Promise<void>((resolve) => { release = resolve; });
    try {
      await runner.configureBrowsingScopes(f);
      let held = false;
      f.state.overrides.set("/sessions", async (route, fulfill) => {
        const target = new URL(route.request().url()).searchParams.get("target");
        if (target === "scope-b") { held = true; await gate; }
        return fulfill(f.state.sessions.filter((session) => session.groupId === target));
      });
      f.state.overrides.set("/sessions/search", (_, fulfill) => fulfill({ query: "needle", hits: [] }));
      const baseline = f.state.requests.length;
      await runner.chooseOperationScope(f.page, "group:scope-b");
      await runner.eventually(() => held, "B scope is genuinely pending before the shortcut");
      await f.page.keyboard.press("Control+k");
      const input = f.page.locator(".cmd-palette").getByRole("textbox", { name: "会话速查", exact: true });
      await input.waitFor(); assert.equal(await input.isDisabled(), true, "A pending scope may show loading but cannot query an old/default scope");
      assert.equal(f.state.requests.slice(baseline).some((item) => item.path === "/sessions/search"), false);
      release(); await runner.eventually(() => input.isEnabled(), "The same shortcut request becomes usable when B is validated");
      await input.fill("needle");
      await runner.eventually(() => f.state.requests.slice(baseline).some((item) => item.path === "/sessions/search" && item.query.target === "scope-b"), "Only B receives the explicit search");
      assert.equal(f.state.requests.slice(baseline).some((item) => item.path === "/sessions/search" && item.query.target !== "scope-b"), false);
      assert.deepEqual(nonAuthenticationWrites(f.state.requests.slice(baseline)), []);
    } finally { release(); await f.close(); }
  });

  await runner.test("WebUI console stop retains original task scope on 503 without an unhandled rejection or replay 390px", async () => {
    const f = await runner.fixture(false, { width: 390, height: 844 });
    try {
      await runner.configureBrowsingScopes(f);
      f.state.sessions.find((session) => session.id === "task-a")!.running = true;
      f.state.overrides.set("/sessions/task-a/stop", (_, fulfill) => fulfill({ error: "fixture stop unknown" }, 503));
      await f.page.evaluate(() => { location.hash = "#/tasks"; });
      await f.page.locator(".flow-item").filter({ hasText: "job-A" }).click();
      await f.page.locator(".tasks-shell .flows-thread").getByRole("button", { name: /^停\s*止$/ }).click();
      const modal = f.page.getByRole("dialog"); await modal.getByText("task-a", { exact: true }).waitFor();
      await changeDefault(f.page, "scope-b");
      await modal.getByRole("button", { name: /^停\s*止$/ }).click();
      await f.page.getByText(/fixture stop unknown/).first().waitFor(); await frames(f.page);
      assert.deepEqual(f.errors, [], "A failed stop must not escape static Modal as an unhandled rejection");
      await modal.waitFor({ state: "hidden" });
      assert.deepEqual(nonAuthenticationWrites(f.state.requests).map(({ path }) => path), ["/sessions/task-a/stop"]);
      assert.equal(f.state.sessions.find((session) => session.id === "task-a")?.running, true, "An unknown stop is not proof the run stopped");
      await f.page.locator(".flows-messages").getByText("History task-a", { exact: true }).waitFor();
    } finally { await f.close(); }
  });

  await runner.test("WebUI console sidebar deletion failure preserves its original session and draft without an unhandled rejection", async () => {
    const f = await runner.fixture();
    try {
      await runner.configureBrowsingScopes(f);
      const a = f.state.sessions.find((session) => session.id === "chat-a")!; a.running = false;
      await f.page.evaluate(async (url) => {
        const { useExm } = await import(url) as typeof import("../../webui/src/store");
        await useExm.getState().selectSession("chat-a");
      }, runner.storeUrl(f.page));
      f.state.overrides.set("/sessions/chat-a", (route, fulfill) => route.request().method() === "DELETE"
        ? fulfill({ error: "fixture delete rejected" }, 503) : fulfill(a));
      await f.page.locator(".composer-textarea").fill("Original A draft survives failed delete");
      await f.page.locator(".session-row").filter({ hasText: "Direct A" }).getByRole("button", { name: "会话操作", exact: true }).click();
      await f.page.getByRole("menuitem", { name: /删除/ }).click();
      const modal = f.page.getByRole("dialog");
      await changeDefault(f.page, "scope-b");
      await settledModal(modal).locator(".ant-modal-confirm-btns .ant-btn-primary").click();
      await f.page.getByText(/fixture delete rejected/).first().waitFor(); await frames(f.page);
      assert.deepEqual(f.errors, [], "A failed sidebar delete must be handled by its original confirmation owner");
      await modal.waitFor({ state: "hidden" });
      assert.equal(await f.page.locator(".composer-textarea").inputValue(), "Original A draft survives failed delete");
      await f.page.locator(".session-row").filter({ hasText: "Direct A" }).waitFor();
      assert.deepEqual(nonAuthenticationWrites(f.state.requests).map(({ path }) => path), ["/sessions/chat-a"]);
      assert.ok(f.state.sessions.some((session) => session.id === "chat-a"));
    } finally { await f.close(); }
  });

  await runner.test("WebUI console plugin credentials keep masked fields and failed original drafts across default changes 390px", async () => {
    const f = await runner.fixture(false, { width: 390, height: 844 });
    try {
      await runner.configureBrowsingScopes(f); const { longError } = seedPlugins(f);
      await openPlugins(f);
      const card = pluginCard(f, "plugin-a");
      const detailToggle = card.locator("details > summary"); await detailToggle.focus(); await detailToggle.press("Enter");
      assert.equal(await card.locator("details[open] .page-full-text").innerText(), longError, "The complete long error is keyboard-readable");
      await card.getByRole("button", { name: /^详\s*情$/ }).click();
      const drawer = f.page.locator(".ant-drawer-content-wrapper:visible");
      const token = drawer.getByLabel("Fixture token", { exact: true }); await token.waitFor();
      assert.equal(await token.inputValue(), ""); assert.equal(await token.getAttribute("type"), "password");
      assert.equal(await token.getAttribute("placeholder"), "已配置（留空 = 沿用）");
      await token.fill("fixture-new-value"); const baseline = f.state.requests.length;
      await changeDefault(f.page, "scope-b");
      assert.equal(await token.inputValue(), "fixture-new-value"); assert.deepEqual(writes(f, baseline), []);
      await drawer.locator(".ant-drawer-close").click();
      await f.page.getByRole("button", { name: "继续编辑", exact: true }).click();
      assert.equal(await token.inputValue(), "fixture-new-value");
      let attempts = 0;
      f.state.overrides.set("/plugins/plugin-a/credentials", (route, fulfill) => {
        if (route.request().method() === "PUT") { attempts += 1; return fulfill({ error: "fixture credential save failed" }, 503); }
        return fulfill({ id: "plugin-a", credentials: { token: KEY_MASK, unchanged: KEY_MASK }, configured: true });
      });
      const save = drawer.getByRole("button", { name: "保存凭据", exact: true }); await save.click();
      await drawer.getByRole("alert").getByText(/fixture credential save failed/).waitFor();
      assert.equal(await token.inputValue(), "fixture-new-value"); assert.equal(attempts, 1);
      const expected = { credentials: { token: "fixture-new-value", unchanged: KEY_MASK } };
      assert.deepEqual(writes(f, baseline).map(({ path, method, body }) => ({ path, method, body })), [{ path: "/plugins/plugin-a/credentials", method: "PUT", body: expected }]);
      await f.screenshot("console-plugin-failed-original-draft-390");
      assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1), false);
      f.state.overrides.set("/plugins/plugin-a/credentials", (route, fulfill) => {
        assert.equal(route.request().method(), "PUT"); attempts += 1; return fulfill({ id: "plugin-a", saved: true });
      });
      await save.click(); await drawer.waitFor({ state: "hidden" }); assert.equal(attempts, 2, "Only an explicit save retries the retained A draft");
      assert.ok(writes(f, baseline).every((item) => item.path === "/plugins/plugin-a/credentials" && JSON.stringify(item.body) === JSON.stringify(expected)));
    } finally { await f.close(); }
  });

  await runner.test("WebUI console plugin failed credential reads never write an empty form and late A details cannot replace B", async () => {
    const f = await runner.fixture(); let release = () => {};
    const gate = new Promise<void>((resolve) => { release = resolve; });
    try {
      await runner.configureBrowsingScopes(f); const { plugins } = seedPlugins(f); await openPlugins(f);
      f.state.overrides.set("/plugins/plugin-a/credentials", (_, fulfill) => fulfill({ error: "fixture credentials unavailable" }, 503));
      const baseline = f.state.requests.length;
      await pluginCard(f, "plugin-a").getByRole("button", { name: /^详\s*情$/ }).click();
      const drawer = f.page.locator(".ant-drawer-content-wrapper:visible");
      await drawer.getByRole("alert").getByText(/fixture credentials unavailable/).waitFor();
      assert.equal(await drawer.getByRole("button", { name: "保存凭据", exact: true }).count(), 0, "A first failed credential read has no writable empty form");
      await drawer.locator(".ant-drawer-close").click(); await drawer.waitFor({ state: "hidden" });
      let held = false;
      f.state.overrides.set("/plugins/plugin-a", async (_, fulfill) => { held = true; await gate; return fulfill(plugins[0]); });
      f.state.overrides.set("/plugins/plugin-a/credentials", (_, fulfill) => fulfill({ id: "plugin-a", credentials: { token: KEY_MASK }, configured: true }));
      await pluginCard(f, "plugin-a").getByRole("button", { name: /^详\s*情$/ }).click();
      await runner.eventually(() => held, "The original A detail is held");
      await drawer.locator(".ant-drawer-close").click(); await drawer.waitFor({ state: "hidden" });
      await pluginCard(f, "plugin-b").getByRole("button", { name: /^详\s*情$/ }).click();
      await drawer.getByLabel("Fixture token", { exact: true }).waitFor();
      const returned = f.page.waitForResponse((response) => new URL(response.url()).pathname === "/api/plugins/plugin-a");
      release(); await (await returned).finished(); await frames(f.page);
      assert.equal(await drawer.locator('[data-scope="bound"] .page-scope-value').innerText(), "plugin-b");
      await drawer.locator(".ant-drawer-title").getByText("Plugin plugin-b", { exact: true }).waitFor();
      assert.deepEqual(writes(f, baseline), []);
    } finally { release(); await f.close(); }
  });

  await runner.test("WebUI console plugin credential save keeps its accessible action during actual loading without duplicate sends 390px", async () => {
    const f = await runner.fixture(false, { width: 390, height: 844 }); let release = () => {};
    const gate = new Promise<void>((resolve) => { release = resolve; });
    try {
      await runner.configureBrowsingScopes(f); seedPlugins(f); await openPlugins(f);
      await pluginCard(f, "plugin-a").getByRole("button", { name: /^详\s*情$/ }).click();
      const drawer = f.page.locator(".ant-drawer-content-wrapper:visible"); const token = drawer.getByLabel("Fixture token", { exact: true });
      await token.fill("fixture-accessible-draft"); const baseline = f.state.requests.length; let attempts = 0;
      f.state.overrides.set("/plugins/plugin-a/credentials", async (route, fulfill) => {
        assert.equal(route.request().method(), "PUT"); attempts += 1;
        assert.deepEqual(route.request().postDataJSON(), { credentials: { token: "fixture-accessible-draft", unchanged: KEY_MASK } });
        await gate; return fulfill({ error: "fixture accessible save failed" }, 503);
      });
      const save = drawer.getByRole("button", { name: "保存凭据", exact: true }); await save.focus(); await save.press("Enter");
      await runner.eventually(() => attempts === 1, "The actual credential save is held before its response");
      await save.getByRole("img", { name: "loading", exact: true }).waitFor();
      assert.equal(await save.getAttribute("aria-busy"), "true");
      assert.ok((await save.ariaSnapshot()).startsWith('- button "保存凭据"'), "The real loading decoration cannot replace the action's accessible name");
      await save.press("Enter"); await frames(f.page); assert.equal(attempts, 1, "Repeated keyboard activation while the original request is pending never sends twice");
      assert.equal(await token.isDisabled(), true); await changeDefault(f.page, "scope-b");
      release(); await drawer.getByRole("alert").getByText(/fixture accessible save failed/).waitFor();
      await runner.eventually(async () => await save.getAttribute("aria-busy") === "false" && await token.isEnabled(), "The original pending save really settles before another action is allowed");
      assert.equal(await token.inputValue(), "fixture-accessible-draft"); assert.equal(await save.getAttribute("aria-label"), "保存凭据");
      assert.deepEqual(writes(f, baseline).map(({ path, method }) => ({ path, method })), [{ path: "/plugins/plugin-a/credentials", method: "PUT" }]);
      assert.equal(attempts, 1); await f.screenshot("console-plugin-stable-save-action-390");
    } finally { release(); await f.close(); }
  });

  await runner.test("WebUI console plugin installation confirmation stays instance-scoped and sends its original catalog source once", async () => {
    const f = await runner.fixture();
    try {
      await runner.configureBrowsingScopes(f); seedPlugins(f); await openPlugins(f);
      f.state.overrides.set("/plugins/install", (_, fulfill) => fulfill({ id: "install-a", version: "2.0.0", updated: false }));
      const baseline = f.state.requests.length;
      const install = f.page.locator(".plugins-pane .ant-table-row").filter({ hasText: "install-a" }).getByRole("button", { name: /^安\s*装$/ });
      await install.focus(); await install.press("Enter");
      let confirm = f.page.locator(".ant-popconfirm:visible"); await confirm.getByText("install-a · 2.0.0", { exact: true }).waitFor();
      assert.deepEqual(writes(f, baseline), []);
      await confirm.getByRole("button", { name: /^取\s*消$/ }).click(); await confirm.waitFor({ state: "hidden" });
      await install.press("Enter"); confirm = f.page.locator(".ant-popconfirm:visible");
      await changeDefault(f.page, "scope-b"); assert.deepEqual(writes(f, baseline), []);
      await confirm.getByRole("button", { name: /^确\s*定$/ }).click();
      await runner.eventually(() => writes(f, baseline).length === 1, "One explicit catalog install is sent");
      assert.deepEqual(writes(f, baseline).map(({ path, method, body }) => ({ path, method, body })), [
        { path: "/plugins/install", method: "POST", body: { source: "install-a", overwrite: false } },
      ]);
      assert.equal((await currentState(runner, f.page)).id, "chat-a");
    } finally { await f.close(); }
  });

  await runner.test("WebUI console automation queue preserves complete A steps and a failed draft before explicit retry", async () => {
    const f = await runner.fixture();
    try {
      await runner.configureBrowsingScopes(f);
      const list = f.state.overrides.get("/cron")!; let attempts = 0;
      f.state.overrides.set("/cron", (route, fulfill) => {
        if (route.request().method() !== "POST") return list(route, fulfill);
        attempts += 1;
        return attempts === 1 ? fulfill({ error: "fixture queue creation failed" }, 503)
          : fulfill({ id: "queue-created", ...route.request().postDataJSON(), enabled: true, createdAt: "2026-12-13T00:00:00Z" });
      });
      await f.page.evaluate(() => { location.hash = "#/automations"; });
      await f.page.getByRole("button", { name: "新建任务", exact: true }).click();
      const modal = f.page.getByRole("dialog", { name: "新建定时任务", exact: true });
      await modal.getByLabel("任务名", { exact: true }).fill("Queue frozen A");
      await modal.getByLabel("提示词（到期注入指挥体）", { exact: true }).fill("Ordered fixture steps only");
      await modal.getByText("连续任务", { exact: true }).click();
      const steps = modal.getByLabel("步骤任务 id", { exact: true });
      await steps.fill("step-first"); await steps.press("Enter"); await steps.fill("step-second"); await steps.press("Enter");
      await modal.getByLabel("任务名", { exact: true }).click();
      assert.equal(attempts, 0, "Entering queue tags must not submit the form before its explicit create action");
      const baseline = f.state.requests.length; await changeDefault(f.page, "scope-b");
      assert.deepEqual(writes(f, baseline), []);
      await modal.locator(".ant-modal-footer .ant-btn-primary").click();
      await f.page.getByText(/fixture queue creation failed/).first().waitFor(); await frames(f.page);
      assert.equal(attempts, 1); assert.equal(await modal.getByLabel("任务名", { exact: true }).inputValue(), "Queue frozen A");
      const expected = { name: "Queue frozen A", prompt: "Ordered fixture steps only", kind: "queue", steps: ["step-first", "step-second"], group: "scope-a", notifyChannels: [] };
      assert.deepEqual(writes(f, baseline).map(({ path, body }) => ({ path, body })), [{ path: "/cron", body: expected }]);
      await modal.locator(".ant-modal-footer .ant-btn-primary").click(); await modal.waitFor({ state: "hidden" });
      assert.equal(attempts, 2); assert.ok(writes(f, baseline).every((item) => item.path === "/cron" && JSON.stringify(item.body) === JSON.stringify(expected)));
    } finally { await f.close(); }
  });

  await runner.test("WebUI console automation history stays on original job after defaults change and refresh failure", async () => {
    const f = await runner.fixture();
    try {
      await runner.configureBrowsingScopes(f);
      const run = { id: "run-a", jobId: "cron-a", jobName: "Automation A", sessionId: "task-a", startedAt: "2026-12-13T00:00:00Z",
        finishedAt: "2026-12-13T00:00:01Z", status: "failed", summary: "Original A failed run evidence" };
      f.state.overrides.set("/cron/runs", (_, fulfill) => fulfill([run]));
      await f.page.evaluate(() => { location.hash = "#/automations"; });
      await f.page.locator(".ant-table-row").filter({ hasText: "Automation A" }).getByRole("button", { name: /^记\s*录$/ }).click();
      const drawer = f.page.locator(".ant-drawer-content-wrapper:visible"); await drawer.getByText(/Original A failed run evidence/).waitFor();
      await changeDefault(f.page, "scope-b");
      await drawer.getByText(/Original A failed run evidence/).waitFor();
      await drawer.locator(".ant-drawer-close").click(); await drawer.waitFor({ state: "hidden" });
      await runner.chooseOperationScope(f.page, "group:scope-a");
      f.state.overrides.set("/cron/runs", (_, fulfill) => fulfill({ error: "fixture original runs unavailable" }, 503));
      await f.page.locator(".ant-table-row").filter({ hasText: "Automation A" }).getByRole("button", { name: /^记\s*录$/ }).click();
      await drawer.getByRole("alert").getByText(/fixture original runs unavailable/).waitFor();
      assert.equal(await drawer.locator('[data-read-state="stale"]').count(), 1, "A failed reread of the same job keeps its previous records as stale");
      await drawer.getByText(/Original A failed run evidence/).waitFor();
      const baseline = f.state.requests.length; await changeDefault(f.page, "scope-b");
      f.state.overrides.set("/cron/runs", (_, fulfill) => fulfill([run]));
      await drawer.getByRole("button", { name: "刷新", exact: true }).click();
      await drawer.getByText(/Original A failed run evidence/).waitFor();
      const requests = f.state.requests.slice(baseline).filter((item) => item.path === "/cron/runs");
      assert.equal(requests.length, 1); assert.deepEqual(requests[0].query, { job: "cron-a", limit: "30" });
      assert.ok(f.state.requests.filter((item) => item.path === "/cron/runs").every((item) => item.query.job === "cron-a" && !item.query.target));
      assert.deepEqual(writes(f), []);
    } finally { await f.close(); }
  });

  for (const viewport of [{ width: 1440, height: 900 }, { width: 390, height: 844 }, { width: 420, height: 480 }]) {
    await runner.test(`WebUI console DAG keyboard node details and local zoom retain the original graph ${viewport.width}x${viewport.height}`, async () => {
      const f = await runner.fixture(false, viewport);
      try {
        await runner.configureBrowsingScopes(f);
        const long = `node-a-${"long-identifier-".repeat(22)}`;
        const graph = { id: "graph-original-a", sessionId: "chat-a", status: "blocked", createdAt: "2026-12-13T00:00:00Z", nodes: [
          { id: long, sessionId: "chat-a", graphId: "graph-original-a", title: "Original blocked node A", agentIdentifier: "chief", objective: `Objective ${long}`,
            acceptance: [`Acceptance ${long}`], priority: "normal", dependsOn: [], status: "blocked", retryCount: 0, createdAt: "2026-12-13T00:00:00Z" },
        ] };
        f.state.overrides.set("/sessions/chat-a/graph", (_, fulfill) => fulfill(graph));
        await f.page.evaluate(async (url) => { const { useExm } = await import(url) as typeof import("../../webui/src/store"); await useExm.getState().selectSession("chat-a"); }, runner.storeUrl(f.page));
        await f.page.evaluate(() => { location.hash = "#/graph"; });
        const pane = f.page.locator(".graph-pane"); await pane.locator(".graph-node").waitFor();
        const before = await currentState(runner, f.page); const baseline = f.state.requests.length;
        await chooseVisibleDefault(runner, f.page, "group:scope-b");
        const source = pane.locator(".graph-node-list > summary");
        if (viewport.width > 860) { await source.focus(); await source.press("Enter"); }
        const node = pane.locator(".graph-node-list button"); await node.focus(); await node.press("Enter");
        const drawer = f.page.locator(".ant-drawer-content-wrapper:visible");
        await drawer.getByText(`Objective ${long}`, { exact: true }).waitFor();
        await drawer.getByText(`Acceptance ${long}`, { exact: true }).waitFor();
        assert.ok((await drawer.locator(".ant-drawer-title").innerText()).includes(long));
        await f.page.keyboard.press("Escape"); await drawer.waitFor({ state: "hidden" });
        const zoom = pane.getByRole("group", { name: "编排图缩放", exact: true });
        const width = await pane.locator("svg.graph-svg").evaluate((element) => element.style.width);
        await zoom.getByRole("button", { name: "+", exact: true }).focus(); await f.page.keyboard.press("Enter");
        await zoom.getByRole("button", { name: "125%", exact: true }).waitFor();
        assert.notEqual(await pane.locator("svg.graph-svg").evaluate((element) => element.style.width), width);
        const after = await currentState(runner, f.page); assert.equal(after.id, before.id); assert.equal(after.revision, before.revision); assert.equal(after.graph, before.graph);
        assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1), false);
        assert.deepEqual(writes(f, baseline), []); await f.screenshot(`console-dag-details-${viewport.width}x${viewport.height}`);
      } finally { await f.close(); }
    });

    await runner.test(`WebUI console ledger keyboard full evidence and stale failures retain original scope ${viewport.width}x${viewport.height}`, async () => {
      const f = await runner.fixture(false, viewport);
      try {
        await runner.configureBrowsingScopes(f);
        const source = `fixture-original-evidence-${"long-source-path/".repeat(35)}END-OF-ORIGINAL-SOURCE`;
        const a = f.state.sessions.find((session) => session.id === "chat-a")!;
        a.ledger = { task: { goal: "Original A ledger goal", acceptance: ["Original A acceptance"], constraints: ["No side effects"], forbidden: ["No retarget"], priorities: [] },
          evidence: { confirmed: [{ level: "B", text: "Original A evidence", source }], gaps: [] },
          risk: { openAssertions: ["Original open assertion"], impact: ["Original impact", "Original impact"], revertPaths: [], blockers: ["Original blocker"] } };
        await f.page.evaluate(async (url) => { const { useExm } = await import(url) as typeof import("../../webui/src/store"); await useExm.getState().selectSession("chat-a"); }, runner.storeUrl(f.page));
        await f.page.evaluate(() => { location.hash = "#/ledger"; }); const pane = f.page.locator(".ledger-pane");
        for (const title of ["任务账", "证据账", "风险账"]) await pane.getByText(title, { exact: true }).waitFor();
        const summary = pane.locator(".ledger-evidence-source summary"); await summary.focus(); await summary.press("Enter");
        assert.equal(await pane.locator(".ledger-evidence-source[open] pre").innerText(), source);
        await chooseVisibleDefault(runner, f.page, "group:scope-b");
        await pane.getByText("Original A ledger goal", { exact: true }).waitFor();
        assert.equal(await pane.getByText("Original impact", { exact: true }).count(), 1);
        assert.equal((await currentState(runner, f.page)).id, "chat-a");
        f.state.overrides.set("/sessions/chat-a", (_, fulfill) => fulfill({ error: "fixture ledger refresh failed" }, 503));
        await pane.locator(".page-actions").getByRole("button", { name: /^刷\s*新$/ }).click();
        await pane.locator('[data-read-state="stale"]').getByText(/fixture ledger refresh failed/).waitFor();
        await pane.getByText("Original A ledger goal", { exact: true }).waitFor();
        assert.equal(await pane.locator(".ledger-evidence-source[open] pre").innerText(), source);
        assert.deepEqual(writes(f), []); assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1), false);
        await f.screenshot(`console-ledger-evidence-${viewport.width}x${viewport.height}`);
      } finally { await f.close(); }
    });
  }

  await runner.test("WebUI console skill full instructions dependencies and original version stay keyboard-readable without writes 390px", async () => {
    const f = await runner.fixture(false, { width: 390, height: 844 });
    try {
      await runner.configureBrowsingScopes(f);
      const full = `Fixture instructions ${"keep-complete-body-".repeat(40)} END-OF-SKILL`;
      const skill: SkillDef = { id: "skill-a", name: "Original A skill", description: "Fixture only", triggers: [], agents: [], instructions: full,
        createdAt: "2026-12-13T00:00:00Z", version: 3, requiredTools: [], dependencies: [] };
      f.state.overrides.set("/skills", (_, fulfill) => fulfill([skill]));
      const versions = Array.from({ length: 11 }, (_, index) => ({ ...skill, version: index + 1,
        instructions: full + " #" + (index + 1), requiredTools: ["fixture-tool"], dependencies: ["fixture-dependency"] }));
      f.state.overrides.set("/skills/skill-a/versions", (_, fulfill) => fulfill({ id: "skill-a", current: 11, deleted: false, versions }));
      await f.page.evaluate(() => { location.hash = "#/skills"; }); const card = f.page.locator(".skill-card"); await card.waitFor();
      const details = card.locator("details");
      for (const index of [0, 1]) { const summary = details.nth(index).locator("summary"); await summary.focus(); await summary.press("Enter"); }
      await card.getByText("未声明依赖：状态未知，不表示已具备运行环境。", { exact: true }).waitFor();
      assert.equal(await card.locator(".skill-instructions").innerText(), full);
      await chooseVisibleDefault(runner, f.page, "group:scope-b");
      const history = card.getByRole("button", { name: "版本历史", exact: true }); await history.focus(); await history.press("Enter");
      const modal = f.page.getByRole("dialog"); await modal.getByText("v11", { exact: true }).waitFor();
      assert.equal(await modal.locator(".skill-history-row").count(), 10);
      await modal.locator(".ant-pagination-next button").press("Enter");
      await modal.getByText("v1", { exact: true }).waitFor();
      const oldest = modal.locator(".skill-history-row");
      for (const summary of await oldest.locator("summary").all()) await summary.press("Enter");
      await oldest.getByText(/所需工具.*fixture-tool/).waitFor();
      await oldest.getByText(/运行依赖.*fixture-dependency/).waitFor();
      assert.equal(await oldest.locator(".skill-instructions").innerText(), versions[0].instructions);
      assert.equal(await modal.locator(".ant-modal-body").evaluate((body) => body.scrollWidth > body.clientWidth + 1), false);
      await f.screenshot("console-skill-history-body-390");
      const request = f.state.requests.find((item) => item.path === "/skills/skill-a/versions"); assert.deepEqual(request?.query, {});
      assert.deepEqual(writes(f), []); await f.page.keyboard.press("Escape"); await modal.waitFor({ state: "hidden" });
      assert.equal(await card.locator(".skill-instructions").innerText(), full);
      assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1), false);
      await f.screenshot("console-skill-full-body-390");
    } finally { await f.close(); }
  });

  await runner.test("WebUI console skill applicability uses the verified roster and searchable declarations without writes 420px", async () => {
    const f = await runner.fixture(false, { width: 420, height: 480 });
    try {
      await runner.configureBrowsingScopes(f);
      const skills: SkillDef[] = Array.from({ length: 30 }, (_, index) => ({ id: "item-" + index, name: "Skill " + index,
        description: "Fixture", triggers: [], agents: index === 0 ? [] : [index === 29 ? "unused" : "chief"],
        requiredTools: ["tool-" + index], dependencies: ["runtime-" + index], instructions: "Body " + index, createdAt: "" }));
      f.state.overrides.set("/skills", (_, fulfill) => fulfill(skills));
      await f.page.evaluate(() => { location.hash = "#/skills"; });
      const pane = f.page.locator(".skills-pane"); const cards = pane.locator(".skill-card");
      const filter = async (label: string) => {
        await pane.locator(".operation-filter .ant-select").click();
        await f.page.locator(".ant-select-dropdown:visible").getByText(label, { exact: true }).click();
      };
      await cards.last().getByText("Skill 29", { exact: true }).waitFor();
      assert.equal(await cards.count(), 30);
      const lastSummary = cards.last().locator("summary").last();
      await lastSummary.focus(); await lastSummary.press("Enter");
      await cards.last().getByText("Body 29", { exact: true }).waitFor();
      const input = pane.getByRole("textbox", { name: "搜索", exact: true });
      for (const term of ["TOOL-29", "runtime-29", "unused"]) {
        await input.fill(term);
        await runner.eventually(async () => await cards.count() === 1 && await cards.getByText("Skill 29", { exact: true }).isVisible(), "Declarations isolate the matching skill");
      }
      await input.fill("missing-fixture"); await pane.getByText(/没有匹配结果/).waitFor(); await input.fill("");
      await filter("Scope EMPTY · 智能体组 · scope-empty");
      await pane.getByText(/所选组没有成员/).waitFor(); assert.equal(await cards.count(), 0);
      await filter("Unused Agent · 独立智能体 · unused");
      await pane.locator('[data-read-state="failed"]').getByText(/返回的成员清单与所选对象不符/).waitFor();
      assert.equal(await cards.count(), 0);
      f.state.overrides.set("/agents", (request, fulfill) => {
        assert.equal(new URL(request.request().url()).searchParams.get("target"), "single:unused");
        return fulfill([{ identifier: "unused" }]);
      });
      await pane.locator('[data-read-state="failed"]').getByRole("button", { name: "刷新" }).click();
      await cards.last().getByText("Skill 29", { exact: true }).waitFor(); assert.equal(await cards.count(), 2);
      await cards.first().getByText("Skill 0", { exact: true }).waitFor();
      assert.deepEqual(writes(f), []);
      assert.equal((await currentState(runner, f.page)).id, "chat-a");
      await f.screenshot("console-skill-roster-420");
    } finally { await f.close(); }
  });

  await runner.test("WebUI console skill rollback requires matching history and blocks replay after failed reread", async () => {
    const f = await runner.fixture();
    try {
      await runner.configureBrowsingScopes(f);
      const original = { id: "removed-a", deletedAt: "2026-12-20T00:00:00Z" };
      const version = { version: 1, name: "Deleted A", agents: [], instructions: "Original body", triggers: [], requiredTools: [], dependencies: [] };
      f.state.overrides.set("/skills/deleted", (_, fulfill) => fulfill({ skills: [original] }));
      const endpoint = "/skills/removed-a/versions";
      f.state.overrides.set(endpoint, (_, fulfill) => fulfill({ id: "other-id", versions: [version], current: null, deleted: true }));
      await f.page.evaluate(() => { location.hash = "#/skills"; });
      await f.page.locator(".skills-pane").getByRole("button", { name: /版本历史/ }).click();
      const modal = f.page.getByRole("dialog");
      await modal.locator('[data-read-state="failed"]').getByText(/版本信息与当前技能不符/).waitFor();
      const rollback = modal.getByRole("button", { name: /回滚到此版本/ });
      assert.equal(await rollback.count(), 0);
      f.state.overrides.set(endpoint, (_, fulfill) => fulfill({ id: original.id, versions: [version], current: null, deleted: true }));
      await modal.locator('[data-read-state="failed"]').getByRole("button", { name: "刷新" }).click();
      await rollback.press("Enter");
      const confirm = f.page.locator(".ant-popconfirm:visible");
      await confirm.getByRole("button", { name: /^取\s*消$/ }).click(); await confirm.waitFor({ state: "hidden" });
      assert.deepEqual(writes(f), []);
      f.state.overrides.set("/skills/removed-a/rollback", (_, fulfill) => {
        f.state.overrides.set(endpoint, (_, reject) => reject({ error: "fixture history reread failed" }, 503));
        return fulfill({ id: original.id, version: 2, rolledBackTo: 1, by: "console" });
      });
      await rollback.press("Enter"); await changeDefault(f.page, "scope-b");
      await confirm.getByRole("button", { name: /^确\s*定$/ }).click();
      await modal.locator('[data-read-state="stale"]').getByText(/fixture history reread failed/).waitFor();
      assert.equal(await rollback.isDisabled(), true);
      assert.deepEqual(writes(f).map(({ path, method, body }) => ({ path, method, body })), [
        { path: "/skills/removed-a/rollback", method: "POST", body: { toVersion: 1 } },
      ]);
    } finally { await f.close(); }
  });
}
