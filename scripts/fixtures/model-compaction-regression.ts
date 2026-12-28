import assert from "node:assert/strict";
import type { Locator } from "playwright-core";
import type { LlmProfile } from "../../client/src/api/core";
import { writes, type ConsoleFixture, type ConsoleRunner } from "./console-detail-regression";

const viewport = { width: 390, height: 844 };
const feature = "model-compaction-trigger-v1";
function setup(f: ConsoleFixture, supported = true) {
  const profile: LlmProfile = { id: "inactive", revision: "read-version", name: "Inactive", baseUrl: "https://fixture.invalid", apiKey: "***已配置***", model: "team/chat", models: [
    { model: "team/chat", contextWindow: 10000, vision: true, audio: false },
    { model: "other/chat", vision: false, audio: true },
  ] };
  const state = { supported, profile, conflict: false };
  f.state.overrides.set("/health", (_, fulfill) => fulfill({ ok: true, mock: true, features: ["operation-scope-v1", "session-workspace-v1", ...(state.supported ? [feature] : [])] }));
  f.state.overrides.set("/config", (_, fulfill) => fulfill({ compaction: { triggerRatio: 0.6 }, experiments: { slidingContextWindow: true } }));
  f.state.overrides.set("/llm/profiles", (route, fulfill) => {
    if (route.request().method() === "POST") {
      if (state.conflict) return fulfill({ ok: false, error: "fixture version conflict" }, 409);
      const body = route.request().postDataJSON();
      profile.models.forEach((m, i) => {
        const next = body.models[i]?.compactionTrigger;
        if (next) m.compactionTrigger = next.mode === "inherit" ? undefined : next;
      });
      profile.revision = "saved-version";
      return fulfill({ ok: true, id: profile.id, revision: profile.revision });
    }
    return fulfill({ active: "active", profiles: [profile, { ...profile, name: "Active", id: "active", revision: "unrelated" }] });
  });
  return state;
}
async function choose(container: Locator, mode: string) {
  const select = container.locator(".model-compaction-editor .ant-select");
  await select.click();
  const listId = await select.getByRole("combobox").getAttribute("aria-controls");
  assert.ok(listId, "The expanded selector identifies its own option list");
  const dropdown = container.page().locator(".ant-select-dropdown").filter({
    has: container.page().locator(`[id="${listId}"]`),
  });
  await dropdown.getByText(mode, { exact: true }).click();
  await dropdown.waitFor({ state: "hidden" });
}
async function openWeb(f: ConsoleFixture) {
  await f.page.evaluate(() => { location.hash = "#/models"; });
  await f.page.getByRole("button", { name: "管理模型" }).click();
  return f.page.locator(".settings-dialog");
}
export async function registerModelCompactionRegressions({ fixture, test }: Pick<ConsoleRunner, "fixture" | "test">) {
  await test("WebUI model compaction keeps 65% and 8 turns by identity across search, removal and conflict", async () => {
    const f = await fixture(false, viewport);
    try {
      const state = setup(f);
      const dialog = await openWeb(f);
      const rows = dialog.locator(".provider-model-field");
      await dialog.getByText(/默认按预算的 60%/).waitFor();
      await dialog.getByText(/当前使用滑动窗口/).waitFor();
      await rows.first().locator(".ant-collapse-header").click();
      await choose(rows.first(), "按上下文占比");
      await rows.first().getByLabel("上下文预算占比（%）").fill("65");
      await rows.nth(1).locator(".ant-collapse-header").click();
      await choose(rows.nth(1), "按对话次数");
      const value = rows.nth(1).getByLabel("每隔几轮检查");
      await value.fill("0");
      await rows.nth(1).getByText(/请填写 1 至/).waitFor();
      const search = dialog.getByPlaceholder("搜索模型名…");
      await search.fill("team");
      const save = dialog.getByRole("button", { name: "保存", exact: true });
      await save.click();
      await value.waitFor({ state: "visible" });
      assert.equal(writes(f).length, 0);
      await value.press("Control+a"); await value.press("8");
      await dialog.locator(".ant-btn-dashed").filter({ visible: true }).last().click();
      await rows.nth(2).locator(".provider-model-name button").click();
      await search.fill("team"); await search.fill("");
      await rows.nth(1).getByText("每 8 轮").waitFor();
      await dialog.locator(".ant-modal-close").click();
      await f.page.getByRole("button", { name: "继续编辑" }).click();
      state.conflict = true;
      await save.click();
      await dialog.getByText(/草稿已保留/).waitFor();
      assert.equal(await value.inputValue(), "8");
      assert.deepEqual(writes(f).map(r => [r.method, r.path, r.body]), [["POST", "/llm/profiles", {
        id: "inactive", expectedRevision: "read-version", models: [
          { model: "team/chat", compactionTrigger: { mode: "context", ratio: 0.65 } },
          { model: "other/chat", compactionTrigger: { mode: "turns", every: 8 } },
        ],
      }]]);
      assert.ok(await dialog.evaluate(el => el.scrollWidth <= el.clientWidth + 1));
      await f.screenshot("webui-model-compaction-conflict");
      assert.deepEqual(f.errors, []);
    } finally { await f.close(); }
  });
  await test("WebUI model compaction keeps separate policies after a catalog refresh and reopen", async () => {
    const f = await fixture(false, viewport);
    try {
      setup(f);
      f.state.overrides.set("/llm/models", (_, fulfill) => fulfill({ ok: true, models: ["other/chat", "new/chat", "team/chat", "new/chat"] }));
      const dialog = await openWeb(f);
      const rows = dialog.locator(".provider-model-field");
      await dialog.getByText(/默认按预算的 60%/).waitFor();
      await rows.first().locator(".ant-collapse-header").click();
      await choose(rows.first(), "按上下文占比");
      await rows.first().getByLabel("上下文预算占比（%）").fill("65");
      await rows.nth(1).locator(".ant-collapse-header").click();
      await choose(rows.nth(1), "按对话次数");
      await rows.nth(1).getByLabel("每隔几轮检查").fill("8");
      await dialog.getByRole("button", { name: "获取可用模型" }).click();
      await f.page.locator(".model-picker-item").getByText("new/chat").click();
      await f.page.getByRole("button", { name: "添加所选（1）" }).click();
      await rows.nth(2).getByText(/继承默认/).waitFor();
      await rows.nth(2).locator(".provider-model-name button").click();
      await dialog.getByRole("button", { name: "保存", exact: true }).click();
      await dialog.waitFor({ state: "hidden" });
      await f.page.getByRole("button", { name: "管理模型" }).click();
      await rows.first().getByText("上下文预算的 65%").waitFor();
      await rows.nth(1).getByText("每 8 轮").waitFor();
      assert.deepEqual(writes(f).map(r => r.path), ["/llm/models", "/llm/profiles"]);
      assert.deepEqual(f.errors, []);
    } finally { await f.close(); }
  });
  await test("WebUI model compaction old gateway blocks overrides", async () => {
    const f = await fixture(false, viewport);
    try {
      setup(f, false);
      const dialog = await openWeb(f);
      await dialog.getByText(/网关未声明逐模型压缩/).waitFor();
      await dialog.locator(".ant-collapse-header").first().click();
      assert.ok(await dialog.locator(".model-compaction-editor input").first().isDisabled());
      assert.equal(writes(f).length, 0);
    } finally { await f.close(); }
  });
  for (const desktop of [false, true]) await test((desktop ? "Desktop" : "WebUI") + " model compaction rejects late reads after a failed refresh", async () => {
    const f = await fixture(desktop, viewport);
    let release!: () => void;
    const gate = new Promise<void>(resolve => { release = resolve; });
    try {
      const { profile } = setup(f);
      profile.models[0].compactionTrigger = { mode: "turns", every: 8 };
      let reads = 0;
      let done!: () => void;
      const retired = new Promise<void>(resolve => { done = resolve; });
      if (!desktop) {
        await f.page.evaluate(() => { location.hash = "#/models"; });
        await f.page.getByRole("button", { name: "管理模型" }).waitFor();
      }
      f.state.overrides.set("/config", async (_, fulfill) => {
        if (++reads > 1) return fulfill({ error: "fixture unavailable" }, 503);
        await gate;
        try { await fulfill({ compaction: { triggerRatio: 0.6 } }); } finally { done(); }
      });
      const dialog = f.page.locator(desktop ? ".desk-settings" : ".settings-dialog");
      if (desktop) {
        await f.page.getByRole("button", { name: "设置", exact: true }).click();
        await dialog.getByRole("tab", { name: "实例配置" }).click();
      } else await f.page.getByRole("button", { name: "管理模型" }).click();
      await dialog.getByText("正在读取压缩设置…").waitFor();
      if (desktop) {
        await dialog.locator(".desk-model-setup .ant-select").first().click();
        await f.page.locator(".ant-select-dropdown:visible").getByText(/Inactive/).click();
      } else {
        await dialog.locator(".ant-modal-close").click();
        await dialog.waitFor({ state: "hidden" });
        await f.page.getByRole("button", { name: "管理模型" }).click();
        await dialog.locator(".ant-collapse-header").first().click();
      }
      const failed = dialog.getByText(/读取压缩设置失败/);
      await failed.waitFor();
      release(); await retired;
      await f.page.evaluate(() => new Promise<void>(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
      assert.ok(await failed.isVisible());
      const value = dialog.getByLabel("每隔几轮检查");
      assert.equal(await value.inputValue(), "8");
      assert.ok(await value.isDisabled());
      assert.deepEqual(writes(f), []);
      assert.deepEqual(f.errors, []);
    } finally { release(); await f.close(); }
  });
  await test("Desktop model compaction saves only inactive profile and restores inheritance on reopen", async () => {
    const f = await fixture(true, viewport);
    try {
      const { profile } = setup(f);
      profile.models[0].compactionTrigger = { mode: "turns", every: 8 };
      profile.models[1].compactionTrigger = { mode: "turns", every: 3 };
      const dialog = f.page.locator(".desk-settings");
      const panel = dialog.getByRole("region", { name: "模型压缩策略" });
      const open = async () => {
        await f.page.getByRole("button", { name: "设置", exact: true }).click();
        await dialog.getByRole("tab", { name: "实例配置" }).click();
        await dialog.locator(".desk-model-setup .ant-select").first().click();
        await f.page.locator(".ant-select-dropdown:visible").getByText(/Inactive/).click();
        await panel.getByText(/默认按预算的 60%/).waitFor();
      };
      await open();
      await choose(panel, "继承默认");
      await panel.getByRole("button", { name: "仅保存压缩策略" }).click();
      await f.page.getByText("压缩策略已保存").waitFor();
      await dialog.locator(".ant-modal-close").click();
      await dialog.waitFor({ state: "hidden" });
      await open();
      await panel.getByText("team/chat · 继承默认 · 60%").first().waitFor();
      assert.deepEqual(writes(f).map(r => [r.method, r.path, r.body]), [["POST", "/llm/profiles", {
        id: "inactive", expectedRevision: "read-version", models: [
          { model: "team/chat", compactionTrigger: { mode: "inherit" } }, { model: "other/chat" },
        ],
      }]]);
      assert.deepEqual(profile.models[1].compactionTrigger, { mode: "turns", every: 3 });
      assert.ok(await panel.evaluate(el => el.scrollWidth <= el.clientWidth + 1));
      await f.screenshot("desktop-model-compaction-inactive");
      assert.deepEqual(f.errors, []);
    } finally { await f.close(); }
  });
}
