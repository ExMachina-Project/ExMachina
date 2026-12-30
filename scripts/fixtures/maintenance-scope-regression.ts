/** 实际WebUI/desktop runner注册器；只编写未运行，不代表真实模型或生产验收。 */
import assert from "node:assert/strict";
import type { Locator, Page, Route, WebSocketRoute } from "playwright-core";
import type { Session } from "../../client/src/types";
import { contextPruningFixture } from "./context-pruning";
import { instructionFixture } from "./instructions";
import { peerFixture } from "./peer";
import { confirmButton } from "./settled-modal";

type Fulfill = (body: unknown, status?: number) => Promise<void>;
type Handler = (route: Route, fulfill: Fulfill) => void | Promise<void>;
interface MaintenanceFixture {
  page: Page;
  state: { sessions: Session[]; sockets: WebSocketRoute[]; overrides: Map<string, Handler>;
    requests: { path: string; method: string; body: unknown; workspace?: string; query: Record<string, string> }[] };
  emit(type: string, payload?: Record<string, unknown>, sessionId?: string): void;
  close(): Promise<void>;
}
interface MaintenanceRunner {
  fixture(desktop?: boolean, viewport?: { width: number; height: number }): Promise<MaintenanceFixture>;
  test(name: string, run: () => Promise<void>): Promise<void>;
  eventually(check: () => boolean | Promise<boolean>, note: string): Promise<void>;
  storeUrl(page: Page): string;
}
const health = { ok: true, features: ["peer-agent-groups-v1", "instruction-memory-v1", "context-pruning-v1",
  "session-workspace-v1", "session-target-v1", "operation-scope-v1", "approval-target-v1"] };
