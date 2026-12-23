/** 隔离浏览器用例注册器：复用 scripts/ui-regression.ts 的真实 fixture/test/WS runner。
 * 无顶层执行；scripts/ui-regression.ts 已在原 try/finally 内注册，仍保持九个独立用例。
 * 本文件只编写，全部开发结束后再统一运行；不启动模型或真实通道。
 */
import assert from "node:assert/strict";
import { nonAuthenticationWrites } from "./request-oracle";
import { confirmButton } from "./settled-modal";
import type { Locator, Page, Route, WebSocketRoute } from "playwright-core";
import type { Channel, ChannelFlow } from "../../client/src/api/core";
import type { PeerRun } from "../../client/src/api/peer";
import type { ChatMessage, Session } from "../../client/src/types";
import { peerFixture } from "./peer";

type Fulfill = (body: unknown, status?: number) => Promise<void>;
type Handler = (route: Route, fulfill: Fulfill) => void | Promise<void>;
interface PeerFlowFixture {
  page: Page;
  state: {
    sessions: Session[]; archivedSessions: Session[]; messages: Record<string, ChatMessage[]>;
    sockets: WebSocketRoute[]; overrides: Map<string, Handler>;
    requests: { path: string; method: string; body: unknown; workspace?: string; query: Record<string, string> }[];
  };
  emit(type: string, payload?: Record<string, unknown>, sessionId?: string): void;
  close(): Promise<void>;
  screenshot(name: string): Promise<void>;
}
export interface FlowPeerRegressionRunner {
  fixture(desktop?: boolean, viewport?: { width: number; height: number }, virtualClock?: boolean, openInitialSession?: boolean): Promise<PeerFlowFixture>;
  test(name: string, run: () => Promise<void>): Promise<void>;
  eventually(check: () => boolean | Promise<boolean>, note: string): Promise<void>;
  storeUrl(page: Page): string;
}
export const FLOW_PEER_REGRESSION_COUNT = 9;
const stamp = "2026-11-16T00:00:00Z";
const originalWorkspace = "/fixture/original-peer-project";
const otherWorkspace = "/fixture/other-peer-project";
const health = { ok: true, features: ["peer-agent-groups-v1", "session-workspace-v1", "session-target-v1", "operation-scope-v1", "approval-target-v1"] };
const ledger: Session["ledger"] = { task: { goal: "Peer flow fixture", acceptance: [], constraints: [], forbidden: [], priorities: [] },
  evidence: { confirmed: [], gaps: [] }, risk: { openAssertions: [], impact: [], revertPaths: [], blockers: [] } };
const session = (id: string, groupId: string, workspace: string): Session => ({ id, groupId, groupType: "peer", workspace, title: `channel:fixture:${id}`,
  origin: `channel:fixture:${id}`, originLabel: `Peer Flow ${id.endsWith("a") ? "A" : "B"}`, status: "active", running: false, createdAt: stamp, updatedAt: stamp, ledger });
const message = (id: string, text: string): ChatMessage => ({ id: `history-${id}`, sessionId: id, role: "orchestrator", statements: [{ tag: "报告", text }], createdAt: stamp });
const readsFor = (f: PeerFlowFixture, id: string) => f.state.requests.filter((item) => item.path.startsWith(`/sessions/${id}/peer-runs`));
const boardFor = (f: PeerFlowFixture) => f.page.getByTestId("flow-peer-observation").getByTestId("peer-board");
const workspaceFor = (f: PeerFlowFixture) => f.page.getByTestId("flow-peer-workspace");
const confirmButtons = /停止全根|仅停止此实例|明确验收|提出分歧|提交人工核验|核验无宿主旧运行/;

