/** 两个客户端使用同一隔离 REST/WS runner；只观察 UI、原始请求及快照，不启动实际执行。 */
import assert from "node:assert/strict";
import type { Locator, Page } from "playwright-core";
import type { UiFixture } from "../ui-regression";
import type { GroupMeta } from "../../client/src/api/core";
import { peerFixture } from "./peer";
import { nonAuthenticationWrites } from "./request-oracle";
import { confirmButton } from "./settled-modal";

interface Runner {
  fixture(desktop: boolean, viewport: { width: number; height: number }): Promise<UiFixture>;
  test(name: string, run: () => Promise<void>): Promise<void>;
  eventually(check: () => boolean | Promise<boolean>, note: string): Promise<void>;
  storeUrl(page: Page): string;
  selectSession(page: Page, id: string): Promise<void>;
  waitForSession(page: Page, id: string, options: { connected: boolean }): Promise<void>;
}

const viewport = { width: 390, height: 844 };
const group: GroupMeta = { id: "peer-fixture", name: "Pair", groupType: "peer", builtin: false, description: "", createdAt: "" };
const members = ["reviewer", "tester"].map((identifier) => ({ id: identifier, identifier, name: identifier,
  description: "isolated", domain: "fixture", tier: "unit", capabilities: [], tools: [], whenToCall: "fixture" }));
const health = { ok: true, features: ["peer-agent-groups-v1", "session-workspace-v1", "session-target-v1", "operation-scope-v1", "approval-target-v1"] };
const writes = (f: UiFixture) => nonAuthenticationWrites(f.state.requests).map(({ path, method, body }) => ({ path, method, body }));
const instance = (board: Locator, index: number) => board.locator(`[data-peer-instance="instance-${index}"]`);
const stop = (board: Locator, index: number) => instance(board, index).getByRole("button", { name: "仅停止此实例", exact: true });
async function fits(area: Locator) {
  const size = await area.evaluate((node) => ({ viewport: innerWidth, page: document.documentElement.scrollWidth,
    area: node.clientWidth, content: node.scrollWidth, desk: document.querySelector(".desk-app")?.scrollWidth,
    wide: Array.from(document.querySelectorAll(".desk-app, .desk-app > *, .desk-main, .desk-chat, .ant-modal, .ant-modal-container"))
      .filter((item) => item.scrollWidth > innerWidth).map((item) => [item.className, item.clientWidth, item.scrollWidth]),
  }));
  assert.ok(size.content <= size.area + 1 && size.page <= size.viewport + 1, `The active control and page fit 390px: ${JSON.stringify(size)}`);
}
const option = (page: Page, label: string) => page.locator(".ant-select-dropdown:visible").getByText(label, { exact: true });
const confirm = (page: Page) => page.locator(".ant-modal-confirm:visible");
const accept = (page: Page) => confirmButton(confirm(page)).click();

function directory(f: UiFixture) {
  f.state.overrides.set("/health", (_, fulfill) => fulfill(health));
  f.state.overrides.set("/singles", (_, fulfill) => fulfill({ singles: [...members, { ...members[0], identifier: "machina", name: "Fixture Agent" }] }));
  f.state.overrides.set("/groups/peer-fixture/agents", (_, fulfill) => fulfill(members));
  f.state.overrides.set("/groups/peer-fixture/overview", (_, fulfill) => fulfill({ agents: 2, sessions: 0, playbooks: 0, memory: {}, agentStats: [] }));
  f.state.overrides.set("/agents", (_, fulfill) => fulfill(members));
}

async function createForm(f: UiFixture, desktop: boolean) {
  const page = f.page;
  if (!desktop) {
    await page.evaluate(() => { location.hash = "#/agent"; });
    await page.locator("#directory-single-reviewer").waitFor();
  }
  await page.getByRole("button", { name: /新建组$/ }).click();
  const modal = page.getByRole("dialog", { name: "新建智能体组", exact: true });
  const name = modal.getByRole("textbox", { name: desktop ? "组名称" : "组名", exact: true });
  await name.fill(group.name);
  await modal.getByRole("textbox", { name: desktop ? "组标识（可选）" : "组 ID（可选）", exact: true }).fill(group.id);
  await modal.getByText("层级组", { exact: true }).waitFor();
  await modal.getByRole("combobox", { name: "组类型", exact: true }).click();
  await option(page, "平级组 · 无固定主智能体").click();
  await modal.getByText(/新组至少两成员，不设置固定 primary/).waitFor();
  assert.equal(await modal.getByText("从模板创建", { exact: true }).count(), 0);
  assert.equal(await modal.getByRole("combobox").count(), 2, "Only type and member selection; no primary");
  const choose = modal.getByRole("combobox", { name: "复制为平级成员的独立档案", exact: true });
  const submit = modal.locator(".ant-modal-footer .ant-btn-primary");
  await choose.click(); await option(page, "reviewer · reviewer").click(); await name.click();
  await submit.click(); await modal.locator(".ant-form-item-explain-error").first().waitFor();
  assert.deepEqual(writes(f), [], "One member cannot create a group");
  await choose.click(); await option(page, "tester · tester").click(); await name.click();
  await fits(modal);
  return { modal, submit };
}

