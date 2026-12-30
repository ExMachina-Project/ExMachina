/** Real WebUI with isolated REST and WS fixtures. No CLI or gateway process is started. */
import assert from "node:assert/strict";
import type { Locator, Page } from "playwright-core";
import { writes, type ConsoleFixture, type ConsoleRunner } from "./console-detail-regression";
import { settledModal } from "./settled-modal";

const phone = { width: 390, height: 844 };
const cli = { id: "native", name: "Native CLI", kind: "codex", enabled: true };
const legacy = { id: "legacy", name: "Legacy CLI", kind: "claude", enabled: true, command: "claude -p" };
const links = [cli, legacy, { ...cli, id: "off", name: "Disabled", enabled: false }];

async function nexus(page: Page, list = true) {
  await page.evaluate(() => { location.hash = "#/nexus"; });
  await page.locator(".channels-pane .page-head .ant-segmented-item").filter({ hasText: "智能接入" }).click();
  const panel = page.locator(".nexus-panel");
  if (list) await panel.locator(".ant-segmented-item").filter({ hasText: "列表" }).click();
  return panel;
}

async function choose(dialog: Locator, label: string, option: string) {
  await dialog.getByRole("combobox", { name: label, exact: true }).click();
  await dialog.page().locator(".ant-select-dropdown:visible").getByText(option, { exact: true }).click();
}

function bindFixture(f: ConsoleFixture, modern = true) {
  f.state.overrides.set("/nexus/links", (_, fulfill) => fulfill({ links, ...(modern && { cliAgentBackend: true }) }));
  f.state.overrides.set("/singles", (route, fulfill) => fulfill(route.request().method() === "GET"
    ? { singles: [{ identifier: "machina", name: "Fixture Agent", description: "Fixture", domain: "", tools: ["read"], link: "native" }] }
    : route.request().postDataJSON()));
  f.state.overrides.set("/singles/machina", (route, fulfill) => fulfill(route.request().postDataJSON()));
  f.state.overrides.set("/singles/machina/persona", (_, fulfill) => fulfill({ persona: "fixture" }));
  f.state.overrides.set("/singles/machina/prompt", (_, fulfill) => fulfill({ prompt: "fixture" }));
}