async function frames(page: Page) {
  await page.evaluate(() => new Promise<void>((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
}
async function stateOf(f: PeerFlowFixture, runner: FlowPeerRegressionRunner) {
  return f.page.evaluate(async (url) => {
    const { useExm } = await import(url) as typeof import("../../webui/src/store"); const state = useExm.getState();
    return { id: state.sessionId, revision: state.sessionSelectionRevision, workspace: state.selectedSession?.workspace,
      group: state.selectedSession?.groupId, parentSession: state.selectedSession?.parentSession, loading: state.sessionLoading,
      peerVersion: state.peerVersion, wsConnected: state.wsConnected };
  }, runner.storeUrl(f.page));
}
async function selectBoundSession(f: PeerFlowFixture, runner: FlowPeerRegressionRunner, id: string) {
  await f.page.evaluate(async ({ url, id }) => {
    const { useExm } = await import(url) as typeof import("../../webui/src/store"); await useExm.getState().selectSession(id);
  }, { url: runner.storeUrl(f.page), id });
  await runner.eventually(async () => { const state = await stateOf(f, runner); return state.id === id && !state.loading && state.wsConnected; }, "The real shared session selection and subscription have settled");
  await frames(f.page);
}
async function reopenFlows(f: PeerFlowFixture) {
  await f.page.evaluate(() => { location.hash = "#/activity"; });
  await f.page.locator('.app-shell[data-view="activity"]').waitFor();
  await f.page.evaluate(() => { location.hash = "#/flows"; });
  await f.page.locator('.app-shell[data-view="flows"]').waitFor();
}
async function chooseDefault(page: Page, key: string) {
  const opener = page.locator(".operation-target-trigger");
  await opener.click();
  await page.getByRole("dialog", { name: "当前操作对象", exact: true }).locator(`[data-target-key="${key}"]:enabled`).click();
}
async function expandBoard(board: Locator) {
  const heading = board.getByText("平级实例与任务板", { exact: true });
  await heading.waitFor();
  const toggle = board.locator(".ant-collapse-header").filter({ hasText: "平级实例与任务板" });
  if (await toggle.getAttribute("aria-expanded") !== "true") await heading.click();
  await board.locator("[data-peer-task]").first().waitFor();
  return board;
}
const openBoard = (f: PeerFlowFixture) => expandBoard(boardFor(f));
async function waitBoardIdle(runner: FlowPeerRegressionRunner, board: Locator, fixture?: PeerFlowFixture) {
  const refresh = board.getByRole("button", { name: "重新读取快照", exact: true });
  try {
    await runner.eventually(async () => await refresh.count() === 1
      && !(await refresh.getAttribute("class"))?.includes("ant-btn-loading"), "Peer snapshot reads have settled before the next navigation or control");
  } catch (error) {
    if (!fixture) throw error;
    const state = await fixture.page.evaluate(() => ({
      workspace: document.querySelector<HTMLElement>('[data-testid="flow-peer-workspace"]')?.outerHTML.slice(0, 1200) ?? null,
      observation: document.querySelector<HTMLElement>('[data-testid="flow-peer-observation"]')?.outerHTML.slice(0, 800) ?? null,
    }));
    throw new Error(`Peer board did not settle: ${JSON.stringify({ ...state,
      boardCount: await board.count(), board: await board.count() ? (await board.evaluate((element) => element.outerHTML)).slice(0, 1800) : null,
      selected: await stateOf(fixture, runner), url: fixture.page.url(), text: (await fixture.page.locator(".app-content").innerText()).slice(0, 1600),
      requests: fixture.state.requests.slice(-12) })}`, { cause: error });
  }
}
async function openManagement(f: PeerFlowFixture, runner: FlowPeerRegressionRunner, original: Session) {
  const before = await stateOf(f, runner);
  await f.page.locator(".flow-peer-manage").click();
  await workspaceFor(f).waitFor();
  assert.equal(await f.page.getByTestId("flow-peer-observation").count(), 0, "Explicit management replaces observation rather than mounting a second board");
  const workspace = workspaceFor(f);
  assert.equal(await workspace.getAttribute("data-session-id"), original.id);
  assert.equal(await workspace.getAttribute("data-workspace"), original.workspace);
  const board = await expandBoard(workspace.getByTestId("peer-board"));
  await runner.eventually(() => board.getByRole("button", { name: "停止全根", exact: true }).isEnabled(), "The real original-root management board is ready");
  const after = await stateOf(f, runner);
  assert.equal(after.id, original.id); assert.equal(after.workspace, original.workspace); assert.equal(after.revision, before.revision);
  assert.equal(await f.page.locator(".app-content textarea, .app-content [contenteditable=true]").count(), 0, "Management itself does not introduce a chat composer");
  return board;
}
async function returnToFlow(f: PeerFlowFixture, runner: FlowPeerRegressionRunner, original: Session) {
  await workspaceFor(f).getByRole("button", { name: "返回聊天流", exact: true }).click();
  await runner.eventually(async () => await workspaceFor(f).count() === 0
    && (await stateOf(f, runner)).id === original.id && !(await stateOf(f, runner)).loading, "An explicit return reaches the original flow, including after a rejected navigation");
  const board = await openBoard(f);
  assert.equal(await f.page.getByTestId("flow-peer-observation").getAttribute("data-workspace"), original.workspace);
  return board;
}
function holdResponse(f: PeerFlowFixture, path: string, body: unknown, status = 200) {
  let release!: () => void;
  const gate = new Promise<void>((resolve) => { release = resolve; });
  let entered = 0; let settled = 0;
  f.state.overrides.set(path, async (route, fulfill) => {
    entered += 1; await gate;
    try { await fulfill(body, status); }
    catch (error) { if (!route.request().failure()) throw error; } // Intentional scope cancellation may close the held request.
    finally { settled += 1; }
  });
  return { release, entered: () => entered, settled: () => settled };
}
async function assertReadOnly(f: PeerFlowFixture, board: Locator) {
  assert.equal(await f.page.locator(".flows-thread textarea, .flows-thread [contenteditable=true]").count(), 0, "Flow observation never adds a message or dispute input");
  assert.equal(await board.getByRole("button", { name: confirmButtons }).count(), 0, "Flow facts do not expose controls as fake-authorized actions");
  assert.equal(await board.getByRole("combobox", { name: "替换本根汇报者", exact: true }).count(), 0);
  assert.equal(await f.page.locator(".flows-thread .composer-send, .flows-thread .composer-stop").count(), 0);
  assert.equal(await f.page.getByRole("dialog").count(), 0);
}
function assertNoExecution(f: PeerFlowFixture) {
  const writes = nonAuthenticationWrites(f.state.requests);
  assert.deepEqual(writes, [], "Reading, navigating and changing defaults never starts chat, controls a root, rebinds channels or modifies global config");
}

async function configure(f: PeerFlowFixture, runner: FlowPeerRegressionRunner) {
  const a = session("flow-peer-a", "peer-flow-a", originalWorkspace);
  const b = session("flow-peer-b", "peer-flow-b", otherWorkspace);
  const runs = new Map<string, PeerRun>([a, b].map((bound) => {
    const value = peerFixture(bound.id); value.groupId = bound.groupId;
    value.tasks[0].objective = `Peer task ${bound.id}`;
    value.reporterReason = `Original reporter ${bound.id}`;
    return [bound.id, value];
  }));
  f.state.sessions.push(a, b);
  for (const bound of [a, b]) {
    f.state.messages[bound.id] = [message(bound.id, `History ${bound.id}`)];
    const run = runs.get(bound.id)!;
    for (const member of run.instances) {
      f.state.sessions.push({ ...bound, id: member.evidenceSession, title: `sub:reviewer:${member.id}`, parentSession: bound.id, origin: "console" });
      f.state.messages[member.evidenceSession] = [message(member.evidenceSession, `Evidence only ${member.id}`)];
    }
    f.state.overrides.set(`/sessions/${bound.id}/peer-runs`, (route, fulfill) => {
      assert.equal(route.request().headers()["x-exm-workspace"], encodeURIComponent(bound.workspace!));
      return fulfill([runs.get(bound.id)!]);
    });
    f.state.overrides.set(`/sessions/${bound.id}/peer-runs/${run.id}`, (route, fulfill) => {
      assert.equal(route.request().headers()["x-exm-workspace"], encodeURIComponent(bound.workspace!));
      return fulfill(runs.get(bound.id)!);
    });
  }
  f.state.overrides.set("/health", (_, fulfill) => fulfill(health));
  f.state.overrides.set("/groups", (_, fulfill) => fulfill({ groups: [a, b].map((bound) => ({ id: bound.groupId, name: bound.groupId, groupType: "peer", createdAt: stamp })) }));
  const channels: Channel[] = [{ id: "fixture", type: "webhook", account: "Peer channel", enabled: true, group: a.groupId, createdAt: stamp }];
  f.state.overrides.set("/channels", (_, fulfill) => fulfill(channels));
  const flows: ChannelFlow[] = [a, b].map((bound) => ({ id: `flow:${bound.id}`, channelId: "fixture", chatKey: bound.id, displayName: bound.originLabel!,
    isGroup: true, activeSession: bound.id, unread: 0, lastMessage: `Preview ${bound.id}`, lastActiveAt: stamp, createdAt: stamp }));
  f.state.overrides.set("/channels/flows", (route, fulfill) => {
    const target = new URL(route.request().url()).searchParams.get("target");
    return fulfill(flows.filter((flow) => !target || [a, b].find((bound) => bound.id === flow.activeSession)?.groupId === target));
  });
  await f.page.evaluate(async () => {
    const { refreshOperationDirectory } = await import("/src/operationContext.ts" as string) as typeof import("../../webui/src/operationContext");
    await refreshOperationDirectory();
  });
  await f.page.evaluate(() => { location.hash = "#/flows"; });
  await runner.eventually(async () => (await stateOf(f, runner)).id === a.id, "The initial flow opens its own shared subscription");
  await runner.eventually(async () => (await stateOf(f, runner)).wsConnected, "The original flow subscription is connected before peer events");
  await f.page.locator(".flows-messages").getByText(`History ${a.id}`, { exact: true }).waitFor();
  const board = await openBoard(f);
  await board.getByText(`Peer task ${a.id}`, { exact: true }).waitFor();
  await waitBoardIdle(runner, board);
  return { a, b, runs, board };
}

/** Nine independent tests, all using the real mounted application and shared REST/WS runner. */
export async function registerFlowPeerRegressions(runner: FlowPeerRegressionRunner): Promise<void> {
  for (const viewport of [{ width: 1440, height: 900 }, { width: 390, height: 844 }, { width: 420, height: 480 }]) {
    await runner.test(`WebUI flow peer live facts and explicit management without a composer ${viewport.width}x${viewport.height}`, async () => {
      const f = await runner.fixture(false, viewport);
      try {
        const { a, runs, board } = await configure(f, runner);
        assert.equal(await board.getByText("同档案实例 1", { exact: true }).count(), 1);
        assert.equal(await board.getByText("同档案实例 2", { exact: true }).count(), 1);
        await board.getByText("Original reporter flow-peer-a", { exact: false }).waitFor();
        const next = structuredClone(runs.get(a.id)!); next.revision += 1; next.reporter = "instance-1";
        next.reporterReason = "LIVE-REPORTER-REPLACED"; next.tasks[0].objective = "LIVE-PEER-TASK";
        next.instances[1].status = "running"; runs.set(a.id, next);
        f.emit("peer.updated", { runId: next.id, revision: next.revision }, a.id);
        await board.getByText("LIVE-PEER-TASK", { exact: true }).waitFor();
        await board.getByText(/LIVE-REPORTER-REPLACED/).waitFor();
        await assertReadOnly(f, board); assertNoExecution(f);
        assert.ok(await board.evaluate((element) => element.scrollWidth <= element.clientWidth + 1));
        assert.ok(await f.page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1));
        assert.equal(await f.page.locator(".flow-peer-manage").isEnabled(), true, "App must wire the explicit original-session management callback");
        await openManagement(f, runner, a);
        assert.equal(await f.page.locator('[data-testid="peer-board"]:visible').count(), 1);
        assertNoExecution(f);
        await f.screenshot(`flow-peer-manage-${viewport.width}x${viewport.height}`);
        const observation = await returnToFlow(f, runner, a);
        await observation.getByText("LIVE-PEER-TASK", { exact: true }).waitFor();
        await assertReadOnly(f, observation); assertNoExecution(f);
      } finally { await f.close(); }
    });
  }

  await runner.test("WebUI flow peer sidebar defaults and candidate filters never rebind the opened original root", async () => {
    const f = await runner.fixture(); let pendingHealth: ReturnType<typeof holdResponse> | undefined;
    try {
      const { a, b, runs } = await configure(f, runner);
      const before = await stateOf(f, runner); const observation = f.page.getByTestId("flow-peer-observation");
      const generation = await observation.getAttribute("data-scope-generation");
      const sockets = f.state.sockets.length;
      await chooseDefault(f.page, `group:${b.groupId}`);
      await f.page.locator(".operation-filter .ant-select").click();
      await f.page.locator(".ant-select-dropdown:visible").getByText(/^侧栏默认 · /).click();
      await runner.eventually(() => f.state.requests.some((item) => item.path === "/channels/flows" && item.query.target === b.groupId), "The default only filters candidate flows");
      const board = boardFor(f);
      await board.getByText(`Peer task ${a.id}`, { exact: true }).waitFor();
      assert.equal(await observation.getAttribute("data-scope-generation"), generation);
      assert.equal((await stateOf(f, runner)).revision, before.revision);
      assert.equal((await stateOf(f, runner)).id, a.id); assert.equal(f.state.sockets.length, sockets);
      const next = structuredClone(runs.get(a.id)!); next.revision += 1; next.tasks[0].objective = "ORIGINAL-ROOT-STILL-LIVE"; runs.set(a.id, next);
      f.emit("peer.updated", { runId: next.id, revision: next.revision }, a.id);
      await board.getByText("ORIGINAL-ROOT-STILL-LIVE", { exact: true }).waitFor();
      assert.ok(readsFor(f, a.id).every((item) => item.workspace === encodeURIComponent(originalWorkspace)));
      await assertReadOnly(f, board); assertNoExecution(f);

      const management = await openManagement(f, runner, a);
      const original = await stateOf(f, runner); const writes: { path: string; workspace: string | undefined; body: unknown }[] = [];
      await chooseDefault(f.page, `group:${a.groupId}`);
      await management.getByRole("button", { name: "仅停止此实例", exact: true }).first().click();
      const confirmation = f.page.getByRole("dialog"); await confirmation.getByText(new RegExp(runs.get(a.id)!.id)).waitFor();
      const confirmationReads = readsFor(f, a.id).length;
      // The confirmation is already frozen. Change the actual sidebar default while it remains open.
      await f.page.evaluate(() => {
        document.querySelector<HTMLElement>(".ant-modal-mask")?.style.setProperty("pointer-events", "none");
        document.querySelector<HTMLElement>(".ant-modal-wrap")?.style.setProperty("pointer-events", "none");
        document.querySelector<HTMLElement>(".ant-modal-content")?.style.setProperty("pointer-events", "auto");
      });
      await chooseDefault(f.page, `group:${b.groupId}`);
      await frames(f.page); await waitBoardIdle(runner, management, f);
      assert.equal(readsFor(f, a.id).length, confirmationReads, "An unrelated sidebar render or new translator function never rereads and replaces the frozen control snapshot");
      f.state.overrides.set(`/sessions/${a.id}/peer-runs/${next.id}/control`, (route, fulfill) => {
        const body = route.request().postDataJSON() as unknown;
        writes.push({ path: `/sessions/${a.id}/peer-runs/${next.id}/control`, workspace: route.request().headers()["x-exm-workspace"], body });
        assert.deepEqual(body, { expectedRevision: next.revision, command: { action: "stop_instance", instanceId: "instance-0" } });
        assert.equal(route.request().headers()["x-exm-workspace"], encodeURIComponent(a.workspace!));
        const result = structuredClone(runs.get(a.id)!); result.revision += 1; result.instances[0].status = "stopped"; runs.set(a.id, result);
        return fulfill(result);
      });
      await confirmButton(confirmation).click();
      await runner.eventually(() => writes.length === 1, "Only the explicitly confirmed original instance is controlled");
      await runner.eventually(async () => await f.page.getByRole("dialog").count() === 0, "The original control receipt has settled");
      await waitBoardIdle(runner, management, f);
      assert.equal((await stateOf(f, runner)).revision, original.revision); assert.equal((await stateOf(f, runner)).id, a.id);

      // Hold the feature GET of a second explicit control, then perform real A→B→A selections.
      pendingHealth = holdResponse(f, "/health", health);
      await management.getByRole("button", { name: "仅停止此实例", exact: true }).nth(1).click();
      const second = f.page.getByRole("dialog"); await confirmButton(second).click();
      await runner.eventually(() => pendingHealth!.entered() > 0, "Control is paused at its actual feature GET, before the POST");
      // Subsequent session-directory feature reads must proceed independently of this one held control GET.
      f.state.overrides.set("/health", (_, fulfill) => fulfill(health));
      await selectBoundSession(f, runner, b.id); await selectBoundSession(f, runner, a.id);
      assert.equal(await workspaceFor(f).getByTestId("peer-board").count(), 0, "A stale management ticket cannot revive after returning to the same ID");
      pendingHealth.release();
      await runner.eventually(() => pendingHealth!.settled() > 0, "The stale feature response has settled");
      await runner.eventually(async () => await f.page.getByRole("dialog").count() === 0, "A stale pending confirmation resolves without replay");
      await frames(f.page); assert.equal(writes.length, 1, "No POST follows a feature await after scope ABA");
      assert.deepEqual(nonAuthenticationWrites(f.state.requests).map(({ path, method, body, workspace }) => ({ path, method, body, workspace })), [
        { ...writes[0], method: "POST" },
      ], "Only the single user-approved original control is written; no chat, target, workspace or channel write");
    } finally { pendingHealth?.release(); await f.close(); }
  });

  for (const stale of ["data", "error"] as const) {
    await runner.test(`WebUI flow peer A-B-A rejects delayed ${stale} from an earlier identical session and project`, async () => {
      const f = await runner.fixture(); let release: (() => void) | undefined;
      let feature: ReturnType<typeof holdResponse> | undefined; let evidence: ReturnType<typeof holdResponse> | undefined;
      try {
        const { a, b, runs } = await configure(f, runner); const firstGeneration = await f.page.getByTestId("flow-peer-observation").getAttribute("data-scope-generation");
        const old = structuredClone(runs.get(a.id)!); old.revision = 50; old.tasks[0].objective = "STALE-ABA-DATA";
        let entered = false; let released = false;
        const gate = new Promise<void>((resolve) => { release = resolve; });
        f.state.overrides.set(`/sessions/${a.id}/peer-runs/${old.id}`, async (route, fulfill) => {
          entered = true; await gate;
          try { await fulfill(stale === "data" ? old : { error: "STALE-ABA-ERROR" }, stale === "data" ? 200 : 503); }
          catch (error) { if (!route.request().failure()) throw error; }
          finally { released = true; }
        });
        f.emit("peer.updated", { runId: old.id, revision: 50 }, a.id);
        await runner.eventually(() => entered, "The original A read is held before switching");
        f.state.overrides.set(`/sessions/${a.id}/peer-runs/${old.id}`, (_, fulfill) => fulfill(runs.get(a.id)!));
        await f.page.locator(".flow-item").filter({ hasText: "Peer Flow B" }).click();
        await runner.eventually(async () => (await stateOf(f, runner)).id === b.id, "Explicitly open B");
        await openBoard(f);
        await f.page.locator(".flow-item").filter({ hasText: "Peer Flow A" }).click();
        await runner.eventually(async () => (await stateOf(f, runner)).id === a.id, "Explicitly return to a new A selection generation");
        const board = await openBoard(f); await board.getByText(`Peer task ${a.id}`, { exact: true }).waitFor();
        assert.notEqual(await f.page.getByTestId("flow-peer-observation").getAttribute("data-scope-generation"), firstGeneration);
        release!(); await runner.eventually(() => released, "The old A response has settled"); await frames(f.page);
        assert.doesNotMatch(await board.innerText(), /STALE-ABA-(DATA|ERROR)/);
        await board.getByText(`Peer task ${a.id}`, { exact: true }).waitFor();
        await waitBoardIdle(runner, board, f);

        feature = holdResponse(f, "/health", health);
        f.emit("peer.updated", { runId: old.id, revision: 51 }, a.id);
        await runner.eventually(() => feature!.entered() > 0, "The observation read is paused at feature discovery, before its business GET");
        f.state.overrides.set("/health", (_, fulfill) => fulfill(health));
        await f.page.locator(".flow-item").filter({ hasText: "Peer Flow B" }).click();
        await runner.eventually(async () => (await stateOf(f, runner)).id === b.id, "Leave the held observation scope");
        await openBoard(f);
        await f.page.locator(".flow-item").filter({ hasText: "Peer Flow A" }).click();
        await runner.eventually(async () => (await stateOf(f, runner)).id === a.id, "Return under a new observation generation");
        const reopened = await openBoard(f); await waitBoardIdle(runner, reopened);
        const businessReads = readsFor(f, a.id).length;
        feature.release(); await runner.eventually(() => feature!.settled() > 0, "The old feature response settled"); await frames(f.page);
        assert.equal(readsFor(f, a.id).length, businessReads, "A stale health continuation cannot issue even an old-root business GET after ABA");
        assert.equal(await reopened.locator(".ant-alert-error").count(), 0, "A stale feature error cannot attach to the fresh board");

        const member = runs.get(a.id)!.instances[0]; const originalEvidence = f.state.sessions.find((item) => item.id === member.evidenceSession)!;
        evidence = holdResponse(f, `/sessions/${member.evidenceSession}`, stale === "data" ? originalEvidence : { error: "STALE-EVIDENCE-ERROR" }, stale === "data" ? 200 : 503);
        await reopened.getByRole("button", { name: "打开实例证据会话", exact: true }).first().click();
        await runner.eventually(() => evidence!.entered() > 0, "The actual App evidence callback is waiting on its first source GET");
        await f.page.locator(".flow-item").filter({ hasText: "Peer Flow B" }).click();
        await runner.eventually(async () => (await stateOf(f, runner)).id === b.id, "A later explicit flow selection wins over a pending evidence navigation");
        await openBoard(f);
        await f.page.locator(".flow-item").filter({ hasText: "Peer Flow A" }).click();
        await runner.eventually(async () => (await stateOf(f, runner)).id === a.id, "An identical root ID does not revive the old App callback");
        const finalBoard = await openBoard(f);
        f.state.overrides.set(`/sessions/${member.evidenceSession}`, (_, fulfill) => fulfill(originalEvidence));
        evidence.release(); await runner.eventually(() => evidence!.settled() > 0, "The old evidence navigation response settled"); await frames(f.page);
        assert.equal((await stateOf(f, runner)).id, a.id); assert.equal(await workspaceFor(f).count(), 0);
        assert.doesNotMatch(await f.page.locator(".app-content").innerText(), /STALE-EVIDENCE-ERROR|Evidence only/);
        await finalBoard.getByText(`Peer task ${a.id}`, { exact: true }).waitFor();
        await assertReadOnly(f, finalBoard); assertNoExecution(f);
      } finally { release?.(); feature?.release(); evidence?.release(); await f.close(); }
    });
  }

  await runner.test("WebUI flow peer receipts reject wrong-session and wrong-group snapshots without contaminating facts", async () => {
    const f = await runner.fixture(); let heldEvidence: ReturnType<typeof holdResponse> | undefined;
    try {
      const { a, b, runs, board } = await configure(f, runner); const correct = structuredClone(runs.get(a.id)!);
      for (const mismatch of ["session", "group"] as const) {
        const wrong = structuredClone(correct); wrong.revision += 1; wrong.tasks[0].objective = "FOREIGN-RECEIPT";
        if (mismatch === "session") wrong.sessionId = "other-session"; else wrong.groupId = "other-group";
        runs.set(a.id, wrong); f.emit("peer.updated", { runId: correct.id, revision: wrong.revision }, a.id);
        await board.locator(".ant-alert-error").waitFor();
        assert.doesNotMatch(await board.innerText(), /FOREIGN-RECEIPT/);
        await board.getByText(`Peer task ${a.id}`, { exact: true }).waitFor();
        runs.set(a.id, correct); await board.getByRole("button", { name: "重新读取快照", exact: true }).click();
        await runner.eventually(async () => await board.locator(".ant-alert-error").count() === 0, "Explicit reread restores only the original receipt");
      }
      const member = correct.instances[0]; const originalEvidence = f.state.sessions.find((item) => item.id === member.evidenceSession)!;
      for (const mismatch of ["root", "workspace"] as const) {
        const management = await openManagement(f, runner, a); await waitBoardIdle(runner, management);
        const before = await stateOf(f, runner);
        const wrong = { ...originalEvidence, ...(mismatch === "root" ? { parentSession: b.id } : { workspace: otherWorkspace }) };
        heldEvidence = holdResponse(f, `/sessions/${member.evidenceSession}`, wrong);
        await management.getByRole("button", { name: "打开实例证据会话", exact: true }).first().click();
        await runner.eventually(() => heldEvidence!.entered() > 0, "The wrong source receipt is held inside the real App callback");
        assert.equal((await stateOf(f, runner)).revision, before.revision); assert.equal((await stateOf(f, runner)).id, a.id);
        assert.equal(await workspaceFor(f).getByTestId("peer-board").count(), 1, "A pending source read retains the original management board");
        heldEvidence.release(); await runner.eventually(() => heldEvidence!.settled() > 0, "The invalid evidence receipt settled");
        await workspaceFor(f).getByText(/^(?:Error: )?实例证据回执不属于原根\/项目，未打开。$/).waitFor();
        assert.equal((await stateOf(f, runner)).revision, before.revision); assert.equal((await stateOf(f, runner)).id, a.id);
        assert.equal(f.state.requests.some((item) => item.path === `/sessions/${member.evidenceSession}/messages`), false, "Wrong-root/project metadata never triggers evidence history reads");
        f.state.overrides.set(`/sessions/${member.evidenceSession}`, (_, fulfill) => fulfill(originalEvidence));
        await returnToFlow(f, runner, a);
      }

      // A valid first GET does not authorize a later changed selectSession receipt.
      const management = await openManagement(f, runner, a); let sourceReads = 0;
      f.state.overrides.set(`/sessions/${member.evidenceSession}`, (_, fulfill) => {
        sourceReads += 1; return fulfill(sourceReads === 1 ? originalEvidence : { ...originalEvidence, parentSession: b.id });
      });
      await management.getByRole("button", { name: "打开实例证据会话", exact: true }).first().click();
      await runner.eventually(async () => sourceReads >= 2 && !(await stateOf(f, runner)).loading, "The actual second source read has completed");
      await runner.eventually(async () => await workspaceFor(f).getByTestId("peer-board").count() === 0, "No original management control survives the changed evidence source");
      assert.equal(await workspaceFor(f).locator("article").count(), 0, "Evidence from another root is never rendered under the frozen original root");
      await f.page.getByText(/^(?:Error: )?实例来源在打开时已变化，未绑定旧视图。$/).waitFor();
      assert.equal(f.state.requests.some((request) => request.path.startsWith(`/sessions/${member.evidenceSession}/`)), false,
        "Even the second metadata receipt must be checked before graph/history requests");
      f.state.overrides.set(`/sessions/${member.evidenceSession}`, (_, fulfill) => fulfill(originalEvidence));
       // 旧票据失效后仍有独立导航错误/显式只读恢复入口，不通过侧栏或聊天输入补签。
       await returnToFlow(f, runner, a); assert.equal(await workspaceFor(f).count(), 0);
      assertNoExecution(f);
    } finally { heldEvidence?.release(); await f.close(); }
  });

  await runner.test("WebUI flow peer reconnect refreshes snapshot once per fact and unrelated peer events cannot cross roots", async () => {
    const f = await runner.fixture();
    try {
      const { a, b, runs, board } = await configure(f, runner);
      const before = await stateOf(f, runner); const reads = readsFor(f, a.id).length;
      f.emit("peer.updated", { runId: "foreign-root", revision: 900 }, b.id);
      await frames(f.page); assert.equal((await stateOf(f, runner)).peerVersion, before.peerVersion); assert.equal(readsFor(f, a.id).length, reads);
      const next = structuredClone(runs.get(a.id)!); next.revision += 1; next.tasks[0].objective = "RECONNECTED-PEER-TASK"; next.reporterReason = "RECONNECTED-REPORTER"; runs.set(a.id, next);
      const call = { callId: "peer-flow-tool", agentId: "reviewer", tool: "terminal", args: { command: "echo original-peer-tool" } };
      const result = { callId: call.callId, ok: true, summary: "original tool receipt" };
      f.state.overrides.set(`/sessions/${a.id}`, (_, fulfill) => fulfill({ ...a, running: true, activity: { events: [
        { type: "tool.call", sessionId: b.id, payload: { ...call, callId: "foreign-tool" } },
        { type: "tool.call", sessionId: a.id, payload: call }, { type: "tool.result", sessionId: a.id, payload: result },
      ] } }));
      const sockets = f.state.sockets.length;
      await f.state.sockets.at(-1)!.close({ code: 1012, reason: "fixture peer reconnect" });
      await runner.eventually(async () => !(await stateOf(f, runner)).wsConnected, "Connection loss belongs to the same original root");
      await frames(f.page); const disconnectedReads = readsFor(f, a.id).length;
      await runner.eventually(() => f.state.sockets.length > sockets, "The original flow subscription reconnects");
      await runner.eventually(async () => (await stateOf(f, runner)).wsConnected, "The original flow connection is restored without replaying any control");
      const toolState = () => f.page.evaluate(async (url) => {
        const { useExm } = await import(url) as typeof import("../../webui/src/store"); const state = useExm.getState();
        return { calls: state.runToolCalls.map((item) => [item.callId, item.status]),
          parts: Object.values(state.liveParts).flat().filter((part) => part.kind === "tool").map((part) => part.callId) };
      }, runner.storeUrl(f.page));
      await runner.eventually(async () => (await toolState()).calls[0]?.[1] === "ok", "The reconnected original session received a completed tool call");
      await frames(f.page);
      assert.equal(readsFor(f, a.id).length, disconnectedReads, "Reconnect alone cannot clear the panel's strong read-required lock");
      await board.getByRole("button", { name: "重新读取快照", exact: true }).click();
      await runner.eventually(() => readsFor(f, a.id).length > disconnectedReads, "Only the explicit reread refreshes the peer snapshot after disconnect");
      await board.getByText("RECONNECTED-PEER-TASK", { exact: true }).waitFor();
      await board.getByText("定向协作消息（1）", { exact: true }).click();
      const version = (await stateOf(f, runner)).peerVersion;
      f.emit("tool.call", call, a.id); f.emit("tool.call", { ...call, callId: "foreign-live-tool" }, b.id);
      f.emit("peer.updated", { runId: next.id, revision: next.revision }, a.id);
      f.emit("peer.updated", { runId: next.id, revision: next.revision }, a.id);
      await runner.eventually(async () => (await stateOf(f, runner)).peerVersion >= version + 2, "Both duplicate invalidation frames were actually consumed");
      await frames(f.page); await waitBoardIdle(runner, board, f);
      assert.deepEqual(await toolState(), { calls: [[call.callId, "ok"]], parts: [call.callId] }, "Live duplicates cannot revive a finished tool or append a second part");
      assert.equal(await board.locator('[data-peer-message="message-1"]').count(), 1);
      assert.equal(await board.getByText("定向公共材料，不广播其他私有历史", { exact: false }).count(), 1);
      assert.equal(await f.page.locator(".flows-messages").getByText(`History ${a.id}`, { exact: true }).count(), 1);
      assert.equal(await board.locator('[data-peer-task="task-1"]').count(), 1);
      assert.equal(await board.getByText("同档案实例 1", { exact: true }).count(), 1);
      assert.equal(await board.getByText("同档案实例 2", { exact: true }).count(), 1);
      await assertReadOnly(f, board); assertNoExecution(f);
    } finally { await f.close(); }
  });

  await runner.test("WebUI flow peer evidence navigation retains original instance identity and never starts a chat", async () => {
    const f = await runner.fixture(); let held: ReturnType<typeof holdResponse> | undefined; let oldEvidence: ReturnType<typeof holdResponse> | undefined;
    try {
      const { a, b, runs, board } = await configure(f, runner); const member = runs.get(a.id)!.instances[1];
      const pending = { id: "peer-flow-approval", sessionId: member.evidenceSession, agentId: member.definitionId, command: "echo flow-evidence-only", status: "pending" };
      f.state.overrides.set("/approvals", (_, fulfill) => fulfill([pending, { ...pending, id: "foreign-approval", sessionId: runs.get(b.id)!.instances[1].evidenceSession, command: "foreign-only" }]));
      f.emit("approval.required", { ...pending, approvalId: pending.id }, pending.sessionId);
      await board.locator('[data-peer-instance="instance-1"] [data-peer-approval="peer-flow-approval"]').waitFor();
      assert.equal(await board.locator("[data-peer-approval]").count(), 1);
      assert.doesNotMatch(await f.page.locator(".flows-thread").innerText(), /foreign-only|foreign-approval|flow-evidence-only/);
      await chooseDefault(f.page, `group:${b.groupId}`);
      const earlier = runs.get(a.id)!.instances[0];
      oldEvidence = holdResponse(f, `/sessions/${earlier.evidenceSession}`, { error: "STALE-INSTANCE-X-ERROR" }, 503);
      held = holdResponse(f, `/sessions/${member.evidenceSession}`, f.state.sessions.find((session) => session.id === member.evidenceSession)!);
      await board.getByRole("button", { name: "打开实例证据会话", exact: true }).first().click();
      await runner.eventually(() => oldEvidence!.entered() > 0, "The first clicked instance metadata is still pending");
      await board.getByRole("button", { name: "打开实例证据会话", exact: true }).nth(1).click();
      await runner.eventually(() => held!.entered() > 0, "A later explicit instance navigation supersedes the earlier one");
      oldEvidence.release(); await runner.eventually(() => oldEvidence!.settled() > 0, "The old instance metadata error settled before the current navigation");
      await frames(f.page);
      assert.doesNotMatch(await f.page.locator(".app-content").innerText(), /STALE-INSTANCE-X-ERROR/);
      assert.equal((await stateOf(f, runner)).id, a.id, "The pending current instance still owns navigation, without selecting the failed earlier instance");
      held.release();
      await runner.eventually(async () => (await stateOf(f, runner)).id === member.evidenceSession && !(await stateOf(f, runner)).loading, "Evidence navigation reaches the clicked instance, not the sidebar default or another root");
      assert.equal((await stateOf(f, runner)).workspace, a.workspace);
      await workspaceFor(f).getByText(`Evidence only ${member.id}`, { exact: true }).waitFor();
      await workspaceFor(f).locator('[data-approval-id="peer-flow-approval"]').getByText(pending.command, { exact: true }).waitFor();
      assert.equal(await workspaceFor(f).locator(".approval-card").count(), 1);
      assert.equal(await workspaceFor(f).locator(".approval-card button").count(), 0, "Flow does not grant approval control");
      assert.doesNotMatch(await workspaceFor(f).innerText(), /foreign-only|foreign-approval/);
      await workspaceFor(f).getByText("实例证据只读；不能在此启动聊天或改绑原任务。", { exact: true }).waitFor();
      assert.equal(await f.page.getByTestId("flow-peer-observation").count(), 0);
      assert.equal(await f.page.locator(".app-content textarea, .app-content [contenteditable=true]").count(), 0, "Evidence navigation does not expose any message composer");
      assert.equal(await workspaceFor(f).getByTestId("peer-board").count(), 0, "Evidence is not a second management board");
      const evidenceRevision = (await stateOf(f, runner)).revision;
      await chooseDefault(f.page, `group:${a.groupId}`);
      assert.equal((await stateOf(f, runner)).revision, evidenceRevision); assert.equal((await stateOf(f, runner)).id, member.evidenceSession);
      // Exercise the shared real history read while its response is held; old verified evidence stays visible.
      held = holdResponse(f, `/sessions/${member.evidenceSession}/messages`, [message(member.evidenceSession, "REFRESHED-ORIGINAL-EVIDENCE")]);
      await f.page.evaluate(async ({ url, id }) => {
        const { useExm } = await import(url) as typeof import("../../webui/src/store"); void useExm.getState().refreshSessionMessages(id);
      }, { url: runner.storeUrl(f.page), id: member.evidenceSession });
      await runner.eventually(() => held!.entered() > 0, "Evidence history request is held independently of navigation");
      await workspaceFor(f).getByText(`Evidence only ${member.id}`, { exact: true }).waitFor();
      held.release(); await runner.eventually(() => held!.settled() > 0, "The evidence refresh settled");
      await workspaceFor(f).getByText("REFRESHED-ORIGINAL-EVIDENCE", { exact: true }).waitFor();
      f.state.overrides.set(`/sessions/${member.evidenceSession}/messages`, (_, fulfill) => fulfill(f.state.messages[member.evidenceSession]));
      await returnToFlow(f, runner, a);

      const originalEvidence = f.state.sessions.find((item) => item.id === member.evidenceSession)!;
      for (const failure of ["read-failure", "changed-root"] as const) {
        const management = await openManagement(f, runner, a);
        await management.getByRole("button", { name: "打开实例证据会话", exact: true }).nth(1).click();
        await workspaceFor(f).getByText(`Evidence only ${member.id}`, { exact: true }).waitFor();
        const detail = `/sessions/${a.id}`; let rootReads = 0; let release!: () => void; let entered = false; let settled = false;
        const gate = new Promise<void>((resolve) => { release = resolve; });
        f.state.overrides.set(detail, async (_, fulfill) => {
          rootReads += 1;
          if (rootReads === 1) return fulfill(a);
          entered = true; await gate;
          try {
            await fulfill(failure === "read-failure" ? { error: "RETURN-ROOT-READ-FAILED" } : { ...a, workspace: otherWorkspace, groupId: b.groupId }, failure === "read-failure" ? 503 : 200);
          } finally { settled = true; }
        });
        held = { release, entered: () => Number(entered), settled: () => Number(settled) };
        await workspaceFor(f).getByRole("button", { name: "返回聊天流", exact: true }).click();
        await runner.eventually(() => entered, "Returning is paused inside selectSession's second original-root GET");
        assert.equal(await f.page.getByTestId("peer-board").count(), 0, "Neither the old evidence ticket nor an unvalidated root exposes management during return");
        assert.equal(await f.page.locator(".app-content textarea").count(), 0);
        // Permit later user reads; only this already-dispatched receipt remains hostile.
        f.state.overrides.set(detail, (_, fulfill) => fulfill(a));
        release(); await runner.eventually(() => settled, "The failing or wrong-scope return receipt settled");
        await runner.eventually(async () => !(await stateOf(f, runner)).loading, "The return attempt has left its loading phase"); await frames(f.page);
        assert.ok(readsFor(f, a.id).every((item) => item.workspace === encodeURIComponent(a.workspace!)), "Any recovery read keeps the original project, never the hostile receipt's project");
        assert.equal(await f.page.getByRole("button", { name: "停止全根", exact: true }).count(), 0);
        assert.equal(await workspaceFor(f).locator("article").count(), 0, "Old evidence does not remain attached to a new selection ticket");
        if (await f.page.getByTestId("flow-peer-observation").count()) {
          assert.equal(await f.page.getByTestId("flow-peer-observation").getAttribute("data-workspace"), a.workspace, "Return failure never shows a different project's facts under the original flow");
        }
        await f.page.getByText(failure === "read-failure" ? /RETURN-ROOT-READ-FAILED/ : "返回时原根来源已变化，未绑定新范围。").waitFor();
        await returnToFlow(f, runner, a);
        assert.equal((await stateOf(f, runner)).workspace, a.workspace); assert.equal(await workspaceFor(f).count(), 0);
        f.state.overrides.set(`/sessions/${member.evidenceSession}`, (_, fulfill) => fulfill(originalEvidence));
      }
      assertNoExecution(f);
    } finally { oldEvidence?.release(); held?.release(); await f.close(); }
  });
}
