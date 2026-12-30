/** 图与导航的独立UI条件；只用隔离合成图，不声明Rust领域/抽取/迁移或生产来源通过。 */
import assert from "node:assert/strict";
import type { Locator, Page, Route } from "playwright-core";
import { emptyMemoryGraphFixture, memoryGraphFixture } from "./memory-graph";
import { writes, type ConsoleFixture, type ConsoleRunner } from "./console-detail-regression";

interface MemoryRunner extends ConsoleRunner {
  openMemoryGraph(f: ConsoleFixture, handler?: (route: Route, fulfill: (body: unknown, status?: number) => Promise<void>) => void | Promise<void>): Promise<void>;
}
const views = ["chat", "flows", "tasks", "agent", "nexus", "models", "plugins", "graph", "automations", "memory", "knowledge", "skills", "approvals", "ledger", "activity", "settings"];
const viewports = [{ width: 1440, height: 900 }, { width: 390, height: 844 }, { width: 420, height: 480 }];
const route = async (page: Page, view: string) => {
  await page.evaluate((view) => { location.hash = `#/${view}`; }, view);
  await page.locator(`.app-shell[data-view="${view}"]`).waitFor();
};
const searchGraph = async (page: Page, query: string) => {
  const input = page.getByRole("searchbox", { name: "搜索实体名称或来源标题", exact: true });
  await input.fill(query); await input.press("Enter");
};
async function language(page: Page, code: "zh" | "en") {
  await page.evaluate(async ({ url, code }) => {
    const { useLang } = await import(url) as typeof import("../../webui/src/i18n/core"); useLang.getState().setLang(code);
  }, { url: `${new URL(page.url()).origin}/src/i18n/core.ts`, code });
}
async function openNavigation(page: Page, width: number) {
  if (width <= 860 && await page.locator(".mobile-nav-btn").getAttribute("aria-expanded") !== "true") {
    await page.getByRole("button", { name: "menu", exact: true }).click();
  }
}
async function assertNavigationGeometry(menu: Locator) {
  const boxes = await menu.locator('[data-view-key="automations"], [data-view-key="memory"], [data-view-key="knowledge"]').evaluateAll((elements) => elements.map((element) => {
    const row = element.getBoundingClientRect(); const icon = element.querySelector(".anticon")!.getBoundingClientRect();
    const label = element.querySelector(".nav-label")!.getBoundingClientRect();
    return { y: row.y, height: row.height, iconX: icon.x, labelX: label.x };
  }));
  assert.equal(boxes.length, 3);
  for (const box of boxes) {
    assert.ok(Math.abs(box.height - boxes[0].height) <= 1, "Three adjacent rows have the same height");
    assert.ok(Math.abs(box.iconX - boxes[0].iconX) <= 1, "Icons share the same slot");
    assert.ok(Math.abs(box.labelX - boxes[0].labelX) <= 1, "Labels have the same starting alignment");
  }
  assert.ok(boxes[0].y < boxes[1].y && boxes[1].y < boxes[2].y);
}