export async function registerNexusCliRegressions({ fixture, test }: Pick<ConsoleRunner, "fixture" | "test">) {
  await test("WebUI Nexus CLI keeps same-ID group and standalone targets separate at 390px", async () => {
    const f = await fixture(false, phone);
    try {
      const shared = { agentId: "machina", agentName: "Fixture Agent", linkId: "native" };
      const group = "review-" + "a".repeat(40);
      let edges = [{ ...shared, linkMode: "backend", target: "single:machina" }, { ...shared, linkMode: "subagent", target: group }];
      f.state.overrides.set("/nexus/graph", (_, fulfill) => fulfill({ nodes: [cli], edges }));
      f.state.overrides.set("/nexus/edges", (route, fulfill) => {
        const { target } = route.request().postDataJSON();
        edges = edges.filter((edge) => edge.target !== target);
        return fulfill({ ok: true, target, agentId: "machina", linkId: null, linkMode: "delegate" });
      });
      const panel = await nexus(f.page, false);
      await panel.getByRole("button", { name: cli.name, exact: true }).press("Enter");
      const rows = panel.locator(".topo-edge-row");
      const member = rows.filter({ hasText: group });
      const single = rows.filter({ hasText: "单体 · machina" });
      await member.waitFor();
      await single.waitFor();
      assert.equal(await panel.locator(".topo-agent").count(), 2);
      assert.equal(new Set(await panel.locator(".topo-agent").evaluateAll((agents) => agents.map((a) => a.getAttribute("transform")))).size, 2);
      assert.ok(await panel.locator(".nexus-topo-detail").evaluate((el) => el.scrollWidth <= el.clientWidth + 1));
      await member.getByRole("button").click();
      await f.page.locator(".ant-popconfirm").getByText(new RegExp(group)).waitFor();
      await f.page.locator(".ant-popconfirm .ant-btn-primary").click();
      await member.waitFor({ state: "hidden" });
      await single.getByRole("button").click();
      await f.page.locator(".ant-popconfirm .ant-btn-primary").click();
      await panel.getByText("无个体绑定该连结体").waitFor();
      assert.deepEqual(writes(f).map((req) => req.body), [
        { action: "unbind", target: group, agentId: "machina", linkId: "native", linkMode: "subagent" },
        { action: "unbind", target: "single:machina", agentId: "machina", linkId: "native", linkMode: "backend" },
      ]);
    } finally { await f.close(); }
  });

  await test("WebUI Nexus CLI topology checks binding role when unbinding", async () => {
    const f = await fixture();
    try {
      let edges = [{ agentId: "machina", agentName: "Fixture Agent", linkId: "native", linkMode: "backend" }];
      f.state.overrides.set("/nexus/graph", (_, fulfill) => fulfill({ nodes: [cli], edges }));
      f.state.overrides.set("/nexus/edges", (_, fulfill) => {
        edges = [];
        return fulfill({ ok: true, agentId: "machina", linkId: null, linkMode: "delegate" });
      });
      const panel = await nexus(f.page, false);
      await panel.getByRole("button", { name: cli.name, exact: true }).press("Enter");
      await panel.locator(".topo-edge-row").getByText("直接后台").waitFor();
      await panel.locator(".topo-edge-row button").click();
      await f.page.locator(".ant-popconfirm .ant-btn-primary").click();
      await panel.getByText("无个体绑定该连结体").waitFor();
      assert.deepEqual(writes(f).map((req) => [req.method, req.path, req.body]), [
        ["PUT", "/nexus/edges", { action: "unbind", agentId: "machina", linkId: "native", linkMode: "backend" }],
      ]);
    } finally { await f.close(); }
  });

  await test("WebUI Nexus CLI rejects a receipt for a namesake and avoids stale topology writes", async () => {
    const f = await fixture();
    try {
      const edge = { agentId: "machina", agentName: "Fixture Agent", linkId: "native", linkMode: "backend", target: "default" };
      f.state.overrides.set("/nexus/graph", (_, fulfill) => fulfill({ nodes: [cli], edges: [edge] }));
      f.state.overrides.set("/nexus/edges", (_, fulfill) => fulfill({ ok: true, agentId: "machina", linkId: null, linkMode: "delegate", target: "single:machina" }));
      const panel = await nexus(f.page, false);
      await panel.getByRole("button", { name: cli.name, exact: true }).press("Enter");
      const unbind = panel.locator(".topo-edge-row button");
      await unbind.click();
      await f.page.locator(".ant-popconfirm .ant-btn-primary").click();
      await f.page.getByText(/网关未确认目标智能体已解绑/).waitFor();
      await unbind.waitFor();
      f.state.overrides.set("/nexus/graph", (_, fulfill) => fulfill({ error: "read failure" }, 503));
      await panel.locator(".page-toolbar").getByRole("button", { name: /^刷\s*新$/ }).click();
      await panel.locator('[data-read-state="stale"]').waitFor();
      await panel.locator(".topo-edge-row button:disabled").waitFor();
      assert.equal(writes(f).length, 1);
    } finally { await f.close(); }
  });

  await test("WebUI Nexus CLI keeps legacy command links editable without exposing provider fields", async () => {
    const f = await fixture();
    try {
      f.state.overrides.set("/nexus/links", (route, fulfill) => route.request().method() === "GET" ? fulfill({ links: [legacy] })
        : fulfill({ ok: true, link: route.request().postDataJSON() }));
      const panel = await nexus(f.page);
      await panel.getByRole("button", { name: "编辑", exact: true }).click();
      const dialog = settledModal(f.page.getByRole("dialog"));
      await dialog.getByText(/此网关仅支持外派/).waitFor();
      assert.equal(await dialog.locator("#cliProvider, #cliModel, #apiKey").count(), 0);
      await dialog.locator("#name").fill("Legacy renamed");
      await dialog.locator(".ant-modal-footer .ant-btn-primary").click();
      await dialog.waitFor({ state: "hidden" });
      assert.deepEqual(writes(f).map((req) => req.body), [{ ...legacy, name: "Legacy renamed" }]);
    } finally { await f.close(); }
  });

  for (const modern of [true, false]) await test("WebUI Nexus CLI creates a standalone binding on " + (modern ? "current" : "legacy") + " gateway", async () => {
    const f = await fixture(false, phone);
    try {
      bindFixture(f, modern);
      await f.page.evaluate(() => { location.hash = "#/agent"; });
      await f.page.getByRole("button", { name: "新建智能体" }).click();
      const dialog = settledModal(f.page.getByRole("dialog"));
      await dialog.locator("#name").fill("Review");
      await dialog.locator("#identifier").fill("review");
      await dialog.locator("#description").fill("Fixture");
      await choose(dialog, "智能连结", "Legacy CLI (legacy)");
      const mode = dialog.getByRole("combobox", { name: "连结用途" });
      assert.equal(await mode.count(), 0);
      await choose(dialog, "智能连结", "Native CLI (native)");
      if (modern) {
        await choose(dialog, "连结用途", "子代理");
        await dialog.getByText(/创建时会为该智能体启用 spawn/).waitFor();
      } else {
        assert.equal(await mode.count(), 0);
        await dialog.getByText(/此网关仅支持外派/).waitFor();
      }
      await dialog.locator(".ant-modal-footer .ant-btn-primary").click();
      await dialog.waitFor({ state: "hidden" });
      assert.deepEqual(writes(f).map((req) => [req.path, req.body]), [["/singles", {
        name: "Review", identifier: "review", description: "Fixture", link: "native", ...(modern && { linkMode: "subagent" }),
      }]]);
    } finally { await f.close(); }
  });

  await test("WebUI Nexus CLI changes a group member from delegation to backend", async () => {
    const f = await fixture();
    try {
      bindFixture(f);
      const member = { identifier: "reviewer", name: "Reviewer", tools: ["read"], description: "Review tasks", link: "native" };
      f.state.overrides.set("/groups/default/agents", (_, fulfill) => fulfill([member]));
      f.state.overrides.set("/groups/default/agents/reviewer/prompt", (_, fulfill) => fulfill({ prompt: "Fixture" }));
      f.state.overrides.set("/agents/reviewer/persona", (_, fulfill) => fulfill({ persona: "Fixture" }));
      f.state.overrides.set("/agents/reviewer", (route, fulfill) => fulfill(Object.assign(member, route.request().postDataJSON())));
      await f.page.evaluate(() => { location.hash = "#/agent"; });
      await f.page.locator(".group-card").getByRole("button", { name: "管理成员" }).click();
      await f.page.locator(".group-member-row").getByRole("button", { name: "配置智能体" }).click();
      const dialog = f.page.locator(".settings-dialog");
      await choose(dialog, "连结用途", "直接后台");
      await dialog.getByRole("button", { name: "保存", exact: true }).click();
      await f.page.locator(".group-member-row").getByText("直接后台 · native").waitFor();
      assert.deepEqual(writes(f).map((req) => [req.path, req.body]), [["/agents/reviewer", { target: "default", link: "native", linkMode: "backend" }]]);
    } finally { await f.close(); }
  });

  await test("WebUI Nexus CLI provider key retention, endpoint changes and reset at 390px", async () => {
    const f = await fixture(false, phone);
    try {
      const saved = { ...cli, cliProvider: "responses", cliBaseUrl: "https://api.example.invalid/v1", cliModel: "team/model", apiKeyConfigured: true };
      f.state.overrides.set("/nexus/links", (route, fulfill) => {
        if (route.request().method() === "GET") return fulfill({ cliAgentBackend: true, links: [{ ...saved, apiKey: "must-not-be-loaded" }] });
        const body = route.request().postDataJSON();
        delete body.apiKey;
        Object.assign(saved, body, { apiKeyConfigured: !!body.cliProvider });
        return fulfill({ ok: true, link: saved });
      });
      const panel = await nexus(f.page);
      const edit = panel.getByRole("button", { name: "编辑", exact: true });
      const dialog = settledModal(f.page.getByRole("dialog"));
      const key = dialog.locator("#apiKey");
      const save = dialog.locator(".ant-modal-footer .ant-btn-primary");
      await edit.click();
      await dialog.getByText("留空沿用已保存的密钥。").waitFor();
      assert.equal(await key.inputValue(), "");
      await dialog.locator("#cliModel").fill("other/model");
      await choose(dialog, "推理强度", "极高 · xhigh");
      await save.click();
      await dialog.waitFor({ state: "hidden" });
      assert.deepEqual(writes(f).map((request) => request.body), [{ ...cli, command: "", cliModel: "other/model", cliProvider: "responses",
        cliBaseUrl: "https://api.example.invalid/v1", cliEffort: "xhigh", cliProfile: "" }]);
      await edit.click();
      await key.fill("old-target-draft");
      await dialog.locator("#command").fill("/opt/cli/codex");
      assert.equal(await key.inputValue(), "");
      await save.click();
      await dialog.getByText("请填写提供商密钥").waitFor();
      assert.equal(writes(f).length, 1);
      await dialog.locator("#command").fill("");
      await dialog.getByText("留空沿用已保存的密钥。").waitFor();
      await key.fill("old-target-draft");
      await dialog.locator("#cliBaseUrl").fill("https://other.example.invalid/v1");
      assert.equal(await key.inputValue(), "");
      await save.click();
      await dialog.getByText("请填写提供商密钥").waitFor();
      assert.equal(writes(f).length, 1);
      assert.ok(await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth + 1));
      await dialog.getByText("请填写提供商密钥").evaluate((el) => el.scrollIntoView({ block: "center" }));
      await f.screenshot("nexus-cli-provider-mobile");
      await key.fill("new-target-draft");
      await choose(dialog, "提供商协议", "使用 CLI 默认设置");
      await choose(dialog, "提供商协议", "OpenAI Responses");
      assert.equal(await key.inputValue(), "");
      assert.equal(await dialog.locator("#cliBaseUrl").inputValue(), "");
      await choose(dialog, "提供商协议", "使用 CLI 默认设置");
      await dialog.locator("#cliProfile").fill("team-default");
      await save.click();
      await dialog.waitFor({ state: "hidden" });
      assert.deepEqual(writes(f)[1].body, { ...cli, command: "", cliModel: "other/model", cliProvider: "", cliBaseUrl: "", cliEffort: "xhigh", cliProfile: "team-default" });
    } finally { await f.close(); }
  });

  await test("WebUI Nexus CLI keeps protocols and credentials scoped to Claude Code and OpenCode", async () => {
    const f = await fixture();
    try {
      f.state.overrides.set("/nexus/links", (route, fulfill) => {
        if (route.request().method() === "GET") return fulfill({ cliAgentBackend: true, links: [] });
        const link = route.request().postDataJSON();
        delete link.apiKey;
        return fulfill({ ok: true, link: { ...link, apiKeyConfigured: true } });
      });
      const panel = await nexus(f.page);
      const dialog = settledModal(f.page.getByRole("dialog"));
      for (const [kind, name, protocol, label] of [["claude", "Claude Code", "anthropic-bearer", "Anthropic Messages · Bearer"],
        ["opencode", "OpenCode", "openai-compatible", "OpenAI 兼容协议"]]) {
        await panel.getByRole("button", { name: "添加连结体" }).click();
        await dialog.locator("#id").fill(kind);
        await dialog.locator("#name").fill(name);
        await choose(dialog, "类型", "Codex");
        await dialog.locator("#cliProfile").fill("private");
        await choose(dialog, "推理强度", "高 · high");
        await choose(dialog, "类型", name);
        assert.equal(await dialog.locator("#cliProfile, #cliEffort").count(), 0);
        await choose(dialog, "提供商协议", "Anthropic Messages · API Key");
        await dialog.locator("#cliBaseUrl").fill("https://previous.invalid");
        await dialog.locator("#apiKey").fill("previous-key");
        await choose(dialog, "提供商协议", label);
        assert.equal(await dialog.locator("#apiKey").inputValue(), "");
        assert.equal(await dialog.locator("#cliBaseUrl").inputValue(), "");
        await dialog.locator("#command").fill(kind + " --extra");
        await dialog.locator("#cliBaseUrl").fill("http://outside.invalid");
        const submit = dialog.locator(".ant-modal-footer .ant-btn-primary");
        await submit.click();
        await dialog.getByText(/请留空，或填写/).waitFor();
        await dialog.getByText(/请填写有效的 API 地址/).waitFor();
        await dialog.getByText("请填写提供商的模型 ID", { exact: true }).waitFor();
        await dialog.locator("#command").fill("/opt/bin/" + kind);
        await dialog.locator("#cliModel").fill("team/model");
        await dialog.locator("#cliBaseUrl").fill("http://127.0.0.1:8000");
        await dialog.locator("#apiKey").fill("fixture-key");
        await submit.click();
        await dialog.waitFor({ state: "hidden" });
        assert.deepEqual(writes(f).at(-1)?.body, { id: kind, name, kind, enabled: true, command: "/opt/bin/" + kind,
          cliModel: "team/model", cliProvider: protocol, cliBaseUrl: "http://127.0.0.1:8000", apiKey: "fixture-key" });
      }
      assert.equal(writes(f).length, 2);
    } finally { await f.close(); }
  });

  await test("WebUI Nexus CLI keeps a failed draft local and clears it when the target changes at 390px", async () => {
    const f = await fixture(false, phone);
    try {
      let attempt = 0;
      f.state.overrides.set("/nexus/links", (route, fulfill) => {
        if (route.request().method() === "GET") return fulfill({ cliAgentBackend: true, links: [cli] });
        attempt++;
        if (attempt === 1) return fulfill({ error: "fixture-partial-key…" }, 400);
        if (attempt === 2) return fulfill({ ok: true, link: { ...cli, id: "new-link", apiKeyConfigured: false } });
        return fulfill({ ok: true, link: route.request().postDataJSON() });
      });
      const panel = await nexus(f.page);
      await panel.getByRole("button", { name: "添加连结体" }).click();
      const dialog = settledModal(f.page.getByRole("dialog"));
      const save = dialog.locator(".ant-modal-footer .ant-btn-primary");
      const key = dialog.locator("#apiKey");
      await dialog.locator("#id").fill(cli.id);
      await dialog.locator("#name").fill(cli.name);
      await choose(dialog, "类型", "Codex");
      await choose(dialog, "提供商协议", "OpenAI Responses");
      await dialog.locator("#cliModel").fill("team/model");
      await dialog.locator("#cliBaseUrl").fill("https://api.example.invalid/v1");
      await key.fill("draft-for-taken-id");
      await save.click();
      await dialog.getByText(/此 ID 已存在/).waitFor();
      assert.equal(attempt, 0);
      await dialog.locator("#id").fill("new-link");
      assert.equal(await key.inputValue(), "");
      await key.fill("fixture-partial-key-123");
      await save.click();
      const error = dialog.locator(".nexus-save-error");
      await error.getByText(/为保护密钥/).waitFor();
      assert.equal(attempt, 1);
      assert.equal(await key.inputValue(), "fixture-partial-key-123");
      assert.ok(!(await f.page.locator("body").innerText()).includes("fixture-partial-key"));
      assert.ok(await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth + 1));
      await save.click();
      await error.getByText(/网关回执与提交内容不符/).waitFor();
      assert.equal(attempt, 2);
      await choose(dialog, "类型", "EXMACHINA 网关");
      assert.equal(await key.inputValue(), "");
      await key.fill("different-service");
      await dialog.locator("#endpoint").fill("https://remote.invalid");
      assert.equal(await key.inputValue(), "");
      await save.click();
      await dialog.waitFor({ state: "hidden" });
      assert.equal(attempt, 3);
      assert.deepEqual(writes(f).at(-1)?.body, { ...cli, id: "new-link", kind: "exmachina", endpoint: "https://remote.invalid" });
    } finally { await f.close(); }
  });

  await test("WebUI Nexus CLI peer members keep delegation only", async () => {
    const f = await fixture();
    try {
      bindFixture(f);
      f.state.overrides.set("/groups", (_, fulfill) => fulfill({ active: "peer", groups: [{ id: "peer", name: "Fixture peers", groupType: "peer", builtin: false }] }));
      f.state.overrides.set("/groups/peer/agents", (_, fulfill) => fulfill([{ identifier: "peerA", name: "Peer A", description: "Fixture", tools: ["read"], link: "native" }]));
      await f.page.evaluate(() => { location.hash = "#/agent"; });
      await f.page.locator("#directory-group-peer").getByRole("button", { name: "管理成员" }).click();
      await f.page.locator(".group-member-row").getByRole("button", { name: "配置智能体" }).click();
      const dialog = f.page.locator(".settings-dialog");
      await dialog.getByText("平级组仅支持外派。").waitFor();
      assert.equal(await dialog.getByRole("combobox", { name: "连结用途" }).count(), 0);
      assert.equal(writes(f).length, 0);
    } finally { await f.close(); }
  });

  await test("WebUI Nexus CLI saves mode-only edits, preserves tools, and clears bindings", async () => {
    const f = await fixture();
    try {
      bindFixture(f);
      await f.page.evaluate(() => { location.hash = "#/agent"; });
      await f.page.locator("#directory-single-machina").getByRole("button", { name: "配置智能体" }).click();
      const dialog = f.page.locator(".settings-dialog");
      const save = dialog.getByRole("button", { name: "保存", exact: true });
      await dialog.getByText("外派", { exact: true }).waitFor();
      await choose(dialog, "连结用途", "子代理");
      await save.click();
      assert.equal(writes(f).length, 0);
      await dialog.getByRole("checkbox", { name: /spawn/ }).check();
      await save.click();
      await f.page.waitForFunction(() => document.querySelector<HTMLButtonElement>(".settings-savebar button")?.disabled);
      await choose(dialog, "连结用途", "直接后台");
      await save.click();
      await f.page.waitForFunction(() => document.querySelector<HTMLButtonElement>(".settings-savebar button")?.disabled);
      const binding = dialog.locator(".ant-select").filter({ hasText: "Native CLI" });
      await binding.hover();
      await binding.locator(".ant-select-clear").click();
      await save.click();
      await f.page.waitForFunction(() => document.querySelector<HTMLButtonElement>(".settings-savebar button")?.disabled);
      assert.deepEqual(writes(f).map((request) => [request.path, request.body]), [
        ["/singles/machina", { link: "native", linkMode: "subagent", tools: ["read", "spawn"] }],
        ["/singles/machina", { link: "native", linkMode: "backend" }],
        ["/singles/machina", { link: "", linkMode: "delegate" }],
      ]);
    } finally { await f.close(); }
  });
}
