/** 作用域与空成功快照的专用回归；沿用真实App/有界runner，不连接真实账号、模型或硬件。 */
import assert from "node:assert/strict";
import type { Page } from "playwright-core";
import type { Channel, ChannelFlow, KnowledgeEntry, LlmProfile } from "../../client/src/api/core";
import { KEY_MASK } from "../../client/src/api/core";
import type { AgentDefinition } from "../../client/src/types";
import { changeDefault, chooseVisibleDefault, currentState, writes, type ConsoleFixture, type ConsoleRunner } from "./console-detail-regression";

const settle = (page: Page) => page.evaluate(() => new Promise<void>((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
const deferred = () => {
  let release = () => {};
  const promise = new Promise<void>((resolve) => { release = resolve; });
  return { promise, release };
};
async function route(f: ConsoleFixture, name: string) {
  await f.page.evaluate((name) => { location.hash = `#/${name}`; }, name);
  await f.page.locator(`.app-shell[data-view="${name}"]`).waitFor();
}

export async function registerConsoleScopeRegressions(runner: ConsoleRunner): Promise<void> {
  for (const name of ["channels", "agents"] as const) {
    for (const firstFailure of [true, false]) {
      await runner.test(`WebUI console ${name} ${firstFailure ? "first failed read is not empty success" : "successful empty snapshot remains stale on refresh failure"}`, async () => {
        const f = await runner.fixture(); const gate = deferred();
        try {
          await runner.configureBrowsingScopes(f);
          const endpoint = name === "channels" ? "/channels" : "/singles";
          const empty = name === "channels" ? [] : { singles: [] };
          if (name === "agents") f.state.overrides.set("/groups", (_, fulfill) => fulfill({ active: "", groups: [] }));
          f.state.overrides.set(endpoint, (_, fulfill) => fulfill(firstFailure ? { error: `fixture ${name} first failure` } : empty, firstFailure ? 503 : 200));
          const before = f.state.requests.length;
          await route(f, name === "channels" ? "nexus" : "agent");
          const pane = f.page.locator(name === "channels" ? ".channels-pane" : ".agents-settings-page");
          if (firstFailure) {
            await pane.locator('[data-read-state="failed"]').getByText(new RegExp(`fixture ${name} first failure`)).waitFor();
            assert.equal(await pane.locator('[data-read-state="stale"]').count(), 0);
          } else {
            await pane.locator(".brand-empty").first().waitFor();
            let held = false;
            f.state.overrides.set(endpoint, async (_, fulfill) => { held = true; await gate.promise; return fulfill({ error: `fixture ${name} empty refresh failed` }, 503); });
            await pane.locator(".page-actions").getByRole("button", { name: /^刷\s*新$/ }).click();
            await runner.eventually(() => held, "The refresh is held after a successful empty snapshot");
            await pane.locator('[data-read-state="refreshing"]').waitFor();
            assert.equal(await pane.locator('[data-read-state="loading"]').count(), 0, "An empty successful snapshot is not first load again");
            gate.release();
            await pane.locator('[data-read-state="stale"]').getByText(new RegExp(`fixture ${name} empty refresh failed`)).waitFor();
            assert.equal(await pane.locator('[data-read-state="failed"]').count(), 0);
          }
          f.state.overrides.set(endpoint, (_, fulfill) => fulfill(empty));
          await pane.locator(".page-read-state").getByRole("button", { name: "刷新", exact: true }).click();
          await pane.locator(".page-read-state[data-read-state=failed], .page-read-state[data-read-state=stale]").waitFor({ state: "hidden" });
          await pane.locator(".brand-empty").first().waitFor();
          assert.deepEqual(writes(f, before), []);
        } finally { gate.release(); await f.close(); }
      });
    }
  }

  await runner.test("WebUI console automation empty run snapshot stays stale and another job cannot inherit it", async () => {
    const f = await runner.fixture();
    try {
      await runner.configureBrowsingScopes(f);
      f.state.overrides.set("/cron/runs", (_, fulfill) => fulfill([]));
      await route(f, "automations");
      const pane = f.page.locator(".automations-pane");
      await pane.locator(".ant-table-row").filter({ hasText: "Automation A" }).getByRole("button", { name: /^记\s*录$/ }).click();
      const drawer = f.page.locator(".ant-drawer-content-wrapper:visible"); await drawer.getByText("无运行记录", { exact: true }).waitFor();
      await drawer.locator(".ant-drawer-close").click(); await drawer.waitFor({ state: "hidden" });
      f.state.overrides.set("/cron/runs", (_, fulfill) => fulfill({ error: "fixture empty run refresh failed" }, 503));
      await pane.locator(".ant-table-row").filter({ hasText: "Automation A" }).getByRole("button", { name: /^记\s*录$/ }).click();
      await drawer.locator('[data-read-state="stale"]').getByText(/fixture empty run refresh failed/).waitFor();
      assert.equal(await drawer.locator('[data-read-state="failed"]').count(), 0);
      await drawer.locator(".ant-drawer-close").click(); await drawer.waitFor({ state: "hidden" });
      await runner.chooseOperationScope(f.page, "group:scope-b");
      await pane.locator(".ant-table-row").filter({ hasText: "Automation B" }).getByRole("button", { name: /^记\s*录$/ }).click();
      await drawer.locator('[data-read-state="failed"]').getByText(/fixture empty run refresh failed/).waitFor();
      assert.equal(await drawer.locator('[data-read-state="stale"]').count(), 0, "A's empty snapshot is not a successful B read");
      assert.deepEqual(writes(f), []);
    } finally { await f.close(); }
  });

  await runner.test("WebUI console automation HTTP200 failed run is not success and an uncertain request never replays", async () => {
    const f = await runner.fixture(); const gate = deferred();
    try {
      await runner.configureBrowsingScopes(f); await route(f, "automations");
      let calls = 0; let held = false;
      f.state.overrides.set("/cron/cron-a/run", async (_, fulfill) => {
        calls += 1; held = true; await gate.promise;
        return fulfill({ id: "failed-run", jobId: "cron-a", jobName: "Automation A", sessionId: "task-a", startedAt: "", finishedAt: "", status: "failed", summary: "Fixture run failed in its original A task" });
      });
      const pane = f.page.locator(".automations-pane");
      await pane.locator(".ant-table-row").filter({ hasText: "Automation A" }).getByRole("button", { name: /^执\s*行$/ }).click();
      await runner.eventually(() => held, "The original run request is genuinely pending");
      await runner.chooseOperationScope(f.page, "group:scope-b");
      assert.equal(calls, 1); assert.equal(await pane.locator(".cron-run-result").count(), 0, "A pending HTTP request is not a completed run");
      gate.release();
      await pane.locator(".cron-run-result.ant-alert-error").getByText(/任务 cron-a 的执行状态：failed/).waitFor();
      await pane.getByText("Fixture run failed in its original A task", { exact: true }).waitFor();
      assert.equal(await pane.locator(".cron-run-result.ant-alert-success").count(), 0);
      await runner.chooseOperationScope(f.page, "group:scope-a");
      f.state.overrides.set("/cron/cron-a/run", (_, fulfill) => { calls += 1; return fulfill({ error: "fixture run outcome unknown" }, 503); });
      await pane.locator(".ant-table-row").filter({ hasText: "Automation A" }).getByRole("button", { name: /^执\s*行$/ }).click();
      await pane.locator(".cron-run-result.ant-alert-error").getByText(/fixture run outcome unknown/).waitFor();
      await pane.getByText(/不会自动重发，请先核验/).waitFor(); await settle(f.page);
      assert.equal(calls, 2); assert.deepEqual(writes(f).map(({ path }) => path), ["/cron/cron-a/run", "/cron/cron-a/run"]);
      assert.equal((await currentState(runner, f.page)).id, "chat-a");
    } finally { gate.release(); await f.close(); }
  });

  await runner.test("WebUI console flow unread clears only on explicit open while default changes keep the original read-only stream", async () => {
    const f = await runner.fixture(false, { width: 390, height: 844 });
    try {
      await runner.configureBrowsingScopes(f);
      const flows: (ChannelFlow & { group: string })[] = ["a", "b"].map((id) => ({ id: `fixture:${id}`, channelId: "fixture", chatKey: id, displayName: `Unread Flow ${id.toUpperCase()}`,
        isGroup: true, lastMessage: "Fixture unread preview", activeSession: `flow-${id}`, group: `scope-${id}`, unread: id === "b" ? 7 : 0, createdAt: "", lastActiveAt: "" }));
      f.state.overrides.set("/channels/flows", (request, fulfill) => {
        const target = new URL(request.request().url()).searchParams.get("target");
        return fulfill(flows.filter((flow) => !target || flow.group === target));
      });
      f.state.overrides.set("/channels/flows/fixture%3Ab/read", (_, fulfill) => { flows[1].unread = 0; return fulfill({ ok: true }); });
      await route(f, "flows"); await f.page.locator(".flows-messages").getByText("History flow-a", { exact: true }).waitFor();
      await f.page.locator(".flows-back").click();
      const b = f.page.locator(".flow-item").filter({ hasText: "Unread Flow B" }); await b.locator(".flow-unread").getByText("7", { exact: true }).waitFor();
      const before = f.state.requests.length;
      await chooseVisibleDefault(runner, f.page, "group:scope-b");
      assert.deepEqual(writes(f, before), [], "A new default cannot acknowledge unread messages");
      assert.equal((await currentState(runner, f.page)).id, "flow-a");
      await b.focus(); await b.press("Enter"); await f.page.locator(".flows-messages").getByText("History flow-b", { exact: true }).waitFor();
      await runner.eventually(() => writes(f, before).length === 1, "Only explicit opening acknowledges B's unread count");
      assert.deepEqual(writes(f, before).map(({ path }) => path), ["/channels/flows/fixture%3Ab/read"]);
      assert.equal(await f.page.locator(".flows-thread textarea, .flows-thread .composer-send").count(), 0);
      await f.page.locator(".flows-back").click(); assert.equal(await b.locator(".flow-unread").count(), 0);
      await f.page.locator(".flows-refresh-trigger").click(); await b.waitFor();
      assert.equal(await b.locator(".flow-unread").count(), 0); assert.equal((await currentState(runner, f.page)).id, "flow-b");
      assert.equal(writes(f, before).length, 1); await f.screenshot("console-flow-explicit-unread-390");
    } finally { await f.close(); }
  });

  await runner.test("WebUI console event type and local-time filters keep exact source payload keyboard-readable 390px", async () => {
    const f = await runner.fixture(false, { width: 390, height: 844 });
    try {
      await runner.configureBrowsingScopes(f);
      const times = await f.page.evaluate(() => [9, 12, 18].map((hour) => new Date(2026, 11, 13, hour).toISOString()));
      const body = `Original A event payload ${"long-evidence-".repeat(55)}END-OF-EVENT`;
      const events = times.map((createdAt, index) => ({ id: `event-${index}`, sessionId: "chat-a", createdAt,
        payload: { type: index === 0 ? "fixture.before" : "fixture.selected", payload: { message: body, index } } }));
      f.state.overrides.set("/sessions/chat-a/events", (request, fulfill) => fulfill(new URL(request.request().url()).searchParams.get("limit") === "300" ? events : []));
      await route(f, "activity"); const pane = f.page.locator(".activity-pane");
      await runner.eventually(async () => await pane.locator(".event-entry").count() === 3, "All three source events are rendered before local filters");
      const before = f.state.requests.length;
      await pane.getByRole("textbox", { name: "已加载记录的类型筛选", exact: true }).fill("fixture.selected");
      await pane.getByLabel("起始时间（本地）", { exact: true }).fill("2026-12-13T11:00");
      await pane.getByLabel("结束时间（本地）", { exact: true }).fill("2026-12-13T13:00");
      await runner.eventually(async () => await pane.locator(".event-entry").count() === 1, "Type and local time apply only to the current loaded records");
      const summary = pane.locator(".event-entry > summary"); await summary.focus(); await summary.press("Enter");
      assert.deepEqual(JSON.parse(await pane.locator(".event-entry[open] pre").innerText()), events[1]);
      await pane.getByText("类型和时间仅过滤本次加载的最近 300 条记录，不代表完整历史。", { exact: true }).waitFor();
      assert.equal(f.state.requests.slice(before).filter((request) => request.path.endsWith("/events")).length, 0, "Local filters do not invent server history queries");
      await chooseVisibleDefault(runner, f.page, "group:scope-b");
      assert.deepEqual(JSON.parse(await pane.locator(".event-entry[open] pre").innerText()), events[1]);
      assert.equal((await currentState(runner, f.page)).id, "chat-a");
      f.state.overrides.set("/sessions/chat-a/events", (request, fulfill) => fulfill(new URL(request.request().url()).searchParams.get("limit") === "300" ? { error: "fixture source event refresh failed" } : [], 503));
      await pane.getByRole("button", { name: "刷新", exact: true }).first().click();
      await pane.locator('[data-read-state="stale"]').getByText(/fixture source event refresh failed/).waitFor();
      assert.deepEqual(JSON.parse(await pane.locator(".event-entry[open] pre").innerText()), events[1]);
      assert.deepEqual(writes(f, before), []); assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1), false);
      await f.screenshot("console-event-local-filter-full-payload-390");
    } finally { await f.close(); }
  });

  await runner.test("WebUI console actual tabs keep independent defaults and original drafts without cross-tab writes", async () => {
    const f = await runner.fixture();
    try {
      await runner.configureBrowsingScopes(f); await f.page.locator(".composer-textarea").fill("First tab A draft");
      const before = f.state.requests.length;
      const second = await f.newTab(); await second.goto(new URL(f.page.url()).origin, { waitUntil: "domcontentloaded" });
      await second.getByRole("button", { name: "打开所选对象会话", exact: true }).click();
      await runner.eventually(async () => {
        const state = await currentState(runner, second);
        return state.id === "chat-a" && state.connected;
      }, "The second real tab opens its own A conversation and connects its WebSocket");
      await second.locator(".composer-textarea").fill("Second tab A draft");
      await runner.chooseOperationScope(second, "group:scope-b");
      await second.locator(".operation-target-trigger strong").getByText("Scope B", { exact: true }).waitFor();
      assert.equal(await f.page.locator(".operation-target-trigger strong").innerText(), "Scope A");
      assert.equal(await f.page.locator(".composer-textarea").inputValue(), "First tab A draft");
      assert.equal(await second.locator(".composer-textarea").inputValue(), "Second tab A draft");
      await runner.chooseOperationScope(f.page, "group:scope-empty");
      assert.equal(await second.locator(".operation-target-trigger strong").innerText(), "Scope B");
      assert.equal((await currentState(runner, f.page)).id, "chat-a"); assert.equal((await currentState(runner, second)).id, "chat-a");
      await second.reload({ waitUntil: "domcontentloaded" });
      await second.locator('.operation-selector[data-availability="available"]').waitFor();
      assert.equal(await second.locator(".operation-target-trigger strong").innerText(), "Scope B", "Only the second tab restores B after its reload");
      assert.equal((await currentState(runner, f.page)).connected, true, "Reloading the second tab preserves the original connection");
      assert.equal(await f.page.locator(".operation-target-trigger strong").innerText(), "Scope EMPTY");
      assert.equal(await f.page.locator(".composer-textarea").inputValue(), "First tab A draft");
      assert.deepEqual(writes(f, before), []);
    } finally { await f.close(); }
  });

  await runner.test("WebUI console group empty member snapshot is stale after refresh failure instead of a first failure", async () => {
    const f = await runner.fixture(); const gate = deferred();
    try {
      await runner.configureBrowsingScopes(f);
      f.state.overrides.set("/groups/scope-a/agents", (_, fulfill) => fulfill([]));
      f.state.overrides.set("/groups/scope-a/overview", (_, fulfill) => fulfill({ agents: 0, sessions: 0, playbooks: 0, memory: {}, agentStats: [] }));
      await route(f, "agent");
      await f.page.locator("#directory-group-scope-a").getByRole("button", { name: /管理成员/ }).click();
      const pane = f.page.locator(".group-settings-page"); await pane.locator(".brand-empty").waitFor();
      let held = false;
      f.state.overrides.set("/groups/scope-a/agents", async (_, fulfill) => { held = true; await gate.promise; return fulfill({ error: "fixture member reread failed" }, 503); });
      await pane.locator(".page-actions").getByRole("button", { name: "刷新", exact: true }).click();
      await runner.eventually(() => held, "The empty member snapshot is refreshed explicitly");
      await pane.locator('[data-read-state="refreshing"]').waitFor(); gate.release();
      await pane.locator('[data-read-state="stale"]').getByText(/fixture member reread failed/).waitFor();
      assert.equal(await pane.locator('[data-read-state="failed"]').count(), 0); assert.equal(await pane.locator(".group-member-row").count(), 0);
      await pane.locator('[data-scope="bound"]').getByText(/group:scope-a/).waitFor(); assert.deepEqual(writes(f), []);
    } finally { gate.release(); await f.close(); }
  });

  await runner.test("WebUI console located group and explicit member search keep unsaved original member settings across defaults", async () => {
    const f = await runner.fixture();
    try {
      await runner.configureBrowsingScopes(f);
      const member: AgentDefinition = { id: "fixture-reviewer-a", identifier: "reviewer", name: "Original reviewer A", domain: "fixture", tier: "unit", description: "Original A review duties", whenToCall: "Fixture review only", capabilities: [], tools: [] };
      f.state.overrides.set("/groups/scope-a/agents", (_, fulfill) => fulfill([member]));
      f.state.overrides.set("/groups/scope-a/overview", (_, fulfill) => fulfill({ agents: 1, sessions: 1, playbooks: 0, memory: {}, agentStats: [] }));
      f.state.overrides.set("/groups/scope-a/agents/reviewer/prompt", (_, fulfill) => fulfill({ prompt: "Original A prompt" }));
      f.state.overrides.set("/agents/reviewer/persona", (_, fulfill) => fulfill({ identifier: "reviewer", persona: "Fixture reviewer", custom: false }));
      await route(f, "agent"); const directory = f.page.locator(".agents-settings-page");
      await directory.getByRole("button", { name: "定位此对象", exact: true }).click();
      assert.equal(await directory.locator(".agent-directory-card").count(), 1);
      await directory.locator("#directory-group-scope-a").getByRole("button", { name: /管理成员/ }).click();
      const group = f.page.locator(".group-settings-page");
      await group.getByRole("textbox", { name: "搜索成员名称、职责或标识…", exact: true }).fill("reviewer");
      await group.locator(".group-member-row h4").filter({ hasText: "Original reviewer A" }).waitFor();
      assert.equal(await group.locator(".group-member-row code").innerText(), "reviewer");
      assert.equal(await group.locator(".group-primary-card").count(), 0, "No missing primary is invented from the first member");
      await group.locator(".group-member-row").getByRole("button", { name: /配置智能体/ }).click();
      const dialog = f.page.locator(".settings-dialog");
      await dialog.getByRole("textbox", { name: "名称", exact: true }).fill("Unsaved reviewer A");
      const before = f.state.requests.length; await changeDefault(f.page, "scope-b");
      assert.equal(await dialog.getByRole("textbox", { name: "名称", exact: true }).inputValue(), "Unsaved reviewer A");
      await dialog.locator(".settings-dialog-title").getByText(/Scope A \/ reviewer/).waitFor();
      await dialog.locator(".ant-modal-close").click(); await f.page.getByRole("button", { name: "继续编辑", exact: true }).click();
      assert.equal(await dialog.getByRole("textbox", { name: "名称", exact: true }).inputValue(), "Unsaved reviewer A");
      assert.deepEqual(writes(f, before), []); await group.locator('[data-scope="bound"]').getByText(/group:scope-a/).waitFor();
    } finally { await f.close(); }
  });

  await runner.test("WebUI console global knowledge keeps full sources and explicit search independent from private defaults 390px", async () => {
    const f = await runner.fixture(false, { width: 390, height: 844 });
    try {
      await runner.configureBrowsingScopes(f);
      const entry: KnowledgeEntry = { id: "shared-knowledge", title: "Shared instance knowledge", body: `Shared body ${"full-reference-".repeat(55)}END-OF-KNOWLEDGE`,
        tags: ["global"], sourceAgent: "manual", hits: 2, createdAt: "2026-12-13T00:00:00Z", updatedAt: "2026-12-13T00:00:00Z" };
      f.state.overrides.set("/knowledge", (request, fulfill) => {
        const url = new URL(request.request().url()); return fulfill({ items: url.searchParams.get("q") === "absent" ? [] : [entry], total: url.searchParams.get("q") === "absent" ? 0 : 1 });
      });
      await route(f, "knowledge"); const pane = f.page.locator(".knowledge-pane");
      await pane.getByText(entry.title, { exact: true }).waitFor();
      const summary = pane.locator(".memory-hits details > summary"); await summary.focus(); await summary.press("Enter");
      assert.equal(await pane.locator(".memory-hits details[open] .page-full-text").innerText(), entry.body);
      await pane.getByText("manual", { exact: true }).waitFor();
      await chooseVisibleDefault(runner, f.page, "group:scope-b");
      assert.equal(await pane.locator(".memory-hits details[open] .page-full-text").innerText(), entry.body);
      await pane.locator('[data-scope="instance"]').waitFor();
      const search = pane.getByRole("textbox", { name: "检索关键词（词项命中 + 热度合排）", exact: true });
      await search.fill("absent"); await search.press("Enter"); await pane.getByText("没有匹配结果，试试其他关键词。", { exact: true }).waitFor();
      await search.fill(""); await pane.getByText(entry.title, { exact: true }).waitFor();
      assert.ok(f.state.requests.filter((request) => request.path === "/knowledge").every((request) => request.query.limit === "50" && !request.query.target && !request.query.agent));
      assert.deepEqual(writes(f), []); assert.equal((await currentState(runner, f.page)).id, "chat-a");
      assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1), false); await f.screenshot("console-global-knowledge-full-reference-390");
    } finally { await f.close(); }
  });

  await runner.test("WebUI console provider draft stays instance-scoped when defaults change and discard is cancelled", async () => {
    const f = await runner.fixture();
    try {
      await runner.configureBrowsingScopes(f);
      const provider: LlmProfile = { id: "provider-a", name: "Provider A", baseUrl: "https://fixture.invalid/v1", model: "fixture", models: [], apiKey: KEY_MASK, apiKeys: [KEY_MASK] };
      f.state.overrides.set("/llm/profiles", (_, fulfill) => fulfill({ active: "provider-a", profiles: [provider] }));
      await route(f, "models"); await f.page.locator(".provider-workspace .settings-detail-actions").getByRole("button", { name: "编辑", exact: true }).click();
      const dialog = f.page.locator(".settings-dialog");
      await dialog.getByLabel("显示名称", { exact: true }).fill("Unsaved instance provider");
      await dialog.getByLabel("Base URL", { exact: true }).fill("https://fixture.invalid/edited");
      const before = f.state.requests.length; await changeDefault(f.page, "scope-b");
      assert.equal(await dialog.getByLabel("显示名称", { exact: true }).inputValue(), "Unsaved instance provider");
      assert.equal(await dialog.getByLabel("Base URL", { exact: true }).inputValue(), "https://fixture.invalid/edited");
      assert.equal(await dialog.getByLabel("API Key 1", { exact: true }).inputValue(), "");
      await dialog.locator(".ant-modal-close").click(); await f.page.getByRole("button", { name: "继续编辑", exact: true }).click();
      assert.equal(await dialog.getByLabel("显示名称", { exact: true }).inputValue(), "Unsaved instance provider");
      assert.deepEqual(writes(f, before), []); assert.equal((await currentState(runner, f.page)).id, "chat-a");
    } finally { await f.close(); }
  });

  await runner.test("WebUI console instance settings draft survives a default change without saving or leaving the original section", async () => {
    const f = await runner.fixture();
    try {
      await runner.configureBrowsingScopes(f); await route(f, "settings");
      await f.page.locator(".cfg-nav-item").filter({ hasText: "运行" }).first().click();
      const field = f.page.locator('[data-config-field="maxConcurrency"]').getByRole("spinbutton");
      await field.fill("4"); const before = f.state.requests.length;
      await runner.chooseOperationScope(f.page, "group:scope-b");
      assert.equal(await field.inputValue(), "4"); assert.equal(new URL(f.page.url()).hash, "#/settings");
      await f.page.locator(".settings-savebar-global").getByRole("button", { name: "保存设置", exact: true }).waitFor();
      assert.deepEqual(writes(f, before), []);
    } finally { await f.close(); }
  });

  await runner.test("WebUI console channel creation and old channel edit retain frozen bindings and failed drafts 390px", async () => {
    const f = await runner.fixture(false, { width: 390, height: 844 });
    try {
      await runner.configureBrowsingScopes(f);
      const channel: Channel = { id: "channel-a", account: "Original channel A", type: "webhook", group: "scope-a", enabled: false, config: {}, secret: KEY_MASK, createdAt: "" };
      f.state.overrides.set("/channels", (request, fulfill) => request.request().method() === "GET" ? fulfill([channel]) : fulfill({ error: "fixture channel create failed" }, 503));
      await route(f, "nexus"); await f.page.getByRole("button", { name: /接入账号/ }).click();
      const modal = f.page.getByRole("dialog", { name: "接入账号", exact: true });
      await modal.getByLabel("通道 ID", { exact: true }).fill("new-channel-a");
      await modal.getByLabel("AppID", { exact: true }).fill("fixture-app-id"); await modal.getByLabel("AppSecret", { exact: true }).fill("fixture-app-secret");
      await modal.locator('[data-scope="default"]').getByText("scope-a", { exact: true }).waitFor();
      const before = f.state.requests.length; await changeDefault(f.page, "scope-b"); assert.deepEqual(writes(f, before), []);
      await modal.locator(".ant-modal-footer .ant-btn-primary").click(); await f.page.getByText(/fixture channel create failed/).first().waitFor();
      assert.equal(await modal.getByLabel("通道 ID", { exact: true }).inputValue(), "new-channel-a");
      assert.deepEqual(writes(f, before).map(({ path, body }) => ({ path, group: (body as { group: string }).group })), [{ path: "/channels", group: "scope-a" }]);
      await modal.locator(".ant-modal-close").click(); await f.page.getByRole("button", { name: "放弃修改", exact: true }).click(); await modal.waitFor({ state: "hidden" });
      await f.page.locator(".ant-table-row").filter({ hasText: "Original channel A" }).getByRole("button", { name: /^编\s*辑$/ }).click();
      const editor = f.page.getByRole("dialog", { name: "编辑账号 channel-a", exact: true });
      await editor.locator('[data-scope="bound"]').getByText("channel-a · scope-a", { exact: true }).waitFor();
      await editor.getByLabel("管理者账号", { exact: true }).fill("fixture-admin");
      f.state.overrides.set("/channels/channel-a", (_, fulfill) => fulfill({ error: "fixture channel update failed" }, 503));
      await changeDefault(f.page, "scope-a"); await changeDefault(f.page, "scope-b");
      await editor.locator(".ant-modal-footer .ant-btn-primary").click(); await f.page.getByText(/fixture channel update failed/).first().waitFor();
      assert.equal(await editor.getByLabel("管理者账号", { exact: true }).inputValue(), "fixture-admin");
      assert.deepEqual(writes(f, before).map(({ path, body }) => ({ path, group: (body as { group: string }).group })), [
        { path: "/channels", group: "scope-a" }, { path: "/channels/channel-a", group: "scope-a" },
      ]);
      assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1), false); await f.screenshot("console-channel-original-binding-390");
    } finally { await f.close(); }
  });

  await runner.test("WebUI console Nexus topology keeps original nodes on a long refresh failure with keyboard details 390px", async () => {
    const f = await runner.fixture(false, { width: 390, height: 844 });
    try {
      await runner.configureBrowsingScopes(f);
      const id = `original-nexus-${"long-id-".repeat(25)}`;
      f.state.overrides.set("/nexus/graph", (_, fulfill) => fulfill({ nodes: [{ id, name: "Original Nexus A", kind: "custom", enabled: false }], edges: [] }));
      await route(f, "nexus"); await f.page.locator(".channels-pane .page-head .ant-segmented-item").filter({ hasText: "智能接入" }).click();
      const pane = f.page.locator(".nexus-panel"); const node = pane.getByRole("button", { name: "Original Nexus A", exact: true });
      await node.focus(); await node.press("Enter"); await pane.locator(".topo-detail-sub").getByText(id, { exact: true }).waitFor();
      await chooseVisibleDefault(runner, f.page, "group:scope-b");
      const error = `fixture topology error ${"long-backend-failure-".repeat(40)} END-OF-TOPOLOGY-ERROR`;
      f.state.overrides.set("/nexus/graph", (_, fulfill) => fulfill({ error }, 503));
      await pane.locator(".page-toolbar").getByRole("button", { name: /^刷\s*新$/ }).click();
      const stale = pane.locator('[data-read-state="stale"]'); await stale.waitFor();
      assert.equal(await stale.locator(".page-error-detail").innerText(), `Error: ${error}`);
      await stale.locator(".page-error-detail").focus(); await pane.locator(".topo-detail-sub").getByText(id, { exact: true }).waitFor();
      assert.equal(await node.count(), 1); assert.deepEqual(writes(f), []);
      assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1), false); await f.screenshot("console-topology-long-stale-error-390");
    } finally { await f.close(); }
  });

  await runner.test("WebUI console DAG stop confirmation freezes original execution while a different default is selected 390px", async () => {
    const f = await runner.fixture(false, { width: 390, height: 844 });
    try {
      await runner.configureBrowsingScopes(f); await route(f, "graph"); const pane = f.page.locator(".graph-pane");
      await pane.locator(".graph-node").waitFor(); const before = f.state.requests.length;
      await pane.getByRole("button", { name: /^停\s*止$/ }).focus(); await f.page.keyboard.press("Enter");
      const modal = f.page.getByRole("dialog"); await modal.getByText("chat-a", { exact: true }).waitFor(); await changeDefault(f.page, "scope-b");
      assert.deepEqual(writes(f, before), []);
      await modal.getByRole("button", { name: /^停\s*止$/ }).click(); await modal.waitFor({ state: "hidden" });
      assert.deepEqual(writes(f, before).map(({ path }) => path), ["/sessions/chat-a/stop"]);
      assert.equal((await currentState(runner, f.page)).id, "chat-a"); await pane.locator(".graph-node").filter({ hasText: "Graph A" }).waitFor();
      assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1), false);
    } finally { await f.close(); }
  });
}