const cases = [
  { kind: "peer", testId: "peer-board", title: "平级实例与任务板", action: "停止全根", reread: "重新读取快照", path: "/sessions/a/peer-runs/peer-a/control" },
  { kind: "pruning", testId: "context-pruning-panel", title: "上下文片段投影", action: "恢复并保护", reread: "显式重读", path: "/sessions/a/context-pruning/control" },
  { kind: "instructions", testId: "instruction-memory-panel", title: "会话临时指令（实验性）", action: "固定", reread: "显式重读", path: "/sessions/a/instructions/control" },
] as const;
export const MAINTENANCE_SCOPE_REGRESSION_COUNT = 12;
const frames = (page: Page) => page.evaluate(() => new Promise<void>((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
const actionFor = (panel: Locator, label: string) => panel.getByRole("button", { name: label, exact: true }).first();
async function select(runner: MaintenanceRunner, f: MaintenanceFixture, id: string) {
  await f.page.evaluate(async ({ url, id }) => {
    const { useExm } = await import(url) as typeof import("../../webui/src/store"); await useExm.getState().selectSession(id);
  }, { url: runner.storeUrl(f.page), id });
  await runner.eventually(() => f.page.evaluate(async ({ url, id }) => {
    const { useExm } = await import(url) as typeof import("../../webui/src/store"); const state = useExm.getState();
    return state.sessionId === id && !state.sessionLoading && state.wsConnected;
  }, { url: runner.storeUrl(f.page), id }), "The actual shared selection generation and subscription settled");
  await frames(f.page);
}
async function configure(runner: MaintenanceRunner, f: MaintenanceFixture, kind: typeof cases[number]["kind"]) {
  const run = peerFixture(); const pruning = contextPruningFixture(); const instructions = instructionFixture();
  const original = f.state.sessions.find((session) => session.id === "a")!;
  f.state.sessions = f.state.sessions.map((session) => kind === "peer" && session.id === "a"
    ? { ...session, groupId: "peer-fixture", groupType: "peer" } : session);
  f.state.overrides.set("/health", (_, fulfill) => fulfill(health));
  f.state.overrides.set("/groups", (_, fulfill) => fulfill({ active: "peer-fixture", groups: [{ id: "peer-fixture", name: "Peer fixture", groupType: "peer", createdAt: "" }] }));
  f.state.overrides.set("/sessions/a/peer-runs", (_, fulfill) => fulfill([run]));
  f.state.overrides.set("/sessions/a/peer-runs/peer-a", (_, fulfill) => fulfill(run));
  f.state.overrides.set("/sessions/a/context-pruning", (_, fulfill) => fulfill(pruning));
  f.state.overrides.set("/sessions/a/instructions/history", (_, fulfill) => fulfill(instructions));
  await select(runner, f, "a");
  assert.equal(original.workspace, "/fixture/project");
  return { run, pruning, instructions };
}
async function open(runner: MaintenanceRunner, f: MaintenanceFixture, item: typeof cases[number]) {
  const panel = f.page.getByTestId(item.testId); await panel.getByText(item.title, { exact: true }).click();
  await runner.eventually(() => actionFor(panel, item.action).isEnabled(), "An original-scope snapshot is ready before opening a control");
  return panel;
}
function holdOnce(f: MaintenanceFixture, path: string, body: unknown) {
  let release!: () => void; const gate = new Promise<void>((resolve) => { release = resolve; });
  let entered = 0; let settled = 0;
  f.state.overrides.set(path, async (_, fulfill) => {
    entered += 1;
    if (entered === 1) await gate;
    try { await fulfill(body); } catch { /* The original request may have been aborted; this is not a successful delivery. */ }
    finally { settled += 1; }
  });
  return { release, entered: () => entered, settled: () => settled };
}
const versionOf = (runner: MaintenanceRunner, f: MaintenanceFixture, kind: typeof cases[number]["kind"]) => f.page.evaluate(async ({ url, kind }) => {
  const { useExm } = await import(url) as typeof import("../../webui/src/store"); const state = useExm.getState();
  return kind === "peer" ? state.peerVersion : kind === "pruning" ? state.contextPruningVersion : state.instructionMemoryVersion;
}, { url: runner.storeUrl(f.page), kind });

export async function registerMaintenanceScopeRegressions(runner: MaintenanceRunner) {
  for (const desktop of [false, true]) for (const item of cases) {
    await runner.test(`${desktop ? "Desktop" : "WebUI"} ${item.kind} health-wait selection ABA never sends an old control 390px`, async () => {
      const f = await runner.fixture(desktop, { width: 390, height: 844 }); let pending: ReturnType<typeof holdOnce> | undefined;
      try {
        await configure(runner, f, item.kind); const panel = await open(runner, f, item);
        pending = holdOnce(f, "/health", health);
        await actionFor(panel, item.action).click(); await confirmButton(f.page.getByRole("dialog")).click();
        await runner.eventually(() => pending!.entered() >= 1, "The original control waits for its actual feature response");
        await select(runner, f, "b"); await select(runner, f, "a");
        pending.release(); await runner.eventually(() => pending!.settled() >= 1, "The old feature response has been released"); await frames(f.page);
        assert.equal(f.state.requests.filter((request) => request.path === item.path && request.method === "POST").length, 0,
          "A→B→A does not revive the original permission to send after feature negotiation");
        assert.equal(await f.page.getByRole("dialog").count(), 0, "Unmounted scope confirmations do not survive as a second decision source");
      } finally { pending?.release(); await f.close(); }
    });
    await runner.test(`${desktop ? "Desktop" : "WebUI"} ${item.kind} invalidation after POST withholds late success and never replays 390px`, async () => {
      const f = await runner.fixture(desktop, { width: 390, height: 844 }); let pending: ReturnType<typeof holdOnce> | undefined;
      try {
        const snapshots = await configure(runner, f, item.kind); const panel = await open(runner, f, item);
        pending = holdOnce(f, item.path, item.kind === "peer" ? snapshots.run : item.kind === "pruning" ? snapshots.pruning : snapshots.instructions);
        await actionFor(panel, item.action).click(); await confirmButton(f.page.getByRole("dialog")).click();
        await runner.eventually(() => pending!.entered() === 1, "The single original POST was actually attempted");
        const version = await versionOf(runner, f, item.kind);
        f.emit(item.kind === "peer" ? "peer.updated" : item.kind === "pruning" ? "context.prune.updated" : "instructions.updated", { revision: 8 }, "a");
        await runner.eventually(async () => await versionOf(runner, f, item.kind) > version, "The actual WS invalidation is observed before releasing the late POST response");
        await frames(f.page);
        pending.release(); await runner.eventually(() => pending!.settled() === 1, "The returned response cannot undo the earlier invalidation"); await frames(f.page);
        await runner.eventually(() => actionFor(panel, item.action).isDisabled(), "An invalidated write remains locked until an explicit read");
        const dialog = f.page.getByRole("dialog");
        await runner.eventually(async () => await dialog.count() === 0,
          "The settled confirmation closes while its original error and reread lock remain; never click a disappearing cancel button");
        const snapshotReads = () => f.state.requests.filter((request) => request.method === "GET" && (item.kind === "peer"
          ? ["/sessions/a/peer-runs", "/sessions/a/peer-runs/peer-a"].includes(request.path)
          : request.path === (item.kind === "pruning" ? "/sessions/a/context-pruning" : "/sessions/a/instructions/history"))).length;
        const beforeReread = snapshotReads();
        await panel.getByRole("button", { name: item.reread, exact: true }).click();
        await runner.eventually(() => actionFor(panel, item.action).isEnabled(), "Only a fresh explicit read permits a new user decision");
        await frames(f.page);
        assert.equal(snapshotReads() - beforeReread, item.kind === "peer" ? 2 : 1,
          "Unlocking after one explicit reread never automatically repeats that read and replaces the freshly confirmed snapshot");
        assert.equal(f.state.requests.filter((request) => request.path === item.path && request.method === "POST").length, 1,
          "No event, late result, explicit read or reconnect replays the original write");
        assert.equal(f.state.requests.find((request) => request.path === item.path)?.workspace, encodeURIComponent("/fixture/project"));
      } finally { pending?.release(); await f.close(); }
    });
  }
}