export async function registerMemoryManagementRegressions(runner: MemoryRunner) {
  for (const viewport of viewports) for (const lang of ["zh", "en"] as const) {
    await runner.test(`WebUI memory navigation names order keyboard and palette stay compatible ${lang} ${viewport.width}x${viewport.height}`, async () => {
      const f = await runner.fixture(false, viewport);
      try {
        await language(f.page, lang); await openNavigation(f.page, viewport.width);
        const menu = f.page.locator(".nav-menu");
        const names = lang === "zh" ? ["记忆图", "知识库"] : ["Memory Graph", "Knowledge Base"];
        assert.deepEqual(await menu.locator("[data-view-key]").evaluateAll((elements) => elements.map((element) => element.getAttribute("data-view-key"))), views);
        assert.deepEqual((await menu.locator("[data-view-key]").evaluateAll((elements) => elements.map((element) => element.getAttribute("data-view-key"))))
          .filter((key) => !["memory", "knowledge"].includes(key ?? "")), views.filter((key) => !["memory", "knowledge"].includes(key)), "All other navigation retains its relative order, including DAG");
        await assertNavigationGeometry(menu);
        for (const [index, view] of ["memory", "knowledge"].entries()) {
          const item = menu.getByRole("menuitem", { name: names[index], exact: true });
          assert.equal(await item.getAttribute("title"), names[index]);
          await item.focus(); assert.equal(await item.evaluate((element) => element === document.activeElement), true);
          await item.press("Enter"); await f.page.locator(`.app-shell[data-view="${view}"]`).waitFor();
          await f.page.getByRole("heading", { name: names[index], exact: true }).waitFor();
          assert.equal(new URL(f.page.url()).hash, `#/${view}`);
          if (view === "memory") {
            await f.page.getByRole("note").filter({ hasText: lang === "zh" ? "文件记忆模式未启用图查询" : "Graph queries are disabled in file-memory mode" }).waitFor();
            assert.equal(await f.page.locator(".memory-graph-panel, .memory-graph-node").count(), 0);
          } else {
            await f.page.locator('.knowledge-pane [data-scope="instance"]').waitFor();
            await runner.eventually(() => f.state.requests.some((request) => request.path === "/knowledge" && request.method === "GET"), "Opening the original knowledge route reads its instance-wide collection");
          }
          if (viewport.width <= 860) {
            await runner.eventually(() => f.page.locator(".mobile-nav-btn").evaluate((element) => element === document.activeElement), "Closed mobile navigation returns focus to its actual toggle");
            assert.equal(await f.page.locator(".mobile-nav-btn").getAttribute("aria-expanded"), "false");
            assert.equal(await menu.getByRole("menuitem").count(), 0, "Closed off-screen navigation cannot capture keyboard focus");
            await f.page.keyboard.press("Tab");
            assert.ok(await f.page.locator(".mobile-operation-target").evaluate((element) => element === document.activeElement));
            await f.page.keyboard.press("Tab");
            assert.ok(await f.page.evaluate(() => document.querySelector(".app-content")!.contains(document.activeElement)),
              "Tab from the mobile actions skips the entire closed drawer and reaches the actual page");
            await f.page.locator(".mobile-appbar").getByText(names[index], { exact: true }).waitFor();
          }
          await f.page.keyboard.press("Control+k"); const palette = f.page.locator(".cmd-palette");
          await palette.getByRole("textbox", { name: lang === "zh" ? "会话速查" : "Session palette", exact: true }).waitFor();
          await palette.getByRole("tab", { name: lang === "zh" ? "页面导航" : "Page navigation", exact: true }).click();
          const pages = palette.locator(".cmd-page-item"); assert.equal(await pages.count(), 16);
          assert.deepEqual(await pages.evaluateAll((elements) => elements.map((element) => element.getAttribute("data-page-key"))), views);
          const query = palette.getByRole("textbox", { name: lang === "zh" ? "页面导航" : "Page navigation", exact: true });
          await query.fill(names[index]); const command = palette.getByRole("button", { name: names[index], exact: true });
          await command.waitFor(); assert.equal(await palette.locator(".cmd-page-item").count(), 1);
          await query.press("Enter"); await palette.waitFor({ state: "hidden" });
          assert.equal(new URL(f.page.url()).hash, `#/${view}`);
          await openNavigation(f.page, viewport.width);
        }
        if (viewport.width > 860) {
          const expandedWidth = (await f.page.locator(".app-content").boundingBox())!.width;
          await f.page.getByRole("button", { name: lang === "zh" ? "折叠主导航" : "Collapse navigation", exact: true }).click();
          await f.page.locator(".app-sider.collapsed").waitFor();
          await runner.eventually(() => f.page.evaluate((width) => {
            const sidebar = document.querySelector(".app-sider")!.getBoundingClientRect();
            const content = document.querySelector(".app-content")!.getBoundingClientRect();
            return content.width > width && Math.abs(content.left - sidebar.right) <= 1;
          }, expandedWidth), "Collapsing the menu returns its space to the content without an empty grid gutter");
          for (const name of names) {
            const item = menu.getByRole("menuitem", { name, exact: true }); await item.focus();
            assert.equal(await item.evaluate((element) => element === document.activeElement), true);
            assert.equal(await item.getAttribute("title"), name);
          }
          await f.screenshot(`memory-navigation-collapsed-${lang}-${viewport.width}`);
          await f.page.getByRole("button", { name: lang === "zh" ? "展开主导航" : "Expand navigation", exact: true }).click();
          await f.page.locator(".app-sider.collapsed").waitFor({ state: "detached" });
        } else {
          await menu.getByRole("menuitem", { name: names[1], exact: true }).focus(); await f.page.keyboard.press("Escape");
          assert.equal(await f.page.locator(".mobile-nav-btn").getAttribute("aria-expanded"), "false");
          await runner.eventually(() => f.page.locator(".mobile-nav-btn").evaluate((element) => element === document.activeElement), "Esc on the real navigation item restores focus");
          await openNavigation(f.page, viewport.width); await assertNavigationGeometry(menu);
        }
        assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1), false);
        assert.ok(f.state.requests.filter((request) => request.path === "/knowledge").every((request) => !request.query.target && !request.query.agent), "Knowledge remains the same global API");
        assert.equal(f.state.requests.some(({ path }) => path.startsWith("/memory/graph")), false, "File memory and the knowledge route do not start graph requests");
        assert.deepEqual(writes(f), []); await f.screenshot(`memory-navigation-${lang}-${viewport.width}x${viewport.height}`);
      } finally { await f.close(); }
    });
  }

  await runner.test("WebUI memory page commands use the common unsaved guard and keep session search separate", async () => {
    const f = await runner.fixture();
    try {
      await route(f.page, "memory"); const editor = f.page.locator(".memory-wrap textarea");
      await runner.eventually(async () => await editor.isEnabled(), "Original file editor is ready"); await editor.fill("Unsent navigation guard draft");
      await f.page.keyboard.press("Control+k"); const palette = f.page.locator(".cmd-palette");
      await palette.getByRole("tab", { name: "页面导航", exact: true }).click();
      const query = palette.getByRole("textbox", { name: "页面导航", exact: true }); await query.fill("知识库");
      const before = f.state.requests.length;
      f.page.once("dialog", (dialog) => void dialog.dismiss()); await query.press("Enter");
      assert.equal(new URL(f.page.url()).hash, "#/memory"); assert.equal(await editor.inputValue(), "Unsent navigation guard draft");
      assert.equal(await palette.isVisible(), true); assert.equal(f.state.requests.slice(before).filter((request) => request.path === "/sessions/search").length, 0);
      f.page.once("dialog", (dialog) => void dialog.accept()); await query.press("Enter");
      await f.page.locator('.app-shell[data-view="knowledge"]').waitFor(); await palette.waitFor({ state: "hidden" });
      await f.page.keyboard.press("Control+k"); await palette.getByRole("tab", { name: "会话检索", exact: true }).click();
      f.state.overrides.set("/sessions/search", (_, fulfill) => fulfill({ query: "fixture-old-search", hits: [] }));
      const sessions = palette.getByRole("textbox", { name: "会话速查", exact: true }); await sessions.fill("fixture-old-search");
      await palette.getByText("无匹配会话", { exact: true }).waitFor();
      assert.ok(f.state.requests.some((request) => request.path === "/sessions/search" && request.query.q === "fixture-old-search" && request.query.limit === "12"));
      assert.deepEqual(writes(f), []);
    } finally { await f.close(); }
  });

  await runner.test("WebUI memory navigation scrolls the keyboard-selected page into view and resets when the shortcut closes 390px", async () => {
    const f = await runner.fixture(false, { width: 390, height: 844 });
    try {
      const palette = f.page.locator(".cmd-palette");
      await f.page.keyboard.press("Control+k"); await palette.getByRole("tab", { name: "页面导航", exact: true }).click();
      const query = palette.getByRole("textbox", { name: "页面导航", exact: true });
      await query.focus();
      const pageKeys = palette.locator(".cmd-page-item");
      const knowledgeIndex = await pageKeys.evaluateAll((buttons) => buttons.findIndex((button) => button.getAttribute("data-page-key") === "knowledge"));
      assert.ok(knowledgeIndex > 0);
      for (let step = 1; step <= knowledgeIndex; step++) {
        await query.press("ArrowDown");
        await runner.eventually(() => pageKeys.nth(step).evaluate((button) => button.classList.contains("on")), `ArrowDown selects page ${step + 1} before the next key event`);
      }
      const selected = palette.locator(".cmd-page-item.on");
      assert.equal(await selected.getAttribute("aria-label"), "知识库");
      assert.ok(await selected.evaluate((button) => {
        const box = button.getBoundingClientRect(); const panel = button.closest(".cmd-body")!.getBoundingClientRect();
        return box.top >= panel.top - 1 && box.bottom <= panel.bottom + 1;
      }), "The selected page must be visible without manually scrolling the dialog");
      await query.press("Enter"); await palette.waitFor({ state: "hidden" });
      await f.page.locator('.knowledge-pane [data-scope="instance"]').waitFor();
      await f.page.keyboard.press("Control+k"); await palette.getByRole("tab", { name: "页面导航", exact: true }).click();
      await query.fill("记忆图"); await f.page.keyboard.press("Control+k"); await palette.waitFor({ state: "hidden" });
      await f.page.keyboard.press("Control+k");
      assert.equal(await palette.getByRole("textbox", { name: "会话速查", exact: true }).inputValue(), "");
      assert.equal(f.state.requests.some(({ path }) => path === "/sessions/search"), false);
      assert.equal(new URL(f.page.url()).hash, "#/knowledge"); assert.deepEqual(writes(f), []);
    } finally { await f.close(); }
  });

  await runner.test("WebUI memory graph source-only progress is read-only and a failed reread keeps the last real counts 390px", async () => {
    const f = await runner.fixture(false, { width: 390, height: 844 });
    try {
      f.state.overrides.set("/memory/graph/status", (_, fulfill) => fulfill({ target: "single:machina", managementOnly: true, readOnly: true,
        counts: { pending: 3, running: 1, complete: 0, failed: 2 }, extractionTriggered: false, migrationTriggered: false }));
      await runner.openMemoryGraph(f, (_, fulfill) => fulfill({ state: "source_only", managementOnly: true, readOnly: true,
        managementCapabilities: { edit: false, migration: false }, graph: null }));
      const panel = f.page.locator(".memory-graph-panel");
      await panel.getByText("当前仅有合法来源，尚无已提交图。读取不会触发迁移或模型调用。", { exact: true }).waitFor();
      const counts = panel.getByText("当前可见来源：待处理 3 · 已领取 1 · 已完成 0 · 失败 2", { exact: true });
      await counts.waitFor(); assert.equal(await panel.locator("[data-entity-id], [data-assertion-id]").count(), 0);
      assert.equal(await panel.getByRole("button", { name: "导出完整图备份", exact: true }).isDisabled(), true);
      f.state.overrides.set("/memory/graph/status", (_, fulfill) => fulfill({ error: "fixture source progress unavailable" }, 503));
      await panel.getByRole("button", { name: "刷新", exact: true }).click();
      await panel.locator('[data-read-state="stale"]').getByText(/fixture source progress unavailable/).waitFor();
      await counts.waitFor();
      const reads = f.state.requests.filter(({ path }) => path.startsWith("/memory/graph"));
      assert.ok(reads.every(({ path, method, query }) => ["/memory/graph", "/memory/graph/status"].includes(path) && method === "GET" && query.target === "single:machina"));
      assert.deepEqual(writes(f), []); await f.screenshot("memory-graph-source-only-stale-390");
    } finally { await f.close(); }
  });

  await runner.test("WebUI memory neighborhood explicit seed inactive filter limits and source-only empty are visible without writes", async () => {
    const f = await runner.fixture();
    try {
      await runner.openMemoryGraph(f, (request, fulfill) => {
        const params = new URL(request.request().url()).searchParams;
        if (!params.get("q") && !params.get("seed")) return fulfill(emptyMemoryGraphFixture());
        if (params.get("q") === "empty") return fulfill(emptyMemoryGraphFixture());
        const graph = memoryGraphFixture(params.has("seed") ? "Seed project" : "Search project");
        graph.graph!.neighborhood.truncated = true;
        if (params.get("includeInactive") === "true") graph.graph!.neighborhood.entities[1].status = "forgotten";
        return fulfill(graph);
      });
      const panel = f.page.locator(".memory-graph-panel"); await panel.getByText("先搜索或选择已有来源邻域；不会首屏加载全图。", { exact: true }).waitFor();
      assert.equal(await panel.locator("[data-entity-id]").count(), 0); await searchGraph(f.page, "fixture-search");
      const entities = panel.getByRole("region", { name: "实体清单", exact: true });
      await entities.getByRole("button", { name: "Search project", exact: true }).waitFor();
      await panel.getByText("已到本次查询上限，可缩小搜索或另查邻域", { exact: false }).waitFor();
      const first = entities.locator(".ant-list-item").filter({ hasText: "Search project" });
      await first.getByRole("button", { name: "查询邻域", exact: true }).focus(); await f.page.keyboard.press("Enter");
      await entities.getByRole("button", { name: "Seed project", exact: true }).waitFor();
      assert.ok(f.state.requests.some((request) => request.path === "/memory/graph" && request.query.seed === "project-a" && request.query.seedKind === "entity" && !request.query.q));
      await panel.getByRole("checkbox", { name: "管理检查：包含非当前/已遗忘图记录（仍核对来源权限）", exact: true }).check();
      await entities.locator(".ant-list-item").filter({ hasText: "数据库B" }).getByText("已遗忘", { exact: true }).waitFor();
      assert.ok(f.state.requests.some((request) => request.path === "/memory/graph" && request.query.includeInactive === "true" && request.query.seed === "project-a"));
      await searchGraph(f.page, "empty"); await panel.getByText("当前范围内没有可见的有效邻域；不代表其他范围没有记忆。", { exact: true }).waitFor();
      assert.equal(await entities.getByRole("button").count(), 0); assert.equal(await panel.locator("[data-entity-id], [data-assertion-id]").count(), 0);
      assert.deepEqual(writes(f), []);
    } finally { await f.close(); }
  });

  for (const invalid of ["nodes", "relations", "bytes"] as const) {
    await runner.test(`WebUI memory graph rejects an over-limit ${invalid} response instead of rendering a partial valid neighborhood`, async () => {
      const f = await runner.fixture();
      try {
        await runner.openMemoryGraph(f, (request, fulfill) => {
          if (!new URL(request.request().url()).searchParams.has("q")) return fulfill(emptyMemoryGraphFixture());
          const graph = memoryGraphFixture(); const data = graph.graph!.neighborhood;
          if (invalid === "nodes") data.entities.push(...Array.from({ length: 252 }, (_, i) => ({ ...data.entities[0], id: `over-node-${i}` })));
          if (invalid === "relations") data.relations = Array.from({ length: 511 }, (_, i) => ({ ...data.relations[0], id: `over-relation-${i}` }));
          if (invalid === "bytes") data.entities.push(...Array.from({ length: 24 }, (_, i) => ({ ...data.entities[0], id: `over-bytes-${i}`, aliases: Array(16).fill("long".repeat(50)) })));
          return fulfill(graph);
        });
        await searchGraph(f.page, "over-limit"); const panel = f.page.locator(".memory-graph-panel");
        await panel.getByText(/图响应结构、引用或版本无效/).waitFor();
        assert.equal(await panel.locator("[data-entity-id], [data-assertion-id]").count(), 0);
        assert.equal(await panel.getByRole("button", { name: "导出完整图备份", exact: true }).isDisabled(), true);
        assert.deepEqual(writes(f), []);
      } finally { await f.close(); }
    });
  }

  await runner.test("WebUI memory graph revision conflict retries only in a newly opened current-version editor without replay", async () => {
    const f = await runner.fixture(); let revision = 7;
    try {
      await runner.openMemoryGraph(f, (request, fulfill) => fulfill(new URL(request.request().url()).searchParams.has("q") ? memoryGraphFixture("项目A", revision) : emptyMemoryGraphFixture(revision)));
      await searchGraph(f.page, "项目A"); const panel = f.page.locator(".memory-graph-panel");
      const openEditor = async () => {
        await panel.getByRole("region", { name: "实体清单", exact: true }).getByRole("button", { name: "项目A", exact: true }).click();
        await f.page.locator(".memory-graph-drawer:visible").getByRole("button", { name: "修订图记录", exact: true }).click();
        return f.page.getByRole("dialog", { name: "修订图记录", exact: true });
      };
      let modal = await openEditor(); await modal.getByRole("textbox", { name: "名称或谓词", exact: true }).fill("Manual conflict draft");
      f.state.overrides.set("/memory/graph/edits", (_, fulfill) => { revision = 8; return fulfill({ error: "fixture concurrent revision conflict", replayAllowed: false }, 409); });
      await modal.getByRole("checkbox").check(); await modal.getByRole("button", { name: "保存", exact: true }).click();
      await modal.getByText(/fixture concurrent revision conflict/).waitFor();
      await modal.getByRole("button", { name: "重读图状态（不重基草稿）", exact: true }).click();
      await runner.eventually(async () => f.state.requests.filter((request) => request.path === "/memory/graph" && request.query.q === "项目A").length >= 2, "Explicit reread obtains the new revision");
      assert.equal(await modal.getByRole("textbox", { name: "名称或谓词", exact: true }).inputValue(), "Manual conflict draft");
      assert.equal(await modal.getByRole("button", { name: "保存", exact: true }).isDisabled(), true);
      await modal.getByText("冻结对象 single:machina · 图 revision 7", { exact: true }).waitFor();
      await modal.getByRole("button", { name: "取消", exact: true }).click();
      const discard = f.page.getByRole("dialog", { name: "放弃未保存的修改？", exact: true });
      await discard.getByRole("button", { name: "放弃修改", exact: true }).click();
      await modal.waitFor({ state: "hidden" }); await discard.waitFor({ state: "hidden" });
      // 原详情抽屉仍是真实打开的；明确关闭再选实体，不穿过其遮罩重开或用force冒充可操作。
      const originalDetail = f.page.locator(".memory-graph-drawer:visible");
      await originalDetail.locator(".ant-drawer-close").click();
      // AntD保留占满viewport的portal根；真正退休的是内容wrapper和mask，不把根存在当抽屉仍打开。
      await originalDetail.locator(".ant-drawer-content-wrapper").waitFor({ state: "hidden" });
      await originalDetail.locator(".ant-drawer-mask").waitFor({ state: "hidden" });
      assert.equal(await f.page.locator(".memory-graph-drawer.ant-drawer-open").count(), 0);
      modal = await openEditor(); await modal.getByText("冻结对象 single:machina · 图 revision 8", { exact: true }).waitFor();
      assert.equal(await modal.getByRole("textbox", { name: "名称或谓词", exact: true }).inputValue(), "项目A", "The new editor does not silently reuse or rebase the failed draft");
      await modal.getByRole("textbox", { name: "名称或谓词", exact: true }).fill("Explicitly retyped current draft");
      f.state.overrides.set("/memory/graph/edits", (request, fulfill) => {
        assert.deepEqual(request.request().postDataJSON(), { expectedRevision: 8, command: { action: "revise_entity", target: { id: "project-a", expectedRevision: 3 }, label: "Explicitly retyped current draft", aliases: [] } });
        revision = 9; return fulfill({ committed: true, target: "single:machina", receipt: { changeId: "manual-new-cas-only", revision, recordsChanged: 1 } });
      });
      await modal.getByRole("checkbox").check(); await modal.getByRole("button", { name: "保存", exact: true }).click(); await modal.waitFor({ state: "hidden" });
      assert.deepEqual(writes(f).map((request) => (request.body as { expectedRevision: number }).expectedRevision), [7, 8]);
    } finally { await f.close(); }
  });

  for (const viewport of viewports) {
    await runner.test(`WebUI memory graph long names source paths and failed drafts remain keyboard-readable ${viewport.width}x${viewport.height}`, async () => {
      const f = await runner.fixture(false, viewport);
      const label = `Project-${"long-name-".repeat(18)}`; const sourceTitle = `fixture/${"source-path-".repeat(15)}`;
      const error = `fixture-long-graph-error-${"unbroken-path-".repeat(50)}END-OF-GRAPH-ERROR`;
      try {
        await runner.openMemoryGraph(f, (request, fulfill) => {
          if (!new URL(request.request().url()).searchParams.has("q")) return fulfill(emptyMemoryGraphFixture());
          const graph = memoryGraphFixture(label); graph.graph!.neighborhood.sources[0].title = sourceTitle; return fulfill(graph);
        });
        await searchGraph(f.page, "long"); const panel = f.page.locator(".memory-graph-panel");
        const item = panel.getByRole("region", { name: "实体清单", exact: true }).getByRole("button", { name: label, exact: true });
        await item.focus(); await item.press("Enter"); const drawer = f.page.locator(".memory-graph-drawer:visible");
        await drawer.getByRole("heading", { name: label, exact: true }).waitFor(); await drawer.getByText(`${sourceTitle} · v2`, { exact: true }).waitFor();
        f.state.overrides.set("/memory/graph/source/source-a", (_, fulfill) => fulfill({ target: "single:machina", managementOnly: true, readOnly: true,
          source: { sourceId: "source-a", sourceVersion: 2, currentVersion: 2, forgotten: false, title: sourceTitle, body: `${label} source body`, kind: "fact" } }));
        const openSource = drawer.locator("section").filter({ hasText: sourceTitle }).getByRole("button", { name: "查看来源原版本", exact: true });
        await openSource.focus(); await openSource.press("Enter");
        const source = f.page.locator(".memory-graph-source:visible"); await source.getByRole("heading", { name: sourceTitle, exact: true }).waitFor();
        assert.equal(await source.locator("pre").innerText(), `${label} source body`);
        await f.page.keyboard.press("Escape"); await source.waitFor({ state: "hidden" });
        await drawer.getByRole("button", { name: "修订图记录", exact: true }).focus(); await f.page.keyboard.press("Enter");
        const modal = f.page.getByRole("dialog", { name: "修订图记录", exact: true });
        await modal.getByRole("textbox", { name: "名称或谓词", exact: true }).fill("Retain keyboard-only long-error draft");
        f.state.overrides.set("/memory/graph/edits", (_, fulfill) => fulfill({ error, replayAllowed: false }, 503));
        await modal.getByRole("checkbox").check(); const save = modal.getByRole("button", { name: "保存", exact: true }); await save.focus(); await save.press("Enter");
        await modal.getByText(new RegExp("END-OF-GRAPH-ERROR")).waitFor();
        assert.equal(await modal.getByRole("textbox", { name: "名称或谓词", exact: true }).inputValue(), "Retain keyboard-only long-error draft");
        assert.equal(await save.isDisabled(), true);
        assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1), false);
        assert.ok(await modal.evaluate((element) => element.scrollWidth <= element.clientWidth + 1));
        assert.equal(writes(f).length, 1); await f.screenshot(`memory-graph-long-error-keyboard-${viewport.width}x${viewport.height}`);
      } finally { await f.close(); }
    });

    await runner.test(`WebUI file memory keeps full original path failed draft and explicit save without graph requests ${viewport.width}x${viewport.height}`, async () => {
      const f = await runner.fixture(false, viewport);
      let release = () => {}; const gate = new Promise<void>((resolve) => { release = resolve; }); let attempts = 0;
      const file = `/fixture/${"long-source-path/".repeat(28)}${"x".repeat(160)}/MEMORY.md`; const draft = "Unsent file-mode original target draft";
      try {
        f.state.overrides.set("/memory/md", (_, fulfill) => fulfill({ content: "Original file mode content", path: file }));
        await route(f.page, "memory"); const pane = f.page.locator(".memory-wrap"); const editor = pane.locator("textarea");
        await runner.eventually(async () => await editor.isEnabled() && await editor.inputValue() === "Original file mode content", "The original file read settles");
        assert.ok((await pane.innerText()).includes(file));
        assert.ok(await pane.locator(".memory-file-hint").evaluate((hint) => hint.scrollWidth <= hint.clientWidth + 1));
        await editor.focus(); await editor.fill(draft);
        f.state.overrides.set("/memory/md", async (request, fulfill) => {
          assert.equal(request.request().method(), "PUT"); attempts += 1; await gate;
          return fulfill({ error: "fixture file save rejected" }, 409);
        });
        const save = pane.getByRole("button", { name: /^保\s*存$/ }); await save.focus(); await save.press("Enter");
        await runner.eventually(() => attempts === 1, "The original file save is held inside the real request");
        await save.getByRole("img", { name: "loading", exact: true }).waitFor();
        assert.equal(await save.getAttribute("aria-busy"), "true");
        assert.ok((await save.ariaSnapshot()).startsWith('- button "保存"'), "The original action name survives real loading decoration");
        await save.press("Enter"); assert.equal(await editor.isDisabled(), true);
        assert.equal(attempts, 1, "A repeated key while the original file write is pending cannot send twice");
        if (viewport.width === 390) {
          const palette = f.page.locator(".cmd-palette"); const dialogs: string[] = [];
          f.page.on("dialog", (dialog) => { dialogs.push(dialog.type()); void dialog.dismiss(); });
          await f.page.keyboard.press("Control+k"); await palette.getByRole("tab", { name: "页面导航", exact: true }).click();
          const query = palette.getByRole("textbox", { name: "页面导航", exact: true });
          await query.fill("知识库"); await query.press("Enter");
          assert.deepEqual(dialogs, [], "Pending writes cannot be discarded even through a confirmation");
          assert.equal(await palette.isVisible(), true); assert.equal(new URL(f.page.url()).hash, "#/memory");
          await query.press("Escape"); await palette.waitFor({ state: "hidden" });
        }
        release();
        await f.page.getByText(/fixture file save rejected/).waitFor(); assert.equal(await editor.inputValue(), draft);
        await runner.eventually(async () => await save.getAttribute("aria-busy") === "false" && await editor.isEnabled()
          && !(await save.getAttribute("class"))?.includes("ant-btn-loading"), "The rejected explicit save actually settles");
        f.state.overrides.set("/memory/md", (request, fulfill) => {
          assert.equal(new URL(request.request().url()).searchParams.get("target"), "single:machina");
          assert.deepEqual(request.request().postDataJSON(), { content: draft }); return fulfill({ ok: true });
        });
        await save.focus(); await save.press("Enter"); await f.page.getByText("memory.md 已保存（下一轮对话即注入）", { exact: true }).waitFor();
        assert.equal(await editor.inputValue(), draft); assert.equal(await pane.locator(".memory-graph-node").count(), 0);
        assert.equal(f.state.requests.filter((request) => request.path.startsWith("/memory/graph")).length, 0);
        assert.deepEqual(writes(f).map(({ path, method, query }) => ({ path, method, query })), Array(2).fill({ path: "/memory/md", method: "PUT", query: { target: "single:machina" } }));
        assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1), false); await f.screenshot(`memory-file-mode-${viewport.width}x${viewport.height}`);
      } finally { release(); await f.close(); }
    });
  }
}