async function openBoard(runner: Runner, f: UiFixture) {
  directory(f);
  const root = { ...f.state.sessions[0], id: "pair", title: "Peer root", groupId: group.id, groupType: "peer" as const };
  const run = peerFixture(root.id);
  for (const member of run.instances) member.name = "Reviewer";
  const path = `/sessions/${root.id}/peer-runs`;
  const detail = `${path}/${run.id}`;
  f.state.sessions.push(root, ...run.instances.map((member) => ({ ...root, id: member.evidenceSession, title: `sub:${member.id}`, parentSession: root.id })));
  f.state.overrides.set("/groups", (_, fulfill) => fulfill({ active: "default", groups: [group] }));
  f.state.overrides.set(path, (_, fulfill) => fulfill([run]));
  f.state.overrides.set(detail, (_, fulfill) => fulfill(run));
  await runner.selectSession(f.page, root.id);
  await runner.waitForSession(f.page, root.id, { connected: true });
  const board = f.page.getByTestId("peer-board");
  await board.getByText("平级实例与任务板", { exact: true }).click();
  await runner.eventually(() => stop(board, 1).isEnabled(), "The original peer snapshot is actionable");
  return { board, run, root, detail };
}

export async function registerPeerManagementRegressions(runner: Runner) {
  for (const desktop of [false, true]) {
    const client = desktop ? "Desktop" : "WebUI";
    await runner.test(`${client} peer management creates an explicit two-member group without a primary or target change 390px`, async () => {
      const f = await runner.fixture(desktop, viewport);
      try {
        directory(f); let created = false;
        f.state.overrides.set("/groups", (route, fulfill) => {
          if (route.request().method() === "POST") { created = true; return fulfill(group); }
          return fulfill({ active: "default", groups: created ? [group] : [] });
        });
        const { modal, submit } = await createForm(f, desktop);
        await f.screenshot(`peer-create-${client}-390`);
        await submit.click(); await modal.waitFor({ state: "hidden" });
        assert.deepEqual(writes(f), [{ path: "/groups", method: "POST", body: { name: group.name, id: group.id, groupType: "peer", memberIds: ["reviewer", "tester"] } }]);
        if (!desktop) {
          const pane = f.page.locator(".group-settings-page");
          await pane.getByText("平级组 · 无固定主智能体", { exact: true }).waitFor();
          await pane.locator(".group-member-row").nth(1).waitFor(); assert.equal(await pane.locator(".group-primary-card").count(), 0);
        }
        await runner.waitForSession(f.page, "a", { connected: true });
      } finally { await f.close(); }
    });

    await runner.test(`${client} peer management rejects a creation receipt for another group and retains the original form 390px`, async () => {
      const f = await runner.fixture(desktop, viewport);
      try {
        directory(f);
        f.state.overrides.set("/groups", (route, fulfill) => fulfill(route.request().method() === "POST" ? { ...group, id: "wrong-id" } : { groups: [] }));
        const { modal, submit } = await createForm(f, desktop);
        await submit.click(); await modal.getByText(/平级组创建未获确认/).waitFor();
        assert.equal(await submit.isDisabled(), true);
        assert.equal(await modal.getByRole("textbox").first().inputValue(), group.name);
        assert.deepEqual(writes(f).map((item) => item.path), ["/groups"]);
        assert.equal(f.state.requests.some(({ path }) => path.includes("wrong-id")), false);
      } finally { await f.close(); }
    });

    await runner.test(`${client} peer management requires an explicit primary for conversion and locks an unconfirmed result 390px`, async () => {
      const f = await runner.fixture(desktop, viewport);
      try {
        const { root } = await openBoard(runner, f);
        if (desktop) await f.page.getByRole("button", { name: "组类型", exact: true }).click();
        else {
          await f.page.evaluate(() => { location.hash = "#/agent"; });
          await f.page.locator(`#directory-group-${group.id}`).getByRole("button", { name: /组设置/ }).click();
        }
        const panel = f.page.getByTestId("group-type-control");
        const convert = panel.getByRole("button", { name: "显式转换组类型", exact: true });
        assert.equal(await convert.isDisabled(), true);
        await panel.getByRole("combobox", { name: "转换回层级组的主智能体", exact: true }).click();
        await option(f.page, "tester · tester").click();
        await convert.click(); await confirm(f.page).getByText(/转换回层级组的主智能体 · tester/).waitFor();
        assert.match(await confirm(f.page).innerText(), /平级组 · 无固定主智能体 → 层级组/);
        assert.deepEqual(writes(f), []);
        const path = `/groups/${group.id}/type`;
        f.state.overrides.set(path, (_, fulfill) => fulfill({ error: "group_type_unconfirmed" }, 503));
        await accept(f.page); await panel.getByText(/转换回执待核验/).waitFor();
        assert.equal(await convert.isDisabled(), true);
        await panel.getByRole("button", { name: "重新读取快照", exact: true }).click();
        await panel.getByText(/转换回执待核验/).waitFor({ state: "hidden" });
        assert.equal(await convert.isDisabled(), true, "Rereading does not reselect the old primary");
        assert.deepEqual(writes(f), [{ path, method: "PUT", body: { expectedType: "peer", groupType: "hierarchical", primary: "tester" } }]);
        await runner.waitForSession(f.page, root.id, { connected: true });
      } finally { await f.close(); }
    });

    await runner.test(`${client} peer management preserves the reporter slot when removing a preceding instance 390px`, async () => {
      const f = await runner.fixture(desktop, viewport);
      try {
        const { board, root } = await openBoard(runner, f);
        await board.getByText("平级实例与任务板", { exact: true }).click();
        const roster = f.page.getByTestId("peer-roster"); await roster.locator("summary").click();
        await roster.getByRole("button", { name: "增加实例", exact: true }).click();
        await roster.getByRole("combobox", { name: "任务汇报者", exact: true }).click();
        await option(f.page, "3 · reviewer").click();
        await roster.getByRole("button", { name: "移除此槽", exact: true }).nth(1).click();
        await roster.getByText("2 · reviewer", { exact: true }).waitFor();
        await fits(roster); await f.screenshot(`peer-roster-${client}-390`);
        assert.deepEqual(writes(f), []);
        await roster.locator("summary").click();
        const text = "Isolated pair request";
        await f.page.locator(desktop ? "#input" : ".chat-composer textarea").fill(text);
        await f.page.locator(desktop ? "#btn-send" : ".composer-send").click();
        await runner.eventually(() => writes(f).length > 0, "The explicit new request reaches the isolated chat endpoint");
        assert.deepEqual(writes(f), [{ path: `/sessions/${root.id}/chat`, method: "POST", body: { text, peer: { instances: ["reviewer", "reviewer"], reporterIndex: 1 } } }]);
      } finally { await f.close(); }
    });

    await runner.test(`${client} peer management disambiguates same-name roles, stops only the confirmed instance and locates its sibling approval 390px`, async () => {
      const f = await runner.fixture(desktop, viewport);
      try {
        const { board, root, run, detail } = await openBoard(runner, f);
        const [first, second] = run.instances;
        assert.match(await board.locator('[data-peer-task="task-1"]').innerText(), /当前所有者: Reviewer · instance-0/);
        await board.getByText("定向协作消息（1）", { exact: true }).click();
        assert.match(await board.locator('[data-peer-message="message-1"]').innerText(), /Reviewer · instance-1 → Reviewer · instance-0/);
        const path = `${detail}/control`;
        f.state.overrides.set(path, (route, fulfill) => {
          const { command } = route.request().postDataJSON();
          if (command.action === "set_reporter") run.reporter = command.instanceId;
          else if (command.action === "stop_instance") run.instances.find((member) => member.id === command.instanceId)!.status = "stopped";
          run.revision += 1; return fulfill(run);
        });
        await board.getByRole("combobox", { name: "替换本根汇报者", exact: true }).click();
        await option(f.page, "Reviewer · instance-1").click();
        assert.match(await confirm(f.page).innerText(), /Reviewer · instance-1 · evidence-pair-1/);
        await accept(f.page); await board.locator('[data-peer-reporter="instance-1"]').filter({ hasText: "Reviewer · instance-1" }).waitFor();
        await stop(board, 0).click();
        const dialog = confirm(f.page); await dialog.getByText(/Reviewer · instance-0 · evidence-pair-0/).waitFor();
        assert.match(await dialog.innerText(), /peer-pair · revision 8 · stop_instance/); await fits(dialog);
        await f.screenshot(`peer-stop-target-${client}-390`);
        await accept(f.page); await instance(board, 0).getByText("已停止", { exact: true }).waitFor();
        await runner.eventually(() => stop(board, 1).isEnabled(), "Sibling remains independently actionable");
        assert.equal(await stop(board, 0).isDisabled(), true);
        const approval = { id: "pair-approval", agentId: second.definitionId, command: "echo pair-approved-source", sessionId: second.evidenceSession };
        f.state.approvals = [approval, { ...approval, id: "unrelated", command: "foreign-command", sessionId: "a" }];
        f.emit("approval.required", { ...approval, approvalId: approval.id }, approval.sessionId);
        await instance(board, 1).locator('[data-peer-approval="pair-approval"]').waitFor();
        assert.equal(await instance(board, 0).locator("[data-peer-approval]").count(), 0);
        assert.doesNotMatch(await board.innerText(), /unrelated|foreign-command|pair-approved-source/);
        if (desktop) {
          const jump = f.page.locator(".desk-scroll-bottom"); await jump.waitFor();
          assert.ok(await jump.evaluate((node) => node.getBoundingClientRect().bottom <= document.querySelector(".desk-composer")!.getBoundingClientRect().top),
            "The jump-to-latest button does not cover the peer roster or composer");
        }
        await fits(board); await f.screenshot(`peer-approval-${client}-390`);
        await instance(board, 1).getByRole("button", { name: "打开实例证据会话", exact: true }).click();
        await runner.waitForSession(f.page, second.evidenceSession, { connected: true });
        const card = f.page.locator(".approval-card"); await card.getByText(approval.command, { exact: true }).waitFor();
        assert.equal(await card.count(), 1); assert.match(await card.innerText(), /pair-approval/);
        assert.equal(await f.page.getByTestId("peer-board").count(), 0);
        assert.deepEqual(writes(f), [
          { path, method: "POST", body: { expectedRevision: 7, command: { action: "set_reporter", instanceId: second.id } } },
          { path, method: "POST", body: { expectedRevision: 8, command: { action: "stop_instance", instanceId: first.id } } },
        ]);
        assert.ok(f.state.requests.filter((r) => r.path === path).every((r) => r.workspace === encodeURIComponent(root.workspace!)));
      } finally { await f.close(); }
    });

    await runner.test(`${client} peer management refuses mismatched snapshots and cross-root evidence before history 390px`, async () => {
      const f = await runner.fixture(desktop, viewport);
      try {
        const { board, root, run, detail } = await openBoard(runner, f);
        f.state.overrides.set(detail, (_, fulfill) => fulfill({ ...run, groupId: "foreign-group", reporterReason: "FOREIGN-RECEIPT" }));
        f.emit("peer.updated", { runId: run.id, revision: 8 }, root.id);
        await board.locator(".ant-alert-error").waitFor(); assert.doesNotMatch(await board.innerText(), /FOREIGN-RECEIPT/);
        assert.equal(await stop(board, 1).isDisabled(), true);
        f.state.overrides.set(detail, (_, fulfill) => fulfill(run));
        await board.getByRole("button", { name: "重新读取快照", exact: true }).click();
        await runner.eventually(() => stop(board, 1).isEnabled(), "Manual reread verified the original group");
        const evidence = run.instances[1].evidenceSession;
        f.state.overrides.set(`/sessions/${evidence}`, (_, fulfill) => fulfill({ ...root, id: evidence, parentSession: "other-root" }));
        await instance(board, 1).getByRole("button", { name: "打开实例证据会话", exact: true }).click();
        await runner.eventually(() => f.page.evaluate(async (url) => {
          const { useExm } = await import(url) as typeof import("../../webui/src/store"); const state = useExm.getState();
          return !state.sessionLoading && state.sessionId === "pair" && !!state.sessionError?.includes("实例来源在打开时已变化");
        }, runner.storeUrl(f.page)), "The rejected evidence receipt leaves the original session selected");
        assert.equal(f.state.requests.some(({ path }) => path.startsWith(`/sessions/${evidence}/`)), false);
        assert.deepEqual(writes(f), []);
      } finally { await f.close(); }
    });
  }
}
