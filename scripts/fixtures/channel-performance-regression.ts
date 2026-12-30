/** 真App的页签与只读轮询回归；用虚拟时钟/可见性事件，不连接外部通道。 */
import assert from "node:assert/strict";
import type { Page } from "playwright-core";
import type { UiFixture } from "../ui-regression";
import { nonAuthenticationWrites } from "./request-oracle";

interface Runner {
  fixture(desktop?: boolean, viewport?: { width: number; height: number }, virtualClock?: boolean): Promise<UiFixture>;
  test(name: string, run: () => Promise<void>): Promise<void>;
  eventually(check: () => boolean | Promise<boolean>, note: string): Promise<void>;
  waitForSession(page: Page, id: string, options?: { connected?: boolean }): Promise<void>;
}

const frames = (page: Page) => page.evaluate(() => new Promise<void>((done) => requestAnimationFrame(() => requestAnimationFrame(() => done()))));
const setVisibility = (page: Page, value: DocumentVisibilityState) => page.evaluate((value) => {
  Object.defineProperty(document, "visibilityState", { configurable: true, value });
  document.dispatchEvent(new Event("visibilitychange"));
}, value);

export async function registerChannelPerformanceRegressions(runner: Runner) {
  await runner.test("WebUI console channel status polling is serial, pauses when hidden and isolates inactive tab errors", async () => {
    const f = await runner.fixture(false, undefined, true);
    let release = () => {};
    const held = new Promise<void>((done) => { release = done; });
    let calls = 0;
    try {
      f.state.overrides.set("/channels", (_, fulfill) => fulfill([{ id: "channel-perf", type: "telegram", account: "Polling fixture", enabled: true, group: "single:machina", createdAt: "2026-12-23T00:00:00Z" }]));
      f.state.overrides.set("/channels/status", async (_, fulfill) => {
        const call = ++calls;
        if (call === 1) await held;
        if (call === 2) return fulfill({ error: "fixture status unavailable" }, 503);
        return fulfill({ "channel-perf": { state: "ok", detail: `state-${call}`, at: "2026-12-23T00:00:00Z" } });
      });
      await f.page.evaluate(() => { location.hash = "#/nexus"; });
      const pane = f.page.locator(".channels-pane");
      const row = pane.locator('tr[data-row-key="channel-perf"]');
      await row.getByText("channel-perf", { exact: true }).waitFor();
      assert.match(await row.innerText(), /Polling fixture/);
      await runner.eventually(() => calls === 1, "The original status request is genuinely held");
      const sockets = f.state.sockets.length;
      await f.page.clock.runFor(20_000);
      assert.equal(calls, 1, "Four nominal intervals cannot overlap a pending status GET");
      release(); await pane.getByText("已连接", { exact: true }).waitFor();
      await setVisibility(f.page, "hidden");
      await f.page.clock.runFor(20_000); assert.equal(calls, 1, "A hidden document does not poll");
      await setVisibility(f.page, "visible");
      await pane.locator('[data-read-state="stale"]').getByText(/fixture status unavailable/).waitFor();
      assert.equal(calls, 2);
      assert.equal(await pane.getByText("已连接", { exact: true }).count(), 1, "A failed status read keeps the last confirmed snapshot");
      const tabs = pane.locator(".page-head .ant-segmented-item");
      await tabs.filter({ hasText: "智能接入" }).click();
      await pane.locator(".nexus-panel").waitFor();
      assert.equal(await pane.locator(':scope > [data-read-state]').count(), 0, "Account failures cannot describe another tab");
      assert.equal(await pane.locator(".page-head").getByRole("button", { name: "刷新", exact: true }).count(), 0);
      await f.page.clock.runFor(20_000); assert.equal(calls, 2);
      await tabs.filter({ hasText: "账号通道" }).click();
      await runner.eventually(() => calls === 3, "Reopening accounts issues exactly one new status read");
      await pane.locator('[data-read-state="stale"]').waitFor({ state: "hidden" });
      await pane.getByText("已连接", { exact: true }).waitFor();
      assert.deepEqual(nonAuthenticationWrites(f.state.requests), []);
      assert.equal(f.state.sockets.length, sockets);
      await runner.waitForSession(f.page, "a", { connected: true });
    } finally { release(); await f.close(); }
  });

  await runner.test("WebUI console channel directory opens without account requests or unrelated refresh controls 390px", async () => {
    const f = await runner.fixture(false, { width: 390, height: 844 });
    try {
      const before = f.state.requests.length;
      await f.page.evaluate(() => { location.hash = "#/nexus/directory"; });
      const pane = f.page.locator(".channels-pane");
      await pane.locator(".connection-directory").waitFor();
      await pane.locator(".connection-directory-error").waitFor();
      await frames(f.page);
      assert.equal(f.state.requests.slice(before).some((r) => ["/channels", "/channels/status", "/plugins"].includes(r.path)), false);
      assert.equal(await pane.locator(".page-head").getByRole("button", { name: "刷新", exact: true }).count(), 0);
      assert.equal(await pane.locator(':scope > [data-read-state]').count(), 0);
      await pane.locator(".page-head .ant-segmented-item").filter({ hasText: "身份配对" }).click();
      await pane.locator(".connection-directory").waitFor({ state: "hidden" });
      await runner.eventually(() => f.state.requests.some((r) => r.path === "/identity/list"), "The identity tab reads only its own source");
      assert.equal(f.state.requests.slice(before).some((r) => ["/channels", "/channels/status", "/plugins"].includes(r.path)), false);
      assert.deepEqual(nonAuthenticationWrites(f.state.requests.slice(before)), []);
      assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1), false);
      await f.screenshot("console-channel-independent-tabs-390");
      await runner.waitForSession(f.page, "a", { connected: true });
    } finally { await f.close(); }
  });
}
