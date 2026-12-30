#!/usr/bin/env -S npx tsx
/** Browser regressions for two independent clients against isolated REST/WS fixtures. */
import assert from "node:assert/strict";
import fs from "node:fs/promises";
import type { AddressInfo } from "node:net";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { chromium, type BrowserContext, type Locator, type Page, type Request, type Route, type WebSocketRoute } from "playwright-core";
import { createServer, optimizeDeps } from "vite";
import type {} from "../desktop/src/native";
import type { ChatMessage, Session, SessionSearchHit, SessionSnapshot } from "../webui/src/types";
import type { ClientIdentity, ClientIdentityPreview } from "../webui/src/api/core";
import type { ModelRouting } from "../webui/src/modelRouting";
import type { CollaborationPage, CollaborationRoom, CollaborationTurnInput } from "../client/src/api/collaborations";
import { prepareArtifactDirectory } from "./artifact-output";
import { createUiFixtureCaches } from "./ui-fixture-cache";
import { retireFixturePage, runIsolatedUiCase, within } from "./ui-runner-lifecycle";
import { emptyMemoryGraphFixture, memoryGraphFixture, memoryGraphScopeRepairFixture, MEMORY_GRAPH_SCOPE_REPAIR_FEATURE } from "./fixtures/memory-graph";
import { peerFixture } from "./fixtures/peer";
import { registerFlowPeerRegressions } from "./fixtures/flow-peer-regression";
import { registerPeerManagementRegressions } from "./fixtures/peer-management-regression";
import { registerMaintenanceScopeRegressions } from "./fixtures/maintenance-scope-regression";
import { registerDeviceManagementRegressions } from "./fixtures/device-management-regression";
import { confirmButton, settledModal } from "./fixtures/settled-modal";
import { registerConsoleDetailRegressions } from "./fixtures/console-detail-regression";
import { registerConsoleScopeRegressions } from "./fixtures/console-scope-regression";
import { registerConsoleFinalRegressions } from "./fixtures/console-final-regression";
import { registerMemoryManagementRegressions } from "./fixtures/memory-management-regression";
import { registerChannelPerformanceRegressions } from "./fixtures/channel-performance-regression";
import { registerModelCompactionRegressions } from "./fixtures/model-compaction-regression";
import { registerNexusCliRegressions } from "./fixtures/nexus-cli-regression";
import { nonAuthenticationWrites } from "./fixtures/request-oracle";
import { contextPruningFixture, contextPruningOriginal, contextRecoveryFixture } from "./fixtures/context-pruning";
import { instructionFixture } from "./fixtures/instructions";
import { deviceFixture } from "./fixtures/devices";
import { mediaFixture } from "./fixtures/media";
import { workflowFixture } from "./fixtures/workflows";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const screenshotDir = await prepareArtifactDirectory(process.env.UI_SCREENSHOT_DIR, root);
const fixtureCaches = await createUiFixtureCaches(root);
console.log(`UI fixture caches (exclusive, retained): ${JSON.stringify(fixtureCaches)}`);
const unmockedApiRequests: string[] = [];
const observedApiRequests: { test: string; phase: string; client: string; method: string; path: string; page: string }[] = [];
let activeTestName = "runner startup";
const servers = await Promise.all(["webui", "desktop"].map((client) => createServer({
  root: path.join(root, client),
  configFile: path.join(root, client, "vite.config.ts"),
  cacheDir: client === "webui" ? fixtureCaches.webui : fixtureCaches.desktop,
  plugins: [{ name: "ui-fixture-no-backend", configResolved(config) { config.server.proxy = {}; }, configureServer(server) {
    server.httpServer?.prependListener("upgrade", (request, socket) => {
      if (!/^\/(?:api|ws)(?:\/|\?|$)/.test(request.url ?? "")) return;
      unmockedApiRequests.push(`${client}:upgrade:${request.url ?? ""}`);
      socket.end("HTTP/1.1 599 Unmocked fixture upgrade\r\nConnection: close\r\n\r\n");
    });
    server.middlewares.use((request, response, next) => {
      if (!/^\/(?:api|ws)(?:\/|\?|$)/.test(request.url ?? "")) return next();
      unmockedApiRequests.push(`${client}:${JSON.stringify({ path: request.url ?? "", method: request.method,
        test: activeTestName, phase: fixturePhase, referer: request.headers.referer ?? null, origin: request.headers.origin ?? null,
        fetchMode: request.headers["sec-fetch-mode"] ?? null, fetchDest: request.headers["sec-fetch-dest"] ?? null,
        remotePort: request.socket.remotePort })}`);
      response.statusCode = 599; response.setHeader("Content-Type", "application/json");
      response.end(JSON.stringify({ error: "Unmocked fixture request; no backend is available" }));
    });
  } }],
  server: { host: "127.0.0.1", port: 0, strictPort: false },
  logLevel: "error",
})));
async function stopServers(): Promise<void> {
  await Promise.all(servers.map((server) => server.close()));
}
const prewarm = process.env.UI_PREWARM === "1";
try {
  // 冷启动时先在本次独占缓存内串行构建第三方依赖，避免两个客户端和 Chromium 同时抢占内存。
  // 真实导航、接口拦截以及每个用例的时限均保持不变。
  if (prewarm) {
    for (const server of servers) {
      const client = path.basename(server.config.root);
      console.log(`Preparing isolated Vite dependencies for ${client}…`);
      await optimizeDeps(server.config);
    }
  }
  await Promise.all(servers.map((server) => server.listen()));
  if (prewarm) {
    for (const server of servers) {
      // WebUI 的首屏对话页和 Nexus 是懒加载模块，入口静态依赖不包含它们。
      // 这里只编译模块，不运行应用或创建会话，所有 API 请求仍由用例接管。
      assert.ok(await server.transformRequest("/src/main.tsx"), "Missing fixture entry module");
      if (path.basename(server.config.root) === "webui") {
        assert.ok(await server.transformRequest("/src/views/ChatView.tsx"), "Missing initial chat module");
        assert.ok(await server.transformRequest("/src/views/channels/ChannelsView.tsx"), "Missing Nexus module");
      }
      await server.waitForRequestsIdle();
      console.log("Ready for browser tests in", path.basename(server.config.root));
    }
  }
} catch (error) { await stopServers(); throw error; }
const [base, desktopBase] = servers.map((server) => `http://127.0.0.1:${(server.httpServer!.address() as AddressInfo).port}`);

const ledger = { task: { goal: "fixture", acceptance: ["works"], constraints: [], forbidden: [], priorities: [] }, evidence: { confirmed: [], gaps: [] }, risk: { openAssertions: [], impact: [], revertPaths: [], blockers: [] } };
const emptyLedger = { task: { goal: "", acceptance: [], constraints: [], forbidden: [], priorities: [] }, evidence: { confirmed: [], gaps: [] }, risk: { openAssertions: [], impact: [], revertPaths: [], blockers: [] } };
const makeSession = (id: string, workspace = "/fixture/project"): Session => ({ id, title: `Conversation ${id}`, groupId: "single:machina", workspace, status: "active", running: false, ledger, createdAt: "2026-11-16T00:00:00Z", updatedAt: "2026-11-16T00:00:00Z" });
const message = (id: string, text: string): ChatMessage => ({ id: `msg-${text}`, sessionId: id, role: "orchestrator", statements: [{ tag: "报告", text }], createdAt: "2026-11-16T00:00:00Z" });
const makeSearchHit = (sessionId: string, title: string, messageId: string, text: string): SessionSearchHit => ({
  sessionId, title, titleMatch: false, messageMatches: 1,
  snippets: [{ messageId, role: "user", text, createdAt: "2026-11-16T00:00:00Z" }],
  lastActiveAt: "2026-11-16T00:00:00Z",
});
const makeSnapshot = (turn: number, overrides: Partial<SessionSnapshot> = {}): SessionSnapshot => ({
  turn, messageCount: turn * 2, status: "done", checkpointIds: [], promptTokens: 120, completionTokens: 40,
  createdAt: `2026-11-${String(14 + turn).padStart(2, "0")}T00:00:00Z`, preview: `User input for turn ${turn}`,
  ...overrides,
});
const png = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/l9sAAAAASUVORK5CYII=", "base64");
const config = { mock: true, llm: { apiKey: "", baseUrl: "", model: "mock" }, memory: { enabled: false, recallLimit: 6, halfLifeDays: 30, semanticModel: "" }, security: { execApproval: "risky", execAllowlist: "" }, automation: {}, maxSessionTokens: 0, maxConcurrency: 2, tools: {}, trash: {}, experiments: {}, identity: {}, limits: {}, triggers: { fileWatch: {}, eventWebhook: {} }, mcpServe: {}, notify: {} };
const profile = { id: "test", name: "Fixture", model: "test", models: [], apiKey: "", baseUrl: "http://fixture.invalid" };
const schema = { configVersion: 1, groups: [{ key: "runtime", label: "运行时", fields: [
  { key: "maxConcurrency", label: "并发", kind: "number", default: "2", min: 1, max: 32 },
  { key: "compaction.triggerRatio", label: "压缩阈值", kind: "number", default: "0.6", min: 0, max: 0.95 },
  { key: "memory.enabled", label: "记忆", kind: "boolean", default: "false" },
] }] };

type Fulfill = (body: unknown, status?: number) => Promise<void>;
type Handler = (route: Route, fulfill: Fulfill) => Promise<void> | void;
let closedFixtureDiagnostic: unknown = null;
let fixturePhase = "idle";
const testContexts = new Set<BrowserContext>();
const contextClosures = new WeakMap<BrowserContext, Promise<void>>();
let acceptingFixtures = false;
let runnerUnavailable: string | null = null;
async function closeFixtureContext(context: BrowserContext): Promise<void> {
  let closing = contextClosures.get(context);
  if (!closing) {
    closing = context.close();
    contextClosures.set(context, closing);
  }
  await within(closing, 5_000, () => "Fixture context did not close within 5 seconds");
}
async function failureDom(page: Page) {
  return page.evaluate(async (url) => {
    const { useExm } = await import(url) as typeof import("../webui/src/store"); const state = useExm.getState();
    return { url: location.href,
    store: { sessionId: state.sessionId, selectionRevision: state.sessionSelectionRevision, loading: state.sessionLoading,
      connected: state.wsConnected, running: state.running, liveOrch: state.liveOrch, liveThinking: state.liveThinking,
      liveParts: state.liveParts, history: state.sessionHistory },
    trace: (window as Window & { __EXM_REGRESSION_TRACE__?: unknown[] }).__EXM_REGRESSION_TRACE__ ?? [],
    flowText: document.querySelector<HTMLElement>(".flows-messages")?.innerText.slice(0, 2500) ?? null,
    dialogs: Array.from(document.querySelectorAll<HTMLElement>('[role="dialog"]')).map((element) => ({ html: element.outerHTML.slice(0, 10000) })),
    inputs: Array.from(document.querySelectorAll<HTMLInputElement | HTMLTextAreaElement>('input,textarea')).filter((element) => element.getClientRects().length)
      .map((element) => ({ type: element.type, label: element.getAttribute("aria-label"), hiddenBy: element.closest('[aria-hidden="true"]')?.outerHTML.slice(0, 300) ?? null, value: element.value, html: element.outerHTML.slice(0, 500) })),
    alerts: Array.from(document.querySelectorAll<HTMLElement>('[role="alert"], [data-testid="instruction-memory-panel"]')).map((element) => element.innerText.slice(0, 1800)),
    boards: Array.from(document.querySelectorAll<HTMLElement>('[data-testid="peer-board"], [data-testid="flow-peer-workspace"], [data-testid="flow-peer-observation"]'))
      .map((element) => ({ testId: element.dataset.testid, html: element.outerHTML.slice(0, 5000) })),
    buttons: Array.from(document.querySelectorAll<HTMLElement>('button')).filter((element) => element.getClientRects().length)
      .map((element) => ({ text: element.innerText, label: element.getAttribute("aria-label"), disabled: element.hasAttribute("disabled"), html: element.outerHTML.slice(0, 500) })).slice(-30),
  }; }, storeUrl(page)).catch((cause: unknown) => ({ diagnosticError: String(cause) }));
}
interface BootDiagnostic {
  phase: string;
  document: unknown;
  routedSocketCount: number;
  assets: { pending: { url: string; kind: string; startedMs: number }[]; completed: { url: string; status: number; atMs: number }[];
    failed: { url: string; error: string; atMs: number }[]; untracked: number; consoles: string[] };
  requests: { path: string; method: string }[];
  errors: string[];
}
async function bootDocument(page: Page): Promise<unknown> {
  // 启动失败时绝不能import store来诊断：入口依赖本身可能尚未返回/执行。
  return within(page.evaluate(() => ({ url: location.href, ready: document.readyState,
    root: document.getElementById("root")?.innerHTML.slice(0, 1800) ?? null,
    body: document.body?.innerText.slice(0, 800) ?? null,
    scripts: Array.from(document.scripts, (script) => script.src),
  })), 1_000, () => "Boot document diagnostics did not finish within 1 second")
    .catch((error: unknown) => ({ diagnosticError: String(error) }));
}
async function fixture(desktop = false, viewport = { width: 1440, height: 900 }, virtualClock = false, openInitialSession = true,
  beforeNavigate?: (page: Page) => Promise<void>) {
  assert.ok(acceptingFixtures, "A retired browser case cannot create another fixture");
  const context = await browser.newContext({ viewport, serviceWorkers: "block" });
  testContexts.add(context);
  context.on("close", () => testContexts.delete(context));
  if (!acceptingFixtures) { await closeFixtureContext(context); throw new Error("Browser case expired while creating its context"); }
  let closing = false;
  await context.route("**/*", async (route) => {
    const origin = new URL(route.request().url()).origin;
    if (origin !== (desktop ? desktopBase : base)) return route.abort("blockedbyclient");
    return route.continue();
  });
  const page = await context.newPage();
  page.setDefaultTimeout(10_000);
  page.setDefaultNavigationTimeout(30_000);
  const errors: string[] = [];
  const bootStarted = performance.now();
  const pendingAssets = new Map<Request, { url: string; kind: string; startedMs: number }>();
  const completedAssets: BootDiagnostic["assets"]["completed"] = [];
  const failedAssets: BootDiagnostic["assets"]["failed"] = [];
  const bootConsoles: string[] = [];
  let untrackedAssets = 0;
  const assetUrl = (request: Request) => { const url = new URL(request.url()); return `${url.pathname}${url.search}`; };
  const isAsset = (request: Request) => ["document", "script", "stylesheet"].includes(request.resourceType());
  page.on("request", (request) => {
    if (!isAsset(request)) return;
    if (pendingAssets.size >= 128) { untrackedAssets += 1; return; }
    pendingAssets.set(request, { url: assetUrl(request), kind: request.resourceType(), startedMs: Math.round(performance.now() - bootStarted) });
  });
  page.on("response", (response) => {
    if (!isAsset(response.request())) return;
    if (completedAssets.length >= 80) completedAssets.shift();
    completedAssets.push({ url: assetUrl(response.request()), status: response.status(), atMs: Math.round(performance.now() - bootStarted) });
  });
  page.on("requestfinished", (request) => pendingAssets.delete(request));
  page.on("requestfailed", (request) => {
    pendingAssets.delete(request);
    if (!isAsset(request)) return;
    if (failedAssets.length >= 40) failedAssets.shift();
    failedAssets.push({ url: assetUrl(request), error: request.failure()?.errorText ?? "unknown", atMs: Math.round(performance.now() - bootStarted) });
  });
  page.on("console", (entry) => {
    if (!["error", "warning"].includes(entry.type())) return;
    if (bootConsoles.length >= 20) bootConsoles.shift();
    bootConsoles.push(`${entry.type()}: ${entry.text().slice(0, 800)}`);
  });
  const state = {
    sessions: [makeSession("a"), makeSession("b")], archivedSessions: [] as Session[], messages: { a: [], b: [] } as Record<string, ChatMessage[]>,
    approvals: [] as { id: string; sessionId: string; agentId: string; command: string; status?: string }[],
    sockets: [] as WebSocketRoute[], requests: [] as { path: string; method: string; body: unknown; workspace?: string; query: Record<string, string> }[],
    frames: [] as { url: string; text: string }[],
    chat: null as Handler | null, overrides: new Map<string, Handler>(),
    pong: true, pings: 0, fileContent: "fn main() {}\n", saved: "", workspace: "/fixture/project",
    config: structuredClone(config), target: { mode: "single", id: "machina", name: "Fixture Agent", primary: "machina" },
    memoryGraphScopeRepair: false, // 专用用例逐次 opt-in；不改变既有健康/图夹具能力。
  };
  const watchPage = (owned: Page) => {
    owned.setDefaultTimeout(10_000); owned.setDefaultNavigationTimeout(30_000);
    owned.on("request", (request) => {
      let url: URL; try { url = new URL(request.url()); } catch { return; }
      if (!/^\/api(?:\/|$)/.test(url.pathname)) return;
      if (observedApiRequests.length >= 160) observedApiRequests.shift();
      observedApiRequests.push({ test: activeTestName, phase: fixturePhase, client: owned.url().startsWith(desktopBase) ? "desktop" : "webui",
        method: request.method(), path: `${url.pathname}${url.search}`, page: owned.url() });
    });
    owned.on("websocket", (socket) => socket.on("framereceived", ({ payload }) => {
      if (state.frames.length >= 40) state.frames.shift(); state.frames.push({ url: socket.url(), text: String(payload).slice(0, 800) });
    }));
    owned.on("pageerror", (error) => errors.push(error.stack ?? error.message));
  };
  watchPage(page);
  if (virtualClock) await page.clock.install();
  await context.addInitScript((origin) => {
    if (location.origin !== origin) return;
    localStorage.setItem("exm.key", "fixture");
    localStorage.setItem("exm.sfx", "0");
    window.__EXM_GATEWAY__ = { url: location.origin, key: "fixture", remote: true };
  }, desktop ? desktopBase : base);
  await context.route("**/api/**", async (route) => {
    if (closing) return route.abort("aborted");
    const url = new URL(route.request().url());
    if (!url.pathname.startsWith("/api/")) return route.continue();
    const p = url.pathname.slice(4);
    state.requests.push({ path: p, method: route.request().method(), body: route.request().postData() ? route.request().postDataJSON() as unknown : null, workspace: route.request().headers()["x-exm-workspace"], query: Object.fromEntries(url.searchParams.entries()) });
    const fulfill = async (body: unknown, status = 200) => {
      if (closing) { await route.abort("aborted").catch(() => undefined); return; }
      await route.fulfill({ status, contentType: "application/json", body: JSON.stringify(body) });
    };
    const override = state.overrides.get(p);
    if (override) return override(route, fulfill);
    if (/\/sessions\/[^/]+\/chat$/.test(p)) return state.chat ? state.chat(route, fulfill) : fulfill({ accepted: true }, 202);
    if (p === "/sessions" && route.request().method() === "GET") {
      const source = url.searchParams.has("archived") ? state.archivedSessions : state.sessions;
      const workspace = url.searchParams.get("workspace");
      const target = url.searchParams.get("target");
      return fulfill(source.filter((session) => (!workspace || session.workspace === workspace) && (!target || session.groupId === target)));
    }
    if (p === "/sessions" && route.request().method() === "POST") {
      const body = route.request().postDataJSON() as { title: string; workspace?: string; target?: string };
      const created = { ...makeSession(`new-${state.sessions.length}`, body.workspace ?? "/fixture/project"), title: body.title, groupId: body.target ?? "single:machina" };
      state.sessions.unshift(created); state.messages[created.id] = []; return fulfill(created);
    }
    if (p === "/workspace" && route.request().method() === "PUT") { state.workspace = (route.request().postDataJSON() as { path: string }).path; return fulfill({ workspace: state.workspace }); }
    if (p === "/sessions/search") return fulfill({ query: url.searchParams.get("q"), hits: [] });
    if (p === "/sessions/batch" && route.request().method() === "POST") return fulfill({ ok: true, affected: (route.request().postDataJSON() as { ids: string[] }).ids.length, failed: [] });
    if (p === "/target" && route.request().method() === "PUT") { Object.assign(state.target, route.request().postDataJSON() as object); return fulfill({ ok: true }); }
    if (p === "/config" && route.request().method() === "PUT") { Object.assign(state.config, route.request().postDataJSON() as object); return fulfill({ ok: true }); }
    const approval = p.match(/^\/approvals\/([^/]+)\/(approve|deny)$/);
    if (approval) { const original = state.approvals.find((item) => item.id === approval[1]); state.approvals = state.approvals.filter((item) => item.id !== approval[1]); return fulfill({ ...original, id: approval[1], status: approval[2] === "approve" ? "executed" : "denied" }); }
    if (p === "/fs/list") return fulfill({ path: "", entries: [
      { name: "src", path: "src", dir: true, size: 0 }, { name: "main.rs", path: "src/main.rs", dir: false, size: state.fileContent.length },
    ] });
    if (p === "/fs/file" && route.request().method() === "GET") return fulfill({ path: url.searchParams.get("path"), content: state.fileContent, size: state.fileContent.length, truncated: false, binary: false });
    if (p === "/fs/file" && route.request().method() === "PUT") { const body = route.request().postDataJSON(); state.saved = body.content; state.fileContent = body.content; return fulfill({ ok: true }); }
    if (p === "/workspace/changes") return fulfill({ source: "git", files: [{ path: "src/main.rs", status: "M", staged: false, diff: { text: "@@\n-old\n+new", truncated: false } }] });
    if (p === "/git/overview") return fulfill({ repo: true, branch: "dev", branches: ["dev"], log: ["abc fixture"] });
    if (p === "/git/op") {
      const body = route.request().postDataJSON();
      if (body.op === "discard") { state.approvals = [{ id: "git-1", sessionId: "", agentId: "desktop", command: "[git] git restore -- \"src/main.rs\"", status: "pending" }]; return fulfill({ pending: true, approvalId: "git-1", command: "git restore" }); }
      return fulfill({ ok: true, output: "" });
    }
    const session = p.match(/^\/sessions\/([^/]+)(?:\/(\w+))?$/);
    if (session) {
      const [, id, part] = session;
      if (!part) return fulfill(state.sessions.find((item) => item.id === id) ?? state.archivedSessions.find((item) => item.id === id) ?? makeSession(id));
      if (part === "messages") return fulfill(state.messages[id] ?? []);
      if (part === "graph") return fulfill({ nodes: [] });
      if (["events", "snapshots", "archive"].includes(part)) return fulfill([]);
      if (part === "tokens") return fulfill({ estimate: 12, budget: 0, unlimited: true });
      if (part === "plan") return fulfill({ sessionId: id, mode: "execute", items: [], count: 0 });
      if (part === "stop") { const item = state.sessions.find((session) => session.id === id); if (item) item.running = false; return fulfill({ ok: true, toolsExecuted: 0 }); }
      if (part === "title" || part === "pin") return fulfill({ ok: true });
    }
    const responses: Record<string, unknown> = {
      "/auth/status": { keyConfigured: true }, "/auth/verify": { ok: true },
      "/config": state.config, "/config/schema": schema,
      "/target": state.target,
      "/groups": { active: "default", groups: [{ id: "default", name: "Default", builtin: true, description: "", createdAt: "" }] },
      "/singles": { active: "machina", singles: [{ identifier: "machina", name: "Fixture Agent", description: "", domain: "" }] },
      "/agents": [{ name: "Fixture Agent", identifier: "machina", domain: "test", tier: "unit", description: "fixture", capabilities: [], tools: [] }],
      "/llm/profiles": { active: "test", mock: true, profiles: [profile] },
      "/llm/effort": { effort: "default" }, "/llm/capabilities": { speech: "", transcribe: "", embedding: "", visionRelay: "" },
      "/workspace": (() => {
        const header = route.request().headers()["x-exm-workspace"];
        return { workspace: header ? decodeURIComponent(header) : state.workspace, explicit: null, scoped: Boolean(header) };
      })(), "/health": { ok: true, mock: true, agents: 1, features: ["session-workspace-v1", "session-target-v1", "operation-scope-v1", "approval-target-v1",
        "memory-graph-query-v1", "memory-graph-edit-v1", "memory-graph-reopen-v1", "memory-graph-export-v1", "memory-graph-status-v1", "memory-graph-source-v1", "memory-graph-migration-v1",
        ...(state.memoryGraphScopeRepair ? [MEMORY_GRAPH_SCOPE_REPAIR_FEATURE] : [])] },
      "/version": { version: "0.7.0", gitHash: "fixture" }, "/audit": { items: [] },
      "/approvals": (() => {
        const workspace = url.searchParams.get("workspace");
        const target = url.searchParams.get("target");
        const status = url.searchParams.get("status");
        return state.approvals.filter((approval) => (!workspace || state.sessions.find((session) => session.id === approval.sessionId)?.workspace === workspace)
          && (!target || state.sessions.find((session) => session.id === approval.sessionId)?.groupId === target)
          && (!status || (approval.status ?? "pending") === status));
      })(),
      "/workbench/tree": { root: "/fixture", count: 0, nodes: [] },
      "/selfcheck": { ok: true, overall: "ok", items: [], errors: 0, warns: 0 },
      "/plugins": { plugins: [] }, "/skills": [], "/cron": [], "/cron/runs": [], "/memory/stats": { memory: { total: 0, pinned: 0, byKind: {} }, agentStats: [] }, "/memory": [], "/knowledge": { items: [], total: 0 }, "/channels": [], "/channels/flows": [],
      // These APIs return named envelopes (not bare arrays); keep empty-state fixtures on contract.
      "/skills/deleted": { skills: [] }, "/memory/forgotten": { entries: [] }, "/memory/md": { content: "", path: "/fixture/MEMORY.md" },
      "/memory/graph": { state: "source_only", managementOnly: true, readOnly: true, managementCapabilities: { edit: false, migration: false }, graph: null },
      "/memory/graph/status": { target: url.searchParams.get("target"), managementOnly: true, readOnly: true,
        counts: { pending: 0, running: 0, complete: 0, failed: 0 }, extractionTriggered: false, migrationTriggered: false },
      "/plugins/index": { entries: [], indexUrl: "" },
      "/nexus/links": { links: [] }, "/nexus/edges": { edges: [] }, "/nexus/status": { links: [], edges: [] },
      "/templates": { templates: [] },
      "/nexus/graph": { nodes: [], edges: [] },
      "/identity/list": { identities: [], codes: [], identityRequired: false },
    };
    return fulfill(responses[p] ?? []);
  });
  // 每个用例独享一个 context；和 REST 一样覆盖 newTab() 及其重载后的应用连接。
  await context.routeWebSocket(/\/ws(?:\?|$)/, (socket) => {
    state.sockets.push(socket);
    socket.onMessage((text) => { if (text === "ping") { state.pings += 1; if (state.pong) socket.send("pong"); } });
  });
  const bootstrap = async (): Promise<BootDiagnostic> => ({ phase: fixturePhase, document: await bootDocument(page),
    routedSocketCount: state.sockets.length,
    assets: { pending: Array.from(pendingAssets.values()), completed: completedAssets.slice(), failed: failedAssets.slice(), untracked: untrackedAssets, consoles: bootConsoles.slice() },
    requests: state.requests.map(({ path, method }) => ({ path, method })).slice(-30), errors: errors.slice(),
  });
  try {
    await beforeNavigate?.(page);
    fixturePhase = "boot: initial navigation";
    await page.goto(desktop ? desktopBase : base, { waitUntil: "domcontentloaded" });
    if (desktop) {
      fixturePhase = "boot: desktop composer";
      await page.waitForSelector("#btn-send", { state: "visible", timeout: 30_000 });
      await waitForSession(page, "a");
    } else {
      fixturePhase = "boot: explicit open action";
      if (openInitialSession) await page.getByRole("button", { name: "打开所选对象会话", exact: true }).click();
      fixturePhase = "boot: chat composer";
      await page.waitForSelector(".chat-composer textarea", { state: "attached", timeout: 30_000 });
      if (openInitialSession) await page.waitForSelector(".chat-composer textarea", { state: "visible" });
    }
    if (desktop || openInitialSession) {
      fixturePhase = "boot: bound session and websocket";
      await waitForSession(page, "a", { connected: true });
      await page.evaluate(() => new Promise<void>((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
    }
    if (process.env.UI_BOOT_TRACE === "1") console.log(`UI fixture boot: ${JSON.stringify(await bootstrap())}`);
    fixturePhase = "active test";
  } catch (error) {
    const diagnostic = await bootstrap();
    closedFixtureDiagnostic = { bootstrap: diagnostic };
    const original = new Error(`${desktop ? "Desktop" : "WebUI"} fixture did not boot: ${JSON.stringify(diagnostic)}`, { cause: error });
    try { await closeFixtureContext(context); }
    catch (cleanup) { throw new AggregateError([original, cleanup], "Fixture boot and cleanup failed"); }
    throw original;
  }
  return {
    page, state, errors,
    newTab: async () => {
      assert.ok(acceptingFixtures, "A retired browser case cannot create another tab");
      const tab = await context.newPage(); watchPage(tab);
      if (!acceptingFixtures) { await closeFixtureContext(context); throw new Error("Browser case expired while creating its tab"); }
      return tab;
    },
    emit: (type: string, payload: Record<string, unknown> = {}, sessionId = "a") => state.sockets.at(-1)!.send(JSON.stringify({ type, payload, sessionId })),
    close: async () => {
      fixturePhase = "teardown: capture DOM";
      closedFixtureDiagnostic = { dom: await failureDom(page), requests: state.requests.slice(-12), sockets: state.sockets.map((socket) => socket.url()), frames: state.frames, errors };
      closing = true;
      const teardownErrors: unknown[] = [];
      for (const owned of context.pages()) try {
        // 拦截仍有效时退休页面与定时器，并等新空白文档加载完成后才关闭target。
        owned.on("dialog", (dialog) => void dialog.accept());
        await retireFixturePage(owned, (phase) => { fixturePhase = phase; });
      } catch (error) { teardownErrors.push(error); }
      fixturePhase = "teardown: close context";
      try { await closeFixtureContext(context); } catch (error) { teardownErrors.push(error); }
      try { assert.deepEqual(errors, [], "No uncaught browser errors"); } catch (error) { teardownErrors.push(error); }
      if (teardownErrors.length) throw new AggregateError(teardownErrors, "Fixture teardown failed");
      fixturePhase = "teardown: complete";
    },
    screenshot: async (name: string) => { if (screenshotDir) { fixturePhase = `screenshot: ${name}`; await page.screenshot({ path: path.join(screenshotDir, `${name}.png`), animations: "disabled", timeout: 10_000 }); fixturePhase = "active test"; } },
  };
}

let browser: Awaited<ReturnType<typeof chromium.launch>>;
const chromiumPath = process.env.CHROMIUM || await fs.access("/usr/bin/chromium").then(() => "/usr/bin/chromium", () => chromium.executablePath());
try { browser = await chromium.launch({ executablePath: chromiumPath, args: ["--no-sandbox", "--disable-dev-shm-usage"] }); }
catch (error) { await stopServers(); throw error; }

let passed = 0;
const failures: { name: string; error: unknown }[] = [];
let notRun = 0;
async function test(name: string, run: () => Promise<void>): Promise<void> {
  if (process.env.UI_TEST_FILTER && !process.env.UI_TEST_FILTER.split("|").some((part) => part && name.includes(part))) return;
  if (runnerUnavailable || !browser.isConnected()) { notRun += 1; console.error(`NOT RUN (${runnerUnavailable ?? "browser unavailable"}): ${name}`); return; }
  closedFixtureDiagnostic = null;
  activeTestName = name;
  fixturePhase = "active test";
  acceptingFixtures = true;
  const result = await runIsolatedUiCase({
    run,
    timeoutMessage: () => `Test exceeded its 90-second deadline: ${name} (${fixturePhase})`,
    onTimeout: () => { acceptingFixtures = false; console.error(`Timed out: ${name} (${fixturePhase})`); },
    diagnose: async () => {
      if (closedFixtureDiagnostic) console.error(`UI failure DOM before fixture close (${name}): ${JSON.stringify(closedFixtureDiagnostic)}`);
      for (const context of testContexts) for (const page of context.pages()) {
        const diagnostic = await failureDom(page);
        console.error(`UI failure DOM (${name}): ${JSON.stringify(diagnostic)}`);
      }
    },
    cleanup: async () => {
      acceptingFixtures = false;
      const results = await Promise.allSettled(Array.from(testContexts, closeFixtureContext));
      const errors = results.flatMap((result) => result.status === "rejected" ? [result.reason as unknown] : []);
      assert.equal(testContexts.size, 0, "Every owned fixture context must actually close before another case starts");
      if (errors.length) throw new AggregateError(errors, "Fixture context cleanup failed");
    },
  });
  acceptingFixtures = false;
  if (!result.reusable) runnerUnavailable = "previous browser case or its cleanup did not stop";
  if (result.errors.length) {
    const error = result.errors.length === 1 ? result.errors[0] : new AggregateError(result.errors, `Browser case failed: ${name}`);
    failures.push({ name, error }); console.error(`✗ ${name}`); console.error(error);
  } else {
    passed += 1; console.log(`✓ ${name}`);
  }
}
const storeUrl = (page: Page) => `${new URL(page.url()).origin}/src/${page.url().startsWith(desktopBase) ? "testing" : "store"}.ts`;
// waitForFunction先检查谓词返回值的真值；async谓词返回的Promise即使解析为false也会让等待提前结束。
// 先解析模块，随后在原页面同步检查实时store，禁止把一次异步读的false当作会话已切换。
async function waitForSession(page: Page, id: string, { connected = false, liveOrch }: { connected?: boolean; liveOrch?: string } = {}) {
  const store = await page.evaluateHandle(async (url) => {
    const { useExm } = await import(url) as typeof import("../webui/src/store");
    return useExm;
  }, storeUrl(page));
  try {
    const ready = await page.waitForFunction(({ store, id, connected, liveOrch }) => {
      const state = store.getState();
      return state.sessionId === id && (!connected || (state.selectedSession?.id === id && !state.sessionLoading && state.wsConnected))
        && (liveOrch === undefined || state.liveOrch === liveOrch);
    }, { store, id, connected, liveOrch });
    await ready.dispose();
  } finally { await store.dispose(); }
}
const webState = (page: Page) => page.evaluate(async (url) => {
  const { useExm } = await import(url) as typeof import("../webui/src/store"); const state = useExm.getState();
  return { messages: state.messages, running: state.running, drafts: state.drafts, approvals: state.approvals, sessionId: state.sessionId, liveOrch: state.liveOrch };
}, storeUrl(page));
async function eventually(check: () => boolean | Promise<boolean>, note: string): Promise<void> {
  const until = Date.now() + 5_000;
  while (!(await check())) { assert.ok(Date.now() < until, note); await new Promise((resolve) => setTimeout(resolve, 20)); }
}
const stop = (desktop: boolean) => desktop ? "#btn-stop" : ".composer-stop";
const inputSelector = (desktop: boolean) => desktop ? "#input" : ".chat-composer textarea";
const sendSelector = (desktop: boolean) => desktop ? "#btn-send" : ".composer-send";
const fileSelector = (desktop: boolean) => desktop ? "#file-pick" : '.chat-composer input[type="file"]';
const selectSession = (page: Page, id: string) => page.evaluate(async ({ url, id }) => {
  const { useExm } = await import(url) as typeof import("../webui/src/store"); await useExm.getState().selectSession(id);
}, { url: storeUrl(page), id });
async function screenshot(page: Page, name: string): Promise<void> {
  if (!screenshotDir) return;
  if (name.includes("settings") || name.includes("allocation")) await page.waitForFunction(() =>
    !Array.from(document.querySelectorAll(".settings-dialog .ant-btn-loading, .settings-page .ant-btn-loading, .settings-page .ant-spin-spinning"))
      .some((element) => element.getClientRects().length));
  fixturePhase = `screenshot: ${name}`;
  await page.screenshot({ path: path.join(screenshotDir, `${name}.png`), animations: "disabled", timeout: 10_000 });
  fixturePhase = "active test";
}
async function openSettings(page: Page, desktop: boolean, section: "模型" | "智能体" | "高级") {
  if (desktop) {
    await page.getByRole("button", { name: "设置", exact: true }).click();
    await page.getByRole("tab", { name: section, exact: true }).click();
  } else await page.evaluate((hash) => { location.hash = hash; }, `#/${section === "模型" ? "models" : section === "智能体" ? "agent" : "settings"}`);
}
async function settingsSection(page: Page, name: string) {
  await page.locator(".settings-dialog-nav button").filter({ hasText: name }).click();
}
async function selectRoutingMode(page: Page, purpose: string, mode: string) {
  await page.locator(`[data-routing-purpose="${purpose}"]:visible .routing-mode`).click();
  await page.locator(".ant-select-dropdown:visible").getByText(mode, { exact: true }).click();
}

async function chooseOperationScope(page: Page, key: string): Promise<void> {
  await page.locator(".operation-target-trigger").click();
  await page.getByRole("dialog", { name: "当前操作对象", exact: true }).locator(`[data-target-key="${key}"]:enabled`).click();
}

async function chooseConsoleReadFilter(page: Page, label: string | RegExp): Promise<void> {
  await page.locator(".operation-filter .ant-select").click();
  await page.locator(".ant-select-dropdown:visible").getByText(label, { exact: true }).click();
}

const settleConsoleRead = (page: Page) => page.evaluate(() => new Promise<void>((resolve) => {
  requestAnimationFrame(() => requestAnimationFrame(() => resolve()));
}));

async function configureBrowsingScopes(f: Awaited<ReturnType<typeof fixture>>): Promise<void> {
  const groups = ["a", "b", "empty"].map((id) => ({ id: `scope-${id}`, name: `Scope ${id.toUpperCase()}`, primary: "chief", builtin: false, createdAt: "" }));
  f.state.sessions = ["a", "b"].flatMap((id) => [
    { ...makeSession(`chat-${id}`), title: `Direct ${id.toUpperCase()}`, groupId: `scope-${id}`, running: true },
    { ...makeSession(`flow-${id}`), title: `channel:flow-${id}`, groupId: `scope-${id}` },
    { ...makeSession(`task-${id}`), title: `job-${id.toUpperCase()}`, groupId: `scope-${id}` },
  ]);
  for (const session of f.state.sessions) f.state.messages[session.id] = [message(session.id, `History ${session.id}`)];
  Object.assign(f.state.target, { mode: "group", id: "scope-a" });
  f.state.overrides.set("/groups", (_, fulfill) => fulfill({ active: "scope-a", groups }));
  f.state.overrides.set("/singles", (_, fulfill) => fulfill({ singles: [{ identifier: "unused", name: "Unused Agent", domain: "", description: "" }] }));
  f.state.overrides.set("/agents", (route, fulfill) => {
    const target = new URL(route.request().url()).searchParams.get("target");
    return fulfill(target === "single:unused" || target === "scope-empty" ? [] : [{ identifier: "chief", name: `Commander ${target}`, tier: "orchestrator", domain: "fixture", capabilities: [] }]);
  });
  f.state.overrides.set("/channels/flows", (route, fulfill) => {
    const target = new URL(route.request().url()).searchParams.get("target");
    return fulfill(["a", "b"].filter((id) => !target || target === `scope-${id}`).map((id) => ({
      id: `fixture:${id}`, channelId: "fixture", chatKey: id, displayName: `Flow ${id.toUpperCase()}`, activeSession: `flow-${id}`, createdAt: "", lastActiveAt: "",
    })));
  });
  f.state.overrides.set("/cron", (route, fulfill) => {
    const target = new URL(route.request().url()).searchParams.get("target");
    return fulfill(["a", "b"].filter((id) => !target || target === `scope-${id}`).map((id) => ({ id: `cron-${id}`, name: `Automation ${id.toUpperCase()}`, group: `scope-${id}`, prompt: "fixture", kind: "cron", cron: "0 9 * * *", enabled: true, createdAt: "" })));
  });
  f.state.overrides.set("/memory/md", (route, fulfill) => {
    const target = new URL(route.request().url()).searchParams.get("target");
    return fulfill({ content: `File ${target}`, path: `/fixture/${target}/MEMORY.md` });
  });
  for (const id of ["a", "b"]) f.state.overrides.set(`/sessions/chat-${id}/graph`, (_, fulfill) => fulfill({
    id: `graph-${id}`, sessionId: `chat-${id}`, status: "done", createdAt: "", nodes: [{
      id: `node-${id}`, sessionId: `chat-${id}`, graphId: `graph-${id}`, agentIdentifier: "chief", title: `Graph ${id.toUpperCase()}`,
      objective: "fixture", acceptance: [], priority: "normal", dependsOn: [], status: "done", retryCount: 0, createdAt: "",
    }],
  }));
  await f.page.evaluate(() => { sessionStorage.clear(); history.replaceState(null, "", "#/chat"); });
  // Retire the old conversation before replacing it so its pending reads cannot
  // escape Playwright interception while Chromium reloads the document.
  await f.page.goto("about:blank", { waitUntil: "load" });
  await f.page.goto(base, { waitUntil: "domcontentloaded" });
  await f.page.getByRole("button", { name: "打开所选对象会话", exact: true }).click();
  await f.page.locator(".chat-session-binding-name").getByText("Scope A", { exact: true }).waitFor();
}

const refreshFixtureApprovals = (page: Page) => page.evaluate(async (url) => {
  const { useExm } = await import(url) as typeof import("../webui/src/store");
  await useExm.getState().refreshPendingApprovals();
}, storeUrl(page));
const makeApproval = (id: string, sessionId = "a", command = `echo ${id}`) => ({ id, sessionId, agentId: "fixture-agent", command, status: "pending" });

// 与 console-operation-context-ux 的 16 页矩阵逐项对应；缺页不能静默跳过。
const consoleRoutes = ["chat", "flows", "tasks", "agent", "nexus", "graph", "automations", "memory", "knowledge", "skills", "plugins", "models", "approvals", "ledger", "activity", "settings"] as const;
const consoleRouteChecks: Record<typeof consoleRoutes[number], { scope: string; content: string; action: string }> = {
  chat: { scope: ".chat-wrap [data-scope='session-binding']", content: ".chat-composer", action: ".composer-attach" },
  flows: { scope: ".flows-thread [data-scope='bound']", content: ".flows-messages", action: ".flows-history-refresh-trigger" },
  tasks: { scope: ".tasks-shell [data-scope], .subbar-rail .flows-rail [data-scope]", content: ".flow-item", action: ".flows-rail button[aria-label='刷新']" },
  agent: { scope: ".agents-settings-page [data-scope='instance']", content: ".agent-directory-card", action: ".agents-settings-page .page-actions button" },
  nexus: { scope: ".channels-pane .page-head [data-scope='instance']", content: ".channels-pane .ant-table-row", action: ".channels-pane .page-actions button" },
  graph: { scope: ".graph-pane [data-scope='bound']", content: ".graph-pane .graph-node", action: ".graph-pane .graph-zoom .ant-btn, .graph-pane .page-actions button" },
  automations: { scope: ".automations-pane .page-head [data-scope]", content: ".automations-pane .ant-table-row", action: ".automations-pane button[aria-label='新建任务']" },
  memory: { scope: ".memory-wrap [data-scope='bound']", content: ".memory-wrap textarea", action: ".memory-wrap .ant-card-extra button" },
  knowledge: { scope: ".knowledge-pane [data-scope='instance']", content: ".knowledge-pane .memory-hits details", action: ".knowledge-pane .ant-card-extra button" },
  skills: { scope: ".skills-pane [data-scope='instance']", content: ".skill-card", action: ".skills-pane .page-actions button" },
  plugins: { scope: ".plugins-pane [data-scope='instance']", content: ".plugins-pane .card-grid .ant-card", action: ".plugins-pane .card-grid .ant-card button" },
  models: { scope: ".models-settings-page [data-scope='instance']", content: ".provider-model-entry", action: ".provider-workspace .settings-detail-actions button[aria-label='编辑']" },
  approvals: { scope: ".approvals-pane .page-head [data-scope='instance']", content: ".approval-entry", action: ".approval-entry button[aria-label='批准']" },
  ledger: { scope: ".ledger-pane [data-scope='bound']", content: ".ledger-wrap .ant-card", action: ".ledger-pane .page-actions button" },
  activity: { scope: ".activity-pane [data-scope='bound']", content: ".event-entry", action: ".activity-pane button[aria-label='刷新']" },
  settings: { scope: ".general-settings-page [data-scope='instance']", content: ".cfg-panel", action: ".cfg-nav-item" },
};
function seedLongConsoleData(f: Awaited<ReturnType<typeof fixture>>) {
  const long = `fixture-${"unbroken-name-path-".repeat(35)}`;
  const at = "2026-11-16T00:00:00Z";
  f.state.sessions = f.state.sessions.map((session) => ({ ...session, title: session.id === "b" ? `job-${long}` : session.id === "c" ? `channel:fixture:${long}` : long }));
  f.state.messages.a = [{ ...message("a", long), createdAt: at }];
  f.state.overrides.set("/singles", (_, fulfill) => fulfill({ singles: [{ identifier: "machina", name: long, description: long, domain: "fixture" }] }));
  f.state.overrides.set("/skills", (_, fulfill) => fulfill(Array.from({ length: 24 }, (_, index) => ({ id: `skill-${index}`, name: long, description: long, agents: [], triggers: [long], instructions: long, dependencies: [long], requiredTools: ["terminal"] }))));
  f.state.overrides.set("/plugins", (_, fulfill) => fulfill({ plugins: Array.from({ length: 24 }, (_, index) => ({ id: `plugin-${index}`, name: long, description: long, version: "1.0.0", form: "process", enabled: false, error: long, capabilities: { tools: 0, watch: false, resources: 0, process: true } })) }));
  f.state.overrides.set("/cron", (_, fulfill) => fulfill(Array.from({ length: 24 }, (_, index) => ({ id: `job-${index}`, name: long, prompt: long, kind: "cron", group: "default", cron: "0 9 * * *", enabled: true, createdAt: at }))));
  f.state.overrides.set("/channels", (_, fulfill) => fulfill([{ id: "long-channel", account: long, type: "webhook", enabled: false, group: "default", config: {} }]));
  f.state.overrides.set("/channels/flows", (_, fulfill) => fulfill([{ id: "long-flow", channelId: "long-channel", channelType: "webhook", group: "single:machina", chatKey: long, chatType: "private", displayName: long, activeSession: "c", messageCount: 1, unread: 0, lastMessageAt: at, lastMessagePreview: long }]));
  f.state.overrides.set("/sessions/a/graph", (_, fulfill) => fulfill({ id: "long-graph", sessionId: "a", status: "blocked", createdAt: at, nodes: [{ id: long, graphId: "long-graph", sessionId: "a", agentIdentifier: "machina", title: long, objective: long, acceptance: [long], priority: "normal", dependsOn: [], retryCount: 0, status: "blocked", createdAt: at }] }));
  f.state.overrides.set("/llm/profiles", (_, fulfill) => fulfill({ profiles: [{ id: "long-profile", name: long, baseUrl: `https://fixture.invalid/${long}`, apiFormat: "openai", apiKey: "******", apiKeys: [], models: [{ model: long, vision: false, audio: false }], model: long }], defaultId: "long-profile", active: "long-profile" }));
  f.state.overrides.set("/knowledge", (_, fulfill) => fulfill({ items: [{ id: "knowledge-long", title: long, body: long, tags: [long], createdAt: at }], total: 1 }));
  f.state.overrides.set("/memory/md", (_, fulfill) => fulfill({ content: long, path: `/fixture/${long}/MEMORY.md` }));
  f.state.overrides.set("/sessions/a/events", (_, fulfill) => fulfill([{ id: "long-event", sessionId: "a", kind: "event", createdAt: at, payload: { type: "run.error", payload: { message: long } } }]));
  f.state.approvals = Array.from({ length: 24 }, (_, index) => ({ ...makeApproval(`approval-${index}`, "a", `echo ${long}`), createdAt: at }));
}

async function openMemoryGraph(f: Awaited<ReturnType<typeof fixture>>, handler?: Handler): Promise<void> {
  f.state.config.memory.enabled = true;
  f.state.overrides.set("/memory/graph", handler ?? ((route, fulfill) => {
    const params = new URL(route.request().url()).searchParams;
    assert.ok(params.get("target"), "Every private graph read must carry the frozen explicit target");
    return fulfill(params.has("q") || params.has("seed") ? memoryGraphFixture() : emptyMemoryGraphFixture());
  }));
  await f.page.evaluate(async (url) => {
    const { useExm } = await import(url) as typeof import("../webui/src/store");
    const current = useExm.getState().config;
    if (current) useExm.setState({ config: { ...current, memory: { ...current.memory, enabled: true } } });
    location.hash = "#/memory";
  }, storeUrl(f.page));
  await f.page.locator(".memory-graph-panel").waitFor();
}

async function searchMemoryGraph(page: Page, query = "项目A"): Promise<void> {
  await page.getByRole("searchbox", { name: "搜索实体名称或来源标题", exact: true }).fill(query);
  await page.getByRole("searchbox", { name: "搜索实体名称或来源标题", exact: true }).press("Enter");
}

const repairLabels = {
  title: "旧项目归属修复", open: "手工计划 Legacy 归属修复", project: "明确批准的项目根", targets: "完整目标与版本 JSON",
  approveProject: "我明确批准将下列完整目标映射到此项目；不会按图连通性推断其他来源同属此项目。",
  plan: "生成新的只读计划", fullPlan: "完整计划（原样核对/复制）", confirm: "明确确认归属修复",
  confirmAll: "我已核对全部目标、全部来源及其版本，并明确确认它们都属于上述同一项目。",
  retype: "再次输入完全相同的项目根以确认", rebind: "已恢复原对象；仅解除范围锁以重新计划（不重放旧确认）",
  scopeChanged: "管理范围、能力或来源状态已变化：草稿保留，旧计划禁止提交。恢复原范围后仍须显式生成并重新核对新计划。",
  missingCapability: "当前未声明独立归属修复能力；普通可编辑权限不能代替 repair owner。",
  draftKept: "草稿和完整计划已保留；禁止自动重放。提交失败后即使重新取得相同计划也不能再次提交。",
  completed: "归属修复已确认提交；以下回执仅属于冻结的原对象/项目，不可重放。",
  deliveryUnknown: "确认期间原范围、能力或来源版本已变化：动作可能已提交，但迟到回执未附入当前视图。保留原草稿，先核验，不重放。",
};
type RepairFixture = ReturnType<typeof memoryGraphScopeRepairFixture>;
const repairDialog = (page: Page) => page.getByRole("dialog", { name: repairLabels.title, exact: true });
const repairCalls = (f: Awaited<ReturnType<typeof fixture>>, action?: "plan" | "confirm") => f.state.requests.filter((request) =>
  request.path === `/memory/graph/scope-repair/${action ?? "plan"}` || (!action && request.path === "/memory/graph/scope-repair/confirm"));
const repairSourceCheckbox = (dialog: Locator, repair: RepairFixture, source: RepairFixture["prepared"]["plan"]["sourceVersions"][number]) =>
  dialog.getByRole("checkbox", { name: `${source.id} · v${source.expectedVersion} → ${repair.prepared.projectId}`, exact: true });

async function configureMemoryGraphScopeRepair(f: Awaited<ReturnType<typeof fixture>>, options: {
  feature?: boolean; capability?: boolean | "missing"; workspace?: string; revision?: number;
} = {}): Promise<RepairFixture> {
  f.state.memoryGraphScopeRepair = options.feature ?? true;
  await configureBrowsingScopes(f);
  const repair = memoryGraphScopeRepairFixture("scope-a", options.workspace, options.revision);
  f.state.overrides.set("/memory/graph/scope-repair/plan", (route, fulfill) => {
    assert.equal(route.request().method(), "POST");
    assert.equal(new URL(route.request().url()).searchParams.get("target"), repair.prepared.target);
    assert.equal(route.request().headers()["x-exm-workspace"], encodeURIComponent(repair.workspace));
    assert.deepEqual(route.request().postDataJSON(), repair.input, "Plan approves exact manual record/CAS targets, not a client-selected projectId");
    return fulfill(repair.prepared);
  });
  f.state.overrides.set("/memory/graph/scope-repair/confirm", (route, fulfill) => {
    assert.equal(route.request().method(), "POST");
    assert.equal(new URL(route.request().url()).searchParams.get("target"), repair.prepared.target);
    assert.equal(route.request().headers()["x-exm-workspace"], encodeURIComponent(repair.workspace));
    assert.deepEqual(route.request().postDataJSON(), { plan: repair.prepared.plan, confirmed: true });
    return fulfill(repair.committed);
  });
  await openMemoryGraph(f, (route, fulfill) => {
    assert.equal(new URL(route.request().url()).searchParams.get("target"), repair.prepared.target);
    const value = emptyMemoryGraphFixture(repair.input.expectedRevision, { scopeRepair: options.capability === undefined || options.capability === true });
    if (options.capability === false) value.managementCapabilities!.scopeRepair = false;
    return fulfill(value);
  });
  const open = f.page.getByRole("button", { name: repairLabels.open, exact: true }); await open.waitFor();
  await eventually(async () => !(await f.page.locator(".memory-graph-panel .ant-btn-loading").count()), "Graph read settles before checking its explicit capability");
  if (options.capability === undefined || options.capability === true) await eventually(async () => !(await open.isDisabled()), "Dedicated graph capability is ready");
  return repair;
}

async function openMemoryGraphRepairDialog(page: Page, keyboard = false): Promise<Locator> {
  const open = page.getByRole("button", { name: repairLabels.open, exact: true });
  if (keyboard) { await open.focus(); await open.press("Enter"); } else await open.click();
  const dialog = repairDialog(page); await dialog.waitFor(); return dialog;
}

async function fillMemoryGraphRepairDraft(dialog: Locator, repair: RepairFixture): Promise<void> {
  await dialog.getByRole("textbox", { name: repairLabels.project, exact: true }).fill(repair.workspace);
  await dialog.getByRole("textbox", { name: repairLabels.targets, exact: true }).fill(JSON.stringify(repair.input, null, 2));
  await dialog.getByRole("checkbox", { name: repairLabels.approveProject, exact: true }).check();
}

async function prepareMemoryGraphRepair(page: Page, repair: RepairFixture): Promise<Locator> {
  const dialog = await openMemoryGraphRepairDialog(page); await fillMemoryGraphRepairDraft(dialog, repair);
  await dialog.getByRole("button", { name: repairLabels.plan, exact: true }).click();
  await dialog.getByRole("textbox", { name: repairLabels.fullPlan, exact: true }).waitFor();
  assert.deepEqual(JSON.parse(await dialog.getByRole("textbox", { name: repairLabels.fullPlan, exact: true }).inputValue()), repair.prepared);
  return dialog;
}

async function approveAllMemoryGraphRepairSources(dialog: Locator, repair: RepairFixture): Promise<void> {
  for (const source of repair.prepared.plan.sourceVersions) await repairSourceCheckbox(dialog, repair, source).check();
  await dialog.getByRole("checkbox", { name: repairLabels.confirmAll, exact: true }).check();
  await dialog.getByRole("textbox", { name: repairLabels.retype, exact: true }).fill(repair.workspace);
  await eventually(async () => !(await dialog.getByRole("button", { name: repairLabels.confirm, exact: true }).isDisabled()), "All explicit source approvals and retyped root enable one confirmation");
}

async function chooseMemoryGraphRepairSidebar(page: Page, key: string): Promise<void> {
  // 模拟确认期间收到并发选择事件；只触发真实处理器，不冒充遮罩后的物理点击或键盘可达性。
  await page.locator(".operation-target-trigger").dispatchEvent("click");
  const picker = page.getByRole("dialog", { name: "当前操作对象", exact: true });
  await picker.locator(`[data-target-key="${key}"]:enabled`).dispatchEvent("click");
  await picker.waitFor({ state: "hidden" });
  await settleConsoleRead(page);
}

async function assertMemoryGraphRepairDraft(dialog: Locator, repair: RepairFixture, fullPlan: string): Promise<void> {
  assert.equal(await dialog.getByRole("textbox", { name: repairLabels.project, exact: true }).inputValue(), repair.workspace);
  assert.deepEqual(JSON.parse(await dialog.getByRole("textbox", { name: repairLabels.targets, exact: true }).inputValue()), repair.input);
  assert.equal(await dialog.getByRole("textbox", { name: repairLabels.fullPlan, exact: true }).inputValue(), fullPlan, "Invalidation never replaces the frozen plan");
  assert.equal(await dialog.getByRole("button", { name: repairLabels.confirm, exact: true }).isDisabled(), true);
}

async function assertMemoryGraphRepairAttemptLocked(dialog: Locator, repair: RepairFixture, fullPlan: string): Promise<void> {
  await assertMemoryGraphRepairDraft(dialog, repair, fullPlan);
  for (const name of [repairLabels.project, repairLabels.targets, repairLabels.retype]) {
    assert.equal(await dialog.getByRole("textbox", { name, exact: true }).isDisabled(), true, "An attempted operation retains its original read-only draft");
  }
  for (const name of [repairLabels.approveProject, repairLabels.confirmAll]) assert.equal(await dialog.getByRole("checkbox", { name, exact: true }).isDisabled(), true);
  for (const source of repair.prepared.plan.sourceVersions) assert.equal(await repairSourceCheckbox(dialog, repair, source).isDisabled(), true);
  assert.equal(await dialog.getByRole("button", { name: repairLabels.plan, exact: true }).isDisabled(), true, "No plan, fingerprint or source ordering can reset this workspace's one-shot attempt");
  const rebind = dialog.getByRole("button", { name: repairLabels.rebind, exact: true });
  if (await rebind.count()) assert.equal(await rebind.isDisabled(), true, "Rebinding cannot authorize a second attempt in this workspace");
}

function assertOnlyDedicatedMemoryGraphRepairActions(f: Awaited<ReturnType<typeof fixture>>): void {
  assert.equal(f.state.requests.some(({ path, method }) => method !== "GET" && path.startsWith("/memory")
    && !["/memory/graph/scope-repair/plan", "/memory/graph/scope-repair/confirm"].includes(path)), false,
    "No ordinary edit, migration, reopen, extraction or clear-pending action");
  assert.equal(f.state.requests.some(({ path, method }) => ["/target", "/workspace"].includes(path) && method === "PUT"), false,
    "Browsing or manual repair never changes the gateway target or cwd");
}

function assertMemoryGraphRepairRequests(f: Awaited<ReturnType<typeof fixture>>, repair: RepairFixture): void {
  for (const request of repairCalls(f)) {
    assert.equal(request.method, "POST"); assert.deepEqual(request.query, { target: repair.prepared.target });
    assert.equal(request.workspace, encodeURIComponent(repair.workspace), "Only the manually approved root supplies the workspace header");
    assert.deepEqual(request.body, request.path.endsWith("/plan") ? repair.input : { plan: repair.prepared.plan, confirmed: true });
  }
  assertOnlyDedicatedMemoryGraphRepairActions(f);
}

export type UiFixture = Awaited<ReturnType<typeof fixture>>;
async function openPeerBoard(f: UiFixture) {
  const run = peerFixture();
  const agents = ["reviewer", "tester"].map((identifier) => ({ id: identifier, identifier, name: identifier, description: "peer fixture", domain: "fixture", tier: "unit" as const, capabilities: [], tools: [], whenToCall: "bounded fixture" }));
  const bound = { ...makeSession("a"), groupId: "peer-fixture", groupType: "peer" as const };
  f.state.sessions = [bound, ...run.instances.map((member) => ({ ...bound, id: member.evidenceSession, title: member.name, parentSession: "a" }))];
  f.state.overrides.set("/health", (_, fulfill) => fulfill({ ok: true, features: ["peer-agent-groups-v1", "session-workspace-v1", "session-target-v1", "operation-scope-v1", "approval-target-v1"] }));
  f.state.overrides.set("/agents", (_, fulfill) => fulfill(agents));
  f.state.overrides.set("/groups", (_, fulfill) => fulfill({ groups: [{ id: "peer-fixture", name: "Peer fixture", groupType: "peer", createdAt: "" }] }));
  f.state.overrides.set("/sessions/a/peer-runs", (_, fulfill) => fulfill([run]));
  f.state.overrides.set("/sessions/a/peer-runs/peer-a", (_, fulfill) => fulfill(run));
  await f.page.evaluate(async ({ url }) => {
    const { useExm } = await import(url) as typeof import("../webui/src/store");
    await useExm.getState().selectSession("a");
  }, { url: storeUrl(f.page) });
  const board = f.page.getByTestId("peer-board"); await board.getByText("平级实例与任务板", { exact: true }).click();
  await board.getByText("原根的待验收事项", { exact: true }).waitFor();
  return { run, board };
}

try {
  await registerFlowPeerRegressions({ fixture, test, eventually, storeUrl });
  await registerPeerManagementRegressions({ fixture, test, eventually, storeUrl, selectSession, waitForSession });
  await registerMaintenanceScopeRegressions({ fixture, test, eventually, storeUrl });
  await registerChannelPerformanceRegressions({ fixture, test, eventually, waitForSession });
  await registerModelCompactionRegressions({ fixture, test });
  await registerNexusCliRegressions({ fixture, test });
  await registerConsoleDetailRegressions({ fixture, test, eventually, storeUrl,
    configureBrowsingScopes: (f) => configureBrowsingScopes(f as Awaited<ReturnType<typeof fixture>>), chooseOperationScope });
  await registerConsoleScopeRegressions({ fixture, test, eventually, storeUrl,
    configureBrowsingScopes: (f) => configureBrowsingScopes(f as Awaited<ReturnType<typeof fixture>>), chooseOperationScope });
  await registerConsoleFinalRegressions({ fixture, test, eventually, storeUrl,
    configureBrowsingScopes: (f) => configureBrowsingScopes(f as Awaited<ReturnType<typeof fixture>>), chooseOperationScope });
  await registerMemoryManagementRegressions({ fixture, test, eventually, storeUrl,
    configureBrowsingScopes: (f) => configureBrowsingScopes(f as Awaited<ReturnType<typeof fixture>>), chooseOperationScope,
    openMemoryGraph: (f, handler) => openMemoryGraph(f as Awaited<ReturnType<typeof fixture>>, handler) });
  for (const status of [200, 503]) await test(`WebUI fixture boot diagnostics retain an unmounted entry response ${status} without importing the store or retrying`, async () => {
    let entries = 0;
    await assert.rejects(fixture(false, { width: 1440, height: 900 }, false, true, async (page) => {
      await page.route("**/src/main.tsx", (route) => {
        entries += 1;
        return route.fulfill({ status, contentType: "application/javascript", body: status === 200 ? "export {};" : "fixture entry unavailable" });
      });
    }), (error: unknown) => error instanceof Error && error.message.includes("fixture did not boot")
      && error.cause instanceof Error && error.cause.message.includes("打开所选对象会话"));
    const diagnostic = (closedFixtureDiagnostic as { bootstrap?: BootDiagnostic } | null)?.bootstrap;
    assert.ok(diagnostic, "The boot diagnostic is captured before its context closes");
    assert.equal(diagnostic.phase, "boot: explicit open action");
    assert.equal((diagnostic.document as { root?: string }).root, "");
    assert.ok(diagnostic.assets.completed.some((asset) => asset.url === "/src/main.tsx" && asset.status === status));
    assert.deepEqual(diagnostic.requests, [], "Diagnostic collection cannot import the store or start application API reads");
    assert.equal(entries, 1, "A failed boot is not navigated or reloaded again to obtain a green result");
    assert.equal(testContexts.size, 0, "The failed boot's context actually closes before the next case");
    closedFixtureDiagnostic = null;
  });
  await registerDeviceManagementRegressions({ fixture, test, eventually, selectSession, waitForSession, storeUrl });
  await test("WebUI physical devices require confirmation, freeze original scope and retain unknown drafts 390px", async () => {
    const f = await fixture(false, {width:390,height:844});
    try {
      let directory = deviceFixture(false); let writes = 0; let captures = 0;
      f.state.overrides.set("/health",(_,fulfill)=>fulfill({ok:true,features:["device-connectivity-v1","session-workspace-v1","session-target-v1","operation-scope-v1","approval-target-v1"]}));
      f.state.overrides.set("/nexus/devices",(_,fulfill)=>fulfill(directory));
      f.state.overrides.set("/nexus/devices/fixture-speaker/pair",(route,fulfill)=>{
        writes++; const input=route.request().postDataJSON();
        assert.equal(input.confirmed,true); assert.equal(input.sessionId,"a"); assert.equal(input.agentId,"machina");
        assert.equal(decodeURIComponent(route.request().headers()["x-exm-workspace"]),"/fixture/project");
        return fulfill({experimental:true,requestId:"pair-unknown",status:"failed",code:"device_commit_unconfirmed",commitUnconfirmed:true,retryAutomatically:false,error:"device_commit_unconfirmed"},503);
      });
      f.state.overrides.set("/nexus/devices/fixture-camera/camera-confirmation",(_,fulfill)=>{
        writes++; return fulfill({experimental:true,requestId:"confirmation",status:"succeeded",result:{confirmationPending:true,expiresInSecs:60,oneUse:true}});
      });
      f.state.overrides.set("/nexus/devices/fixture-camera/actions/camera-capture",(route,fulfill)=>{
        writes++;captures++; assert.deepEqual(route.request().postDataJSON(),{agentId:"machina",sessionId:"a"});
        return fulfill({experimental:true,requestId:"capture",status:"succeeded",imageCount:1,stagedForSession:"a",summary:"单帧已验证可交付当前会话视觉链，requestId=capture"});
      });
      await f.page.evaluate(()=>{location.hash="#/nexus";});
      await f.page.locator(".pane-wrap .page-head .ant-segmented-item").nth(1).click();
      const panel=f.page.getByTestId("device-panel"); await panel.waitFor();
      assert.equal(writes,0,"Mounting a panel never scans or captures");
      await panel.getByRole("button",{name:"使用当前原会话读取设备",exact:true}).click();
      await panel.getByText(/设备实验未启用/).waitFor();
      assert.equal(await panel.getByRole("button",{name:"主动发现",exact:true}).isDisabled(),true);
      directory=deviceFixture(); await panel.getByRole("button",{name:"刷新",exact:true}).click();
      await panel.getByRole("textbox",{name:"明确授权的 Agent 标识"}).fill("machina");
      await panel.getByRole("button",{name:"确认配对",exact:true}).click();
      const dialog=f.page.getByRole("dialog"); await dialog.waitFor();
      assert.equal(writes,0,"Opening a confirmation dialog does not pair");
      await selectSession(f.page,"b");
      await eventually(()=>dialog.getByRole("button",{name:"确认上述范围并执行一次",exact:true}).isDisabled(),"A real session subscription switch invalidates the old device confirmation before any send");
      assert.equal(writes,0,"A disconnect is not permission to send a frozen old decision");
      assert.match(await dialog.innerText(),/a · \/fixture\/project · machina · fixture-speaker/);
      await settledModal(dialog).getByRole("button", { name: /取.*消/ }).click();
      const changed = dialog.locator(".device-discard-prompt"); await changed.waitFor();
      await changed.getByRole("button", { name: "明确放弃草稿", exact: true }).click(); await dialog.waitFor({ state: "hidden" });
      await panel.getByRole("button",{name:"刷新",exact:true}).click();
      await panel.getByRole("button",{name:"确认配对",exact:true}).click();
      await settledModal(dialog).getByRole("button",{name:"确认上述范围并执行一次",exact:true}).click();
      await dialog.getByText(/请显式重读/).waitFor();
      assert.equal(writes,1); assert.equal(await dialog.getByRole("button",{name:"确认上述范围并执行一次",exact:true}).isDisabled(),true);
      const version = () => f.page.evaluate(async (url) => {
        const { useExm } = await import(url) as typeof import("../webui/src/store"); return useExm.getState().deviceVersion;
      }, storeUrl(f.page));
      const beforePair = await version(); f.emit("device.pair", {}, "b");
      await eventually(async () => (await version()) > beforePair, "The device event reached the active subscription");
      assert.equal(writes, 1, "WS invalidation never replays an unknown pair");
      await dialog.getByRole("button", {name:/取.*消/}).click();
      const discard = dialog.locator(".device-discard-prompt"); await discard.waitFor();
      await discard.getByRole("button", { name: "保留草稿", exact: true }).click(); await discard.waitFor({ state: "detached" });
      await dialog.getByRole("button", { name: /取.*消/ }).click();
      await discard.getByRole("button", { name: "明确放弃草稿", exact: true }).click(); await dialog.waitFor({state:"hidden"});
      await panel.getByRole("button",{name:"刷新",exact:true}).click();
      await panel.getByRole("button",{name:"确认采集一帧",exact:true}).click();
      assert.equal(captures,0); await f.page.getByRole("dialog").getByText(/仅确认此设备/).waitFor();
      await settledModal(dialog).getByRole("button",{name:"确认上述范围并执行一次",exact:true}).click();
      await eventually(()=>captures===1,"Explicit confirmation followed by exactly one capture");
      await panel.getByText("succeeded：收到真实完成回执。",{exact:true}).waitFor();
      assert.equal(writes,3); assert.equal(captures,1);
      assert.ok(await panel.evaluate(element=>element.scrollWidth<=element.clientWidth+1),"Device panel fits 390px");
      await f.screenshot("devices-390");
    } finally {await f.close();}
  });
  for (const desktop of [false, true]) {
    await test(`${desktop ? "Desktop" : "WebUI"} media confirmation freezes source and retains unknown drafts without generic assets 390px`, async () => {
      const f = await fixture(desktop, { width: 390, height: 844 });
      try {
        const inventory = mediaFixture(); let writes = 0;
        inventory.artifacts.forEach((item) => { if (item.status === "registered_not_revalidated") { item.artifact.sourceSession = "a"; item.artifact.projectRoot = "/fixture/project"; } });
        inventory.deliveries.forEach((record) => { record.sourceSession = "a"; record.projectRoot = "/fixture/project"; record.artifact.sourceSession = "a"; record.artifact.projectRoot = "/fixture/project"; });
        inventory.connectors.forEach((connector) => { connector.projectRoot = "/fixture/project"; connector.sessions = ["a"]; });
        f.state.overrides.set("/health", (_, fulfill) => fulfill({ ok: true, features: ["media-delivery-v1", "session-workspace-v1", "session-target-v1", "operation-scope-v1", "approval-target-v1"] }));
        f.state.overrides.set("/sessions/a/media", (route, fulfill) => {
          assert.equal(route.request().headers()["x-exm-workspace"], encodeURIComponent("/fixture/project"));
          if (route.request().method() === "GET") return fulfill(inventory);
          writes += 1; const body = route.request().postDataJSON();
          assert.equal(body.schemaVersion, 1); assert.deepEqual(body.command, { op: "decide", id: "delivery-fixture", revision: 1, fingerprint: "d".repeat(64), decision: "approve" });
          return fulfill({ code: "media_commit_unconfirmed", requestId: "media-explicit-request", commitUnconfirmed: true, retryAutomatically: false, error: "media_commit_unconfirmed" }, 503);
        });
        f.emit("run.progress", { stage: "working", message: "isolated tool-registration fixture" });
        f.emit("tool.call", { callId: "media-event-shot", agentId: "machina", tool: "browser", args: { op: "screenshot" } });
        f.emit("tool.result", { callId: "media-event-shot", ok: true, summary: "isolated screenshot registration", images: ["private/never-auto-read-tool.png"] });
        await f.page.locator(".usage-bar").filter({ hasText: /工具/ }).first().getByRole("button").click();
        const tool = f.page.locator(".tool-card.tool-ok").filter({ hasText: "browser" }).last();
        await tool.click(); await tool.locator(".tool-media-registration").waitFor();
        assert.equal(await tool.locator("img, video, audio, a[href*='/asset']").count(), 0, "Expanding a tool event never reads its image paths or builds asset URLs");
        f.emit("run.finished", { statements: [{ tag: "报告", text: "isolated artifact registration" }], artifacts: [{ path: "private/never-auto-read.png", kind: "image", caption: "unverified event" }] });
        const panel = f.page.getByTestId("media-delivery-panel"); await panel.getByRole("button", { name: "查看原会话媒体", exact: true }).click();
        const drawer = f.page.locator(".ant-drawer:visible"); await drawer.getByText("仅供夹具核对的正文", { exact: true }).waitFor();
        assert.equal(writes, 0, "Opening and reading never approves or dispatches");
        assert.equal(f.state.requests.some((item) => item.path.startsWith("/asset")), false, "An event path never triggers generic asset requests");
        const draft = drawer.getByRole("textbox", { name: "拟发布正文", exact: true }); await draft.fill("保留这份原会话草稿，不自动重发。");
        await drawer.getByRole("button", { name: "批准此提案", exact: true }).click();
        const confirmation = f.page.locator(".ant-modal-confirm"); await confirmation.waitFor();
        assert.match(await confirmation.innerText(), /explicit-account/); assert.match(await confirmation.innerText(), /revision/);
        await selectSession(f.page, "b");
        await eventually(async () => await confirmation.count() === 0, "The subscription change dismisses the old media confirmation instead of sending it");
        assert.equal(writes, 0, "A disconnected or invalidated original decision cannot send");
        assert.equal(await draft.inputValue(), "保留这份原会话草稿，不自动重发。");
        await drawer.getByRole("button", { name: "显式重读", exact: true }).click();
        await eventually(() => drawer.getByRole("button", { name: "批准此提案", exact: true }).isEnabled(), "A new explicit read keeps original A even while current chat is B");
        await drawer.getByRole("button", { name: "批准此提案", exact: true }).click();
        await confirmButton(confirmation).click();
        await drawer.getByText(/media_commit_unconfirmed/).waitFor();
        await eventually(async () => await confirmation.count() === 0, "An uncertain media decision retains its error and draft outside the closed one-shot confirmation");
        assert.equal(writes, 1); assert.equal(await draft.inputValue(), "保留这份原会话草稿，不自动重发。");
        assert.ok(await drawer.getByRole("button", { name: "批准此提案", exact: true }).isDisabled());
        f.emit("media.delivery.changed", { id: "delivery-fixture", revision: 2 }, "a");
        await settleConsoleRead(f.page);
        await drawer.getByRole("button", { name: "显式重读", exact: true }).click();
        await eventually(async () => !(await drawer.getByRole("button", { name: "批准此提案", exact: true }).isDisabled()), "Explicit reread refreshes the frozen original session");
        assert.equal(writes, 1, "Reread and WS events never replay an uncertain decision");
        assert.equal(f.state.requests.some((item) => item.path === "/sessions/b/media"), false);
        assert.ok(await drawer.locator(".ant-drawer-body").evaluate((element) => element.scrollWidth <= element.clientWidth + 1));
        await f.screenshot(`media-${desktop ? "desktop" : "webui"}-390`);
      } finally { await f.close(); }
    });
    await test(`${desktop ? "Desktop" : "WebUI"} media version changes discard late inventory and disconnect does not resubmit`, async () => {
      const f = await fixture(desktop, { width: 390, height: 844 });
      let release: () => void = () => undefined;
      try {
        const inventory = mediaFixture(); let hold = false; let entered = false; let writes = 0;
        inventory.artifacts.forEach((item) => { if (item.status === "registered_not_revalidated") { item.artifact.sourceSession = "a"; item.artifact.projectRoot = "/fixture/project"; } });
        inventory.deliveries.forEach((record) => { record.sourceSession = "a"; record.projectRoot = "/fixture/project"; record.artifact.sourceSession = "a"; record.artifact.projectRoot = "/fixture/project"; });
        inventory.connectors.forEach((connector) => { connector.projectRoot = "/fixture/project"; connector.sessions = ["a"]; });
        const pending = new Promise<void>((resolve) => { release = resolve; });
        f.state.overrides.set("/health", (_, fulfill) => fulfill({ ok: true, features: ["media-delivery-v1", "session-workspace-v1", "session-target-v1"] }));
        f.state.overrides.set("/sessions/a/media", async (route, fulfill) => {
          if (route.request().method() === "POST") { writes += 1; return fulfill({}); }
          if (hold) { entered = true; await pending; }
          await fulfill(inventory).catch(() => undefined);
        });
        await f.page.getByTestId("media-delivery-panel").getByRole("button", { name: "查看原会话媒体", exact: true }).click();
        const drawer = f.page.locator(".ant-drawer:visible"); const approve = drawer.getByRole("button", { name: "批准此提案", exact: true });
        await eventually(async () => !(await approve.isDisabled()), "Initial frozen inventory read");
        hold = true; await drawer.getByRole("button", { name: "显式重读", exact: true }).click();
        await eventually(() => entered, "Delayed inventory request entered");
        f.emit("media.delivery.changed", { id: "delivery-fixture", revision: 2 }, "a");
        release(); await f.page.waitForTimeout(80); assert.ok(await approve.isDisabled(), "Late inventory must not clear the explicit-reread requirement");
        await f.page.evaluate(async (url) => { const { useExm } = await import(url) as typeof import("../webui/src/store"); useExm.setState({ wsConnected: false }); }, storeUrl(f.page));
        await drawer.getByText(/连接中断或连接实例已变化/).waitFor();
        await f.page.evaluate(async (url) => { const { useExm } = await import(url) as typeof import("../webui/src/store"); useExm.setState({ wsConnected: true }); }, storeUrl(f.page));
        assert.ok(await approve.isDisabled()); hold = false;
        await drawer.getByRole("button", { name: "显式重读", exact: true }).click();
        await eventually(async () => !(await approve.isDisabled()), "Only an explicit current reread restores controls");
        assert.equal(writes, 0, "Late reads, disconnects and reconnects never submit commands");
      } finally { release(); await f.close(); }
    });
    await test(`${desktop ? "Desktop" : "WebUI"} deep delegation displays three observational halts without authorizing work 390px`, async () => {
      const f = await fixture(desktop, { width: 390, height: 844 });
      try {
        const labels = { delivered: "交付输出", needs_decision: "需要决策", blocked: "无法继续" };
        for (const kind of ["delivered", "needs_decision", "blocked"] as const) {
          f.emit("run.progress", { stage: "working", message: "fixture" });
          f.emit("super.halt", { haltKind: kind, preview: `isolated ${kind}`, observational: true });
          f.emit("run.finished", { haltKind: kind, statements: [] });
          const status = f.page.locator(".super-agent-status");
          await status.getByText(`深度委托 · ${labels[kind]}`, { exact: true }).waitFor();
          assert.match(await status.innerText(), /不表示用户已验收/);
          assert.equal(await status.getByRole("button").count(), 0, "A halt is not a retry, acceptance or approval action");
        }
        f.emit("super.halt", { haltKind: "delivered", preview: "other session must not replace the current halt" }, "b");
        assert.match(await f.page.locator(".super-agent-status").innerText(), /无法继续/);
        f.emit("run.progress", { stage: "preparing", message: "next explicit run" });
        await f.page.locator(".super-agent-status").waitFor({ state: "detached" });
        assert.deepEqual(nonAuthenticationWrites(f.state.requests), [], "Rendering events never starts work or accepts a task");
      } finally { await f.close(); }
    });
    await test(`${desktop ? "Desktop" : "WebUI"} conversation parity keeps persisted thinking tool diff and scoped root warnings 390px`, async () => {
      const f = await fixture(desktop, { width: 390, height: 844 });
      try {
        f.state.messages.a = [{ id: "persisted-edit", sessionId: "a", role: "orchestrator", createdAt: "2026-11-16T00:00:00Z",
          statements: [{ tag: "报告", text: "isolated diff fixture" }], thinking: "bounded persistent reasoning",
          steps: [{ kind: "thinking", text: "bounded persistent reasoning" }, { kind: "tool", callId: "edit-a" }],
          toolCalls: [{ callId: "edit-a", agentId: "machina", tool: "edit", args: { path: "src/main.rs", old_string: "old behavior", new_string: "new behavior" }, status: "ok", summary: "fixture write receipt" }] }];
        f.state.approvals = [makeApproval("root-a", "a", "[root] id -u"), makeApproval("other-b", "b", "echo other")];
        await f.page.evaluate(async (url) => { const { useExm } = await import(url) as typeof import("../webui/src/store"); await useExm.getState().selectSession("a"); await useExm.getState().refreshPendingApprovals(); }, storeUrl(f.page));
        const process = f.page.locator(".msg-process").first();
        await process.locator(".usage-bar-head").first().click();
        assert.match(await process.locator(".usage-think").innerText(), /persistent reasoning/);
        await process.locator(".usage-bar-head").nth(1).click();
        await process.locator(".tool-card").click();
        assert.match(await process.locator(".diff-del").innerText(), /old behavior/);
        assert.match(await process.locator(".diff-add").innerText(), /new behavior/);
        assert.equal(await f.page.locator(".approval-card").count(), 1, "Other sessions never appear as current-session approvals");
        const approval = f.page.locator(".approval-card");
        assert.match(await approval.innerText(), /提权|root/);
        assert.equal(await approval.getByRole("button", { name: "本会话允许", exact: true }).count(), 0);
        assert.equal(await approval.getByRole("button", { name: "加入白名单", exact: true }).count(), 0);
        await f.screenshot(`conversation-parity-${desktop ? "desktop" : "webui"}-390`);
        assert.deepEqual(nonAuthenticationWrites(f.state.requests), [], "Inspecting diffs and approval warnings never writes or decides");
      } finally { await f.close(); }
    });
  }
  await test("Desktop tray approvals navigates to the original same-project session without deciding", async () => {
    const f = await fixture(true);
    try {
      f.state.approvals = [makeApproval("tray-b", "b", "echo pending")];
      await f.page.evaluate(() => window.dispatchEvent(new Event("exm:tray-approvals", { cancelable: true })));
      await eventually(async () => (await webState(f.page)).sessionId === "b", "Tray navigation opens the approval source rather than the current conversation");
      const card = f.page.locator('[data-approval-id="tray-b"]'); await card.waitFor();
      assert.equal(await card.evaluate((item) => document.activeElement === item), true);
      assert.deepEqual(nonAuthenticationWrites(f.state.requests), []);
    } finally { await f.close(); }
  });
  for (const desktop of [false, true]) {
    await test(`${desktop ? "Desktop" : "WebUI"} instruction sources, failed draft, frozen CAS and no replay 390px`, async () => {
      const f = await fixture(desktop, { width: 390, height: 844 });
      try {
        let snapshot = instructionFixture(); let reads = 0; let writes = 0;
        f.state.overrides.set("/health", (_, fulfill) => fulfill({ ok: true, features: ["instruction-memory-v1", "session-workspace-v1", "session-target-v1"] }));
        f.state.overrides.set("/sessions/a/instructions/history", (route, fulfill) => {
          reads += 1; assert.equal(route.request().headers()["x-exm-workspace"], encodeURIComponent("/fixture/project")); return fulfill(snapshot);
        });
        f.state.overrides.set("/sessions/a/instructions/control", (route, fulfill) => {
          writes += 1; assert.equal(route.request().headers()["x-exm-workspace"], encodeURIComponent("/fixture/project"));
          const body = route.request().postDataJSON(); assert.equal(body.expectedRevision, snapshot.revision);
          if (body.command.action === "revise") {
            assert.equal(body.command.id, "i-rule"); assert.equal(body.command.text, "不提交代码，先保留这份修订草稿。");
            return fulfill({ code: "instruction_commit_unconfirmed", committed: true, retryAutomatically: false, error: "instruction_commit_unconfirmed" }, 503);
          }
          assert.ok(["pin", "revoke"].includes(body.command.action));
          snapshot = { ...snapshot, revision: snapshot.revision + 1, entries: snapshot.entries.map((entry) => ({ ...entry, revision: snapshot.revision + 1,
            pinned: body.command.action === "pin" ? true : entry.pinned, status: body.command.action === "revoke" ? "revoked" : entry.status })),
            history: [...snapshot.history, { id: `event-${snapshot.revision + 1}`, revision: snapshot.revision + 1, action: body.command.action, actor: "fixture-owner", ids: ["i-rule"], at: "2026-12-12T00:00:00Z" }] };
          return fulfill(snapshot);
        });
        const panel = f.page.getByTestId("instruction-memory-panel"); await panel.getByText("会话临时指令（实验性）", { exact: true }).click();
        await panel.getByRole("paragraph").filter({ hasText: /^不要改动生产配置。$/ }).waitFor();
        assert.equal(await f.page.getByText(/SOURCE-ONLY-ON-EXPAND/).count(), 0);
        await panel.getByRole("button", { name: /原始来源/ }).first().click();
        const source = f.page.locator(".ant-drawer").filter({ has: f.page.getByRole("dialog", { name: "原始来源", exact: true, includeHidden: true }) });
        await source.getByText(/SOURCE-ONLY-ON-EXPAND/).waitFor();
        await source.getByRole("button", { name: /Close|关.*闭/ }).click();
        await source.locator(".ant-drawer-content-wrapper").waitFor({ state: "hidden" });
        await source.locator(".ant-drawer-mask").waitFor({ state: "hidden" });
        // 记录实际点击发生时的弹窗状态，不改样式或推进时钟。失败时保留在 DOM 诊断中。
        await f.page.evaluate(() => {
          const trace: unknown[] = [];
          (window as Window & { __EXM_REGRESSION_TRACE__?: unknown[] }).__EXM_REGRESSION_TRACE__ = trace;
          for (const type of ["pointerdown", "pointerup", "click"]) document.addEventListener(type, (event) => {
            if (!(event.target instanceof Element) || trace.length >= 48) return;
            const modal = event.target.closest(".ant-modal-confirm");
            trace.push({ type, trusted: event.isTrusted, dialog: modal?.className, button: event.target.closest("button")?.innerText });
          }, true);
        });
        const confirmInstruction = async (action: string, status: number) => {
          const dialog = f.page.getByRole("dialog", { name: "确认修改原会话临时指令", exact: true });
          const visible = settledModal(dialog);
          const expectedRevision = snapshot.revision;
          await visible.getByText(`a · revision ${expectedRevision}`, { exact: true }).waitFor();
          const payload = JSON.parse(await dialog.locator("pre").innerText());
          assert.equal(payload.action, action); assert.equal(payload.id, "i-rule");
          await eventually(() => visible.evaluate((node) => getComputedStyle(node).opacity === "1" && getComputedStyle(node).transform === "none"
            && node.getAnimations().every((animation) => animation.playState === "finished")), "Original instruction confirmation has finished opening");
          const before = writes;
          const [response] = await Promise.all([
            f.page.waitForResponse((r) => new URL(r.url()).pathname === "/api/sessions/a/instructions/control" && r.request().method() === "POST"),
            confirmButton(dialog).click(),
          ]);
          assert.deepEqual(response.request().postDataJSON(), { expectedRevision, command: payload });
          assert.equal(response.status(), status);
          const clicks = await f.page.evaluate(() => {
            const trace = (window as Window & { __EXM_REGRESSION_TRACE__?: { type: string; trusted: boolean; dialog?: string; button?: string }[] }).__EXM_REGRESSION_TRACE__;
            return trace?.filter((event) => event.type === "click" && event.trusted && event.dialog && /确\s*定|OK/.test(event.button ?? ""));
          });
          assert.equal(clicks?.length, before + 1, "Each command has one physical confirmation click");
          assert.ok(clicks?.every((event) => !event.dialog?.includes("ant-zoom")), "No confirmation click during modal motion");
          // 静态确认框退场时会先移除 motion 选择器；必须核验原对话框本身已退出。
          await dialog.waitFor({ state: "hidden" });
          assert.equal(writes, before + 1);
        };
        const draft = panel.getByRole("textbox", { name: "修订草稿 i-rule", exact: true }); await draft.fill("不提交代码，先保留这份修订草稿。");
        await panel.getByRole("button", { name: "修订为新版本", exact: true }).click(); await confirmInstruction("revise", 503);
        await panel.getByText(/instruction_commit_unconfirmed/).waitFor(); await eventually(async () => await f.page.getByRole("dialog").count() === 0, "The failed instruction confirmation closes, retaining the original draft and error");
        assert.equal(await draft.inputValue(), "不提交代码，先保留这份修订草稿。");
        assert.ok(await panel.getByRole("button", { name: "固定", exact: true }).isDisabled());
        const previousReads = reads; f.emit("instructions.updated", { revision: 8 }, "a");
        await panel.getByRole("button", { name: "显式重读", exact: true }).click(); await eventually(() => reads > previousReads, "Explicit read after an unknown instruction commit");
        assert.equal(writes, 1, "Events or rereads never replay an uncertain revision");
        for (const label of ["固定", "撤销"]) {
          await eventually(async () => !(await panel.getByRole("button", { name: label, exact: true }).isDisabled()), "Current CAS snapshot is ready");
          await panel.getByRole("button", { name: label, exact: true }).click(); await confirmInstruction(label === "固定" ? "pin" : "revoke", 200);
          await panel.getByText(label === "固定" ? "已固定" : "已撤销", { exact: true }).waitFor();
        }
        assert.equal(writes, 3); assert.ok(await panel.evaluate((element) => element.scrollWidth <= element.clientWidth + 1));
        await f.screenshot(`instruction-memory-${desktop ? "desktop" : "webui"}-390`);
      } finally { await f.close(); }
    });
  }
  for (const desktop of [false, true]) {
    await test(`${desktop ? "Desktop" : "WebUI"} pruning legacy summary and missing wire source remain distinct after disabling 390px`, async () => {
      const f = await fixture(desktop, { width: 390, height: 844 });
      try {
        const { snapshot, legacy, missing, kept, detail } = contextRecoveryFixture();
        const path = "/sessions/a/context-pruning"; const detailPath = `${path}/fragments/${legacy.source.fragmentId}`;
        f.state.overrides.set("/health", (_, fulfill) => fulfill({ ok: true, features: ["context-pruning-v1", "session-workspace-v1", "session-target-v1"] }));
        let enabled = false;
        f.state.overrides.set(path, (route, fulfill) => {
          assert.equal(route.request().headers()["x-exm-workspace"], encodeURIComponent("/fixture/project"));
          return fulfill({ ...snapshot, enabled });
        });
        f.state.overrides.set(detailPath, (route, fulfill) => {
          assert.equal(route.request().headers()["x-exm-workspace"], encodeURIComponent("/fixture/project"));
          return fulfill(detail);
        });
        const panel = f.page.getByTestId("context-pruning-panel"); await panel.getByText("上下文片段投影", { exact: true }).click();
        await panel.getByText("实验关闭 · 投影仅供审计", { exact: true }).waitFor();
        const old = panel.locator(`[data-prune-fragment="${legacy.source.fragmentId}"]`);
        const lost = panel.locator(`[data-prune-fragment="${missing.source.fragmentId}"]`);
        const intact = panel.locator(`[data-prune-fragment="${kept.source.fragmentId}"]`);
        await old.getByText("旧摘要 · 原文覆盖未核验，缺失原文不可恢复", { exact: true }).waitFor();
        await lost.getByText("原文缺失或校验失败，无法恢复。治理记录仍可查看。", { exact: true }).waitFor();
        await intact.getByText("保留完整原文", { exact: true }).waitFor();
        assert.ok(await intact.getByRole("button", { name: "固定原文", exact: true }).isDisabled());
        assert.ok(await intact.getByRole("button", { name: "展开来源", exact: true }).isEnabled());
        for (const card of [old, lost]) {
          assert.equal(await card.getByText("保留完整原文", { exact: true }).count(), 0);
          for (const name of ["固定原文", "恢复并保护"]) assert.ok(await card.getByRole("button", { name, exact: true }).isDisabled());
        }
        assert.ok(await lost.getByRole("button", { name: "展开来源", exact: true }).isDisabled());
        await lost.getByText(`治理理由: ${missing.state.decision!.reason}`, { exact: true }).waitFor();
        await panel.getByText("治理批次与前后量级", { exact: true }).click();
        await panel.getByText(/40000 → 20500 字符（估算口径）/).waitFor();
        assert.ok(await panel.getByRole("button", { name: "撤销此批治理", exact: true }).isDisabled());
        assert.equal(await f.page.getByText(/EARLY-SUMMARY-ONLY/).count(), 0);
        await old.getByRole("button", { name: "查看旧摘要", exact: true }).click();
        const drawer = f.page.locator(".ant-drawer-content-wrapper:visible");
        await drawer.getByText(/EARLY-SUMMARY-ONLY/).waitFor();
        assert.equal(await drawer.getByText("原片段 · 完整来源", { exact: true }).count(), 0);
        assert.deepEqual(JSON.parse(await drawer.locator("pre").innerText()), detail.messages[0]);
        assert.deepEqual(f.state.requests.filter(({ path: url }) => url.startsWith(`${path}/fragments/`)).map((entry) => entry.path), [detailPath]);
        assert.deepEqual(nonAuthenticationWrites(f.state.requests), []);
        await f.page.keyboard.press("Escape"); await drawer.waitFor({ state: "hidden" });
        await old.scrollIntoViewIfNeeded();
        assert.ok(await panel.evaluate((element) => element.scrollWidth <= element.clientWidth + 1));
        await f.screenshot(`context-recovery-${desktop ? "desktop" : "webui"}-390`);
        enabled = true;
        await panel.getByRole("button", { name: "显式重读", exact: true }).click();
        await panel.getByText("实验开启", { exact: true }).waitFor();
        assert.ok(await intact.getByRole("button", { name: "固定原文", exact: true }).isEnabled());
        for (const card of [old, lost]) {
          for (const name of ["固定原文", "恢复并保护"]) assert.ok(await card.getByRole("button", { name, exact: true }).isDisabled());
        }
        assert.ok(await panel.getByRole("button", { name: "撤销此批治理", exact: true }).isDisabled());
        assert.deepEqual(nonAuthenticationWrites(f.state.requests), []);
      } finally { await f.close(); }
    });
  }
  for (const desktop of [false, true]) {
    await test(`${desktop ? "Desktop" : "WebUI"} pruning original labels, frozen CAS and no replay 390px`, async () => {
      const f = await fixture(desktop, { width: 390, height: 844 });
      try {
        const snapshot = contextPruningFixture(); let writes = 0; let reads = 0;
        f.state.overrides.set("/health", (_, fulfill) => fulfill({ ok: true, features: ["context-pruning-v1", "session-workspace-v1", "session-target-v1"] }));
        f.state.overrides.set("/sessions/a/context-pruning", (route, fulfill) => {
          reads += 1; assert.equal(route.request().headers()["x-exm-workspace"], encodeURIComponent("/fixture/project")); return fulfill(snapshot);
        });
        f.state.overrides.set(`/sessions/a/context-pruning/fragments/${snapshot.fragments[0].source.fragmentId}`, (_, fulfill) => fulfill(contextPruningOriginal(snapshot)));
        f.state.overrides.set("/sessions/a/context-pruning/control", (route, fulfill) => {
          writes += 1; assert.equal(route.request().headers()["x-exm-workspace"], encodeURIComponent("/fixture/project"));
          assert.deepEqual(route.request().postDataJSON(), { expectedRevision: 7, command: { action: "restore", fragmentId: snapshot.fragments[0].source.fragmentId } });
          return fulfill({ code: "context_prune_commit_unconfirmed", committed: true, retryAutomatically: false, error: "context_prune_commit_unconfirmed" }, 503);
        });
        const panel = f.page.getByTestId("context-pruning-panel"); await panel.getByText("上下文片段投影", { exact: true }).click();
        await panel.getByText("局部摘要 · 非原始观察", { exact: true }).waitFor();
        assert.equal(await f.page.getByText(/ORIGINAL-ONLY-AFTER-EXPAND/).count(), 0);
        await panel.getByRole("button", { name: "展开来源", exact: true }).first().click();
        await f.page.locator(".ant-drawer:visible").getByText(/ORIGINAL-ONLY-AFTER-EXPAND/).waitFor();
        await f.page.locator(".ant-drawer:visible").getByRole("button", { name: /Close|关.*闭/ }).click();
        await panel.getByRole("button", { name: "恢复并保护", exact: true }).first().click();
        await confirmButton(f.page.getByRole("dialog")).click();
        await panel.getByText(/context_prune_commit_unconfirmed/).waitFor();
        await eventually(async () => await f.page.getByRole("dialog").count() === 0, "The failed pruning confirmation closes without an unhandled promise or a replay action");
        await eventually(() => panel.getByRole("button", { name: "恢复并保护", exact: true }).first().isDisabled(), "Uncertain control keeps the old snapshot and locks new controls");
        const readsAtUnknown = reads; f.emit("context.prune.updated", { revision: 8 }, "a");
        await panel.getByRole("button", { name: "显式重读", exact: true }).click();
        await eventually(() => reads > readsAtUnknown, "Explicit read only after uncertain control");
        assert.equal(writes, 1, "Events, rereads and a failed confirmation never replay writes");
        assert.ok(await panel.evaluate((element) => element.scrollWidth <= element.clientWidth + 1), "Pruning controls fit within 390px");
        await f.screenshot(`context-pruning-${desktop ? "desktop" : "webui"}-390`);
      } finally { await f.close(); }
    });
  }
  for (const desktop of [false, true]) {
    await test(`${desktop ? "Desktop" : "WebUI"} pruning governance facts and explicit pin retain both pin and restore failures 390px`, async () => {
      const f = await fixture(desktop, { width: 390, height: 844 });
      try {
        let snapshot = contextPruningFixture(); let writes = 0; let reads = 0;
        const original = snapshot.fragments[0].source.fragmentId; const replacement = snapshot.fragments[1].source.fragmentId;
        f.state.overrides.set("/health", (_, fulfill) => fulfill({ ok: true, features: ["context-pruning-v1", "session-workspace-v1", "session-target-v1"] }));
        f.state.overrides.set("/sessions/a/context-pruning", (route, fulfill) => {
          reads += 1; assert.equal(route.request().headers()["x-exm-workspace"], encodeURIComponent("/fixture/project")); return fulfill(snapshot);
        });
        f.state.overrides.set(`/sessions/a/context-pruning/fragments/${original}`, (_, fulfill) => fulfill(contextPruningOriginal(snapshot)));
        f.state.overrides.set("/sessions/a/context-pruning/control", (route, fulfill) => {
          writes += 1; assert.equal(route.request().headers()["x-exm-workspace"], encodeURIComponent("/fixture/project"));
          const body = route.request().postDataJSON();
          if (writes === 1) {
            assert.deepEqual(body, { expectedRevision: 7, command: { action: "pin", fragmentId: replacement } });
            snapshot = { ...snapshot, revision: 8, fragments: snapshot.fragments.map((fragment) => fragment.source.fragmentId === replacement
              ? { ...fragment, state: { ...fragment.state, pinned: true } } : fragment) };
            return fulfill(snapshot);
          }
          assert.deepEqual(body, { expectedRevision: 8, command: { action: writes === 2 ? "pin" : "restore", fragmentId: original } });
          return fulfill({ error: writes === 2 ? "fixture pin conflict" : "fixture restore unconfirmed", retryAutomatically: false }, writes === 2 ? 409 : 503);
        });
        const panel = f.page.getByTestId("context-pruning-panel"); await panel.getByText("上下文片段投影", { exact: true }).click();
        const first = panel.locator(`[data-prune-fragment="${original}"]`); const second = panel.locator(`[data-prune-fragment="${replacement}"]`);
        await first.getByText("局部摘要 · 非原始观察", { exact: true }).waitFor();
        await second.getByText("保留完整原文", { exact: true }).waitFor();
        const reason = `治理理由: ${snapshot.fragments[0].state.decision!.reason}`;
        await first.getByText(reason, { exact: true }).waitFor();
        await panel.getByText("治理批次与前后量级", { exact: true }).click();
        await panel.getByText(/40000 → 20500 字符（估算口径）/).waitFor();
        await panel.getByText("治理用量与未知预留", { exact: true }).click();
        await panel.getByText(/实际 token：未知（继续占用） · 调用预留：12000/).waitFor();
        assert.deepEqual(nonAuthenticationWrites(f.state.requests), [], "Opening reasons, size changes and unknown reservations is read-only");
        const pin = second.getByRole("button", { name: "固定原文", exact: true }); await pin.focus(); await pin.press("Enter");
        const pinnedConfirmation = f.page.getByRole("dialog");
        await confirmButton(pinnedConfirmation).click();
        await second.getByText("人工固定", { exact: true }).waitFor();
        await pinnedConfirmation.waitFor({ state: "hidden" });
        assert.equal(await f.page.getByRole("dialog").count(), 0, "The completed pin confirmation must actually retire before a new decision opens");
        await eventually(() => first.getByRole("button", { name: "固定原文", exact: true }).isEnabled(), "The new revision actually settles before the next explicit action");
        for (const [action, failure] of [["固定原文", "fixture pin conflict"], ["恢复并保护", "fixture restore unconfirmed"]]) {
          const before = writes;
          await first.getByRole("button", { name: action, exact: true }).focus(); await f.page.keyboard.press("Enter");
          const dialog = f.page.getByRole("dialog"); await dialog.getByText(/a · revision 8/).waitFor();
          await confirmButton(dialog).click();
          await panel.getByText(new RegExp(failure)).waitFor(); await dialog.waitFor({ state: "hidden" });
          assert.equal(writes, before + 1); await first.getByText(reason, { exact: true }).waitFor(); await second.getByText("人工固定", { exact: true }).waitFor();
          assert.equal(await first.getByRole("button", { name: "固定原文", exact: true }).isDisabled(), true);
          assert.equal(await first.getByRole("button", { name: "恢复并保护", exact: true }).isDisabled(), true);
          const priorReads = reads; f.emit("context.prune.updated", { revision: 9 }, "a");
          await panel.getByRole("button", { name: "显式重读", exact: true }).click();
          await eventually(() => reads > priorReads, "A failed control requires a new explicit read, never a replay");
          await eventually(() => first.getByRole("button", { name: "展开来源", exact: true }).isEnabled(), "The original snapshot is verified again before inspecting it");
          assert.equal(writes, before + 1);
        }
        await first.getByRole("button", { name: "展开来源", exact: true }).focus(); await f.page.keyboard.press("Enter");
        const drawer = f.page.locator(".ant-drawer-content-wrapper:visible");
        const expected = contextPruningOriginal(snapshot); await drawer.getByText(/原片段 · 完整来源/).waitFor();
        assert.deepEqual(JSON.parse(await drawer.locator("pre").innerText()), expected.messages[0], "The complete source is not replaced by its displayed local summary");
        await f.page.keyboard.press("Escape"); await drawer.waitFor({ state: "hidden" });
        assert.equal(writes, 3); assert.deepEqual(nonAuthenticationWrites(f.state.requests).map(({ path }) => path), Array(3).fill("/sessions/a/context-pruning/control"));
        assert.ok(await panel.evaluate((element) => element.scrollWidth <= element.clientWidth + 1));
        await f.screenshot(`context-pruning-facts-pin-failures-${desktop ? "desktop" : "webui"}-390`);
      } finally { await f.close(); }
    });
  }
  for (const desktop of [false, true]) {
    await test(`${desktop ? "Desktop" : "WebUI"} peer board frozen CAS, instance identity and uncertain control without replay 390px`, async () => {
      const f = await fixture(desktop, { width: 390, height: 844 });
      try {
        const { run, board } = await openPeerBoard(f); let writes = 0;
        f.state.overrides.set("/sessions/a/peer-runs/peer-a/control", (route, fulfill) => {
          writes += 1;
          assert.equal(route.request().headers()["x-exm-workspace"], encodeURIComponent("/fixture/project"));
          assert.deepEqual(route.request().postDataJSON(), { expectedRevision: run.revision, command: { action: "stop_instance", instanceId: "instance-0" } });
          return fulfill({ error: "peer_commit_unconfirmed", retryAutomatically: false }, 503);
        });
        assert.equal(await board.getByText("同档案实例 1", { exact: true }).count(), 1);
        assert.equal(await board.getByText("同档案实例 2", { exact: true }).count(), 1);
        await board.getByRole("button", { name: "仅停止此实例", exact: true }).first().click();
        await confirmButton(f.page.getByRole("dialog")).click();
        await eventually(() => writes === 1, "One explicit original-instance control");
        await eventually(() => board.getByRole("button", { name: "停止全根", exact: true }).isDisabled(), "Uncertain control requires explicit read");
        f.emit("peer.updated", { runId: "other-root", revision: 900 }, "unrelated-session");
        await board.getByRole("button", { name: "重新读取快照", exact: true }).click();
        await eventually(() => board.getByRole("button", { name: "停止全根", exact: true }).isEnabled(), "Explicit read permits a new user decision only");
        assert.equal(writes, 1, "Reread and unrelated events do not replay the control");
        assert.ok(await board.evaluate((element) => element.scrollWidth <= element.clientWidth + 1), "Task board stays inside the 390px viewport");
        await f.screenshot(`peer-board-${desktop ? "desktop" : "webui"}-390`);
      } finally { await f.close(); }
    });
  }

  await test("WebUI peer late confirmation cannot control a newly selected root", async () => {
    const f = await fixture();
    try {
      const { run, board } = await openPeerBoard(f); let writes = 0;
      const next = { ...structuredClone(run), id: "peer-second", objective: "另一根任务" };
      f.state.overrides.set("/sessions/a/peer-runs", (_, fulfill) => fulfill([run, next]));
      f.state.overrides.set("/sessions/a/peer-runs/peer-second", (_, fulfill) => fulfill(next));
      f.state.overrides.set("/sessions/a/peer-runs/peer-a/control", (_, fulfill) => { writes += 1; return fulfill(run); });
      await board.getByRole("button", { name: "重新读取快照", exact: true }).click();
      await board.getByRole("button", { name: "停止全根", exact: true }).click();
      // 并发根选择事件触发组件真实处理器；不修改遮罩或声称可物理点击模态框后的控件。
      await board.getByRole("combobox", { name: "根任务", exact: true }).dispatchEvent("mousedown");
      await f.page.locator(".ant-select-dropdown:visible").getByText(/另一根任务/).dispatchEvent("click");
      await eventually(async () => (await board.getByRole("combobox", { name: "根任务", exact: true }).locator("..").innerText()).includes("另一根任务"), "The original root selection has really changed before the old confirmation resolves");
      await confirmButton(f.page.getByRole("dialog")).click();
      await board.getByText("当前根任务已切换；旧确认框未执行，请重新选择原根并核验。", { exact: true }).waitFor();
      assert.equal(writes, 0, "An old modal cannot retarget or execute against another root");
    } finally { await f.close(); }
  });

  for (const viewport of [{ width: 1440, height: 900 }, { width: 390, height: 844 }, { width: 420, height: 480 }]) {
    await test(`WebUI memory graph real facts and equivalent keyboard list ${viewport.width}x${viewport.height}`, async () => {
      const f = await fixture(false, viewport);
      try {
        await openMemoryGraph(f);
        await f.page.getByText("先搜索或选择已有来源邻域；不会首屏加载全图。", { exact: true }).waitFor();
        await searchMemoryGraph(f.page);
        const panel = f.page.locator(".memory-graph-panel");
        await panel.getByRole("button", { name: "项目A · 使用 · 数据库B", exact: true }).waitFor();
        assert.equal(await panel.locator("[data-entity-id]").count(), 3);
        assert.equal(await panel.locator("[data-assertion-id]").count(), 2);
        await panel.getByRole("button", { name: "uses-b · contradicts → uses-c", exact: true }).waitFor();
        const accessible = viewport.width > 600 ? panel.locator('[data-entity-id="project-a"]')
          : panel.getByRole("region", { name: "实体清单", exact: true }).getByRole("button", { name: "项目A", exact: true });
        await accessible.focus(); await accessible.press("Enter");
        const drawer = f.page.locator(".memory-graph-drawer:visible");
        await drawer.getByText("项目A经批准的来源材料 · v2", { exact: true }).waitFor();
        await drawer.getByText("项目A使用数据库B。", { exact: true }).waitFor();
        await drawer.getByRole("button", { name: "修订图记录", exact: true }).click();
        const modal = f.page.getByRole("dialog", { name: "修订图记录", exact: true });
        await modal.getByRole("textbox", { name: "名称或谓词", exact: true }).fill("人工修订草稿");
        await modal.getByRole("textbox", { name: "实体别名（每行一个，最多16个）", exact: true }).fill("别名一\n别名二");
        const overflow = await f.page.evaluate(() => document.documentElement.scrollWidth - window.innerWidth);
        assert.ok(overflow <= 1, `Graph lists and editor must not overflow viewport: ${overflow}`);
        await f.screenshot(`memory-graph-edit-${viewport.width}x${viewport.height}`);
        assert.equal(f.state.requests.some((request) => request.path === "/memory/graph/edits"), false, "Reading and drafting never mutate or call a model");
      } finally { await f.close(); }
    });
  }

  await test("WebUI memory graph frozen target and exact CAS survive sidebar changes", async () => {
    const f = await fixture();
    try {
      await configureBrowsingScopes(f); await openMemoryGraph(f); await searchMemoryGraph(f.page);
      await f.page.locator('.memory-graph-panel [data-entity-id="project-a"]').click();
      await f.page.locator(".memory-graph-drawer:visible").getByRole("button", { name: "修订图记录", exact: true }).click();
      const modal = f.page.getByRole("dialog", { name: "修订图记录", exact: true });
      await modal.getByRole("textbox", { name: "名称或谓词", exact: true }).fill("仍属于A的修订");
      await f.page.locator(".operation-target-trigger").dispatchEvent("click");
      const targetB = f.page.getByRole("dialog", { name: "当前操作对象", exact: true }).locator('[data-target-key="group:scope-b"]:enabled');
      await targetB.waitFor({ state: "visible" });
      await targetB.click();
      await modal.getByText("冻结对象 scope-a · 图 revision 7", { exact: true }).waitFor();
      f.state.overrides.set("/memory/graph/edits", (route, fulfill) => {
        assert.equal(new URL(route.request().url()).searchParams.get("target"), "scope-a");
        const body = route.request().postDataJSON();
        assert.deepEqual(body, { expectedRevision: 7, command: { action: "revise_entity", target: { id: "project-a", expectedRevision: 3 }, label: "仍属于A的修订", aliases: [] } });
        return fulfill({ committed: true, target: "scope-a", receipt: { changeId: "frozen-edit", revision: 8, recordsChanged: 1 } });
      });
      f.state.overrides.set("/memory/graph", (_, fulfill) => fulfill(memoryGraphFixture("仍属于A的修订", 8)));
      await modal.getByRole("checkbox").check(); await modal.getByRole("button", { name: "保存", exact: true }).click();
      await modal.waitFor({ state: "hidden" });
      await f.page.locator('.memory-graph-panel [data-entity-id="project-a"] text').filter({ hasText: /^仍属于A的修订$/ }).waitFor();
      assert.equal(f.state.requests.filter((request) => request.path === "/memory/graph/edits").length, 1);
      assert.ok(f.state.requests.filter((request) => request.path === "/memory/graph").every((request) => request.query.target === "scope-a"));
      assert.equal(f.state.requests.some((request) => request.path === "/target" && request.method === "PUT"), false);
    } finally { await f.close(); }
  });

  for (const failure of ["conflict", "committed-audit-unknown", "invalid-receipt", "disconnect"] as const) {
    await test(`WebUI memory graph ${failure} preserves draft and forbids replay or implicit rebase`, async () => {
      const f = await fixture();
      try {
        await openMemoryGraph(f); await searchMemoryGraph(f.page);
        await f.page.locator('.memory-graph-panel [data-entity-id="project-a"]').click();
        await f.page.locator(".memory-graph-drawer:visible").getByRole("button", { name: "修订图记录", exact: true }).click();
        const modal = f.page.getByRole("dialog", { name: "修订图记录", exact: true });
        await modal.getByRole("textbox", { name: "名称或谓词", exact: true }).fill("必须保留的草稿");
        f.state.overrides.set("/memory/graph/edits", (route, fulfill) => {
          if (failure === "disconnect") return route.abort("connectionreset");
          if (failure === "invalid-receipt") return fulfill({ committed: true, target: "other-scope", receipt: { changeId: "invalid", revision: 8, recordsChanged: 1 } });
          return fulfill({ error: failure, code: failure === "conflict" ? "conflict" : "audit_unconfirmed", committed: failure !== "conflict", replayAllowed: false }, failure === "conflict" ? 409 : 503);
        });
        await modal.getByRole("checkbox").check(); await modal.getByRole("button", { name: "保存", exact: true }).click();
        await modal.getByText(/草稿已保留，保存已锁定/).waitFor();
        assert.equal(await modal.getByRole("button", { name: "保存", exact: true }).isDisabled(), true);
        assert.equal(await modal.getByRole("textbox", { name: "名称或谓词", exact: true }).inputValue(), "必须保留的草稿");
        f.state.overrides.set("/memory/graph", (_, fulfill) => fulfill(memoryGraphFixture("服务端已变更", 9)));
        await modal.getByRole("button", { name: "重读图状态（不重基草稿）", exact: true }).click();
        await eventually(() => f.page.locator('.memory-graph-panel [data-entity-id="project-a"] text').filter({ hasText: /^服务端已变更$/ }).count().then((count) => count === 1), "Explicit reread updates the underlying view only");
        await modal.getByText("冻结对象 single:machina · 图 revision 7", { exact: true }).waitFor();
        assert.equal(await modal.getByRole("textbox", { name: "名称或谓词", exact: true }).inputValue(), "必须保留的草稿");
        assert.equal(await modal.getByRole("button", { name: "保存", exact: true }).isDisabled(), true);
        assert.equal(f.state.requests.filter((request) => request.path === "/memory/graph/edits").length, 1);
      } finally { await f.close(); }
    });
  }

  await test("WebUI memory graph ignores late queries and rejects broken reference closures", async () => {
    const f = await fixture(); let release: (() => Promise<void>) | undefined;
    try {
      await openMemoryGraph(f, async (route, fulfill) => {
        const q = new URL(route.request().url()).searchParams.get("q");
        if (q === "old-query") return new Promise<void>((resolve) => { release = async () => { await fulfill(memoryGraphFixture("迟到旧图")); resolve(); }; });
        if (q === "broken") { const value = memoryGraphFixture("损坏闭包"); value.graph!.neighborhood.sources = []; return fulfill(value); }
        return fulfill(q ? memoryGraphFixture("当前新图") : emptyMemoryGraphFixture());
      });
      await searchMemoryGraph(f.page, "old-query"); await eventually(() => Boolean(release), "First graph query is held");
      await searchMemoryGraph(f.page, "new-query");
      await f.page.locator('.memory-graph-panel [data-entity-id="project-a"] text').filter({ hasText: /^当前新图$/ }).waitFor();
      await release!(); release = undefined;
      assert.equal(await f.page.getByText("迟到旧图", { exact: true }).count(), 0);
      await searchMemoryGraph(f.page, "broken");
      await f.page.getByText(/图响应结构、引用或版本无效/).waitFor();
      assert.equal(await f.page.locator(".memory-graph-panel [data-entity-id]").count(), 0, "Malformed graph must not become interactive or look valid");
      assert.equal(await f.page.getByRole("button", { name: "导出完整图备份", exact: true }).isDisabled(), true);
    } finally { if (release) await release().catch(() => undefined); await f.close(); }
  });

  await test("WebUI memory graph source detail reads only the frozen original version and rejects wrong-target bodies", async () => {
    const f = await fixture();
    try {
      await openMemoryGraph(f); await searchMemoryGraph(f.page);
      f.state.overrides.set("/memory/graph/source/source-a", (route, fulfill) => {
        const query = new URL(route.request().url()).searchParams;
        assert.equal(query.get("target"), "single:machina"); assert.equal(query.get("version"), "2");
        return fulfill({ target: "single:machina", managementOnly: true, readOnly: true,
          source: { sourceId: "source-a", sourceVersion: 2, currentVersion: 3, forgotten: false, title: "批准原文", body: "项目A使用数据库B。", kind: "fact" } });
      });
      await f.page.locator('.memory-graph-panel [data-entity-id="project-a"]').click();
      await f.page.locator(".memory-graph-drawer:visible").getByRole("button", { name: "查看来源原版本", exact: true }).first().click();
      const source = f.page.locator(".memory-graph-source:visible");
      await source.getByRole("heading", { name: "批准原文", exact: true }).waitFor();
      await source.getByText("当前来源版本 3", { exact: false }).waitFor();
      assert.equal(await source.locator("pre").innerText(), "项目A使用数据库B。");
      await source.locator(".ant-drawer-close").click();
      f.state.overrides.set("/memory/graph/source/source-a", (_, fulfill) => fulfill({ target: "another-private-target", managementOnly: true, readOnly: true,
        source: { sourceId: "source-a", sourceVersion: 2, currentVersion: 3, forgotten: false, title: "private-source-canary", body: "private-source-canary", kind: "fact" } }));
      await f.page.locator(".memory-graph-drawer:visible").getByRole("button", { name: "查看来源原版本", exact: true }).first().click();
      await source.getByText(/图响应结构、引用或版本无效/).waitFor();
      assert.equal(await source.getByText("private-source-canary", { exact: true }).count(), 0);
      assert.equal(f.state.requests.filter(({ path }) => path === "/memory/graph/edits").length, 0);
    } finally { await f.close(); }
  });

  await test("WebUI memory graph explicit reopen sends one confirmation without replaying edits or extraction", async () => {
    const f = await fixture(); let reopened = false;
    try {
      await openMemoryGraph(f, (_, fulfill) => reopened ? fulfill(emptyMemoryGraphFixture(8)) : fulfill({ error: "fixture-closed-graph", code: "graph_unavailable" }, 503));
      await f.page.getByText(/fixture-closed-graph/).waitFor();
      assert.equal(f.state.requests.some(({ path }) => path === "/memory/graph/reopen"), false);
      f.state.overrides.set("/memory/graph/reopen", (route, fulfill) => {
        assert.equal(new URL(route.request().url()).searchParams.get("target"), "single:machina");
        assert.deepEqual(route.request().postDataJSON(), { confirm: true }); reopened = true;
        return fulfill({ target: "single:machina", replayed: false, availability: { state: "ready", revision: 8 } });
      });
      await f.page.getByRole("button", { name: "显式重开核验", exact: true }).click();
      await settledModal(f.page.locator(".ant-modal-confirm:visible")).locator(".ant-modal-confirm-btns .ant-btn-primary").click();
      await f.page.getByText("先搜索或选择已有来源邻域；不会首屏加载全图。", { exact: true }).waitFor();
      assert.equal(f.state.requests.filter(({ path }) => path === "/memory/graph/reopen").length, 1);
      assert.equal(f.state.requests.some(({ path, method }) => method === "POST" && (path === "/memory/graph/edits" || path.includes("extract"))), false);
    } finally { await f.close(); }
  });

  await test("WebUI memory graph backup keeps raw u64 bytes and rejects an HTTP-200 error envelope", async () => {
    const f = await fixture();
    try {
      await openMemoryGraph(f);
      const raw = `{"payload":{"format":"exmachina-memory-graph","backupVersion":1,"id":"fixture-backup","exportedAtMs":1796200000000,"originRevision":18446744073709551615,"records":[],"sourceHistory":{}},"sha256":"${"0".repeat(64)}"}`;
      f.state.overrides.set("/memory/graph/export", (route) => route.fulfill({ status: 200, contentType: "application/json", body: raw }));
      const downloading = f.page.waitForEvent("download");
      await f.page.getByRole("button", { name: "导出完整图备份", exact: true }).click();
      await settledModal(f.page.locator(".ant-modal-confirm:visible")).locator(".ant-modal-confirm-btns .ant-btn-primary").click();
      const download = await downloading; const file = await download.path(); assert.ok(file);
      assert.equal(await fs.readFile(file, "utf8"), raw, "Download must not JSON-reserialize u64 values or digest input");
      f.state.overrides.set("/memory/graph/export", (_, fulfill) => fulfill({ error: "not-a-backup" }));
      const result = await f.page.evaluate(async (url) => {
        const { memoryForTarget } = await import(url) as typeof import("../webui/src/api/memory");
        try { await memoryForTarget("single:machina").exportMemoryGraph(); return "unexpected-success"; } catch { return "rejected"; }
      }, `${base}/src/api/memory.ts`);
      assert.equal(result, "rejected");
      assert.ok(f.state.requests.filter(({ path }) => path === "/memory/graph/export").every(({ query }) => query.target === "single:machina"));
    } finally { await f.close(); }
  });

  await test("WebUI memory graph status rejects wrong targets, unknown fields and unsafe counters without extraction", async () => {
    const f = await fixture();
    try {
      await openMemoryGraph(f);
      for (const invalid of [
        { target: "hidden-target", counts: { pending: 1, running: 0, complete: 0, failed: 0 } },
        { target: "single:machina", counts: { pending: -1, running: 0, complete: 0, failed: 0 } },
        { target: "single:machina", counts: { pending: 16_384, running: 1, complete: 0, failed: 0 } },
        { target: "single:machina", counts: { pending: 0, running: 0, complete: 0, failed: 0, hidden: 1 } },
        { target: "single:machina", counts: { pending: 0.5, running: 0, complete: 0, failed: 0 } },
      ]) {
        f.state.overrides.set("/memory/graph/status", (_, fulfill) => fulfill({ managementOnly: true, readOnly: true,
          extractionTriggered: false, migrationTriggered: false, ...invalid }));
        const outcome = await f.page.evaluate(async (url) => {
          const { memoryForTarget } = await import(url) as typeof import("../webui/src/api/memory");
          try { await memoryForTarget("single:machina").memoryGraphStatus(); return "unexpected-success"; } catch { return "rejected"; }
        }, `${base}/src/api/memory.ts`);
        assert.equal(outcome, "rejected", JSON.stringify(invalid));
      }
      assert.equal(f.state.requests.some(({ path, method }) => path.startsWith("/memory/graph") && method === "POST"), false);
    } finally { await f.close(); }
  });

  for (const action of ["aliases", "assertion", "merge", "split", "status", "forget"] as const) {
    await test(`WebUI memory graph ${action} sends complete frozen record fields and undo uses committed CAS`, async () => {
      const f = await fixture(); let revision = 7; let command: Record<string, unknown> | undefined;
      try {
        await openMemoryGraph(f, (route, fulfill) => {
          const params = new URL(route.request().url()).searchParams;
          return fulfill(params.has("q") ? memoryGraphFixture("项目A", revision) : emptyMemoryGraphFixture(revision));
        });
        await searchMemoryGraph(f.page);
        f.state.overrides.set("/memory/graph/edits", (route, fulfill) => {
          assert.equal(new URL(route.request().url()).searchParams.get("target"), "single:machina");
          const body = route.request().postDataJSON(); assert.equal(body.expectedRevision, revision);
          command = body.command; revision += 1;
          return fulfill({ committed: true, target: "single:machina", receipt: { changeId: `fixture-edit-${revision}`, revision, recordsChanged: 1 } });
        });
        if (action === "assertion") {
          await f.page.getByRole("region", { name: "事实断言", exact: true }).getByRole("button", { name: "项目A · 使用 · 数据库B", exact: true }).click();
        } else await f.page.locator('.memory-graph-panel [data-entity-id="project-a"]').click();
        const drawer = f.page.locator(".memory-graph-drawer:visible");
        const entry = { aliases: "修订图记录", assertion: "修订图记录", merge: "合并实体", split: "拆分实体", status: "裁决记录状态", forget: "遗忘此记录" }[action];
        await drawer.getByRole("button", { name: entry, exact: true }).click();
        const dialog = f.page.getByRole("dialog", { name: "修订图记录", exact: true });
        const choose = async (name: string, label: string) => {
          const input = dialog.getByRole("combobox", { name, exact: true }); await input.click();
          await f.page.locator(".ant-select-dropdown:visible").getByText(label, { exact: true }).click();
          await input.press("Escape"); await f.page.locator(".ant-select-dropdown:visible").waitFor({ state: "hidden" });
        };
        if (action === "aliases") await dialog.getByRole("textbox", { name: "实体别名（每行一个，最多16个）", exact: true }).fill("项目别名一\n项目别名二");
        if (action === "assertion") {
          await dialog.getByRole("spinbutton", { name: "适用起点（Unix毫秒，可空）", exact: true }).fill("100");
          await dialog.getByRole("spinbutton", { name: "适用终点（Unix毫秒，可空）", exact: true }).fill("200");
          await choose("断言对象类型", "对象文本");
          await dialog.getByRole("textbox", { name: "对象文本", exact: true }).fill("已核对的数据库描述");
        }
        if (action === "merge" || action === "forget") {
          const confirm = dialog.getByRole("checkbox", { name: "我已核对明确目标、来源版本与影响，提交此变更", exact: true });
          const save = dialog.getByRole("button", { name: "保存", exact: true });
          await dialog.getByText("冻结对象 single:machina · 图 revision 7", { exact: true }).waitFor();
          await dialog.getByText("项目A · project-a · v3", { exact: true }).waitFor();
          await dialog.getByText(/合并会重接引用；遗忘会让记录退出普通召回/).waitFor();
          if (action === "merge") {
            assert.equal(await confirm.isDisabled(), true, "An unselected destination cannot be approved");
            await choose("明确的合并目标", "数据库C · database-c");
            await dialog.getByText("明确的合并目标: 数据库C · database-c · v1", { exact: true }).waitFor();
            await confirm.check(); assert.equal(await save.isEnabled(), true);
            await choose("明确的合并目标", "数据库B · database-b");
            await dialog.getByText("明确的合并目标: 数据库B · database-b · v1", { exact: true }).waitFor();
          } else await dialog.getByText("遗忘此记录: project-a · v3", { exact: true }).waitFor();
          assert.equal(await confirm.isChecked(), false);
          assert.equal(await save.isDisabled(), true, "The current target needs its own explicit confirmation");
          assert.equal(f.state.requests.filter(({ path }) => path === "/memory/graph/edits").length, 0);
        }
        if (action === "split") {
          await dialog.getByRole("textbox", { name: "名称或谓词", exact: true }).fill("拆分项目");
          await choose("明确搬移的断言", "使用 · uses-b · v2");
        }
        if (action === "status") await choose("裁决记录状态", "存在冲突");
        await dialog.getByRole("checkbox").last().check();
        await dialog.getByRole("button", { name: "保存", exact: true }).click();
        await dialog.waitFor({ state: "hidden" });
        assert.ok(command);
        switch (action) {
          case "aliases":
            assert.deepEqual(command, { action: "revise_entity", target: { id: "project-a", expectedRevision: 3 }, label: "项目A", aliases: ["项目别名一", "项目别名二"] }); break;
          case "assertion":
            assert.equal(command.action, "revise_assertion"); assert.deepEqual(command.target, { id: "uses-b", expectedRevision: 2 });
            assert.deepEqual(command.object, { kind: "literal", value: "已核对的数据库描述" }); assert.deepEqual(command.validTime, { fromMs: 100, untilMs: 200 });
            assert.deepEqual(command.evidence, memoryGraphFixture().graph!.neighborhood.assertions[0].evidence); break;
          case "merge":
            assert.deepEqual(command, { action: "merge", from: { id: "project-a", expectedRevision: 3 }, into: { id: "database-b", expectedRevision: 1 } }); break;
          case "split":
            assert.equal(command.action, "split"); assert.deepEqual(command.from, { id: "project-a", expectedRevision: 3 });
            assert.deepEqual(command.assertions, [{ id: "uses-b", expectedRevision: 2 }]); assert.equal(command.label, "拆分项目"); assert.match(String(command.newId), /^[a-f0-9-]{36}$/); break;
          case "status": case "forget":
            assert.deepEqual(command, { action: "set_status", target: { id: "project-a", expectedRevision: 3 }, status: action === "forget" ? "forgotten" : "disputed" }); break;
        }
        // 保存会同时关闭编辑框与详情抽屉。等原遮罩退场，再核对这次提交的撤销确认框。
        await drawer.locator(".ant-drawer-content-wrapper").waitFor({ state: "hidden" });
        await drawer.locator(".ant-drawer-mask").waitFor({ state: "hidden" });
        const undo = f.page.getByRole("button", { name: "撤销本次图纠错", exact: true });
        await eventually(() => undo.isEnabled(), "Undo requires the committed revision to be read back");
        await undo.click();
        const confirmation = f.page.getByRole("dialog", { name: "撤销本次图纠错", exact: true });
        await settledModal(confirmation).getByText(/fixture-edit-8$/).waitFor();
        await eventually(() => confirmation.evaluate((node) => getComputedStyle(node).transform === "none"
          && node.getAnimations().every((animation) => animation.playState === "finished")), "Undo dialog has finished opening");
        const [undone] = await Promise.all([
          f.page.waitForResponse((response) => response.url().includes("/memory/graph/edits") && response.request().method() === "POST"),
          confirmButton(confirmation).click(),
        ]);
        assert.equal(undone.status(), 200);
        await confirmation.waitFor({ state: "hidden" });
        assert.deepEqual(command, { action: "undo", changeId: "fixture-edit-8" });
        assert.equal(f.state.requests.filter(({ path, method }) => path === "/memory/graph/edits" && method === "POST").length, 2);
      } finally { await f.close(); }
    });
  }

  await test("WebUI memory graph isolated migration freezes target and copy CAS, one batch per explicit action", async () => {
    const f = await fixture();
    try {
      await configureBrowsingScopes(f);
      const fingerprint = "a".repeat(64);
      const workspace = { copyId: "copy-fixture-a", revision: 0, preflight: { fingerprint, sourceCount: 2, forgottenCount: 0, unresolvedCount: 0,
        historyVersions: 2, materialLinks: 0, orphanLinks: 0, unsupportedLinks: 0 }, checkpoint: null as null | {
        id: string; fingerprint: string; state: "running" | "paused" | "complete"; acceptedSources: number; totalSources: number; acceptedLinks: number; totalLinks: number; lastSourceId: string } };
      await openMemoryGraph(f, (_, fulfill) => { const value = emptyMemoryGraphFixture(); value.managementCapabilities!.migration = true; return fulfill(value); });
      f.state.overrides.set("/memory/graph/migration", (route, fulfill) => {
        assert.equal(new URL(route.request().url()).searchParams.get("target"), "scope-a");
        if (route.request().method() === "GET") return fulfill({ target: "scope-a", managementOnly: true, readOnly: true, migrationTriggered: false, extractionTriggered: false, workspace });
        const body = route.request().postDataJSON(); assert.equal(body.copyId, "copy-fixture-a"); assert.equal(body.confirm, true);
        assert.equal(body.command.expectedRevision, workspace.revision);
        assert.equal("path" in body || "isolatedCopy" in body || "path" in body.command, false);
        if (body.command.action === "accept") {
          assert.equal(body.command.fingerprint, fingerprint); assert.equal(body.command.batchSize, 1);
          assert.equal(body.command.resume, workspace.checkpoint?.state === "paused");
          workspace.checkpoint = { id: "migration-fixture", fingerprint, state: workspace.revision === 0 ? "running" : "complete",
            acceptedSources: workspace.revision === 0 ? 1 : 2, totalSources: 2, acceptedLinks: 0, totalLinks: 0, lastSourceId: "source-last" };
        } else { assert.equal(body.command.action, "pause"); assert.ok(workspace.checkpoint); workspace.checkpoint.state = "paused"; }
        workspace.revision += 1;
        return fulfill({ target: "scope-a", copyId: workspace.copyId, applied: true, replayed: false, extractionTriggered: false, workspace });
      });
      assert.equal(f.state.requests.some(({ path }) => path === "/memory/graph/migration"), false, "Opening the graph does not even preflight an optional copy");
      await f.page.getByRole("button", { name: "隔离副本预检与迁移", exact: true }).click();
      const migration = f.page.locator(".memory-graph-migration");
      await migration.getByText(/copy-fixture-a · revision 0/).waitFor();
      await migration.getByRole("spinbutton", { name: "本批最多接纳数（1–128）", exact: true }).fill("1");
      await chooseOperationScope(f.page, "group:scope-b");
      for (const [label, revision] of [["接纳一批来源与材料边", 1], ["暂停隔离迁移", 2], ["明确继续一批", 3]] as const) {
        await migration.getByRole("button", { name: label, exact: true }).click();
        await settledModal(f.page.locator(".ant-modal-confirm:visible")).locator(".ant-modal-confirm-btns .ant-btn-primary").click();
        await migration.getByText(new RegExp(`copy-fixture-a · revision ${revision}`)).waitFor();
        assert.equal(f.state.requests.filter(({ path, method }) => path === "/memory/graph/migration" && method === "POST").length, revision, "No automatic next batch");
      }
      assert.equal(await migration.getByRole("button", { name: "接纳一批来源与材料边", exact: true }).isDisabled(), true);
      assert.equal(f.state.requests.some(({ path, method }) => path === "/target" && !["GET", "HEAD"].includes(method)), false, "Sidebar defaults cannot register or switch a migration copy");
    } finally { await f.close(); }
  });

  // 仅编写未运行：专用 repair 用例直接接入现有 runner、操作实际面板，逐次 opt-in 隔离 REST/WS 能力。
  await test("WebUI memory graph scope repair opens read-only with zero API actions and no inferred project", async () => {
    const f = await fixture();
    try {
      assert.equal(f.state.memoryGraphScopeRepair, false, "Old fixtures do not advertise repair by default");
      assert.equal(memoryGraphFixture().managementCapabilities?.scopeRepair, undefined);
      f.state.workspace = "/fixture/implicit-cwd-must-not-authorize-repair";
      const repair = await configureMemoryGraphScopeRepair(f);
      const before = f.state.requests.length; const dialog = await openMemoryGraphRepairDialog(f.page);
      const project = dialog.getByRole("textbox", { name: repairLabels.project, exact: true });
      const targets = dialog.getByRole("textbox", { name: repairLabels.targets, exact: true });
      const approval = dialog.getByRole("checkbox", { name: repairLabels.approveProject, exact: true });
      assert.equal(await project.inputValue(), "", "Neither sidebar, session project nor gateway cwd grants a repair project");
      assert.equal(await targets.inputValue(), "", "Ordinary graph connectivity never selects isolated Legacy targets");
      assert.equal(await approval.isDisabled(), true);
      assert.equal(await dialog.getByRole("button", { name: repairLabels.plan, exact: true }).isDisabled(), true);
      assert.equal(await dialog.getByRole("button", { name: repairLabels.confirm, exact: true }).isDisabled(), true);
      await project.fill(repair.workspace); await targets.fill(JSON.stringify(repair.input, null, 2));
      assert.equal(await approval.isChecked(), false);
      assert.equal(await dialog.getByRole("button", { name: repairLabels.plan, exact: true }).isDisabled(), true, "Typing a root and complete CAS is not explicit approval");
      await settleConsoleRead(f.page);
      assert.deepEqual(f.state.requests.slice(before).filter(({ method }) => method !== "GET"), []);
      assert.equal(repairCalls(f).length, 0, "Opening and drafting do not even call the read-only plan action");
      assert.equal(f.state.requests.some(({ path }) => path.startsWith("/memory/graph/source/legacy-")), false);
      assertMemoryGraphRepairRequests(f, repair);
    } finally { await f.close(); }
  });

  await test("WebUI memory graph scope repair posts exact manual CAS and requires every source version plus retyped root", async () => {
    const f = await fixture();
    try {
      const repair = await configureMemoryGraphScopeRepair(f); const dialog = await prepareMemoryGraphRepair(f.page, repair);
      assert.equal(repairCalls(f, "plan").length, 1); assert.equal(repairCalls(f, "confirm").length, 0);
      for (const target of repair.input.targets) await dialog.getByText(`${target.id} · v${target.expectedRevision}`, { exact: true }).waitFor();
      const sourceCheckboxes = repair.prepared.plan.sourceVersions.map((source) => repairSourceCheckbox(dialog, repair, source));
      for (const checkbox of sourceCheckboxes) { await checkbox.waitFor(); assert.equal(await checkbox.isChecked(), false); }
      const all = dialog.getByRole("checkbox", { name: repairLabels.confirmAll, exact: true });
      const retype = dialog.getByRole("textbox", { name: repairLabels.retype, exact: true });
      const confirm = dialog.getByRole("button", { name: repairLabels.confirm, exact: true });
      assert.equal(await all.isDisabled(), true); assert.equal(await confirm.isDisabled(), true);
      await sourceCheckboxes[0].check(); assert.equal(await all.isDisabled(), true, "One source never approves the other source or its different version");
      await sourceCheckboxes[1].check(); await eventually(async () => !(await all.isDisabled()), "Every listed source has its own approval");
      await all.check(); assert.equal(await confirm.isDisabled(), true, "Summary approval cannot replace retyping the root");
      await retype.fill(`${repair.workspace}/`); assert.equal(await confirm.isDisabled(), true, "Root re-entry must be exact, not normalized by the client");
      await retype.fill(repair.workspace); await eventually(async () => !(await confirm.isDisabled()), "Exact root and all source versions enable confirmation");
      await sourceCheckboxes[0].uncheck(); assert.equal(await all.isChecked(), false); assert.equal(await confirm.isDisabled(), true);
      await sourceCheckboxes[0].check(); assert.equal(await confirm.isDisabled(), true, "Rechecking a source does not silently restore summary approval");
      await all.check(); await eventually(async () => !(await confirm.isDisabled()), "Explicit summary approval is required again");
      assert.equal(repairCalls(f, "confirm").length, 0, "Even a fully approved form never commits before its dedicated confirm action");
      assertMemoryGraphRepairRequests(f, repair);
    } finally { await f.close(); }
  });

  for (const change of ["sidebar A-B-A", "same-group new generation"] as const) {
    await test(`WebUI memory graph scope repair ${change} keeps drafts and locks the old plan until explicit replanning`, async () => {
      const f = await fixture();
      try {
        const repair = await configureMemoryGraphScopeRepair(f); const dialog = await prepareMemoryGraphRepair(f.page, repair);
        await approveAllMemoryGraphRepairSources(dialog, repair);
        const fullPlan = await dialog.getByRole("textbox", { name: repairLabels.fullPlan, exact: true }).inputValue();
        const beforeRevision = await f.page.evaluate(async (url) => {
          const { operationContext } = await import(url) as typeof import("../webui/src/operationContext"); return operationContext.getState().revision;
        }, `${base}/src/operationContext.ts`);
        if (change === "sidebar A-B-A") {
          await chooseMemoryGraphRepairSidebar(f.page, "group:scope-b");
          await dialog.getByText(repairLabels.scopeChanged, { exact: true }).waitFor();
          await assertMemoryGraphRepairDraft(dialog, repair, fullPlan);
          assert.equal(await dialog.getByRole("button", { name: repairLabels.plan, exact: true }).isDisabled(), true);
        }
        await chooseMemoryGraphRepairSidebar(f.page, "group:scope-a");
        await dialog.getByText(repairLabels.scopeChanged, { exact: true }).waitFor();
        const afterRevision = await f.page.evaluate(async (url) => {
          const { operationContext } = await import(url) as typeof import("../webui/src/operationContext"); return operationContext.getState().revision;
        }, `${base}/src/operationContext.ts`);
        assert.ok(afterRevision > beforeRevision, "Returning to the same group ID is a new browsing generation, not the old approval");
        await assertMemoryGraphRepairDraft(dialog, repair, fullPlan);
        assert.equal(await dialog.getByRole("textbox", { name: repairLabels.retype, exact: true }).inputValue(), "");
        for (const source of repair.prepared.plan.sourceVersions) {
          const checkbox = repairSourceCheckbox(dialog, repair, source); assert.equal(await checkbox.isChecked(), false); assert.equal(await checkbox.isDisabled(), true);
        }
        assert.equal(repairCalls(f, "plan").length, 1); assert.equal(repairCalls(f, "confirm").length, 0);
        const rebind = dialog.getByRole("button", { name: repairLabels.rebind, exact: true });
        await eventually(async () => !(await rebind.isDisabled()), "Restored original scope offers an explicit replan-only unlock");
        await dialog.locator(".ant-modal-close").focus(); await f.page.keyboard.press("Tab");
        assert.equal(await rebind.evaluate((element) => element === document.activeElement), true, "Rebind is inside the actual Modal's normal keyboard order");
        // 覆盖正常点击及键盘激活；不 force/dispatch、不移除遮罩来掩盖不可达问题。
        if (change === "sidebar A-B-A") await rebind.click(); else await rebind.press("Enter");
        await settleConsoleRead(f.page);
        await assertMemoryGraphRepairDraft(dialog, repair, fullPlan);
        assert.equal(repairCalls(f, "plan").length, 1, "Restoring the original scope never fetches a replacement plan automatically");
        const plan = dialog.getByRole("button", { name: repairLabels.plan, exact: true });
        await eventually(async () => !(await plan.isDisabled()), "Only an explicit plan action may refresh the restored scope"); await plan.click();
        await eventually(async () => repairCalls(f, "plan").length === 2 && !(await repairSourceCheckbox(dialog, repair, repair.prepared.plan.sourceVersions[0]).isDisabled()), "Explicit replan completes without restoring old approvals");
        assert.equal(await dialog.getByRole("button", { name: repairLabels.confirm, exact: true }).isDisabled(), true);
        for (const source of repair.prepared.plan.sourceVersions) assert.equal(await repairSourceCheckbox(dialog, repair, source).isChecked(), false);
        await approveAllMemoryGraphRepairSources(dialog, repair);
        assert.equal(repairCalls(f, "confirm").length, 0, "Neither returning to A nor explicit replanning confirms on the user's behalf");
        assertMemoryGraphRepairRequests(f, repair);
      } finally { await f.close(); }
    });
  }

  await test("WebUI memory graph scope repair source-version invalidation preserves the complete old plan without refreshing approvals", async () => {
    const f = await fixture();
    try {
      const repair = await configureMemoryGraphScopeRepair(f); const dialog = await prepareMemoryGraphRepair(f.page, repair);
      await approveAllMemoryGraphRepairSources(dialog, repair);
      const frozen = structuredClone(repair); const fullPlan = await dialog.getByRole("textbox", { name: repairLabels.fullPlan, exact: true }).inputValue();
      const graphReads = f.state.requests.filter(({ path }) => path === "/memory/graph").length;
      repair.prepared.plan.sourceVersions[0].expectedVersion += 1; repair.prepared.plan.fingerprint = "e".repeat(64);
      f.emit("memory.written", { entries: [{ id: "legacy-source-a", version: repair.prepared.plan.sourceVersions[0].expectedVersion }] }, "chat-a");
      await dialog.getByText(repairLabels.scopeChanged, { exact: true }).waitFor();
      await eventually(() => f.state.requests.filter(({ path }) => path === "/memory/graph").length > graphReads, "A source event invalidates the actual parent memory version");
      await assertMemoryGraphRepairDraft(dialog, frozen, fullPlan);
      for (const source of frozen.prepared.plan.sourceVersions) {
        const checkbox = repairSourceCheckbox(dialog, frozen, source); assert.equal(await checkbox.isChecked(), false); assert.equal(await checkbox.isDisabled(), true);
      }
      assert.equal(await dialog.getByRole("textbox", { name: repairLabels.retype, exact: true }).inputValue(), "");
      await settleConsoleRead(f.page);
      assert.equal(repairCalls(f, "plan").length, 1); assert.equal(repairCalls(f, "confirm").length, 0, "A changed source version is not a ticket to refetch and replay the plan");
      assertMemoryGraphRepairRequests(f, frozen);
    } finally { await f.close(); }
  });

  await test("WebUI memory graph scope repair 503 commit unknown sends once and identical replanning cannot replay", async () => {
    const f = await fixture();
    try {
      const repair = await configureMemoryGraphScopeRepair(f); const dialog = await prepareMemoryGraphRepair(f.page, repair);
      await approveAllMemoryGraphRepairSources(dialog, repair);
      const fullPlan = await dialog.getByRole("textbox", { name: repairLabels.fullPlan, exact: true }).inputValue();
      f.state.overrides.set("/memory/graph/scope-repair/confirm", (_, fulfill) => fulfill({ error: "fixture-scope-repair-commit-unknown",
        code: "scope_repair_unconfirmed", replayAllowed: false, retryAutomatically: false }, 503));
      const confirm = dialog.getByRole("button", { name: repairLabels.confirm, exact: true }); await confirm.click();
      await dialog.getByText(/fixture-scope-repair-commit-unknown/).waitFor();
      await assertMemoryGraphRepairAttemptLocked(dialog, repair, fullPlan); await confirm.dispatchEvent("click");
      const reads = f.state.requests.filter(({ path }) => path === "/memory/graph").length;
      f.emit("memory.written", { entries: [] }, "chat-a");
      await eventually(() => f.state.requests.filter(({ path }) => path === "/memory/graph").length > reads, "Rereading after an event does not replay an uncertain repair");
      await settleConsoleRead(f.page); assert.equal(repairCalls(f, "plan").length, 1); assert.equal(repairCalls(f, "confirm").length, 1);
      const plan = dialog.getByRole("button", { name: repairLabels.plan, exact: true });
      assert.equal(await plan.isDisabled(), true); await plan.dispatchEvent("click"); await settleConsoleRead(f.page);
      assert.equal(repairCalls(f, "plan").length, 1, "Commit unknown locks replanning as well as confirmation for this workspace");
      await dialog.getByText(/fixture-scope-repair-commit-unknown/).waitFor();
      await dialog.getByText(repairLabels.draftKept, { exact: true }).first().waitFor();
      await assertMemoryGraphRepairAttemptLocked(dialog, repair, fullPlan);
      await confirm.dispatchEvent("click"); await settleConsoleRead(f.page);
      assert.equal(repairCalls(f, "confirm").length, 1, "Neither double activation, source events nor identical replanning retries commit unknown");
      assertMemoryGraphRepairRequests(f, repair);
    } finally { await f.close(); }
  });

  await test("WebUI memory graph scope repair commit unknown cannot be unlocked by reordered equivalent CAS and a new fingerprint", async () => {
    const f = await fixture();
    try {
      const repair = await configureMemoryGraphScopeRepair(f); const dialog = await prepareMemoryGraphRepair(f.page, repair);
      await approveAllMemoryGraphRepairSources(dialog, repair);
      const fullPlan = await dialog.getByRole("textbox", { name: repairLabels.fullPlan, exact: true }).inputValue();
      f.state.overrides.set("/memory/graph/scope-repair/confirm", (_, fulfill) => fulfill({ error: "fixture-scope-repair-commit-unknown",
        code: "scope_repair_unconfirmed", replayAllowed: false, retryAutomatically: false }, 503));
      const confirm = dialog.getByRole("button", { name: repairLabels.confirm, exact: true }); await confirm.click();
      await dialog.getByText(/fixture-scope-repair-commit-unknown/).waitFor();
      const equivalent = structuredClone(repair.prepared);
      equivalent.plan.targets.reverse(); equivalent.plan.sourceVersions.reverse(); equivalent.plan.fingerprint = "f".repeat(64);
      f.state.overrides.set("/memory/graph/scope-repair/plan", (_, fulfill) => fulfill(equivalent));
      await assertMemoryGraphRepairAttemptLocked(dialog, repair, fullPlan);
      const plan = dialog.getByRole("button", { name: repairLabels.plan, exact: true }); await plan.dispatchEvent("click");
      await chooseMemoryGraphRepairSidebar(f.page, "group:scope-b"); await chooseMemoryGraphRepairSidebar(f.page, "group:scope-a");
      await assertMemoryGraphRepairAttemptLocked(dialog, repair, fullPlan);
      await dialog.getByText(/fixture-scope-repair-commit-unknown/).waitFor();
      const rebind = dialog.getByRole("button", { name: repairLabels.rebind, exact: true }); await rebind.waitFor();
      assert.equal(await rebind.isDisabled(), true, "Even explicit return to the original group cannot reset an attempted operation");
      assert.equal(await confirm.isDisabled(), true, "A new opaque fingerprint or array order cannot wash away an uncertain attempt for the same complete CAS");
      await confirm.dispatchEvent("click"); await settleConsoleRead(f.page);
      assert.equal(repairCalls(f, "plan").length, 1); assert.equal(repairCalls(f, "confirm").length, 1);
      assertMemoryGraphRepairRequests(f, repair);
    } finally { await f.close(); }
  });

  for (const change of ["sidebar A-B", "sidebar A-B-A", "source-version"] as const) {
    await test(`WebUI memory graph scope repair delayed success after ${change} stays delivery-unknown without attaching a receipt or replaying`, async () => {
      const f = await fixture(); let release: (() => Promise<void>) | undefined;
      try {
        const repair = await configureMemoryGraphScopeRepair(f); const dialog = await prepareMemoryGraphRepair(f.page, repair);
        await approveAllMemoryGraphRepairSources(dialog, repair);
        const fullPlan = await dialog.getByRole("textbox", { name: repairLabels.fullPlan, exact: true }).inputValue();
        const deliver = f.state.overrides.get("/memory/graph/scope-repair/confirm")!;
        f.state.overrides.set("/memory/graph/scope-repair/confirm", (route, fulfill) => new Promise<void>((resolve) => {
          release = async () => { await deliver(route, fulfill); resolve(); };
        }));
        const confirm = dialog.getByRole("button", { name: repairLabels.confirm, exact: true }); await confirm.click();
        await eventually(() => Boolean(release), "The original confirmation is in flight"); await confirm.dispatchEvent("click");
        assert.equal(repairCalls(f, "confirm").length, 1, "A pending click cannot issue a duplicate confirmation");
        if (change === "source-version") {
          const reads = f.state.requests.filter(({ path }) => path === "/memory/graph").length;
          f.emit("memory.written", { entries: [{ id: "legacy-source-a", version: repair.prepared.plan.sourceVersions[0].expectedVersion + 1 }] }, "chat-a");
          await eventually(() => f.state.requests.filter(({ path }) => path === "/memory/graph").length > reads, "The actual parent sourceVersion changes while confirmation is in flight");
          await eventually(async () => !(await f.page.locator(".memory-graph-panel .ant-btn-loading").count()), "The new source-version reads settle before delivery, isolating version mismatch from a loading lock");
        } else {
          await chooseMemoryGraphRepairSidebar(f.page, "group:scope-b");
          if (change === "sidebar A-B-A") {
            await chooseMemoryGraphRepairSidebar(f.page, "group:scope-a");
            const rebind = dialog.getByRole("button", { name: repairLabels.rebind, exact: true }); await rebind.waitFor();
            assert.equal(await rebind.isDisabled(), true, "Returning A during pending confirmation must not restore the old authorization epoch");
          }
        }
        f.state.workspace = "/fixture/new-cwd-after-original-confirmation";
        await dialog.getByText(repairLabels.scopeChanged, { exact: true }).waitFor();
        const reads = f.state.requests.filter(({ path }) => path === "/memory/graph" || path === "/memory/graph/status").length;
        await release!(); release = undefined;
        await dialog.getByText(repairLabels.deliveryUnknown, { exact: true }).waitFor();
        assert.equal(await dialog.locator(".ant-alert-success").count(), 0, "A valid late HTTP-200 receipt is not proof for the current view");
        assert.equal(await dialog.getByText(repairLabels.completed, { exact: true }).count(), 0);
        assert.equal(await dialog.getByText(repair.committed.receipt.changeId, { exact: false }).count(), 0, "The late receipt is not rendered in the retained draft");
        await dialog.getByText(`冻结对象 ${repair.prepared.target} · 图 revision ${repair.input.expectedRevision}`, { exact: true }).waitFor();
        await dialog.getByText(`${repair.prepared.target} · ${repair.workspace} · ${repair.prepared.projectId}`, { exact: true }).waitFor();
        assert.equal(await f.page.locator(".operation-target-trigger strong").innerText(), change === "sidebar A-B" ? "Scope B" : "Scope A");
        await assertMemoryGraphRepairAttemptLocked(dialog, repair, fullPlan);
        for (const source of repair.prepared.plan.sourceVersions) {
          const checkbox = repairSourceCheckbox(dialog, repair, source); assert.equal(await checkbox.isChecked(), false); assert.equal(await checkbox.isDisabled(), true);
        }
        assert.equal(await dialog.getByRole("textbox", { name: repairLabels.retype, exact: true }).inputValue(), "");
        await confirm.dispatchEvent("click"); await settleConsoleRead(f.page);
        assert.equal(f.state.requests.filter(({ path }) => path === "/memory/graph" || path === "/memory/graph/status").length, reads,
          "Delivery-unknown never invokes onCommitted to refresh either graph or status in the new view");
        assert.equal(repairCalls(f, "plan").length, 1); assert.equal(repairCalls(f, "confirm").length, 1);
        assertMemoryGraphRepairRequests(f, repair);
      } finally { if (release) await release().catch(() => undefined); await f.close(); }
    });
  }

  await test("WebUI memory graph scope repair timely success keeps its original receipt through later query and source-version refreshes", async () => {
    const f = await fixture(); let committed = false;
    try {
      const repair = await configureMemoryGraphScopeRepair(f); const dialog = await prepareMemoryGraphRepair(f.page, repair);
      await approveAllMemoryGraphRepairSources(dialog, repair);
      const fullPlan = await dialog.getByRole("textbox", { name: repairLabels.fullPlan, exact: true }).inputValue();
      const deliver = f.state.overrides.get("/memory/graph/scope-repair/confirm")!;
      f.state.overrides.set("/memory/graph/scope-repair/confirm", async (route, fulfill) => { committed = true; await deliver(route, fulfill); });
      f.state.overrides.set("/memory/graph", (route, fulfill) => {
        assert.equal(new URL(route.request().url()).searchParams.get("target"), repair.prepared.target);
        return fulfill(emptyMemoryGraphFixture(committed ? repair.committed.receipt.revision : repair.input.expectedRevision, { scopeRepair: true }));
      });
      const graphReads = () => f.state.requests.filter(({ path }) => path === "/memory/graph").length;
      const statusReads = () => f.state.requests.filter(({ path }) => path === "/memory/graph/status").length;
      const beforeGraph = graphReads(); const beforeStatus = statusReads();
      await dialog.getByRole("button", { name: repairLabels.confirm, exact: true }).click();
      const success = dialog.locator(".ant-alert-success"); await success.getByText(repairLabels.completed, { exact: true }).waitFor();
      await eventually(async () => graphReads() > beforeGraph && statusReads() > beforeStatus
        && !(await f.page.locator(".memory-graph-panel .ant-btn-loading").count()), "A timely validated receipt invokes the normal original-scope query reload");
      assert.deepEqual(JSON.parse(await success.locator("pre").innerText()), repair.committed);
      const refreshed = graphReads();
      f.emit("memory.written", { entries: [{ id: "legacy-source-a", version: repair.prepared.plan.sourceVersions[0].expectedVersion + 1 }] }, "chat-a");
      await eventually(async () => graphReads() > refreshed && !(await f.page.locator(".memory-graph-panel .ant-btn-loading").count()), "A later source generation is a refresh, not retroactive delivery failure");
      await chooseMemoryGraphRepairSidebar(f.page, "group:scope-b");
      f.state.workspace = "/fixture/another-cwd-after-timely-confirmation";
      await assertMemoryGraphRepairAttemptLocked(dialog, repair, fullPlan);
      await success.getByText(repairLabels.completed, { exact: true }).waitFor();
      assert.deepEqual(JSON.parse(await success.locator("pre").innerText()), repair.committed);
      assert.equal(await dialog.getByText(repairLabels.deliveryUnknown, { exact: true }).count(), 0, "A genuinely delivered receipt is never relabelled uncommitted by a later refresh");
      await dialog.getByText(`冻结对象 ${repair.prepared.target} · 图 revision ${repair.input.expectedRevision}`, { exact: true }).waitFor();
      await dialog.getByText(`${repair.prepared.target} · ${repair.workspace} · ${repair.prepared.projectId}`, { exact: true }).waitFor();
      assert.equal(repairCalls(f, "plan").length, 1); assert.equal(repairCalls(f, "confirm").length, 1);
      assertMemoryGraphRepairRequests(f, repair);
    } finally { await f.close(); }
  });

  for (const invalid of ["graph-over-safe", "record-over-safe", "reserved-max-current"] as const) {
    await test(`WebUI memory graph scope repair ${invalid} revision cannot send a plan or enable confirmation`, async () => {
      const f = await fixture();
      try {
        const repair = await configureMemoryGraphScopeRepair(f); const dialog = await openMemoryGraphRepairDialog(f.page);
        await fillMemoryGraphRepairDraft(dialog, repair); const input = structuredClone(repair.input);
        if (invalid === "record-over-safe") input.targets[0].expectedRevision = Number.MAX_SAFE_INTEGER + 1;
        else input.expectedRevision = invalid === "graph-over-safe" ? Number.MAX_SAFE_INTEGER + 1 : Number.MAX_SAFE_INTEGER;
        const draft = JSON.stringify(input, null, 2); await dialog.getByRole("textbox", { name: repairLabels.targets, exact: true }).fill(draft);
        await dialog.getByRole("button", { name: repairLabels.plan, exact: true }).click();
        await dialog.getByText(/图响应结构、引用或版本无效/).waitFor();
        assert.equal(await dialog.getByRole("textbox", { name: repairLabels.targets, exact: true }).inputValue(), draft);
        assert.equal(await dialog.getByRole("textbox", { name: repairLabels.project, exact: true }).inputValue(), repair.workspace);
        assert.equal(await dialog.getByRole("button", { name: repairLabels.confirm, exact: true }).isDisabled(), true);
        assert.equal(await dialog.getByRole("textbox", { name: repairLabels.fullPlan, exact: true }).count(), 0);
        assert.equal(repairCalls(f).length, 0, "Unsafe revisions fail before HTTP instead of being rounded into a different CAS");
        assertMemoryGraphRepairRequests(f, repair);
      } finally { await f.close(); }
    });
  }

  await test("WebUI memory graph scope repair largest current revision produces an exact safe-integer success receipt", async () => {
    const f = await fixture();
    try {
      const repair = await configureMemoryGraphScopeRepair(f, { revision: Number.MAX_SAFE_INTEGER - 1 });
      repair.input.targets[0].expectedRevision = Number.MAX_SAFE_INTEGER - 1;
      repair.prepared.plan.targets[0].expectedRevision = Number.MAX_SAFE_INTEGER - 1;
      repair.prepared.plan.sourceVersions[0].expectedVersion = Number.MAX_SAFE_INTEGER - 1;
      const dialog = await prepareMemoryGraphRepair(f.page, repair); await approveAllMemoryGraphRepairSources(dialog, repair);
      await dialog.getByRole("button", { name: repairLabels.confirm, exact: true }).click();
      const success = dialog.locator(".ant-alert-success"); await success.getByText(repairLabels.completed, { exact: true }).waitFor();
      const result = JSON.parse(await success.locator("pre").innerText()); assert.deepEqual(result, repair.committed);
      assert.equal(result.receipt.revision, Number.MAX_SAFE_INTEGER, "Only the next-version receipt may equal the maximum safe integer");
      assert.equal(repairCalls(f, "plan").length, 1); assert.equal(repairCalls(f, "confirm").length, 1);
      assertMemoryGraphRepairRequests(f, repair);
    } finally { await f.close(); }
  });

  for (const capability of ["missing", false] as const) {
    await test(`WebUI memory graph scope repair independent capability ${capability} cannot inherit ordinary edit authority`, async () => {
      const f = await fixture();
      try {
        const repair = await configureMemoryGraphScopeRepair(f, { capability });
        await f.page.getByText(repairLabels.missingCapability, { exact: true }).waitFor();
        const open = f.page.getByRole("button", { name: repairLabels.open, exact: true }); assert.equal(await open.isDisabled(), true);
        await open.dispatchEvent("click"); await settleConsoleRead(f.page);
        assert.equal(await repairDialog(f.page).count(), 0); assert.equal(repairCalls(f).length, 0);
        assertMemoryGraphRepairRequests(f, repair);
      } finally { await f.close(); }
    });
  }

  await test("WebUI memory graph scope repair missing health feature fails closed before its plan request", async () => {
    const f = await fixture();
    try {
      const repair = await configureMemoryGraphScopeRepair(f, { feature: false });
      const dialog = await openMemoryGraphRepairDialog(f.page); await fillMemoryGraphRepairDraft(dialog, repair);
      await dialog.getByRole("button", { name: repairLabels.plan, exact: true }).click();
      await dialog.getByText(/此网关不支持显式对象范围/).waitFor();
      assert.equal(await dialog.getByRole("button", { name: repairLabels.confirm, exact: true }).isDisabled(), true);
      assert.equal(await dialog.getByRole("textbox", { name: repairLabels.fullPlan, exact: true }).count(), 0);
      assert.equal(repairCalls(f).length, 0, "Ordinary graph and edit features do not substitute for the dedicated repair feature");
      assertMemoryGraphRepairRequests(f, repair);
    } finally { await f.close(); }
  });

  await test("WebUI memory graph scope repair unsafe graph response revision disables the entry despite its advertised capability", async () => {
    // 本例只验证图能力入口对无效revision fail-closed，不依赖已打开的会话；避免无关会话导航延迟占满启动预算。
    const f = await fixture(false, { width: 1440, height: 900 }, false, false);
    try {
      const repair = await configureMemoryGraphScopeRepair(f);
      f.state.overrides.set("/memory/graph", (_, fulfill) => fulfill(emptyMemoryGraphFixture(Number.MAX_SAFE_INTEGER + 1, { scopeRepair: true })));
      await f.page.locator(".memory-graph-panel .ant-card-head").getByRole("button", { name: "刷新", exact: true }).click();
      await f.page.locator(".memory-graph-panel").getByText(/图响应结构、引用或版本无效/).waitFor();
      const open = f.page.getByRole("button", { name: repairLabels.open, exact: true }); assert.equal(await open.isDisabled(), true);
      await open.dispatchEvent("click"); await settleConsoleRead(f.page);
      assert.equal(await repairDialog(f.page).count(), 0); assert.equal(repairCalls(f).length, 0);
      assertMemoryGraphRepairRequests(f, repair);
    } finally { await f.close(); }
  });

  for (const invalid of ["wrong-target", "project-mismatch", "unsafe-source-version", "unknown-field"] as const) {
    await test(`WebUI memory graph scope repair bad plan response ${invalid} never becomes interactive`, async () => {
      const f = await fixture();
      try {
        const repair = await configureMemoryGraphScopeRepair(f); const bad = structuredClone(repair.prepared);
        if (invalid === "wrong-target") bad.target = "scope-b";
        if (invalid === "project-mismatch") bad.projectId = `workspace-${"b".repeat(64)}`;
        if (invalid === "unsafe-source-version") bad.plan.sourceVersions[0].expectedVersion = Number.MAX_SAFE_INTEGER + 1;
        f.state.overrides.set("/memory/graph/scope-repair/plan", (_, fulfill) => fulfill(invalid === "unknown-field" ? { ...bad, approvedSources: [] } : bad));
        const dialog = await openMemoryGraphRepairDialog(f.page); await fillMemoryGraphRepairDraft(dialog, repair);
        await dialog.getByRole("button", { name: repairLabels.plan, exact: true }).click();
        await dialog.getByText(/图响应结构、引用或版本无效/).waitFor();
        assert.equal(await dialog.getByRole("textbox", { name: repairLabels.project, exact: true }).inputValue(), repair.workspace);
        assert.deepEqual(JSON.parse(await dialog.getByRole("textbox", { name: repairLabels.targets, exact: true }).inputValue()), repair.input);
        assert.equal(await dialog.getByRole("textbox", { name: repairLabels.fullPlan, exact: true }).count(), 0);
        for (const source of repair.prepared.plan.sourceVersions) assert.equal(await repairSourceCheckbox(dialog, repair, source).count(), 0);
        assert.equal(await dialog.getByRole("button", { name: repairLabels.confirm, exact: true }).isDisabled(), true);
        assert.equal(repairCalls(f, "plan").length, 1); assert.equal(repairCalls(f, "confirm").length, 0);
        assertMemoryGraphRepairRequests(f, repair);
      } finally { await f.close(); }
    });
  }

  for (const invalid of ["wrong-target", "wrong-project", "unsafe-receipt-revision"] as const) {
    await test(`WebUI memory graph scope repair bad confirmation response ${invalid} preserves the original draft without success or replay`, async () => {
      const f = await fixture();
      try {
        const repair = await configureMemoryGraphScopeRepair(f); const dialog = await prepareMemoryGraphRepair(f.page, repair);
        await approveAllMemoryGraphRepairSources(dialog, repair);
        const fullPlan = await dialog.getByRole("textbox", { name: repairLabels.fullPlan, exact: true }).inputValue();
        const bad = structuredClone(repair.committed);
        if (invalid === "wrong-target") bad.target = "scope-b";
        if (invalid === "wrong-project") bad.projectId = `workspace-${"b".repeat(64)}`;
        if (invalid === "unsafe-receipt-revision") bad.receipt.revision = Number.MAX_SAFE_INTEGER + 1;
        f.state.overrides.set("/memory/graph/scope-repair/confirm", (_, fulfill) => fulfill(bad));
        const confirm = dialog.getByRole("button", { name: repairLabels.confirm, exact: true }); await confirm.click();
        await dialog.getByText(/保存回执的对象或版本不匹配/).waitFor();
        await assertMemoryGraphRepairAttemptLocked(dialog, repair, fullPlan); assert.equal(await dialog.locator(".ant-alert-success").count(), 0);
        await confirm.dispatchEvent("click"); await settleConsoleRead(f.page);
        assert.equal(repairCalls(f, "plan").length, 1); assert.equal(repairCalls(f, "confirm").length, 1);
        assertMemoryGraphRepairRequests(f, repair);
      } finally { await f.close(); }
    });
  }

  await test("WebUI memory graph scope repair 390px keyboard-only approvals and confirmation have no horizontal overflow", async () => {
    const f = await fixture(false, { width: 390, height: 844 });
    try {
      const repair = await configureMemoryGraphScopeRepair(f, { workspace: `/fixture/明确批准-${"long-project-root-".repeat(12)}` });
      const dialog = await openMemoryGraphRepairDialog(f.page, true);
      const focused = async (control: Locator, note: string) => assert.equal(await control.evaluate((element) => element === document.activeElement), true, note);
      const project = dialog.getByRole("textbox", { name: repairLabels.project, exact: true });
      const approval = dialog.getByRole("checkbox", { name: repairLabels.approveProject, exact: true });
      const targets = dialog.getByRole("textbox", { name: repairLabels.targets, exact: true });
      const plan = dialog.getByRole("button", { name: repairLabels.plan, exact: true });
      await project.focus(); await f.page.keyboard.insertText(repair.workspace); await project.press("Tab");
      await focused(approval, "The explicit project approval is reachable by Tab"); await approval.press("Space"); await approval.press("Tab");
      await focused(targets, "The complete targets JSON has a labelled keyboard input"); await f.page.keyboard.insertText(JSON.stringify(repair.input, null, 2));
      await targets.press("Tab"); await focused(plan, "The dedicated plan action is in keyboard order"); await plan.press("Enter");
      const fullPlan = dialog.getByRole("textbox", { name: repairLabels.fullPlan, exact: true }); await fullPlan.waitFor();
      assert.deepEqual(JSON.parse(await fullPlan.inputValue()), repair.prepared);
      await plan.press("Tab"); await focused(fullPlan, "The complete frozen plan is keyboard-readable, not canvas-only");
      assert.equal(await fullPlan.evaluate((element) => (element as HTMLTextAreaElement).readOnly), true);
      let previous = fullPlan; const sourceControls: Locator[] = [];
      for (const source of repair.prepared.plan.sourceVersions) {
        const checkbox = repairSourceCheckbox(dialog, repair, source); sourceControls.push(checkbox);
        await previous.press("Tab"); await focused(checkbox, `Source ${source.id} v${source.expectedVersion} can be approved by keyboard`);
        await checkbox.press("Space"); previous = checkbox;
      }
      const all = dialog.getByRole("checkbox", { name: repairLabels.confirmAll, exact: true });
      await eventually(async () => !(await all.isDisabled()), "All source versions were checked with Space");
      await previous.press("Tab"); await focused(all, "The full-source confirmation is in keyboard order"); await all.press("Space");
      const retype = dialog.getByRole("textbox", { name: repairLabels.retype, exact: true });
      await all.press("Tab"); await focused(retype, "The root re-entry control is keyboard-accessible"); await f.page.keyboard.insertText(repair.workspace);
      const confirm = dialog.getByRole("button", { name: repairLabels.confirm, exact: true });
      await eventually(async () => !(await confirm.isDisabled()), "Only all explicit keyboard approvals enable confirmation");
      const close = dialog.locator(".ant-modal-footer").getByRole("button", { name: "关闭", exact: true });
      await retype.press("Tab"); await focused(close, "The footer remains in the keyboard tab order");
      await close.press("Tab"); await focused(confirm, "The final confirm action is reachable without a pointer");
      for (const control of [project, approval, targets, plan, fullPlan, ...sourceControls, all, retype, close, confirm]) {
        await control.scrollIntoViewIfNeeded(); const bounds = await control.boundingBox();
        assert.ok(bounds && bounds.x >= -1 && bounds.x + bounds.width <= 391, "Every repair control fits the 390px viewport without horizontal scrolling");
      }
      const fits = async () => {
        assert.ok(await dialog.evaluate((element) => element.scrollWidth <= element.clientWidth + 1), "Repair modal has no horizontal overflow");
        assert.ok(await dialog.locator(".ant-modal-body").evaluate((element) => element.scrollWidth <= element.clientWidth + 1), "Repair body does not hide horizontally overflowing controls or source approvals");
        assert.ok(await f.page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1), "Repair does not widen the page");
      };
      await fits(); assert.equal(repairCalls(f, "confirm").length, 0);
      await confirm.press("Enter"); await dialog.getByText(repairLabels.completed, { exact: true }).waitFor(); await fits();
      assert.equal(repairCalls(f, "plan").length, 1); assert.equal(repairCalls(f, "confirm").length, 1);
      assertMemoryGraphRepairRequests(f, repair);
    } finally { await f.close(); }
  });

  for (const viewport of [{ width: 1440, height: 900 }, { width: 390, height: 844 }, { width: 420, height: 480 }]) {
    await test(`WebUI console page matrix long data ${viewport.width}x${viewport.height}`, async () => {
      const f = await fixture(false, viewport);
      try {
        seedLongConsoleData(f);
        await selectSession(f.page, "a");
        const visited = new Set<string>();
        for (const route of consoleRoutes) {
          await f.page.evaluate((route) => { location.hash = `#/${route}`; }, route);
          await f.page.locator(`.app-shell[data-view="${route}"]`).waitFor();
          if (["graph", "ledger", "activity"].includes(route)) await selectSession(f.page, "a");
          await eventually(async () => (await f.page.locator(".page-title:visible, .flows-title:visible, .console-title:visible").count()) > 0, `${route} must expose a visible title`);
          const check = consoleRouteChecks[route];
          await f.page.locator(check.scope).filter({ visible: true }).first().waitFor();
          await f.page.locator(check.content).filter({ visible: true }).first().waitFor();
          const overflow = await f.page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1);
          assert.equal(overflow, false, `${route} must not create page-level horizontal overflow`);
          const action = f.page.locator(check.action).filter({ visible: true }).first();
          await action.waitFor();
          await action.scrollIntoViewIfNeeded();
          const bounds = await action.boundingBox();
          assert.ok(bounds && bounds.x >= -1 && bounds.x + bounds.width <= viewport.width + 1, `${route}'s first action must remain reachable`);
          await screenshot(f.page, `console-matrix-${route}-${viewport.width}x${viewport.height}`);
          visited.add(route);
        }
        assert.deepEqual([...visited], [...consoleRoutes], "All 16 pages are required; no missing-route skip is allowed");
        assert.deepEqual(nonAuthenticationWrites(f.state.requests), [], "Inspecting pages cannot execute or mutate configuration");
      } finally { await f.close(); }
    });
  }

  for (const viewport of [{ width: 1440, height: 900 }, { width: 390, height: 844 }, { width: 420, height: 480 }]) {
    const failures: Record<typeof consoleRoutes[number], string> = {
      chat: "/sessions/a", flows: "/channels/flows", tasks: "/sessions", agent: "/singles", nexus: "/channels",
      graph: "/sessions", automations: "/cron", memory: "/memory/md", knowledge: "/knowledge", skills: "/skills",
      plugins: "/plugins", models: "/llm/profiles", approvals: "/approvals", ledger: "/sessions/a",
      activity: "/sessions/a/events", settings: "/config/schema",
    };
    const emptyResponses: Partial<Record<typeof consoleRoutes[number], unknown>> = {
      flows: [], tasks: [], agent: { singles: [] }, nexus: [], graph: [],
      automations: [], memory: { content: "", path: "/fixture/MEMORY.md" }, knowledge: { items: [], total: 0 },
      skills: [], plugins: { plugins: [] }, models: { profiles: [], defaultId: "", active: "" }, approvals: [],
      activity: [], settings: { groups: [] },
    };
    const emptySelectors: Record<typeof consoleRoutes[number], string> = {
      chat: ".chat-composer", flows: ".flows-list .ant-empty", tasks: ".flows-list .ant-empty", agent: ".agents-settings-page .brand-empty",
      nexus: ".channels-pane .brand-empty", graph: ".graph-empty", automations: ".automations-pane .brand-empty", memory: ".memory-wrap textarea",
      knowledge: ".knowledge-pane .brand-empty", skills: ".skills-pane .brand-empty", plugins: ".plugins-pane .brand-empty", models: ".models-settings-page .brand-empty",
      approvals: ".approvals-pane .ant-empty", ledger: ".ledger-wrap", activity: ".event-stream .brand-empty", settings: ".cfg-panel",
    };
    for (const route of consoleRoutes) await test(`WebUI console page matrix empty and failed ${route} ${viewport.width}x${viewport.height}`, async () => {
      const f = await fixture(false, viewport);
      try {
        // 先读空集合/空正文，再在同页刷新失败。每个页面必须有可见错误，不能伪装成空成功。
        const endpoint = failures[route];
        if (route in emptyResponses) f.state.overrides.set(endpoint, (_, fulfill) => fulfill(emptyResponses[route]));
        if (route === "agent") f.state.overrides.set("/groups", (_, fulfill) => fulfill({ active: "default", groups: [] }));
        if (route === "ledger") f.state.sessions.find(({ id }) => id === "a")!.ledger = structuredClone(emptyLedger);
        f.state.messages.a = [];
        const beforeRead = f.state.requests.length;
        await f.page.evaluate(() => { location.hash = "#/chat"; });
        await selectSession(f.page, "a");
        await f.page.evaluate((route) => { location.hash = `#/${route}`; }, route);
        await f.page.locator(`.app-shell[data-view="${route}"]`).waitFor();
        await eventually(() => f.state.requests.slice(beforeRead).some(({ path }) => path === endpoint), `${route} must read its empty resource`);
        await f.page.locator(emptySelectors[route]).filter({ visible: true }).first().waitFor();
        if (route === "memory") assert.equal(await f.page.locator(".memory-wrap textarea").inputValue(), "");
        if (route === "chat") assert.equal((await webState(f.page)).messages.length, 0);
        if (route === "ledger") {
          const pane = f.page.locator(".ledger-pane");
          await pane.getByText("（未设定）", { exact: true }).waitFor();
          await pane.getByText("（尚无确认证据）", { exact: true }).waitFor();
          assert.equal(await pane.getByText("（无）", { exact: true }).count(), 6);
          assert.deepEqual((await webState(f.page)).messages, []);
          assert.deepEqual(await f.page.evaluate(async (url) => {
            const { useExm } = await import(url) as typeof import("../webui/src/store"); return useExm.getState().ledger;
          }, storeUrl(f.page)), emptyLedger, "Empty ledger fixture must not reuse the default task goal");
        }
        assert.equal(await f.page.locator(".view-stage .ant-alert-error:visible").count(), 0, `${route} must not report a successful empty fixture as a failure`);
        await screenshot(f.page, `console-matrix-${route}-empty-${viewport.width}x${viewport.height}`);
        f.state.overrides.set(endpoint, (_, fulfill) => fulfill({ error: `fixture-failure-${route}` }, 503));
        if (["chat", "ledger"].includes(route)) {
          await f.page.evaluate(async (url) => {
            const { useExm } = await import(url) as typeof import("../webui/src/store");
            await useExm.getState().selectSession("a").catch(() => undefined);
          }, storeUrl(f.page));
        } else {
          await f.page.evaluate(() => { location.hash = "#/chat"; });
          await f.page.locator('.app-shell[data-view="chat"] .chat-shell').waitFor({ state: "attached" });
          await f.page.evaluate((route) => { location.hash = `#/${route}`; }, route);
        }
        await f.page.getByRole("alert").getByText(`fixture-failure-${route}`, { exact: false }).first().waitFor();
        if (route === "ledger") {
          await f.page.locator('.ledger-pane [data-read-state="stale"]').waitFor();
          assert.equal(await f.page.locator(".ledger-pane").getByText("（无）", { exact: true }).count(), 6);
          await f.page.locator(".ledger-pane").getByText("（未设定）", { exact: true }).waitFor();
        }
        assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1), false, `${route} failure must remain within its viewport`);
        assert.deepEqual(nonAuthenticationWrites(f.state.requests), [], `${route} empty reads, navigation and failures cannot write`);
        await screenshot(f.page, `console-matrix-${route}-read-failure-${viewport.width}x${viewport.height}`);
      } finally { await f.close(); }
    });
  }

  await test("WebUI console explicit session creation preserves drafts and never runs a model", async () => {
    const f = await fixture();
    try {
      await configureBrowsingScopes(f);
      await f.page.locator(".composer-textarea").fill("Draft bound to A");
      const baseline = f.state.requests.length;
      const sockets = f.state.sockets.length;
      await chooseOperationScope(f.page, "group:scope-empty");
      assert.equal((await webState(f.page)).sessionId, "chat-a");
      assert.equal(await f.page.locator(".composer-textarea").inputValue(), "Draft bound to A");
      assert.equal(f.state.sockets.length, sockets);
      assert.equal(f.state.requests.slice(baseline).some(({ method }) => method !== "GET"), false);
      await f.page.getByRole("button", { name: "为所选对象新建会话", exact: true }).click();
      await eventually(async () => (await webState(f.page)).sessionId?.startsWith("new-") === true, "Only the explicit create action selects a new resource");
      const writes = f.state.requests.slice(baseline).filter(({ method }) => method !== "GET");
      assert.deepEqual(writes.map(({ path }) => path), ["/sessions"]);
      assert.equal((writes[0].body as { target: string }).target, "scope-empty");
      assert.equal(await f.page.locator(".composer-textarea").inputValue(), "");
      await selectSession(f.page, "chat-a");
      assert.equal(await f.page.locator(".composer-textarea").inputValue(), "Draft bound to A", "Opening another resource preserves A's draft");
    } finally { await f.close(); }
  });

  for (const route of ["graph", "automations", "skills"] as const) {
    await test(`WebUI console read scope preserves ${route} snapshots through directory loading and failure`, async () => {
      const f = await fixture();
      let release = () => {};
      const delayed = new Promise<void>((resolve) => { release = resolve; });
      try {
        await configureBrowsingScopes(f);
        f.state.overrides.set("/skills", (_, fulfill) => fulfill([{ id: "chief-skill", name: "Scope A skill", agents: ["chief"], triggers: [], description: "fixture", instructions: "Keep the scoped result" }]));
        await f.page.evaluate((route) => { location.hash = `#/${route}`; }, route);
        const pane = f.page.locator(`.${route === "graph" ? "graph" : route === "automations" ? "automations" : "skills"}-pane`);
        await pane.waitFor();
        if (route === "skills") await chooseConsoleReadFilter(f.page, /^侧栏默认 ·/);
        const assertSnapshot = async () => {
          if (route === "graph") {
            await pane.locator(".graph-node").filter({ hasText: "Graph A" }).waitFor();
            await pane.locator(".resource-picker").click();
            await f.page.locator(".ant-select-dropdown:visible").getByText("job-A", { exact: true }).waitFor();
            await f.page.keyboard.press("Escape");
          } else if (route === "automations") {
            await pane.locator(".ant-table-row").filter({ hasText: "Automation A" }).waitFor();
          } else {
            await pane.locator(".skill-card").filter({ hasText: "Scope A skill" }).waitFor();
          }
        };
        await assertSnapshot();
        const endpoint = route === "graph" ? "/sessions" : route === "automations" ? "/cron" : "/agents";
        const readCount = () => f.state.requests.filter((item) => item.path === endpoint).length;
        const before = readCount();
        const baseline = f.state.requests.length;
        const sockets = f.state.sockets.length;
        const originalDirectory = f.state.overrides.get("/singles")!;
        let held = false;
        f.state.overrides.set("/singles", async (_, fulfill) => {
          held = true; await delayed; return fulfill({ error: "fixture directory refresh failed" }, 503);
        });
        await f.page.locator(".operation-target-trigger").click();
        await eventually(() => held, "Directory refresh must remain pending while page data is inspected");
        await pane.locator('.operation-filter [data-read-state="refreshing"]').waitFor();
        await assertSnapshot();
        release();
        await pane.locator('.operation-filter [data-read-state="blocked"]').getByText(/fixture directory refresh failed/).waitFor();
        await f.page.keyboard.press("Escape");
        await assertSnapshot();
        assert.equal(readCount(), before, "A disabled filter cannot fetch a fallback or turn the snapshot into a successful empty result");
        assert.equal((await webState(f.page)).sessionId, "chat-a");
        assert.equal(f.state.sockets.length, sockets, "A directory failure must not replace the fixed session subscription");
        f.state.overrides.set("/singles", originalDirectory);
        await pane.locator(".operation-filter").getByRole("button", { name: "刷新目录", exact: true }).click();
        await pane.locator('.operation-filter [data-read-state="blocked"]').waitFor({ state: "hidden" });
        await eventually(() => readCount() > before, "Re-enabling the same scope must perform a real read");
        await assertSnapshot();
        if (route === "skills") {
          f.state.overrides.set("/agents", (_, fulfill) => fulfill({ error: "fixture member refresh failed" }, 503));
          await pane.locator(".page-actions").getByRole("button", { name: "刷新", exact: true }).click();
          await pane.locator('[data-read-state="stale"]').getByText("Error: fixture member refresh failed", { exact: true }).waitFor();
          await assertSnapshot();
          await chooseConsoleReadFilter(f.page, "Scope B · 智能体组 · scope-b");
          await pane.locator('[data-read-state="failed"]').getByText("Error: fixture member refresh failed", { exact: true }).waitFor();
          assert.equal(await pane.locator(".skill-card").count(), 0, "A first failed read for B cannot reuse A's applicability");
          assert.equal(await pane.getByText("没有匹配结果，试试其他关键词。", { exact: true }).count(), 0, "A failed applicability read is not a no-results response");
          const failedReads = readCount();
          await chooseConsoleReadFilter(f.page, "全部对象");
          await assertSnapshot();
          assert.equal(readCount(), failedReads, "The instance-wide view must not issue a member query with an empty/default target");
        }
        assert.equal(f.state.requests.slice(baseline).some(({ method }) => method !== "GET"), false, "Directory faults and read retries never execute or save anything");
      } finally { release(); await f.close(); }
    });
  }

  await test("WebUI console read scope skips absent-session and closed-draft requests", async () => {
    const f = await fixture(false, { width: 1440, height: 900 }, true, false);
    try {
      assert.equal((await webState(f.page)).sessionId, null);
      await eventually(() => f.page.evaluate(async (url) => {
        const { useOperationScope } = await import(url) as typeof import("../webui/src/operationContext");
        const state = useOperationScope.getState();
        return state.key === "single:machina" && state.hasData && !state.loading && !state.error;
      }, `${base}/src/operationContext.ts`), "The original candidate request completes before measuring absent-session reads");
      const baseline = f.state.requests.length;
      await f.page.evaluate(() => { location.hash = "#/tasks"; });
      await f.page.locator(".tasks-shell .flows-thread > .ant-empty").waitFor();
      await f.page.locator(".subbar-rail .flows-list .ant-empty").waitFor();
      await f.page.evaluate(() => {
        window.dispatchEvent(new CustomEvent("exm:bound-refresh"));
        document.dispatchEvent(new Event("visibilitychange"));
      });
      await f.page.clock.runFor(6_000);
      assert.equal(f.state.requests.slice(baseline).some(({ path }) => path.endsWith("/messages")), false, "An absent task session has neither an initial read nor an event/poll fallback");
      const candidateReads = () => f.state.requests.filter(({ path }) => path === "/sessions").length;
      const before = candidateReads();
      await f.page.clock.resume();
      await f.page.evaluate(() => { location.hash = "#/automations"; });
      const pane = f.page.locator(".automations-pane"); await pane.waitFor();
      await eventually(() => f.state.requests.slice(baseline).some(({ path }) => path === "/cron"), "The automation list must load independently of its closed draft");
      await pane.locator(".ant-table-empty .brand-empty").waitFor();
      await settleConsoleRead(f.page);
      assert.equal(candidateReads(), before, "Mounting with a closed creation form cannot query draft candidates");
      const refreshed = f.page.waitForResponse((response) => new URL(response.url()).pathname === "/api/cron");
      await pane.locator(".page-actions").getByRole("button", { name: "刷新", exact: true }).click();
      await (await refreshed).finished();
      await settleConsoleRead(f.page);
      assert.equal(candidateReads(), before, "Refreshing the list/catalog cannot query candidates for a closed creation form");
      assert.equal(f.state.requests.slice(baseline).some(({ path }) => path.endsWith("/messages")), false);
      assert.equal(f.state.requests.slice(baseline).some(({ method }) => method !== "GET"), false);
    } finally { await f.close(); }
  });

  await test("WebUI console read scope keeps automation channels independent and freezes the complete draft", async () => {
    const f = await fixture();
    try {
      await configureBrowsingScopes(f);
      const listJobs = f.state.overrides.get("/cron")!;
      f.state.overrides.set("/cron", (route, fulfill) => route.request().method() === "POST"
        ? fulfill({ id: "created-frozen", ...route.request().postDataJSON(), enabled: true, createdAt: "2026-11-16T00:00:00Z" }) : listJobs(route, fulfill));
      f.state.overrides.set("/channels", (_, fulfill) => fulfill([{ id: "notice-a", account: "Notice A", type: "webhook", enabled: true, config: {} }]));
      const baseline = f.state.requests.length;
      await f.page.evaluate(() => { location.hash = "#/automations"; });
      const pane = f.page.locator(".automations-pane");
      await pane.locator(".ant-table-row").filter({ hasText: "Automation A" }).waitFor();
      await pane.getByRole("button", { name: "新建任务", exact: true }).click();
      const modal = f.page.locator(".ant-modal:visible");
      await modal.getByLabel("任务名", { exact: true }).fill("Frozen notification draft");
      await modal.getByLabel("提示词（到期注入指挥体）", { exact: true }).fill("Keep A's prompt and routing");
      await modal.getByText("一次性时间", { exact: true }).click();
      await modal.getByLabel("执行时间（ISO8601）", { exact: true }).fill("2030-01-01T09:00:00Z");
      await modal.getByLabel("投递到已有会话（可选）", { exact: true }).click();
      await f.page.locator(".ant-select-dropdown:visible").getByText("Direct A（chat-a…）", { exact: true }).click();
      await modal.getByText("高级设置（会话标题 / 结果推送）", { exact: true }).click();
      await modal.getByLabel("结果推送通道", { exact: true }).click();
      await f.page.locator(".ant-select-dropdown:visible").getByText("Notice A（notice-a）", { exact: true }).click();
      await modal.getByLabel("任务名", { exact: true }).click();
      const channelReads = () => f.state.requests.filter(({ path }) => path === "/channels").length;
      const before = channelReads();
      await f.page.evaluate(async (url) => {
        const { operationContext } = await import(url) as typeof import("../webui/src/operationContext");
        const next = operationContext.getState().directory.find((target) => target.kind === "group" && target.id === "scope-b");
        if (!next || !operationContext.getState().select(next)) throw new Error("Missing scope B fixture");
      }, `${base}/src/operationContext.ts`);
      await pane.locator(".ant-table-row").filter({ hasText: "Automation B" }).waitFor();
      await modal.getByText(/侧栏默认已变化；此草稿保持原目标/).waitFor();
      assert.equal(channelReads(), before, "A target change cannot reload the instance channel catalog");
      assert.equal(await modal.getByLabel("任务名", { exact: true }).inputValue(), "Frozen notification draft");
      assert.equal(await modal.getByLabel("提示词（到期注入指挥体）", { exact: true }).inputValue(), "Keep A's prompt and routing");
      assert.equal(await modal.getByLabel("执行时间（ISO8601）", { exact: true }).inputValue(), "2030-01-01T09:00:00Z");
      assert.match(await modal.locator('.ant-form-item:has(label[for="group"])').innerText(), /Scope A/);
      assert.match(await modal.locator('.ant-form-item:has(label[for="targetSession"])').innerText(), /Direct A/);
      assert.match(await modal.locator('.ant-form-item:has(label[for="notifyChannels"])').innerText(), /Notice A/);
      f.state.overrides.set("/channels", (_, fulfill) => fulfill({ error: "fixture channel catalog failed" }, 503));
      await pane.locator(".page-actions").getByRole("button", { name: "刷新", exact: true }).dispatchEvent("click");
      await modal.locator('[data-read-state="stale"]').getByText("Error: fixture channel catalog failed", { exact: true }).waitFor();
      assert.match(await modal.locator('.ant-form-item:has(label[for="notifyChannels"])').innerText(), /Notice A/, "A catalog refresh failure must retain the notification selection");
      await pane.locator(".ant-table-row").filter({ hasText: "Automation B" }).waitFor();
      await modal.locator(".ant-modal-footer .ant-btn-primary").click();
      await modal.waitFor({ state: "hidden" });
      const writes = f.state.requests.slice(baseline).filter(({ method }) => method !== "GET");
      assert.deepEqual(writes.map(({ path }) => path), ["/cron"]);
      assert.deepEqual(writes[0].body, { name: "Frozen notification draft", prompt: "Keep A's prompt and routing", kind: "at", at: "2030-01-01T09:00:00Z", targetSession: "chat-a", group: "scope-a", notifyChannels: ["notice-a"] });
    } finally { await f.close(); }
  });

  await test("WebUI console read scope reports a failed refresh after successful empty task history as stale", async () => {
    const f = await fixture();
    try {
      await configureBrowsingScopes(f);
      f.state.messages["task-a"] = [];
      await f.page.evaluate(() => { location.hash = "#/tasks"; });
      await f.page.locator(".flow-item").filter({ hasText: "job-A" }).click();
      const thread = f.page.locator(".tasks-shell .flows-thread");
      await thread.locator(".flows-messages").getByText("暂无消息", { exact: true }).waitFor();
      await eventually(async () => (await webState(f.page)).sessionId === "task-a", "The task's source session must finish opening before its history refresh fails");
      const baseline = f.state.requests.length;
      f.state.overrides.set("/sessions/task-a/messages", (_, fulfill) => fulfill({ error: "fixture empty history refresh failed" }, 503));
      await f.page.evaluate(() => window.dispatchEvent(new CustomEvent("exm:bound-refresh", { detail: "task-a" })));
      const stale = thread.locator('[data-read-state="stale"]').filter({ hasText: "fixture empty history refresh failed" });
      await stale.waitFor();
      assert.equal(await thread.locator('[data-read-state="failed"]').filter({ hasText: "fixture empty history refresh failed" }).count(), 0);
      assert.equal(await thread.locator(".flows-messages .ant-skeleton, .flows-messages .ant-empty").count(), 0, "A refresh failure is neither initial loading nor a fresh empty success");
      await thread.locator('[data-scope="bound"]').getByText(/task-a/).waitFor();
      f.state.overrides.set("/sessions/task-a/messages", (_, fulfill) => fulfill([]));
      await stale.getByRole("button", { name: "刷新", exact: true }).click();
      await stale.waitFor({ state: "hidden" });
      await thread.locator(".flows-messages").getByText("暂无消息", { exact: true }).waitFor();
      assert.equal(f.state.requests.slice(baseline).some(({ method }) => method !== "GET"), false);
    } finally { await f.close(); }
  });

  for (const late of ["success", "failure"] as const) {
    await test(`WebUI console read scope ignores late A ${late} after A B A event queries`, async () => {
      const f = await fixture();
      let release = () => {};
      const delayed = new Promise<void>((resolve) => { release = resolve; });
      try {
        let aReads = 0;
        let holdNextA = false;
        let held = false;
        const event = (id: string, text: string) => [{ id: text, sessionId: id, createdAt: "2026-11-16T00:00:00Z", payload: { type: "fixture.read", payload: { message: text } } }];
        f.state.overrides.set("/sessions/a/events", async (route, fulfill) => {
          if (new URL(route.request().url()).searchParams.get("limit") !== "300") return fulfill([]);
          aReads += 1;
          if (holdNextA) {
            holdNextA = false; held = true; await delayed;
            return late === "failure" ? fulfill({ error: "fixture obsolete A failure" }, 503) : fulfill(event("a", "obsolete-A-result"));
          }
          return fulfill(event("a", "current-A-result"));
        });
        f.state.overrides.set("/sessions/b/events", (_, fulfill) => fulfill(event("b", "current-B-result")));
        const baseline = f.state.requests.length;
        await f.page.evaluate(() => { location.hash = "#/activity"; });
        await f.page.locator(".event-text").getByText("current-A-result", { exact: true }).waitFor();
        await settleConsoleRead(f.page);
        const before = aReads;
        // Hold an explicit refresh after mount, not a StrictMode initialization read.
        holdNextA = true;
        await f.page.locator(".activity-pane").getByRole("button", { name: "刷新", exact: true }).click();
        await eventually(() => held, "An A refresh must remain in flight before changing the explicit query");
        const chooseSession = async (id: string) => {
          await f.page.locator(".activity-pane .ant-select").last().click();
          await f.page.locator(".ant-select-dropdown:visible").getByText(`Conversation ${id} · single:machina · ${id}`, { exact: true }).click();
        };
        await chooseSession("b");
        await f.page.locator(".event-text").getByText("current-B-result", { exact: true }).waitFor();
        await chooseSession("a");
        await f.page.locator(".event-text").getByText("current-A-result", { exact: true }).waitFor();
        assert.equal(aReads, before + 2, "Returning to A starts a new generation, not the old pending request");
        const returned = f.page.waitForResponse((response) => {
          const url = new URL(response.url()); return url.pathname === "/api/sessions/a/events" && url.searchParams.get("limit") === "300";
        });
        release(); await (await returned).finished(); await settleConsoleRead(f.page);
        assert.deepEqual(await f.page.locator(".event-text").allTextContents(), ["current-A-result"]);
        assert.equal(await f.page.locator(".activity-pane").getByText(/fixture obsolete A failure/).count(), 0);
        assert.equal(f.state.requests.slice(baseline).some(({ method }) => method !== "GET"), false);
        assert.equal((await webState(f.page)).sessionId, "a", "Explicit event queries do not change the shared session");
      } finally { release(); await f.close(); }
    });
  }

  await test("WebUI console read scope paginates approvals and clamps a shrinking filtered result", async () => {
    const f = await fixture(false, { width: 390, height: 844 });
    try {
      const approvals = Array.from({ length: 27 }, (_, index) => ({ ...makeApproval(`paged-${String(index).padStart(2, "0")}`), createdAt: "2026-11-16T00:00:00Z" }));
      f.state.approvals = approvals;
      await f.page.evaluate(() => { location.hash = "#/approvals"; });
      const pane = f.page.locator(".approvals-pane");
      await pane.locator('[data-approval-id="paged-24"]').waitFor();
      assert.equal(await pane.locator(".approval-entry").count(), 25);
      assert.equal(await pane.locator('[data-approval-id="paged-26"]').count(), 0);
      await pane.locator(".approvals-pagination .ant-pagination-next").click();
      await pane.locator('[data-approval-id="paged-26"]').waitFor();
      assert.equal(await pane.locator(".approval-entry").count(), 2);
      await pane.getByRole("textbox", { name: "搜索", exact: true }).fill("paged-00");
      await pane.locator('[data-approval-id="paged-00"]').waitFor();
      assert.equal(await pane.locator(".approval-entry").count(), 1, "A narrower query must not remain on an empty second page");
      await pane.getByRole("textbox", { name: "搜索", exact: true }).fill("");
      const pageInput = pane.locator(".approvals-pagination .ant-pagination-simple-pager input");
      await pageInput.fill("2"); await pageInput.press("Enter");
      await pane.locator('[data-approval-id="paged-26"]').waitFor();
      await pane.locator('[data-approval-id="paged-26"]').getByRole("button", { name: "批准", exact: true }).click();
      const modal = f.page.locator(".ant-modal:visible");
      await modal.locator('[data-scope="bound"]').getByText(/paged-26 · a · fixture-agent/).waitFor();
      await modal.locator(".ant-modal-footer .ant-btn-primary").click();
      await modal.waitFor({ state: "hidden" });
      await pane.locator('[data-approval-id="paged-26"]').waitFor({ state: "hidden" });
      assert.deepEqual(f.state.requests.filter(({ method, path }) => method === "POST" && path.startsWith("/approvals/")).map(({ path, body }) => ({ path, body })), [{ path: "/approvals/paged-26/approve", body: { scope: "once" } }]);
      f.state.approvals = approvals.slice(0, 3);
      await pane.locator(".page-actions").getByRole("button", { name: "刷新", exact: true }).click();
      await pane.getByText("共 3 条", { exact: true }).waitFor();
      assert.equal(await pane.locator(".approval-entry").count(), 3, "Shrinking the current result clamps its page without a false empty state");
      assert.equal(await pane.locator('[data-approval-id="paged-00"]').count(), 1);
      assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth > innerWidth + 1), false);
    } finally { await f.close(); }
  });

  for (const field of ["nodeId", "originUser", "originRole", "createdAt"] as const) {
    await test(`WebUI console read scope revalidates approval ${field} and preserves its failed confirmation`, async () => {
      const f = await fixture();
      try {
        const original = { ...makeApproval(`source-${field}`), nodeId: "original-node", originUser: "original-user", originRole: "user", createdAt: "2026-11-16T00:00:00Z" };
        f.state.approvals = [original];
        await f.page.evaluate(() => { location.hash = "#/approvals"; });
        await f.page.locator(`[data-approval-id="${original.id}"]`).getByRole("button", { name: "批准", exact: true }).click();
        const modal = f.page.locator(".ant-modal:visible");
        await modal.locator('[data-scope="bound"]').getByText(`${original.id} · a · fixture-agent`, { exact: true }).waitFor();
        const baseline = f.state.requests.length;
        f.state.approvals = [{ ...original, [field]: field === "createdAt" ? "2026-11-17T00:00:00Z" : "changed-source" }];
        await modal.locator(".ant-modal-footer .ant-btn-primary").click();
        await modal.getByRole("alert").getByText("Error: 原审批单已失效、已处理或内容已变化，请刷新后重新确认。", { exact: true }).waitFor();
        assert.equal(f.state.requests.slice(baseline).some(({ method }) => method !== "GET"), false, `${field} drift must be rejected before any decision is posted`);
        assert.ok(f.state.requests.slice(baseline).some(({ path, query }) => path === "/approvals" && query.status === "pending" && query.limit === "1000" && !query.target), "The confirmed request is checked against global pending sources, not a sidebar target");
        assert.equal(await modal.locator("pre").innerText(), original.command, "The failed confirmation retains its original command and target");
        f.state.approvals = [original];
        await modal.locator(".ant-modal-footer .ant-btn-primary").click();
        await modal.waitFor({ state: "hidden" });
        assert.deepEqual(f.state.requests.slice(baseline).filter(({ method }) => method === "POST").map(({ path, body }) => ({ path, body })), [{ path: `/approvals/${original.id}/approve`, body: { scope: "once" } }]);
      } finally { await f.close(); }
    });
  }

  await test("WebUI console events isolate late responses and retain stale data on refresh failure", async () => {
    const f = await fixture();
    let release = () => {};
    const delayed = new Promise<void>((resolve) => { release = resolve; });
    try {
      let held = false;
      const event = (id: string) => [{ id, sessionId: id, createdAt: "2026-11-16T00:00:00Z", payload: { type: `fixture-${id}`, payload: { message: `${id}-only` } } }];
      f.state.overrides.set("/sessions/a/events", async (_, fulfill) => { held = true; await delayed; return fulfill(event("a")); });
      f.state.overrides.set("/sessions/b/events", (_, fulfill) => fulfill(event("b")));
      await f.page.evaluate(() => { location.hash = "#/activity"; });
      await eventually(() => held, "A events are held before switching the explicit session");
      await f.page.locator(".activity-pane .ant-select").last().click();
      await f.page.locator(".ant-select-dropdown:visible").getByText("Conversation b · single:machina · b", { exact: true }).click();
      await f.page.locator(".event-text").getByText("b-only", { exact: true }).waitFor();
      release();
      await f.page.evaluate(() => new Promise(requestAnimationFrame));
      assert.equal(await f.page.locator(".event-text").getByText("a-only", { exact: true }).count(), 0);
      f.state.overrides.set("/sessions/b/events", (_, fulfill) => fulfill({ error: "fixture refresh failure" }, 503));
      await f.page.locator(".activity-pane").getByRole("button", { name: "刷新", exact: true }).click();
      await f.page.getByRole("alert").getByText(/刷新失败：下方是上次成功数据/).waitFor();
      await f.page.locator(".event-text").getByText("b-only", { exact: true }).waitFor();
      await f.page.locator(".event-entry summary").focus();
      await f.page.keyboard.press("Enter");
      await f.page.locator(".event-entry[open] pre").getByText(/b-only/).waitFor();
    } finally { release(); await f.close(); }
  });

  await test("WebUI connection approval is once-only and approval never implies execution", async () => {
    const f = await fixture();
    try {
      const original = makeApproval("connection-a", "a", "[connection] documents.write · account-a · connection-a");
      f.state.approvals = [original];
      f.state.overrides.set("/approvals/connection-a/approve", (_, fulfill) => {
        f.state.approvals = [];
        return fulfill({ ...original, status: "approved", result: "Approved intent only; no send performed" });
      });
      await f.page.evaluate(() => { location.hash = "#/approvals"; });
      await f.page.locator('[data-approval-id="connection-a"]').getByRole("button", { name: "批准", exact: true }).click();
      const modal = f.page.locator(".ant-modal:visible");
      assert.equal(await modal.locator(".ant-select-disabled").count(), 1, "A connection intent cannot create a session/prefix grant");
      await modal.getByRole("button", { name: /确/ }).click();
      await f.page.getByText("已批准，尚未执行（审批单 connection-a）", { exact: true }).waitFor();
      assert.equal(await f.page.getByText("已批准并代执行（审批单 connection-a）", { exact: true }).count(), 0);
      assert.deepEqual(f.state.requests.find(({ path }) => path === "/approvals/connection-a/approve")?.body, { scope: "once" });
    } finally { await f.close(); }
  });

  await test("WebUI console approvals stay instance-wide and decisions keep the confirmed source", async () => {
    const f = await fixture();
    try {
      await configureBrowsingScopes(f);
      f.state.approvals = [makeApproval("source-a", "chat-a"), makeApproval("source-b", "chat-b")];
      await f.page.evaluate(() => { location.hash = "#/approvals"; });
      await f.page.locator('[data-approval-id="source-a"]').waitFor();
      await chooseOperationScope(f.page, "group:scope-b");
      assert.equal(await f.page.locator(".approval-entry").count(), 2, "Sidebar changes never hide other pending requests");
      await f.page.locator('[data-approval-id="source-a"]').getByRole("button", { name: "批准", exact: true }).click();
      const modal = f.page.locator(".ant-modal:visible");
      await modal.getByText(/source-a · chat-a/).waitFor();
      await f.page.evaluate(async (url) => {
        const { operationContext } = await import(url) as typeof import("../webui/src/operationContext");
        const target = operationContext.getState().directory.find((item) => item.id === "scope-empty")!;
        operationContext.getState().select(target);
      }, `${base}/src/operationContext.ts`);
      await modal.locator(".ant-modal-footer .ant-btn-primary").click();
      await eventually(() => f.state.requests.some(({ path, method }) => path === "/approvals/source-a/approve" && method === "POST"), "Only the confirmed original request is decided");
      assert.equal(f.state.requests.some(({ path, method }) => path === "/approvals/source-b/approve" && method === "POST"), false);
      assert.deepEqual(f.state.requests.find(({ path }) => path === "/approvals/source-a/approve")?.body, { scope: "once" });
    } finally { await f.close(); }
  });

  for (const viewport of [{ width: 1440, height: 900 }, { width: 390, height: 844 }, { width: 420, height: 480 }]) {
    await test(`WebUI session approvals places both tools at the right and fits ${viewport.width}x${viewport.height}`, async () => {
      const f = await fixture(false, viewport);
      try {
        if (viewport.width === 1440) await f.page.evaluate(async (url) => {
          const { useTheme } = await import(url) as typeof import("../webui/src/theme");
          useTheme.getState().setPreset("minimal");
        }, `${base}/src/theme.ts`);
        f.state.approvals = [makeApproval("a1"), makeApproval("a2", "a", `echo ${"long-command-".repeat(40)}`), makeApproval("b1", "b"), makeApproval("unbound", "")];
        await refreshFixtureApprovals(f.page);
        await f.page.locator(".console-actions .ant-badge-count").getByText("2", { exact: true }).waitFor();
        assert.equal(await f.page.locator(".approval-card").count(), 2, "Only requests owned by the open conversation appear inline");
        assert.equal(await f.page.locator(".chat-acquire").count(), 0, "Pending approvals must not overlap an empty-conversation placeholder");
        assert.equal(await f.page.locator(".nav-menu").getByRole("menuitem", { name: /审批/, includeHidden: true }).count(), 1, "The instance-wide approval page remains reachable alongside source-session approvals");
        assert.equal(await f.page.locator(".console-bar > .agent-work-trigger").count(), 0);
        const geometry = await f.page.locator(".console-bar").evaluate((bar) => {
          const work = bar.querySelector(".agent-work-trigger")!.getBoundingClientRect();
          const approvals = bar.querySelector(".session-approvals-trigger")!.getBoundingClientRect();
          const led = bar.querySelector(".status-led")!.getBoundingClientRect();
          const actions = bar.querySelector(".console-actions")!.getBoundingClientRect();
          const bounds = bar.getBoundingClientRect();
          return { ordered: work.right <= approvals.left && approvals.right <= led.left,
            fits: actions.left >= 0 && actions.right <= innerWidth, rightAligned: bounds.right - actions.right <= 8,
            scopeLabelFits: bar.querySelector(".console-session-scope .k")!.getBoundingClientRect().height <= 18 };
        });
        assert.deepEqual(geometry, { ordered: true, fits: true, rightAligned: true, scopeLabelFits: true });
        await screenshot(f.page, `chat-approval-header-${viewport.width}x${viewport.height}`);
        await f.page.locator(".agent-work-trigger").click();
        await f.page.locator(".agent-work-drawer").waitFor();
        await f.page.locator(".agent-work-drawer .ant-drawer-close").click();
        await f.page.locator(".session-approvals-trigger").click();
        const drawer = f.page.locator(".session-approvals-drawer");
        await drawer.locator(".approval-batch-item").first().waitFor();
        assert.equal(await drawer.locator(".approval-batch-item").count(), 2);
        await screenshot(f.page, `chat-approval-drawer-${viewport.width}x${viewport.height}`);
        assert.equal(await drawer.getByRole("button", { name: "批准所选", exact: true }).isDisabled(), true);
        const footer = await drawer.locator(".approval-batch-footer").boundingBox();
        assert.ok(footer && footer.x >= 0 && footer.x + footer.width <= viewport.width + 1 && footer.y + footer.height <= viewport.height + 1);
        assert.equal(await drawer.evaluate((element) => element.scrollWidth <= element.clientWidth + 1), true);
        await drawer.getByRole("checkbox", { name: "全选", exact: true }).check();
        await drawer.getByRole("button", { name: "批准所选", exact: true }).click();
        const confirm = f.page.locator(".approval-batch-confirm");
        await confirm.getByRole("button", { name: "批准并执行", exact: true }).waitFor();
        await confirm.getByRole("button", { name: "取消", exact: true }).click();
        assert.equal(f.state.requests.some(({ path, method }) => path.startsWith("/approvals/") && method === "POST"), false, "Opening and canceling a batch never decides a request");
        await drawer.locator(".ant-drawer-close").click();
        await f.page.evaluate(() => { location.hash = "#/approvals"; });
        await f.page.locator(".approvals-pane").waitFor();
        assert.equal(await f.page.locator('.app-shell[data-view="approvals"]').count(), 1, "The explicit instance-wide page complements source-session approvals");
      } finally { await f.close(); }
    });
  }

  await test("WebUI session approvals batches only the selected source-session commands once", async () => {
    const f = await fixture();
    try {
      f.state.approvals = [makeApproval("a1"), makeApproval("a2", "a", "[root] rm /fixture/example"), makeApproval("b1", "b"), makeApproval("unbound", "")];
      await refreshFixtureApprovals(f.page);
      await f.page.locator(".session-approvals-trigger").click();
      const drawer = f.page.locator(".session-approvals-drawer");
      await drawer.getByRole("checkbox", { name: "全选", exact: true }).check();
      f.state.approvals.push(makeApproval("arrived-after-selection"));
      await refreshFixtureApprovals(f.page);
      await drawer.getByText("已选 2 项", { exact: true }).waitFor();
      assert.equal(await drawer.locator(".approval-batch-item").count(), 3);
      assert.equal(await drawer.locator('[data-approval-id="arrived-after-selection"] input').isChecked(), false);
      await drawer.getByRole("button", { name: "批准所选", exact: true }).click();
      const confirm = f.page.locator(".approval-batch-confirm");
      await confirm.getByText("批准并执行这 2 项请求？", { exact: true }).waitFor();
      assert.equal(await confirm.locator(".approval-batch-preview pre").count(), 2);
      await confirm.getByRole("button", { name: "批准并执行", exact: true }).hover();
      await screenshot(f.page, "chat-approval-confirm-once");
      await confirm.getByRole("button", { name: "批准并执行", exact: true }).click();
      await drawer.getByText("已选 0 项", { exact: true }).waitFor();
      await eventually(() => f.state.requests.filter(({ path, method }) => path.startsWith("/approvals/") && method === "POST").length === 2, "Only the two confirmed requests should be submitted");
      const writes = f.state.requests.filter(({ path, method }) => path.startsWith("/approvals/") && method === "POST");
      assert.deepEqual(writes.map(({ path, body }) => ({ path, body })), [
        { path: "/approvals/a1/approve", body: { scope: "once" } }, { path: "/approvals/a2/approve", body: { scope: "once" } },
      ]);
      assert.deepEqual(f.state.approvals.map(({ id }) => id).sort(), ["arrived-after-selection", "b1", "unbound"]);
      await drawer.locator(".ant-drawer-close").click();
      await f.page.locator(".approval-card").getByText("echo arrived-after-selection", { exact: true }).waitFor();
      await f.page.locator(".approval-card").getByRole("button", { name: "拒绝", exact: true }).click();
      await eventually(() => !f.state.approvals.some(({ id }) => id === "arrived-after-selection"), "Single approvals remain actionable inside the conversation");
    } finally { await f.close(); }
  });

  await test("WebUI session approvals reports partial failures and can reject remaining requests", async () => {
    const f = await fixture();
    try {
      f.state.approvals = [makeApproval("ok"), makeApproval("http-fail"), makeApproval("exec-fail")];
      f.state.overrides.set("/approvals/http-fail/approve", (_, fulfill) => fulfill({ error: "fixture rejection" }, 500));
      f.state.overrides.set("/approvals/exec-fail/approve", (_, fulfill) => {
        f.state.approvals = f.state.approvals.filter(({ id }) => id !== "exec-fail");
        return fulfill({ id: "exec-fail", status: "failed", result: "fixture execution failed" });
      });
      await refreshFixtureApprovals(f.page);
      await f.page.locator(".session-approvals-trigger").click();
      const drawer = f.page.locator(".session-approvals-drawer");
      await drawer.getByRole("checkbox", { name: "全选", exact: true }).check();
      await drawer.getByRole("button", { name: "批准所选", exact: true }).click();
      await f.page.locator(".approval-batch-confirm").getByRole("button", { name: "批准并执行", exact: true }).click();
      await f.page.getByText("已处理 1 项，失败 2 项，已失效或跳过 0 项。", { exact: true }).waitFor();
      assert.equal(await drawer.locator(".approval-batch-item").count(), 1);
      assert.equal(await drawer.locator('[data-approval-id="http-fail"] input').isChecked(), true, "An HTTP failure stays pending and selected for an explicit retry");
      await drawer.getByRole("button", { name: "拒绝所选", exact: true }).click();
      const confirm = f.page.locator(".approval-batch-confirm");
      await confirm.getByText(/不会执行这些命令/).waitFor();
      await confirm.getByRole("button", { name: "拒绝", exact: true }).click();
      await drawer.getByText("当前会话暂无待审批请求", { exact: true }).waitFor();
      assert.deepEqual(f.state.requests.find(({ path }) => path === "/approvals/http-fail/deny")?.body, {});
    } finally { await f.close(); }
  });

  await test("WebUI session approvals skips resolved requests without expanding the confirmed batch", async () => {
    const f = await fixture();
    try {
      f.state.approvals = [makeApproval("a1"), makeApproval("a2")];
      await refreshFixtureApprovals(f.page);
      await f.page.locator(".session-approvals-trigger").click();
      const drawer = f.page.locator(".session-approvals-drawer");
      await drawer.getByRole("checkbox", { name: "全选", exact: true }).check();
      await drawer.getByRole("button", { name: "批准所选", exact: true }).click();
      f.state.approvals = [makeApproval("a1"), makeApproval("a3")];
      await refreshFixtureApprovals(f.page);
      await f.page.locator(".approval-batch-confirm").getByRole("button", { name: "批准并执行", exact: true }).click();
      await f.page.getByText("已处理 1 项，失败 0 项，已失效或跳过 1 项。", { exact: true }).waitFor();
      assert.deepEqual(f.state.requests.filter(({ path, method }) => path.startsWith("/approvals/") && method === "POST").map(({ path }) => path), ["/approvals/a1/approve"]);
      assert.equal(await drawer.locator('[data-approval-id="a3"] input').isChecked(), false);
    } finally { await f.close(); }
  });

  await test("WebUI session approvals closes stale confirmations and stops unsent decisions on navigation", async () => {
    const f = await fixture();
    let release = () => {};
    const delayed = new Promise<void>((resolve) => { release = resolve; });
    try {
      f.state.approvals = [makeApproval("a1"), makeApproval("a2"), makeApproval("b1", "b")];
      await refreshFixtureApprovals(f.page);
      await f.page.locator(".session-approvals-trigger").click();
      const drawer = f.page.locator(".session-approvals-drawer");
      await drawer.getByRole("checkbox", { name: "全选", exact: true }).check();
      await drawer.getByRole("button", { name: "批准所选", exact: true }).click();
      await f.page.evaluate(() => { location.hash = "#/chat/b"; });
      await eventually(async () => (await webState(f.page)).sessionId === "b", "A route change must select B");
      await f.page.locator(".approval-batch-confirm").waitFor({ state: "hidden" });
      assert.equal(f.state.requests.some(({ path, method }) => path.startsWith("/approvals/") && method === "POST"), false);
      await f.page.locator(".session-approvals-trigger").click();
      await drawer.locator('[data-approval-id="b1"]').waitFor();
      assert.equal(await drawer.locator("input:checked").count(), 0, "Selection must not carry into B");
      await drawer.locator(".ant-drawer-close").click();
      await f.page.evaluate(() => { location.hash = "#/chat/a"; });
      await eventually(async () => (await webState(f.page)).sessionId === "a", "A route change must select A");
      let held = false;
      f.state.overrides.set("/approvals/a1/approve", async (_, fulfill) => {
        held = true;
        await delayed;
        f.state.approvals = f.state.approvals.filter(({ id }) => id !== "a1");
        return fulfill({ id: "a1", status: "executed" });
      });
      await f.page.locator(".session-approvals-trigger").click();
      await drawer.getByRole("checkbox", { name: "全选", exact: true }).check();
      await drawer.getByRole("button", { name: "批准所选", exact: true }).click();
      await f.page.locator(".approval-batch-confirm").getByRole("button", { name: "批准并执行", exact: true }).click();
      await eventually(() => held, "The first approved command must be in flight");
      await f.page.evaluate(() => { location.hash = "#/chat/b"; });
      await eventually(async () => (await webState(f.page)).sessionId === "b", "Navigation must detach the batch while its first request is pending");
      const returned = f.page.waitForResponse((response) => new URL(response.url()).pathname === "/api/approvals/a1/approve");
      release();
      await returned;
      await f.page.locator(".approval-card").getByText("echo b1", { exact: true }).waitFor();
      await eventually(async () => !(await webState(f.page)).approvals.some(({ approvalId }) => approvalId === "a1"), "The confirmed in-flight decision may finish");
      assert.equal(f.state.requests.some(({ path }) => path === "/approvals/a2/approve"), false, "Unsent A decisions must stop after navigation");
      assert.equal(await f.page.locator(".session-approvals-drawer").count(), 0);
    } finally { release(); await f.close(); }
  });

  await test("WebUI operation scope rejects unsupported explicit filters without hiding all-object observations", async () => {
    const f = await fixture();
    try {
      f.state.overrides.set("/health", (_, fulfill) => fulfill({ ok: true, mock: true, agents: 1, features: ["session-target-v1"] }));
      const baseline = f.state.requests.length;
      await f.page.reload({ waitUntil: "domcontentloaded" });
      await f.page.locator('.operation-selector[data-availability="available"]').waitFor();
      const scopedPaths = ["/sessions", "/agents", "/channels/flows", "/cron", "/memory", "/memory/stats", "/memory/md"];
      for (const route of ["chat", "flows", "tasks", "graph", "automations", "memory"]) {
        await f.page.evaluate((route) => { location.hash = `#/${route}`; }, route);
        if (route === "flows") {
          await f.page.locator(".flows-rail .flows-list .ant-empty").waitFor();
          await chooseConsoleReadFilter(f.page, /^侧栏默认 ·/);
        }
        await f.page.getByRole("alert").getByText(/此网关不支持显式对象范围，请升级网关；未切换全局对象。/).waitFor();
      }
      await f.page.keyboard.press("Control+k");
      const palette = f.page.locator(".cmd-palette");
      await palette.getByRole("tab", { name: "页面导航", exact: true }).waitFor();
      const sessions = palette.getByRole("tab", { name: "会话检索", exact: true });
      await sessions.click();
      assert.equal(await palette.getByRole("textbox", { name: "会话速查", exact: true }).isDisabled(), true,
        "Explicit session search remains disabled without the gateway scope capability");
      await palette.getByText(/此网关不支持显式对象范围/).waitFor();
      await palette.getByRole("tab", { name: "页面导航", exact: true }).click();
      assert.equal(await palette.locator(".cmd-page-item").count(), 16, "Read-only page navigation is independent from session search capability");
      assert.equal(f.state.requests.slice(baseline).some(({ path }) => path === "/sessions/search"), false,
        "Page navigation cannot issue session search requests");
      assert.equal(f.state.requests.slice(baseline).some(({ path, query }) => scopedPaths.includes(path) && query.target !== undefined), false, "Unsupported gateways must not receive explicit scoped reads they could silently treat as global");
      assert.deepEqual(nonAuthenticationWrites(f.state.requests.slice(baseline)), []);
    } finally { await f.close(); }
  });

  await test("WebUI operation scope clears palette results and ignores late result navigation", async () => {
    const f = await fixture();
    let release = () => {};
    const delayed = new Promise<void>((resolve) => { release = resolve; });
    try {
      await configureBrowsingScopes(f);
      f.state.overrides.set("/sessions/search", (route, fulfill) => {
        const url = new URL(route.request().url());
        const id = url.searchParams.get("target") === "scope-a" ? "a" : "b";
        return fulfill({ query: url.searchParams.get("q"), hits: [makeSearchHit(`chat-${id}`, `Direct ${id.toUpperCase()}`, `m-chat-${id}`, "fixture")] });
      });
      await f.page.keyboard.press("Control+k");
      await f.page.locator(".cmd-palette input").fill("needle");
      await f.page.locator(".cmd-item-title").getByText("Direct A", { exact: true }).waitFor();
      await f.page.keyboard.press("Control+k");
      await f.page.locator(".cmd-palette").waitFor({ state: "hidden" });
      await chooseOperationScope(f.page, "group:scope-b");
      await f.page.locator(".operation-target-trigger strong").getByText("Scope B", { exact: true }).waitFor();
      assert.equal((await webState(f.page)).sessionId, "chat-a", "Changing search defaults does not open a result");
      await f.page.keyboard.press("Control+k");
      const input = f.page.locator(".cmd-palette input");
      await input.waitFor();
      assert.equal(await input.inputValue(), "", "An object switch must discard the previous palette query and results");
      assert.equal(await f.page.locator(".cmd-item").count(), 0);
      await input.fill("needle");
      await f.page.locator(".cmd-item-title").getByText("Direct B", { exact: true }).waitFor();
      let held = false;
      f.state.overrides.set("/sessions/chat-b", async (_, fulfill) => {
        held = true;
        await delayed;
        return fulfill(f.state.sessions.find(({ id }) => id === "chat-b"));
      });
      await f.page.locator(".cmd-item").click();
      await eventually(() => held, "Result navigation must be held before the object changes");
      await f.page.keyboard.press("Control+k");
      await f.page.locator(".cmd-palette").waitFor({ state: "hidden" });
      await chooseOperationScope(f.page, "group:scope-empty");
      const returned = f.page.waitForResponse((response) => new URL(response.url()).pathname === "/api/sessions/chat-b");
      release();
      await returned;
      await eventually(async () => f.page.evaluate(async (url) => {
        const { useExm } = await import(url) as typeof import("../webui/src/store");
        const state = useExm.getState(); return state.sessionId === "chat-b" && !state.sessionLoading;
      }, storeUrl(f.page)), "The explicit result selection settles after its metadata, roster and history reads, not just response headers");
      assert.equal(await f.page.locator(".operation-target-trigger strong").innerText(), "Scope EMPTY");
      assert.equal((await webState(f.page)).sessionId, "chat-b", "An explicitly opened resource remains independent from the newer default");
    } finally { release(); await f.close(); }
  });

  await test("WebUI operation scope preserves bound resources across all six pages without writes", async () => {
    const f = await fixture();
    try {
      await configureBrowsingScopes(f);
      const bindings = f.state.sessions.map(({ id, groupId }) => ({ id, groupId }));
      const baseline = f.state.requests.length;
      for (const route of ["chat", "flows", "tasks", "graph", "automations", "memory"]) {
        await chooseOperationScope(f.page, "group:scope-a");
        await selectSession(f.page, "chat-a");
        await f.page.evaluate((route) => { location.hash = `#/${route}`; }, route);
        if (route === "tasks") await f.page.locator(".flow-item").filter({ hasText: "job-A" }).click();
        if (route === "flows") await f.page.locator(".flow-item").filter({ hasText: "Flow A" }).click();
        if (route === "memory") await eventually(async () => await f.page.locator(".memory-wrap textarea").inputValue() === "File scope-a", "Initial memory scope is A");
        for (const id of ["b", "a"]) {
          await chooseOperationScope(f.page, `group:scope-${id}`);
          const label = id.toUpperCase();
          if (route === "chat") {
            await f.page.locator(".session-row").filter({ hasText: `Direct ${label}` }).waitFor();
            await f.page.locator(".msg-bubble").filter({ hasText: "History chat-a" }).waitFor();
            assert.equal((await webState(f.page)).sessionId, "chat-a");
          } else if (route === "flows") {
            await f.page.locator(".flow-name").getByText(`Flow ${label}`, { exact: true }).waitFor();
            await f.page.locator(".flows-messages").getByText("History flow-a", { exact: true }).waitFor();
          } else if (route === "tasks") {
            await f.page.locator(".flows-messages").getByText("History task-a", { exact: true }).waitFor();
          } else if (route === "graph") {
            await f.page.locator(".graph-node").filter({ hasText: "Graph A" }).waitFor();
            assert.equal(await f.page.locator(".graph-node").count(), 1);
          } else if (route === "automations") {
            await f.page.locator("tr").filter({ hasText: `Automation ${label}` }).waitFor();
            assert.equal(await f.page.locator(".ant-table-row").count(), 1);
          } else {
            assert.equal(await f.page.locator(".memory-wrap textarea").inputValue(), "File scope-a", "An opened memory workspace is fixed until explicitly reset");
          }
          assert.equal(new URL(f.page.url()).hash, `#/${route}`, "Object changes must preserve the current page");
          if (id === "b") await f.screenshot(`scope-${route}-b`);
        }
      }
      assert.deepEqual(f.state.sessions.map(({ id, groupId }) => ({ id, groupId })), bindings);
      assert.equal(f.state.requests.slice(baseline).some(({ method }) => method !== "GET"), false, "Browsing must not create, execute, stop or rebind resources");
      const scopedPaths = ["/sessions", "/agents", "/channels/flows", "/cron", "/memory", "/memory/stats", "/memory/forgotten", "/memory/md"];
      assert.ok(f.state.requests.filter(({ path, query }) => scopedPaths.includes(path) && query.target).every(({ query }) => ["scope-a", "scope-b", "single:machina"].includes(query.target)), "Explicit filters carry their captured scope; all-object views stay unfiltered");
    } finally { await f.close(); }
  });

  await test("WebUI operation scope ignores late sessions and roster during rapid A B A changes", async () => {
    const f = await fixture();
    let release = () => {};
    const delayed = new Promise<void>((resolve) => { release = resolve; });
    try {
      await configureBrowsingScopes(f);
      let held = 0;
      for (const endpoint of ["/sessions"]) f.state.overrides.set(endpoint, async (route, fulfill) => {
        const target = new URL(route.request().url()).searchParams.get("target");
        if (target === "scope-b") { held += 1; await delayed; }
        return fulfill(endpoint === "/sessions" ? f.state.sessions.filter((session) => session.groupId === target)
          : [{ identifier: "chief", name: `Commander ${target}`, tier: "orchestrator", capabilities: [] }]);
      });
      await chooseOperationScope(f.page, "group:scope-b");
      await eventually(() => held === 1, "The B candidate response must be held without reloading A's roster");
      await chooseOperationScope(f.page, "group:scope-a");
      await f.page.locator(".chat-session-binding-name").getByText("Scope A", { exact: true }).waitFor();
      const returned = ["/sessions"].map((endpoint) => f.page.waitForResponse((response) => {
        const url = new URL(response.url());
        return url.pathname === `/api${endpoint}` && url.searchParams.get("target") === "scope-b";
      }));
      release();
      await Promise.all(returned);
      await f.page.evaluate(() => new Promise(requestAnimationFrame));
      assert.equal((await webState(f.page)).sessionId, "chat-a");
      const current = await f.page.evaluate(async (url) => {
        const { useExm } = await import(url) as typeof import("../webui/src/store");
        return { groups: useExm.getState().sessions.map((session) => session.groupId), names: useExm.getState().agents.map((agent) => agent.name) };
      }, storeUrl(f.page));
      assert.ok(current.groups.every((group) => group === "scope-a"));
      assert.deepEqual(current.names, ["Commander scope-a"]);
      assert.equal(f.state.requests.some(({ path, method }) => path === "/target" && method !== "GET"), false);
    } finally { release(); await f.close(); }
  });

  for (const aba of [false, true]) await test(`WebUI operation scope ignores a late dispatch-triggered session refresh${aba ? " A-B-A" : ""}`, async () => {
    const f = await fixture();
    let release = () => {};
    const delayed = new Promise<void>((resolve) => { release = resolve; });
    try {
      await configureBrowsingScopes(f);
      let held = false;
      f.state.overrides.set("/sessions", async (route, fulfill) => {
        const target = new URL(route.request().url()).searchParams.get("target");
        if (target === "scope-a" && !held) {
          held = true; await delayed;
          return fulfill(f.state.sessions.filter((session) => session.groupId === target).map((session) => ({ ...session, title: "STALE-DISPATCH-LIST" })));
        }
        return fulfill(f.state.sessions.filter((session) => session.groupId === target));
      });
      f.emit("dispatch.sent", { agentIdentifier: "chief", nodeId: "node-a", childSessionId: "new-child-a" }, "chat-a");
      await eventually(() => held, "Dispatch must trigger a held A list refresh");
      await chooseOperationScope(f.page, "group:scope-b");
      await f.page.locator(".operation-target-trigger strong").getByText("Scope B", { exact: true }).waitFor();
      await f.page.locator(".session-row").filter({ hasText: "Direct B" }).waitFor();
      if (aba) {
        await chooseOperationScope(f.page, "group:scope-a");
        await f.page.locator(".session-row").filter({ hasText: "Direct B" }).waitFor({ state: "hidden" });
      }
      const returned = f.page.waitForResponse((response) => {
        const url = new URL(response.url());
        return url.pathname === "/api/sessions" && url.searchParams.get("target") === "scope-a";
      });
      release();
      await returned;
      await f.page.evaluate(() => new Promise(requestAnimationFrame));
      if (!aba) await f.page.locator(".session-row").filter({ hasText: "Direct B" }).waitFor();
      assert.equal(await f.page.locator(".session-row").filter({ hasText: "STALE-DISPATCH-LIST" }).count(), 0, "Neither a new default nor returning to the same target revives a retired list request");
      assert.equal(await f.page.locator(".session-row").filter({ hasText: "Direct A" }).count(), 1, "The current resource is kept outside the new candidate filter");
      assert.equal((await webState(f.page)).sessionId, "chat-a");
    } finally { release(); await f.close(); }
  });

  await test("WebUI operation scope preserves the websocket and never creates for empty targets", async () => {
    const f = await fixture();
    try {
      await configureBrowsingScopes(f);
      const oldSocket = f.state.sockets.at(-1)!;
      let closed = false;
      oldSocket.onClose(() => { closed = true; });
      const baseline = f.state.requests.length;
      await chooseOperationScope(f.page, "single:unused");
      await f.page.locator(".operation-target-trigger strong").getByText("Unused Agent", { exact: true }).waitFor();
      await f.page.waitForFunction(() => document.querySelectorAll(".ant-wave").length === 0);
      const sockets = f.state.sockets.length;
      await f.page.clock.install();
      await f.page.clock.runFor(60_000);
      assert.equal(f.state.sockets.length, sockets, "Changing a default must not reconnect the bound resource");
      assert.equal(closed, false, "The original resource subscription must remain open");
      const state = await webState(f.page);
      assert.equal(state.sessionId, "chat-a");
      assert.ok(state.messages.some((item) => item.sessionId === "chat-a"));
      assert.equal(f.state.sessions.find(({ id }) => id === "chat-a")?.running, true, "The original background run must remain active");
      await f.page.clock.resume();
      await f.page.evaluate(() => { location.hash = "#/automations"; });
      await f.page.getByRole("button", { name: /新建任务/ }).waitFor();
      await f.page.getByRole("button", { name: /新建任务/ }).click();
      const modal = f.page.locator(".ant-modal:visible");
      await modal.getByText("定时任务目前只支持智能体组；请选择组后创建。").waitFor();
      assert.equal(f.state.requests.slice(baseline).some(({ method }) => method !== "GET"), false);
    } finally { await f.close(); }
  });

  await test("WebUI operation scope freezes file memory and confirms only an explicit workspace reset", async () => {
    const f = await fixture();
    try {
      f.state.overrides.set("/config", (_, fulfill) => fulfill({ ...config, memory: { ...config.memory, mdMaxChars: 120 } }));
      await configureBrowsingScopes(f);
      await f.page.evaluate(() => { location.hash = "#/memory"; });
      const editor = f.page.locator(".memory-wrap textarea");
      await eventually(async () => await editor.inputValue() === "File scope-a", "A file must load");
      await f.page.getByText(/上限 120，超限请先精简内容/).waitFor();
      await editor.fill("Unsaved A draft");
      await chooseOperationScope(f.page, "group:scope-b");
      assert.equal(await editor.inputValue(), "Unsaved A draft");
      assert.equal(await f.page.locator(".operation-target-trigger strong").innerText(), "Scope B");
      await f.page.getByRole("button", { name: "使用当前默认", exact: true }).click();
      await f.page.getByRole("button", { name: "继续编辑", exact: true }).click();
      assert.equal(await editor.inputValue(), "Unsaved A draft");
      await f.page.getByRole("button", { name: "使用当前默认", exact: true }).click();
      await f.page.getByRole("button", { name: "放弃修改", exact: true }).click();
      await eventually(async () => await editor.inputValue() === "File scope-b", "Accepted switch must discard only the old local draft");
      await chooseOperationScope(f.page, "group:scope-a");
      await f.page.getByRole("button", { name: "使用当前默认", exact: true }).click();
      await eventually(async () => await editor.inputValue() === "File scope-a", "Discarding a draft must not save it to either object");
      assert.equal(f.state.requests.some(({ path, method }) => path === "/memory/md" && method === "PUT"), false);
    } finally { await f.close(); }
  });

  await test("WebUI operation scope does not retarget an explicit deep link when the default changes", async () => {
    const f = await fixture();
    let release = () => {};
    const delayed = new Promise<void>((resolve) => { release = resolve; });
    try {
      await configureBrowsingScopes(f);
      let held = false;
      f.state.overrides.set("/sessions/chat-b", async (_, fulfill) => {
        held = true;
        await delayed;
        return fulfill(f.state.sessions.find(({ id }) => id === "chat-b"));
      });
      await f.page.evaluate(() => { location.hash = "#/chat/chat-b"; });
      await eventually(() => held, "The deep-link lookup must be delayed");
      await chooseOperationScope(f.page, "group:scope-empty");
      const returned = f.page.waitForResponse((response) => new URL(response.url()).pathname === "/api/sessions/chat-b");
      release();
      await returned;
      await f.page.evaluate(() => new Promise(requestAnimationFrame));
      assert.equal(await f.page.locator(".operation-target-trigger strong").innerText(), "Scope EMPTY");
      await eventually(async () => (await webState(f.page)).sessionId === "chat-b", "The explicitly requested resource opens independently");
      assert.equal((await webState(f.page)).sessionId, "chat-b", "Opening the link never overwrites the newer sidebar default");
    } finally { release(); await f.close(); }
  });

  await test("WebUI operation context preserves memory and knowledge routes without claiming graph migration", async () => {
    const f = await fixture();
    try {
      f.state.overrides.set("/memory/md", (_, fulfill) => fulfill({ content: "Existing source", path: "memory.md" }));
      const baseline = f.state.requests.length;
      for (const [route, title] of [["memory", "记忆图"], ["knowledge", "知识库"], ["graph", "编排图"]]) {
        await f.page.evaluate((route) => { location.hash = `#/${route}`; }, route);
        await f.page.locator(".page-title").filter({ hasText: title }).waitFor();
        assert.equal(new URL(f.page.url()).hash, `#/${route}`);
        if (route === "memory") await f.page.getByRole("note").filter({ hasText: "文件记忆模式未启用图查询" }).waitFor();
      }
      await f.page.locator(".operation-target-trigger").click();
      const picker = f.page.getByRole("dialog", { name: "当前操作对象", exact: true });
      await picker.getByRole("combobox").waitFor();
      assert.equal(await picker.locator(".operation-help, .operation-actions").count(), 0, "The picker contains only search, directory status and objects");
      assert.equal(f.state.requests.slice(baseline).some((request) => request.method !== "GET"), false);
    } finally { await f.close(); }
  });

  await test("WebUI operation context selects typed browsing scopes without rebinding resources or writing configuration", async () => {
    const f = await fixture();
    try {
      f.state.overrides.set("/singles", (_, fulfill) => fulfill({ singles: [
        { identifier: "machina", name: "Fixture Agent", description: "", domain: "" },
        { identifier: "unused", name: "Unused Agent", description: "", domain: "" },
      ] }));
      f.state.overrides.set("/groups", (_, fulfill) => fulfill({ active: "default", groups: [{ id: "machina", name: "Fixture Agent", builtin: false, createdAt: "" }] }));
      await f.page.locator(".operation-target-trigger").click();
      const popover = f.page.getByRole("dialog", { name: "当前操作对象", exact: true });
      await popover.locator('[data-target-key="group:machina"]').waitFor();
      assert.equal(await popover.locator('[data-target-key="single:machina"]').innerText(), "Fixture Agent\n独立智能体 · machina");
      assert.equal(await popover.locator('[data-target-key="group:machina"]').innerText(), "Fixture Agent\n智能体组 · machina");
      const baseline = f.state.requests.length;
      const initialUrl = f.page.url();
      await popover.locator('[data-target-key="group:machina"]').click();
      await f.page.waitForSelector(".chat-composer textarea", { state: "attached" });
      assert.equal((await webState(f.page)).sessionId, "a", "An empty candidate target must preserve the open conversation");
      assert.equal(f.page.url(), initialUrl, "Selection must preserve the route (including an empty initial hash)");
      assert.equal(f.state.requests.slice(baseline).some((request) => request.method !== "GET"), false, "Selection must never create/switch/write/stop");
      await f.page.locator(".operation-target-trigger").click();
      await popover.getByRole("combobox").fill("Unused");
      await popover.locator('[data-target-key="single:unused"]').click();
      await f.page.reload();
      await f.page.locator(".operation-target-trigger").getByText("Unused Agent", { exact: true }).waitFor();
      await f.page.locator('.operation-selector[data-availability="available"]').waitFor();
      await f.page.waitForSelector(".chat-composer textarea", { state: "attached" });
      assert.equal((await webState(f.page)).sessionId, null, "an empty remembered target must stay empty after reload");
      assert.equal(f.state.requests.some((request) => request.path === "/sessions" && request.method === "POST"), false);
      assert.equal(f.state.requests.some((request) => request.path === "/target" && request.method === "PUT"), false);
    } finally { await f.close(); }
  });

  for (const desktop of [false, true]) await test(`${desktop ? "Desktop" : "WebUI"} workflow nested plan contract preserves original session and does not execute actions`, async () => {
    const f = await fixture(desktop, { width: 390, height: 844 });
    try {
      let response = workflowFixture("a");
      f.state.overrides.set("/sessions/a/workflow", (_, fulfill) => fulfill(response));
      const refresh = () => f.page.evaluate(async (url) => {
        const { useExm } = await import(url) as typeof import("../webui/src/store");
        await useExm.getState().refreshWorkflow("a");
        return useExm.getState().workflow;
      }, storeUrl(f.page));
      const baseline = f.state.requests.length;
      assert.deepEqual(await refresh(), response);
      if (!desktop) {
        await f.page.locator(".plan-mode-hint").waitFor();
        await f.page.locator(".wf-goal-paused").waitFor();
        await f.page.locator(".wf-spec").waitFor();
      }
      response = { ...workflowFixture("a"), plan: { mode: "execute", items: [], count: 0 } };
      assert.deepEqual(await refresh(), response);
      if (!desktop) await f.page.locator(".plan-mode-hint").waitFor({ state: "hidden" });
      const lastAccepted = response;
      response = workflowFixture("other-session");
      assert.deepEqual(await refresh(), lastAccepted, "foreign session response cannot replace the accepted snapshot");
      assert.deepEqual(nonAuthenticationWrites(f.state.requests.slice(baseline)), [], "view reads never approve or execute the fixture plan");
      await f.screenshot(`workflow-contract-${desktop ? "desktop" : "webui"}-390`);
    } finally { await f.close(); }
  });

  await test("WebUI ChatView switches browsing scope, resolves the bound commander name and preserves resource ownership", async () => {
    const f = await fixture();
    try {
      f.state.sessions = [
        { ...makeSession("a"), title: "Session A", groupId: "group-a" },
        { ...makeSession("b"), title: "Session B", groupId: "group-b" },
      ];
      f.state.messages.a = [message("a", "Session A history")];
      f.state.overrides.set("/groups", (_, fulfill) => fulfill({ active: "group-a", groups: [
        { id: "group-a", name: "Group A 演算机", primary: "chief", builtin: false, createdAt: "" },
        { id: "group-b", name: "Group B 演算机", primary: "chief", builtin: false, createdAt: "" },
      ] }));
      f.state.overrides.set("/singles", (_, fulfill) => fulfill({ singles: [] }));
      f.state.overrides.set("/agents", (route, fulfill) => fulfill([{ identifier: "chief", name: new URL(route.request().url()).searchParams.get("target") === "group-b" ? "Commander B" : "Commander A", tier: "orchestrator", domain: "test", capabilities: [] }]));
      Object.assign(f.state.target, { mode: "group", id: "group-a" });
      await f.page.evaluate(() => sessionStorage.clear());

      await f.page.reload({ waitUntil: "domcontentloaded" });
      await f.page.locator(".chat-session-binding").waitFor();
      await f.page.getByRole("button", { name: "打开所选对象会话", exact: true }).click();
      await f.page.locator(".msg-bubble").filter({ hasText: "Session A history" }).getByText("Commander A", { exact: true }).waitFor();
      const picker = f.page.locator(".operation-target-trigger");
      await picker.click();
      const popover = f.page.getByRole("dialog", { name: "当前操作对象", exact: true });
      await popover.locator('[data-target-key="group:group-b"]').click();
      await f.page.locator(".chat-session-binding-name").getByText("Group A 演算机", { exact: true }).waitFor();
      assert.equal(await picker.locator("strong").innerText(), "Group B 演算机");
      assert.equal(await f.page.locator(".console-session-scope-id").innerText(), "group:group-a");
      assert.equal(await f.page.locator(".console-session-scope .v").innerText(), "Group A 演算机");
      await f.page.locator(".msg-bubble").filter({ hasText: "Session A history" }).getByText("Commander A", { exact: true }).waitFor();
      const selected = await f.page.evaluate(async (url) => {
        const { useExm } = await import(url) as typeof import("../webui/src/store");
        return { sessionId: useExm.getState().sessionId, binding: useExm.getState().selectedSession?.groupId };
      }, `${new URL(f.page.url()).origin}/src/store.ts`);
      assert.deepEqual(selected, { sessionId: "a", binding: "group-a" });

      await f.page.locator(".composer-textarea").fill("Send to session A");
      const baseline = f.state.requests.length;
      await f.page.locator(".composer-send").click();
      await eventually(() => f.state.requests.some((request) => request.path === "/sessions/a/chat" && request.method === "POST"), "Chat send must use A while B is only the default");
      const sent = f.state.requests.slice(baseline).find((request) => request.path === "/sessions/a/chat");
      assert.equal((sent?.body as { text?: string } | null)?.text, "Send to session A");
      assert.deepEqual(f.state.sessions.map((session) => session.groupId), ["group-a", "group-b"], "browsing must not rebind either session");
      assert.equal(f.state.requests.slice(baseline).some((request) => request.path === "/sessions" && request.method === "POST"), false, "changing the default must not create a session");
      assert.equal(f.state.requests.some((request) => request.path === "/target" && request.method === "PUT"), false, "changing the default must not switch the server target");

      await f.page.goto(`${new URL(f.page.url()).origin}/#/chat/a`, { waitUntil: "domcontentloaded" });
      await f.page.locator(".chat-session-binding-name").waitFor();
      assert.equal(new URL(f.page.url()).hash, "#/chat/a", "the legacy chat deep link must remain intact");
      await f.page.locator(".chat-session-binding-name").getByText("Group A 演算机", { exact: true }).waitFor();
      assert.equal(await f.page.locator(".operation-target-trigger strong").innerText(), "Group B 演算机", "An explicit deep link does not rewrite the sidebar default");
      await f.screenshot("chat-commander-and-group-scoped");
    } finally { await f.close(); }
  });

  await test("WebUI automation scope freezes drafts across default changes and keeps destructive targets explicit", async () => {
    const f = await fixture();
    try {
      const targets: Array<{ kind: "group"; id: string; name: string }> = [
        { kind: "group", id: "group-a", name: "Group A" },
        { kind: "group", id: "group-b", name: "Group B" },
        { kind: "group", id: "group-c", name: "Group C" },
      ];
      await f.page.evaluate(async ({ storeUrl, contextUrl, targets }) => {
        const { useExm } = await import(storeUrl) as typeof import("../webui/src/store");
        const { operationContext } = await import(contextUrl) as typeof import("../webui/src/operationContext");
        useExm.setState({ groups: targets.map(({ id, name }) => ({ id, name, builtin: false, description: "", createdAt: "" })), activeGroup: "group-a" });
        operationContext.setState({ target: targets[0], directory: targets, status: "ready", error: null, chosen: true });
      }, {
        storeUrl: `${new URL(f.page.url()).origin}/src/store.ts`,
        contextUrl: `${new URL(f.page.url()).origin}/src/operationContext.ts`,
        targets,
      });
      const selectOperationTarget = (target: typeof targets[number]) => f.page.evaluate(async ({ contextUrl, target }) => {
        const { operationContext } = await import(contextUrl) as typeof import("../webui/src/operationContext");
        if (!operationContext.getState().select(target)) throw new Error(`Could not select ${target.kind}:${target.id}`);
      }, { contextUrl: `${new URL(f.page.url()).origin}/src/operationContext.ts`, target });
      f.state.overrides.set("/groups", (_, fulfill) => fulfill({ active: "group-a", groups: targets.map((target) => ({ ...target, builtin: false, createdAt: "" })) }));
      await f.page.evaluate(() => { location.hash = "#/automations"; });
      await f.page.locator(".page-title").filter({ hasText: "自动化" }).waitFor();
      await f.page.getByRole("button", { name: "新建任务" }).click();
      const modal = f.page.locator(".ant-modal:visible").last();
      const groupField = modal.locator(".ant-select").last();
      const selectedGroup = () => groupField.innerText();
      assert.match(await selectedGroup(), /Group A/);
      await f.page.getByLabel("任务名").fill("Frozen target A");
      await f.page.getByLabel(/提示词/).fill("Keep this draft after cancel");
      await f.page.getByPlaceholder("0 9 * * *").fill("0 9 * * *");

      // Changing a default is not leaving this draft and must not discard or reset it.
      await f.page.locator(".operation-target-trigger").dispatchEvent("click");
      const picker = f.page.getByRole("dialog", { name: "当前操作对象", exact: true });
      const nextTarget = picker.locator('[data-target-key="group:group-b"]:enabled');
      await nextTarget.waitFor({ state: "visible" });
      await nextTarget.click();
      assert.equal(await f.page.locator(".operation-target-trigger strong").innerText(), "Group B");
      assert.match(await selectedGroup(), /Group A/, "Selecting B preserves the A snapshot");
      await modal.locator(".ant-modal-footer button").first().click();
      await f.page.getByRole("button", { name: "继续编辑" }).click();
      assert.equal(await f.page.getByLabel("任务名").inputValue(), "Frozen target A");
      assert.equal(await f.page.getByLabel(/提示词/).inputValue(), "Keep this draft after cancel");
      assert.match(await selectedGroup(), /Group A/);
      assert.equal(f.state.requests.some((request) => request.path === "/cron" && request.method === "POST"), false, "canceling the discard confirmation must not write");
      await modal.locator(".ant-modal-footer .ant-btn-primary").click();
      assert.equal(f.state.requests.find((request) => request.path === "/cron" && request.method === "POST")?.body && (f.state.requests.find((request) => request.path === "/cron" && request.method === "POST")!.body as { group?: string }).group, "group-a");

      await selectOperationTarget(targets[1]);
      await f.page.getByRole("button", { name: "新建任务" }).click();
      assert.match(await selectedGroup(), /Group B/);
      await groupField.click();
      await groupField.press("ArrowDown");
      await groupField.press("Enter");
      assert.match(await selectedGroup(), /Group C/);
      assert.match(await selectedGroup(), /Group C/, "the explicit manual override stays in the draft");
      await f.page.getByRole("button", { name: "重置为当前默认" }).click();
      await f.page.getByRole("button", { name: "放弃修改", exact: true }).click();
      assert.match(await selectedGroup(), /Group B/, "reset uses the current scope");

      await groupField.click();
      await groupField.press("ArrowDown");
      await groupField.press("Enter");
      await f.page.getByLabel("任务名").fill("Manual target C");
      await f.page.getByLabel(/提示词/).fill("Explicit group override");
      await f.page.getByPlaceholder("0 9 * * *").fill("0 10 * * *");
      await modal.locator(".ant-modal-footer .ant-btn-primary").click();
      const submittedGroups = f.state.requests.filter((request) => request.path === "/cron" && request.method === "POST").map((request) => (request.body as { group?: string } | null)?.group);
      assert.deepEqual(submittedGroups, ["group-a", "group-c"]);

      await selectOperationTarget(targets[0]);
      f.state.overrides.set("/cron", (route, fulfill) => {
        const target = new URL(route.request().url()).searchParams.get("target");
        const job = target === "group-a" ? { id: "job-a", name: "Frozen target A" }
          : target === "group-b" ? { id: "job-b", name: "Current target B" } : null;
        return fulfill(job ? [{ ...job, prompt: "fixture", kind: "cron", cron: "0 9 * * *", group: target, enabled: true, createdAt: "" }] : []);
      });
      await f.page.getByRole("button", { name: "刷新" }).click();
      const job = f.page.locator("tr").filter({ hasText: "Frozen target A" });
      await job.getByRole("button").last().click();
      await f.page.getByText("确认删除该任务？").waitFor();
      const beforeSwitch = f.state.requests.length;
      await selectOperationTarget(targets[1]);
      await f.page.locator(".ant-popconfirm-buttons .ant-btn-primary").waitFor({ state: "hidden" });
      // A 的确认框会先卸载；等 B 的列表和侧栏候选都真正落地，再退休页面。
      await f.page.locator('.automations-pane tr[data-row-key="job-b"]').getByText("Current target B", { exact: true }).waitFor();
      await eventually(() => f.page.evaluate(async (url) => {
        const { useOperationScope } = await import(url) as typeof import("../webui/src/operationContext");
        const scope = useOperationScope.getState();
        return scope.key === "group:group-b" && scope.hasData && !scope.loading && !scope.error;
      }, `${base}/src/operationContext.ts`), "Group B's session candidates have finished loading");
      const switched = f.state.requests.slice(beforeSwitch);
      for (const path of ["/cron", "/sessions"]) {
        assert.ok(switched.some((r) => r.path === path && r.method === "GET" && r.query.target === "group-b"), `Missing B read: ${path}`);
      }
      assert.equal(await job.count(), 0);
      assert.equal(switched.some((r) => r.method !== "GET"), false);
      assert.equal(f.state.requests.some((request) => request.path === "/cron/job-a" && request.method === "DELETE"), false, "the old object's confirmation must disappear without deleting anything");
    } finally { await f.close(); }
  });

  await test("WebUI operation context retains unavailable targets and refreshes the directory when reopened", async () => {
    const f = await fixture();
    try {
      await f.page.locator('.operation-selector[data-availability="available"]').waitFor();
      f.state.overrides.set("/singles", (_, fulfill) => fulfill({ error: "directory failed" }, 503));
      await f.page.locator(".operation-target-trigger").click();
      const popover = f.page.getByRole("dialog", { name: "当前操作对象", exact: true });
      await popover.getByRole("alert").filter({ hasText: "目录读取失败" }).waitFor();
      assert.equal(await f.page.locator(".operation-target-trigger strong").innerText(), "Fixture Agent");
      f.state.overrides.set("/singles", (_, fulfill) => fulfill({ singles: [] }));
      f.state.overrides.set("/groups", (_, fulfill) => fulfill({ active: "default", groups: [] }));
      await f.page.locator(".operation-target-trigger").click();
      await f.page.locator(".operation-target-trigger").click();
      await popover.getByText("没有可用对象。", { exact: true }).waitFor();
      await popover.getByRole("alert").filter({ hasText: "当前对象已失效，请重新选择。" }).waitFor();
      assert.equal(await f.page.locator(".operation-target-trigger strong").innerText(), "Fixture Agent");
      assert.equal(await popover.getByRole("button").count(), 0, "Removed footer actions must stay absent");
      await popover.getByRole("combobox").fill("unknown");
      await popover.getByText("没有匹配的对象。", { exact: true }).waitFor();
    } finally { await f.close(); }
  });

  for (const viewport of [{ width: 1440, height: 900 }, { width: 390, height: 844 }, { width: 420, height: 480 }]) {
    await test(`WebUI operation context sidebar keyboard and geometry ${viewport.width}x${viewport.height}`, async () => {
      const f = await fixture(false, viewport);
      try {
        const longName = `Default ${"非常长的对象名称".repeat(12)}`;
        f.state.overrides.set("/groups", (_, fulfill) => fulfill({ active: "default", groups: [{ id: "default", name: longName, builtin: true, createdAt: "" }] }));
        if (viewport.width <= 860) await f.page.getByRole("button", { name: "menu", exact: true }).click();
        assert.equal(await f.page.locator(".brand-sub").count(), 0);
        assert.ok((await f.page.locator(".brand").boundingBox())!.height < 50, "Removed subtitle must not leave an empty row");
        const menu = await f.page.locator(".nav-menu").getByRole("menuitem").allTextContents();
        const index = menu.findIndex((item) => item.includes("自动化"));
        assert.ok(index >= 0 && menu[index + 1].includes("记忆图") && menu[index + 2].includes("知识库"), "Three-character navigation items must stay adjacent and ordered");
        const nexusIndex = menu.findIndex((item) => item.includes("智能连结"));
        assert.ok(nexusIndex >= 0 && menu[nexusIndex + 1].includes("模型配置") && menu[nexusIndex + 2].includes("插件扩展"), "Model configuration and plugins must immediately follow Nexus");
        await f.page.locator('.operation-selector[data-availability="available"]').waitFor();
        const trigger = f.page.locator(".operation-target-trigger");
        await trigger.focus(); await trigger.press("Enter");
        const popover = f.page.getByRole("dialog", { name: "当前操作对象", exact: true });
        const search = popover.getByRole("combobox");
        await search.waitFor();
        await search.fill("Default");
        await popover.locator('.operation-option:enabled').first().waitFor();
        await search.press("ArrowDown"); await search.press("Enter");
        await trigger.getByText(longName, { exact: true }).waitFor();
        await trigger.press("Enter");
        await search.waitFor(); await search.press("Escape");
        await eventually(() => trigger.evaluate((element) => element === document.activeElement), "Esc must restore trigger focus");
        await trigger.click(); await search.waitFor();
        const bounds = await popover.boundingBox();
        assert.ok(bounds && bounds.x >= 0 && bounds.y >= 0 && bounds.x + bounds.width <= viewport.width && bounds.y + bounds.height <= viewport.height, `Target picker must fit viewport: ${JSON.stringify(bounds)}`);
        assert.equal(await f.page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
        await screenshot(f.page, `operation-context-${viewport.width}x${viewport.height}`);
        if (viewport.width <= 860) {
          await search.press("Escape");
          await f.page.getByRole("button", { name: "menu", exact: true }).click();
          await f.page.locator(".mobile-operation-target").click();
          await popover.waitFor();
          await search.press("Escape");
        }
      } finally { await f.close(); }
    });
  }

  await test("WebUI stays on its own instance despite a legacy remote address", async () => {
    const f = await fixture();
    try {
      const apiOrigins: string[] = [];
      f.page.on("request", (request) => {
        const url = new URL(request.url());
        if (url.pathname.startsWith("/api/")) apiOrigins.push(url.origin);
      });
      await f.page.evaluate(() => localStorage.setItem("exm.server", "https://legacy-remote.invalid"));
      await f.page.reload({ waitUntil: "domcontentloaded" });
      await f.page.locator(".chat-composer textarea").waitFor();
      assert.ok(apiOrigins.length > 0);
      assert.ok(apiOrigins.every((origin) => origin === base), "WebUI must never send instance credentials to a saved remote address");
      f.state.overrides.set("/auth/verify", (_, fulfill) => fulfill({ ok: false }));
      await f.page.reload({ waitUntil: "domcontentloaded" });
      await f.page.locator(".login-box input[type=password]").waitFor();
      assert.equal(await f.page.locator(".login-remote-toggle").count(), 0);
      assert.equal(await f.page.locator(".login-box input").count(), 1);
    } finally { await f.close(); }
  });
  // Desktop intentionally keeps instance administration out of the coding shell;
  // the WebUI suite remains the owner of model/agent/provider settings coverage.
  for (const desktop of [false]) {
    const client = desktop ? "Desktop" : "WebUI";
    await test(`${client} settings UX preserves multi-section agent drafts and retries failed saves`, async () => {
      const f = await fixture(desktop);
      try {
        const agent = { identifier: "machina", name: "Fixture Agent", description: "Handles product questions", domain: "support", modelRouting: null as ModelRouting | null };
        let prompt = "Follow the project instructions.";
        let persona = "Clear, thoughtful, and precise.";
        let rejectPrompt = true;
        f.state.overrides.set("/singles", (_, fulfill) => fulfill({ singles: [agent] }));
        f.state.overrides.set("/singles/machina", (route, fulfill) => { Object.assign(agent, route.request().postDataJSON()); return fulfill(agent); });
        f.state.overrides.set("/singles/machina/model-routing", (route, fulfill) => {
          if (route.request().method() === "PUT") agent.modelRouting = route.request().postDataJSON() as ModelRouting;
          return fulfill({ ok: true, policies: [] });
        });
        f.state.overrides.set("/singles/machina/prompt", (route, fulfill) => {
          if (route.request().method() === "PUT") {
            if (rejectPrompt) return fulfill({ error: "fixture prompt temporarily unavailable" }, 503);
            prompt = (route.request().postDataJSON() as { prompt: string }).prompt;
          }
          return fulfill({ prompt });
        });
        f.state.overrides.set("/singles/machina/persona", (route, fulfill) => {
          if (route.request().method() === "PUT") persona = (route.request().postDataJSON() as { persona: string }).persona;
          return fulfill({ persona, custom: true });
        });
        f.state.overrides.set("/llm/profiles", (_, fulfill) => fulfill({ active: "test", profiles: [{ ...profile, models: [{ model: "small", vision: false, audio: false, cost: "economy" }] }] }));
        await openSettings(f.page, desktop, "智能体");
        await f.page.locator(".agent-directory-card").filter({ hasText: "Fixture Agent" }).getByRole("button", { name: /配置智能体/ }).click();
        const dialog = f.page.locator(".settings-dialog");
        await dialog.getByRole("textbox", { name: "名称", exact: true }).fill("Product Assistant");
        await settingsSection(f.page, "系统提示词");
        await dialog.getByRole("textbox", { name: "系统提示词", exact: true }).fill("Updated instructions kept between sections.");
        await settingsSection(f.page, "模型与能力");
        await selectRoutingMode(f.page, "default", "手动指定");
        await dialog.getByRole("combobox", { name: "默认对话与任务 模型", exact: true }).click();
        await f.page.locator(".ant-select-dropdown:visible .ant-select-item-option").filter({ hasText: "Fixture / small" }).click();
        await settingsSection(f.page, "基本资料");
        assert.equal(await dialog.getByRole("textbox", { name: "名称", exact: true }).inputValue(), "Product Assistant");
        await dialog.locator(".ant-modal-close").click();
        await f.page.getByRole("button", { name: "继续编辑", exact: true }).click();
        await dialog.getByRole("button", { name: "保存", exact: true }).click();
        await dialog.getByRole("alert").filter({ hasText: "fixture prompt temporarily unavailable" }).waitFor();
        assert.equal(agent.name, "Product Assistant");
        assert.equal(agent.modelRouting?.default?.model, "test/small");
        assert.equal(prompt, "Follow the project instructions.");
        await settingsSection(f.page, "系统提示词");
        assert.equal(await dialog.getByRole("textbox", { name: "系统提示词", exact: true }).inputValue(), "Updated instructions kept between sections.");
        rejectPrompt = false;
        await dialog.getByRole("button", { name: "保存", exact: true }).click();
        await eventually(() => prompt.startsWith("Updated instructions"), "Prompt retry was not saved");
        await eventually(async () => dialog.getByRole("button", { name: "保存", exact: true }).isDisabled(), "Successful save did not clear dirty state");
        assert.equal(f.state.requests.filter((request) => request.path === "/singles/machina" && request.method === "PUT").length, 1, "Retry must not repeat completed sections");
        assert.equal(f.state.requests.filter((request) => request.path === "/singles/machina/model-routing" && request.method === "PUT").length, 1);
        await settingsSection(f.page, "人设与语气");
        await dialog.getByRole("textbox", { name: "人设与语气", exact: true }).fill("Warm and concise.");
        await dialog.getByRole("button", { name: "保存", exact: true }).click();
        await eventually(() => persona === "Warm and concise.", "Persona was not saved");
        await screenshot(f.page, `${desktop ? "desktop" : "webui"}-settings-agent`);
        assert.equal(f.state.requests.filter((request) => request.path === "/target" && request.method === "PUT").length, 0);
      } finally { await f.close(); }
    });
    await test(`${client} model page stays instance-scoped and saves only global capabilities`, async () => {
      const f = await fixture(desktop);
      try {
        f.state.overrides.set("/llm/profiles", (_, fulfill) => fulfill({ active: "test", profiles: [{ ...profile, models: [{ model: "small", purposes: ["speech"], vision: false, audio: true }] }] }));
        let capabilities = { speech: "", transcribe: "", visionRelay: "", embedding: "" };
        f.state.overrides.set("/llm/capabilities", (route, fulfill) => {
          if (route.request().method() === "PUT") capabilities = route.request().postDataJSON() as typeof capabilities;
          return fulfill(capabilities);
        });
        await openSettings(f.page, desktop, "模型");
        assert.equal(await f.page.getByRole("tab", { name: "智能体分配", exact: true }).count(), 0);
        assert.equal(await f.page.locator(".allocation-workspace").count(), 0);
        await f.page.getByRole("tab", { name: "全局能力", exact: true }).click();
        await f.page.getByRole("combobox", { name: "语音合成（TTS）", exact: true }).click();
        await f.page.locator(".ant-select-dropdown:visible .ant-select-item-option").filter({ hasText: "Fixture / small" }).click();
        await f.page.locator(".global-cap-workspace").getByRole("button", { name: "保存", exact: true }).click();
        await eventually(() => capabilities.speech === "test/small", "Global capability did not save");
        assert.equal(f.state.requests.filter((request) => request.path.includes("model-routing") && request.method === "PUT").length, 0);
        await screenshot(f.page, `${desktop ? "desktop" : "webui"}-settings-global-capabilities`);
      } finally { await f.close(); }
    });
    await test(`${client} settings UX preserves key indexes and catalog metadata when editing a provider`, async () => {
      const f = await fixture(desktop);
      try {
        const mask = "***已配置***";
        let saved = { ...profile, apiKey: mask, apiKeys: [mask, mask, mask],
          models: [{ model: "small", vision: true, audio: false, cost: "economy", autoEligible: true, purposes: ["chat"], usageNotes: "Fast everyday tasks", contextWindow: 128000 }] };
        const originalModels = structuredClone(saved.models);
        let posted: { apiKey: string; apiKeys: (string | { keep: number })[]; clearKeys: boolean; models: typeof saved.models } | undefined;
        f.state.overrides.set("/llm/profiles", (route, fulfill) => {
          if (route.request().method() === "POST") {
            posted = route.request().postDataJSON() as typeof posted;
            saved = { ...saved, ...posted, apiKey: mask, apiKeys: [mask, mask] };
            return fulfill({ ok: true, id: "test" });
          }
          return fulfill({ active: "test", profiles: [saved] });
        });
        await openSettings(f.page, desktop, "模型");
        await f.page.locator(".provider-workspace .settings-detail-actions").getByRole("button", { name: "编辑", exact: true }).click();
        let dialog = f.page.locator(".settings-dialog");
        assert.ok(await dialog.getByRole("button", { name: "保存", exact: true }).isDisabled(), "Opening a saved profile must not mark it dirty");
        await dialog.locator(".key-row").nth(2).getByRole("button", { name: "移除这把密钥", exact: true }).click();
        await dialog.getByRole("button", { name: /添加密钥/ }).click();
        await dialog.locator(".key-row").last().getByRole("textbox").fill("fixture-new-key");
        await settingsSection(f.page, "模型清单");
        await dialog.getByRole("textbox", { name: "模型 1", exact: true }).fill("small");
        await settingsSection(f.page, "连接与密钥");
        await dialog.getByRole("button", { name: "保存", exact: true }).click();
        await dialog.waitFor({ state: "hidden" });
        assert.ok(posted);
        assert.equal(posted.apiKey, mask);
        assert.deepEqual(posted.apiKeys, [{ keep: 0 }, "__CLEAR__", { keep: 2 }, "fixture-new-key"]);
        assert.equal(posted.clearKeys, false);
        assert.deepEqual(posted.models, originalModels, "Collapsed metadata must survive edits");
        await f.page.locator(".provider-workspace .settings-detail-actions").getByRole("button", { name: "编辑", exact: true }).click();
        dialog = f.page.locator(".settings-dialog");
        while (await dialog.locator(".key-row").count()) await dialog.locator(".key-row").first().getByRole("button", { name: "移除这把密钥", exact: true }).click();
        await dialog.getByRole("button", { name: "保存", exact: true }).click();
        await dialog.waitFor({ state: "hidden" });
        assert.equal(posted.clearKeys, true);
        await screenshot(f.page, `${desktop ? "desktop" : "webui"}-settings-provider`);
      } finally { await f.close(); }
    });
    await test(`${client} settings UX keeps group defaults and member capabilities in their own scope`, async () => {
      const f = await fixture(desktop);
      try {
        const group = { id: "default", name: "Engineering", builtin: true, primary: "chief", description: "Review and implementation", createdAt: "", workspace: "", selfOptimize: true, modelRouting: null as ModelRouting | null };
        const member = { identifier: "reviewer", name: "Reviewer", description: "Review code changes", domain: "review", tier: "unit", tools: ["read", "grep"], capabilities: [], modelRouting: null as ModelRouting | null };
        const chief = { ...member, identifier: "chief", name: "Lead", description: "Coordinate the engineering group" };
        f.state.overrides.set("/groups", (_, fulfill) => fulfill({ active: "default", groups: [group] }));
        f.state.overrides.set("/groups/default", (route, fulfill) => { Object.assign(group, route.request().postDataJSON()); return fulfill(group); });
        f.state.overrides.set("/groups/default/agents", (_, fulfill) => fulfill([chief, member]));
        f.state.overrides.set("/groups/default/overview", (_, fulfill) => fulfill({ agents: 2, sessions: 3, playbooks: 1, memory: { group: 2, shared: 1 }, agentStats: [] }));
        f.state.overrides.set("/groups/default/workspace", (route, fulfill) => { group.workspace = (route.request().postDataJSON() as { workspace: string }).workspace; return fulfill({ ok: true }); });
        f.state.overrides.set("/groups/default/model-routing", (route, fulfill) => { group.modelRouting = route.request().postDataJSON() as ModelRouting; return fulfill({ ok: true }); });
        f.state.overrides.set("/groups/default/self-optimize", (route, fulfill) => { group.selfOptimize = (route.request().postDataJSON() as { enabled: boolean }).enabled; return fulfill({ ok: true }); });
        f.state.overrides.set("/groups/default/agents/reviewer/model-routing", (route, fulfill) => {
          if (route.request().method() === "PUT") member.modelRouting = route.request().postDataJSON() as ModelRouting;
          return fulfill({ ok: true, policies: [] });
        });
        f.state.overrides.set("/groups/default/agents/reviewer/prompt", (_, fulfill) => fulfill({ prompt: "Review the code carefully." }));
        f.state.overrides.set("/agents/reviewer/persona", (_, fulfill) => fulfill({ persona: "Precise reviewer", custom: true }));
        f.state.overrides.set("/llm/profiles", (_, fulfill) => fulfill({ active: "test", profiles: [{ ...profile, models: [{ model: "small", vision: true, audio: false, cost: "economy" }] }] }));
        await openSettings(f.page, desktop, "智能体");
        await f.page.locator(".group-card").getByRole("button", { name: /组设置/ }).click();
        let dialog = f.page.locator(".settings-dialog");
        await dialog.getByRole("textbox", { name: "组名", exact: true }).fill("Engineering Studio");
        await dialog.getByRole("textbox", { name: "工作区", exact: true }).fill("/fixture/engineering");
        assert.ok(await dialog.getByRole("textbox", { name: "组 ID", exact: true }).isDisabled());
        await settingsSection(f.page, "模型与能力");
        await selectRoutingMode(f.page, "default", "手动指定");
        await dialog.getByRole("combobox", { name: "默认对话与任务 模型", exact: true }).click();
        await f.page.locator(".ant-select-dropdown:visible .ant-select-item-option").filter({ hasText: "Fixture / small" }).click();
        await settingsSection(f.page, "协作与自我优化");
        await dialog.getByRole("switch", { name: "自我优化", exact: true }).click();
        await dialog.getByRole("button", { name: "保存", exact: true }).click();
        await eventually(async () => dialog.getByRole("button", { name: "保存", exact: true }).isDisabled(), "Group save did not finish");
        assert.equal(group.selfOptimize, false); assert.equal(group.workspace, "/fixture/engineering"); assert.equal(group.modelRouting?.default?.model, "test/small");
        await dialog.locator(".ant-modal-close").click();
        await f.page.locator(".group-card").getByRole("button", { name: /管理成员/ }).click();
        await f.page.locator(".group-member-row").filter({ hasText: "Reviewer" }).getByRole("button", { name: /配置智能体/ }).click();
        dialog = f.page.locator(".settings-dialog");
        await settingsSection(f.page, "模型与能力");
        await dialog.getByRole("tab", { name: /多模态与检索/ }).click();
        await selectRoutingMode(f.page, "speech", "关闭此能力");
        await dialog.getByRole("button", { name: "保存", exact: true }).click();
        await eventually(async () => dialog.getByRole("button", { name: "保存", exact: true }).isDisabled(), "Member save did not finish");
        assert.equal(member.modelRouting?.purposes?.speech?.mode, "disabled");
        assert.equal(group.modelRouting?.purposes?.speech, undefined);
        await settingsSection(f.page, "人设与语气");
        assert.ok(await dialog.getByRole("button", { name: /恢复默认/ }).isDisabled(), "Factory persona protection must remain visible");
        assert.equal(f.state.requests.filter((request) => request.path === "/target" && request.method === "PUT").length, 0);
        await screenshot(f.page, `${desktop ? "desktop" : "webui"}-settings-group-member`);
      } finally { await f.close(); }
    });
  }
  await test("WebUI settings UX searches across sections and protects unsaved navigation", async () => {
    const f = await fixture();
    try {
      await openSettings(f.page, false, "高级");
      const search = f.page.getByRole("textbox", { name: "搜索所有设置…", exact: true });
      await search.fill("子个体并发数");
      await f.page.locator(".settings-search-result").filter({ hasText: "子个体并发数" }).click();
      const concurrency = f.page.locator('[data-config-field="maxConcurrency"]').getByRole("spinbutton");
      await concurrency.fill("4");
      f.page.once("dialog", (dialog) => { void dialog.dismiss(); });
       await f.page.locator(".nav-menu").getByText("模型配置", { exact: true }).click();
      assert.ok(f.page.url().endsWith("#/settings"));
      assert.equal(await concurrency.inputValue(), "4");
      await f.page.locator(".settings-savebar-global").getByRole("button", { name: "保存设置", exact: true }).click();
      await f.page.locator(".settings-savebar-global").waitFor({ state: "hidden" });
      const update = f.state.requests.findLast((request) => request.path === "/config" && request.method === "PUT")!.body;
      assert.deepEqual(update, { maxConcurrency: 4 });
       await f.page.locator(".nav-menu").getByText("模型配置", { exact: true }).click();
      await f.page.locator(".provider-workspace").waitFor();
    } finally { await f.close(); }
  });
  await test("WebUI settings directory searches model catalogs and agent profiles", async () => {
    const f = await fixture();
    try {
      const models = [
        { model: "gpt-6.1", vision: true, audio: false, cost: "premium", purposes: ["planning", "coding", "review"], usageNotes: "复杂规划、代码实施与高风险审查", autoEligible: true },
        { model: "gpt-6-mini", vision: true, audio: false, cost: "economy", purposes: ["chat", "summary"], usageNotes: "日常对话、摘要与轻量整理", autoEligible: true },
        { model: "text-embedding-3-small", vision: false, audio: false, cost: "economy", purposes: ["embedding"], usageNotes: "记忆向量与语义检索", autoEligible: false },
      ];
      f.state.overrides.set("/llm/profiles", (_, fulfill) => fulfill({ active: "primary", profiles: [
        { ...profile, id: "primary", name: "OpenAI", baseUrl: "https://api.example.com/v1", apiKey: "***已配置***", model: "gpt-6.1", models },
        { ...profile, id: "local", name: "本地推理", baseUrl: "http://localhost:11434/v1", models: [{ ...models[1], model: "local-model" }] },
      ] }));
      await openSettings(f.page, false, "模型");
      const search = f.page.getByRole("textbox", { name: "搜索提供商或模型…", exact: true });
      await search.fill("gpt-6-mini");
      assert.equal(await f.page.locator(".provider-workspace .settings-object-list button").count(), 1);
      await search.fill("");
      await f.page.locator(".provider-workspace .settings-detail-head h3").getByText("OpenAI", { exact: true }).waitFor();
      await screenshot(f.page, "webui-settings-provider-catalog");
      await f.page.locator(".provider-workspace .settings-detail-actions").getByRole("button", { name: "编辑", exact: true }).click();
      await settingsSection(f.page, "模型清单");
      await f.page.locator(".provider-model-field").first().locator(".ant-collapse-header").click();
      await screenshot(f.page, "webui-settings-model-catalog-editor");
      await f.page.locator(".settings-dialog .ant-modal-close").click();
      f.state.overrides.set("/singles", (_, fulfill) => fulfill({ singles: [
        { identifier: "assistant", name: "工作助理", description: "日常问答、资料整理与内容总结", domain: "general", modelHint: "primary/gpt-6-mini" },
        { identifier: "reviewer", name: "代码审查", description: "审查代码质量、验证改动与分析风险", domain: "review", modelHint: "primary/gpt-6.1" },
      ] }));
      await openSettings(f.page, false, "智能体");
      await f.page.getByRole("textbox", { name: "搜索智能体、组或标识…", exact: true }).fill("审查");
      assert.equal(await f.page.locator(".agent-directory-card").count(), 1);
      await f.page.getByRole("textbox", { name: "搜索智能体、组或标识…", exact: true }).fill("");
      await screenshot(f.page, "webui-settings-agent-directory");
    } finally { await f.close(); }
  });
  for (const viewport of [{ width: 1916, height: 867 }, { width: 1440, height: 900 }]) {
    await test(`WebUI model workspace fills available height and scrolls its catalog ${viewport.width}x${viewport.height}`, async () => {
      const f = await fixture(false, viewport);
      try {
        await f.page.evaluate(async (url) => {
          const { useTheme } = await import(url) as typeof import("../webui/src/theme");
          useTheme.getState().setPreset("minimal");
        }, `${base}/src/theme.ts`);
        let models = [{ model: "small", vision: true, audio: false }];
        f.state.overrides.set("/llm/profiles", (_, fulfill) => fulfill({ active: "test", profiles: [{ ...profile, apiKey: "***已配置***", models }] }));
        await openSettings(f.page, false, "模型");
        await f.page.locator(".provider-model-entry").first().waitFor();
        const geometry = await f.page.evaluate(() => {
          const content = document.querySelector(".app-content")!.getBoundingClientRect();
          const workspace = document.querySelector(".provider-workspace")!.getBoundingClientRect();
          const list = document.querySelector(".provider-workspace .settings-list-panel")!.getBoundingClientRect();
          const detail = document.querySelector(".provider-workspace .settings-detail-panel")!.getBoundingClientRect();
          const footer = document.querySelector(".provider-owner-hint")!.getBoundingClientRect();
          return { bottomGap: content.bottom - workspace.bottom, panelGap: Math.abs(list.bottom - detail.bottom), footerGap: workspace.bottom - footer.bottom };
        });
        assert.ok(geometry.bottomGap >= 0 && geometry.bottomGap <= 16, `Dead space below model workspace: ${JSON.stringify(geometry)}`);
        assert.ok(geometry.panelGap <= 1 && geometry.footerGap <= 20, `Provider panels/actions do not fill their allocated workspace: ${JSON.stringify(geometry)}`);
        await screenshot(f.page, `webui-model-height-${viewport.width}x${viewport.height}`);
        models = Array.from({ length: 40 }, (_, index) => ({ model: `catalog-${index}`, vision: true, audio: false }));
        await f.page.getByRole("button", { name: "刷新", exact: true }).click();
        await f.page.locator(".provider-model-entry").filter({ hasText: "catalog-39" }).waitFor({ state: "attached" });
        const scroll = await f.page.locator(".provider-model-list").evaluate((element) => {
          element.scrollTop = element.scrollHeight;
          const bounds = element.getBoundingClientRect();
          const workspace = element.closest(".provider-workspace")!.getBoundingClientRect();
          return { scrolls: element.scrollHeight > element.clientHeight && element.scrollTop > 0, contained: bounds.bottom <= workspace.bottom, height: element.clientHeight };
        });
        assert.ok(scroll.scrolls && scroll.contained && scroll.height >= 80, `Catalog should scroll inside the workspace: ${JSON.stringify(scroll)}`);
        assert.ok(await f.page.locator(".provider-owner-hint").isVisible());
      } finally { await f.close(); }
    });
  }
  for (const viewport of [{ width: 1440, height: 900 }, { width: 420, height: 820 }, { width: 420, height: 480 }]) {
    await test(`WebUI console keeps every route inside a compact viewport ${viewport.width}x${viewport.height}`, async () => {
      const f = await fixture(false, viewport);
      try {
        f.state.sessions.push(...Array.from({ length: 18 }, (_, index) => makeSession(`layout-${index}`)),
          { ...makeSession("layout-job"), title: "job-layout" });
        f.state.overrides.set("/singles", (_, fulfill) => fulfill({ active: "machina", singles: Array.from({ length: 12 }, (_, index) => ({
          identifier: `agent-${index}`, name: `Fixture Agent ${index}`, description: "Compact layout fixture",
          domain: "test", modelHint: "test/small", modelRouting: null,
        })) }));
        f.state.overrides.set("/groups", (_, fulfill) => fulfill({ active: "default", groups: [{ id: "default", name: "Default", builtin: true, description: "Fixture group" }] }));
        f.state.overrides.set("/llm/profiles", (_, fulfill) => fulfill({ active: "test", mock: true, profiles: [{ ...profile, models: [{ model: "small", vision: true, audio: false, cost: "economy" }] }] }));
        f.state.overrides.set("/memory/md", (_, fulfill) => fulfill({ content: "fixture memory", path: "/fixture/memory.md" }));
        f.state.overrides.set("/memory", (_, fulfill) => fulfill(Array.from({ length: 12 }, (_, index) => ({
          id: `memory-${index}`, kind: index % 2 ? "fact" : "decision", scope: "group", title: `Long fixture memory ${index} — compact display check`,
          body: "A dense but readable memory entry with enough text to verify that content wraps within its table cell instead of widening the console. ".repeat(2),
          tags: ["fixture", "layout"], importance: 0.8, confidence: 0.9, pinned: index === 0, createdAt: "2026-11-18T00:00:00Z", updatedAt: "2026-11-18T00:00:00Z", accessCount: index,
        }))));
        f.state.overrides.set("/memory/stats", (_, fulfill) => fulfill({ memory: { total: 24, pinned: 3, individual: 14, shared: 10, terms: 30, byKind: {}, dbPath: "/fixture/memory.sqlite" }, agentStats: [{ agentId: "fixture-agent-with-a-long-name", runs: 18, done: 13, blocked: 2, failed: 3, avgConfidence: 0.83, updatedAt: "2026-11-18T00:00:00Z" }] }));
        f.state.overrides.set("/knowledge", (_, fulfill) => fulfill({ total: 12, items: Array.from({ length: 8 }, (_, index) => ({
          id: `knowledge-${index}`, title: `Long fixture knowledge item ${index}`, body: "Shared knowledge content that should wrap within a compact list row. ".repeat(2), tags: ["fixture", "reference"], sourceAgent: "fixture-agent-with-a-long-name", hits: 8, createdAt: "2026-11-18T00:00:00Z", updatedAt: "2026-11-18T00:00:00Z",
        })) }));
        f.state.overrides.set("/skills", (_, fulfill) => fulfill(Array.from({ length: 9 }, (_, index) => ({
          id: `skill-${index}`, name: `Long fixture skill ${index}`, description: "A short skill description for checking card density.", triggers: ["review", "verify"], instructions: "Detailed skill steps remain collapsed until requested.\n".repeat(8), agents: [], createdAt: "2026-11-18T00:00:00Z", useCount: 14, successCount: 12,
        }))));
        f.state.overrides.set("/plugins", (_, fulfill) => fulfill({ plugins: Array.from({ length: 8 }, (_, index) => ({ id: `plugin-${index}`, name: `Long fixture plugin ${index}`, version: "1.0.0", description: "A plugin summary that should stay compact in a responsive card grid.", form: "declarative", enabled: true, capabilities: { tools: 2, watch: false, resources: 0, process: false } })) }));
        f.state.overrides.set("/plugins/index", (_, fulfill) => fulfill({ entries: Array.from({ length: 8 }, (_, index) => ({ id: `catalog-${index}`, name: `Catalog fixture ${index}`, version: "1.0.0", description: "Plugin catalog description wraps inside its table cell.", status: "available" })), indexUrl: "fixture" }));
        f.state.overrides.set("/cron", (_, fulfill) => fulfill(Array.from({ length: 8 }, (_, index) => ({ id: `cron-${index}`, name: `Long scheduled task ${index}`, prompt: "Fixture task prompt", kind: "cron", cron: "0 9 * * *", group: "default", enabled: true, createdAt: "2026-11-18T00:00:00Z", nextRunAt: "2026-11-19T09:00:00Z", lastStatus: "done" }))));
        f.state.overrides.set("/audit", (_, fulfill) => fulfill({ items: Array.from({ length: 12 }, (_, index) => ({ id: `audit-${index}`, callId: `call-${index}`, tool: `tool-${index}`, agentId: "fixture-agent-with-a-long-name", ok: index % 4 !== 0, summary: "Fixture audit summary containing enough information to wrap safely on narrow displays.", args: { path: "/fixture/a-very-long-file-name.rs" }, createdAt: "2026-11-18T00:00:00Z", durationMs: 240 })) }));
        f.state.overrides.set("/nexus/links", (_, fulfill) => fulfill({ links: Array.from({ length: 6 }, (_, index) => ({ id: `nexus-${index}`, name: `External connection ${index}`, kind: "custom", command: "external-agent --run", enabled: true })) }));
        f.state.overrides.set("/nexus/graph", (_, fulfill) => fulfill({ nodes: Array.from({ length: 8 }, (_, index) => ({ id: `nexus-${index}`, name: `External agent ${index}`, kind: "custom", enabled: true })), edges: Array.from({ length: 8 }, (_, index) => ({ agentId: `agent-${index}`, agentName: `Long fixture agent name ${index}`, linkId: `nexus-${index}` })) }));
        f.state.overrides.set("/nexus/status", (_, fulfill) => fulfill({ links: [], edges: [] }));
        f.state.overrides.set("/identity/list", (_, fulfill) => fulfill({ identityRequired: true, identities: Array.from({ length: 6 }, (_, index) => ({ id: `identity-${index}`, channel: `channel-${index}`, externalId: `external-id-${index}`, displayName: `Long paired user name ${index}`, role: "member", pairedAt: "2026-11-18T00:00:00Z", note: "fixture" })), codes: Array.from({ length: 6 }, (_, index) => ({ code: `pair-${index}`, note: `Long fixture pairing note ${index}`, platform: "napcat", createdAt: "2026-11-18T00:00:00Z", expiresAtMs: Date.now() + 60_000, expired: false, role: "member" })) }));
        f.state.approvals = Array.from({ length: 8 }, (_, index) => ({ id: `approval-${index}`, sessionId: "a", agentId: `fixture-agent-${index}`, command: `cargo test --package fixture-crate --test a-very-long-test-name-${index} -- --nocapture`, status: "pending" }));
        f.state.overrides.set("/channels", (_, fulfill) => fulfill(Array.from({ length: 5 }, (_, index) => ({ id: `channel-${index}`, type: "napcat", enabled: true, account: `Fixture account ${index}`, group: "default", capability: "chat", createdAt: "2026-11-18T00:00:00Z" }))));
        f.state.overrides.set("/channels/status", (_, fulfill) => fulfill(Object.fromEntries(Array.from({ length: 5 }, (_, index) => [`channel-${index}`, { state: "ok", detail: "Fixture channel online", at: "2026-11-18T00:00:00Z" }]))));
        f.state.overrides.set("/channels/flows", (_, fulfill) => fulfill(Array.from({ length: 8 }, (_, index) => ({ id: `flow-${index}`, channelId: `channel-${index % 5}`, chatKey: `group-${index}`, displayName: `Long external conversation ${index}`, isGroup: true, activeSession: `layout-${index}`, unread: index, lastMessage: "A compact preview of a long fixture conversation.", lastActiveAt: "2026-11-18T00:00:00Z", createdAt: "2026-11-18T00:00:00Z" }))));
        await f.page.evaluate(async (url) => {
          const { useExm } = await import(url) as typeof import("../webui/src/store");
          const current = useExm.getState().config;
          if (current) useExm.setState({ config: { ...current, memory: { ...current.memory, enabled: true } } });
        }, storeUrl(f.page));
        const routes = ["chat", "flows", "tasks", "agent", "nexus", "graph", "automations", "skills", "plugins", "models", "ledger", "memory", "knowledge", "activity", "settings"];
        const contentSelectors: Record<string, string> = {
          chat: ".chat-shell", flows: ".flows-rail .flow-item", tasks: ".flows-rail .flow-item", agent: ".agent-directory-card",
          nexus: ".ant-table", graph: ".graph-empty", automations: ".ant-table-tbody > .ant-table-row",
          skills: ".skill-card", plugins: ".card-grid .ant-card", models: ".provider-model-entry",
          ledger: ".ledger-wrap .ant-card", memory: ".memory-stats", knowledge: ".memory-hits .ant-list-item", activity: ".event-stream", settings: ".cfg-panel",
        };
        for (const route of routes) {
          await f.page.evaluate((next) => { location.hash = `#/${next}`; }, route);
          await f.page.waitForFunction((expected) => document.querySelector(".app-shell")?.getAttribute("data-view") === expected, route);
          await f.page.waitForFunction(() => !document.querySelector(".view-loading"));
          await f.page.locator(contentSelectors[route]).first().waitFor({ state: route === "flows" ? "attached" : "visible", timeout: 10_000 });
          const layout = await f.page.evaluate(() => {
            const shell = document.querySelector<HTMLElement>(".app-shell")!;
            const content = document.querySelector<HTMLElement>(".app-content")!;
            const main = content.getBoundingClientRect();
            return {
              shellOverflow: shell.scrollWidth > innerWidth + 1,
              contentOverflow: content.scrollWidth > content.clientWidth + 1,
              mainOutsideViewport: main.left < -1 || main.right > innerWidth + 1 || main.bottom > innerHeight + 1,
              hiddenByFooter: !!document.querySelector(".telemetry-bar") && getComputedStyle(document.querySelector(".telemetry-bar")!).display !== "none" && main.bottom > document.querySelector(".telemetry-bar")!.getBoundingClientRect().top + 1,
            };
          });
          assert.equal(layout.shellOverflow, false, `${route} overflows shell: ${JSON.stringify(layout)}`);
          assert.equal(layout.contentOverflow, false, `${route} overflows content: ${JSON.stringify(layout)}`);
          assert.equal(layout.mainOutsideViewport, false, `${route} escapes viewport: ${JSON.stringify(layout)}`);
          assert.equal(layout.hiddenByFooter, false, `${route} is obscured by telemetry: ${JSON.stringify(layout)}`);
        }
      } finally { await f.close(); }
    });
  }
  for (const desktop of [false]) for (const viewport of [{ width: 1440, height: 900 }, { width: 420, height: 820 }, { width: 420, height: 480 }]) {
    await test(`${desktop ? "Desktop" : "WebUI"} settings layout keeps fields and save actions reachable ${viewport.width}x${viewport.height}`, async () => {
      const f = await fixture(desktop, viewport);
      try {
        f.state.overrides.set("/llm/profiles", (_, fulfill) => fulfill({ active: "test", profiles: [{ ...profile, apiKey: "***已配置***", models: [{ model: "small", vision: true, audio: false, cost: "economy", autoEligible: true, purposes: ["chat", "coding"], usageNotes: "Fast routine tasks" }] }] }));
        await openSettings(f.page, desktop, "模型");
        await f.page.locator(".provider-workspace .settings-detail-actions").getByRole("button", { name: "编辑", exact: true }).click();
        const dialog = f.page.locator(".settings-dialog");
        for (const section of ["连接与密钥", "模型清单", "客户端伪装", "高级（回退与覆盖）"]) {
          await settingsSection(f.page, section);
          const save = await dialog.getByRole("button", { name: "保存", exact: true }).boundingBox();
          assert.ok(save && save.x >= 0 && save.y >= 0 && save.x + save.width <= viewport.width + 1 && save.y + save.height <= viewport.height + 1, `${section} save action outside viewport: ${JSON.stringify(save)}`);
          const fits = await dialog.evaluate((element) => element.scrollWidth <= element.clientWidth + 1);
          assert.ok(fits, `${section} has horizontal overflow`);
        }
        await settingsSection(f.page, "模型清单");
        const catalogDetails = dialog.locator(".provider-model-field .ant-collapse-header").first();
        await catalogDetails.scrollIntoViewIfNeeded();
        await catalogDetails.click();
        const switches = dialog.locator(".provider-capability-switches .ant-form-item");
        await switches.first().waitFor();
        assert.equal(await switches.count(), 3);
        const heights = await switches.evaluateAll((items) => items.map((item) => item.getBoundingClientRect().height));
        assert.ok(heights.every((height) => height <= 48), `Model capability options remain compact: ${heights.join(", ")}`);
        if (!desktop) assert.ok(!(await f.page.locator(".telemetry-bar").innerText()).includes("MODEL"));
        await settingsSection(f.page, "客户端伪装");
        await dialog.getByTestId("client-identity-preset").click();
        await f.page.locator(".ant-select-dropdown:visible").getByText("Codex CLI", { exact: true }).click();
        await dialog.getByTestId("client-identity-headers").fill('{"x-client-name":"fixture"}');
        await dialog.getByTestId("client-identity-preview-button").scrollIntoViewIfNeeded();
        const content = await dialog.locator(".settings-dialog-content").evaluate((element) => ({ scrollHeight: element.scrollHeight, clientHeight: element.clientHeight, scrollTop: element.scrollTop }));
        assert.ok(content.clientHeight > 50, JSON.stringify(content));
        await screenshot(f.page, `${desktop ? "desktop" : "webui"}-settings-${viewport.width}x${viewport.height}`);
      } finally { await f.close(); }
    });
  }
  for (const desktop of [false]) {
    await test(`${desktop ? "Desktop" : "WebUI"} model rules are configured inside the agent's own settings`, async () => {
      const f = await fixture(desktop);
      try {
        const agent = { identifier: "machina", name: "Fixture Agent", description: "fixture", domain: "test", modelRouting: null as ModelRouting | null };
        const models = [{ model: "small", vision: false, audio: false, purposes: ["chat", "coding"], cost: "economy", autoEligible: true, usageNotes: "Routine coding and summaries" }];
        f.state.overrides.set("/llm/profiles", (_, fulfill) => fulfill({ active: "test", mock: true, profiles: [{ ...profile, models }] }));
        f.state.overrides.set("/singles", (_, fulfill) => fulfill({ active: "machina", singles: [agent] }));
        f.state.overrides.set("/singles/machina/model-routing", (route, fulfill) => {
          if (route.request().method() === "PUT") agent.modelRouting = route.request().postDataJSON() as ModelRouting;
          return fulfill({ ...(route.request().method() === "PUT" ? { ok: true } : {}), policies: [] });
        });
        f.state.overrides.set("/singles/machina/prompt", (_, fulfill) => fulfill({ prompt: "Help the user." }));
        f.state.overrides.set("/singles/machina/persona", (_, fulfill) => fulfill({ persona: "Friendly", custom: false }));
        if (desktop) {
          await f.page.getByRole("button", { name: "设置", exact: true }).click();
          await f.page.getByRole("tab", { name: "智能体", exact: true }).click();
        } else await f.page.evaluate(() => { location.hash = "#/agent"; });
        await f.page.locator(".agent-directory-card").filter({ hasText: "Fixture Agent" }).getByRole("button", { name: /配置智能体/ }).click();
        const dialog = f.page.locator(".settings-dialog");
        await settingsSection(f.page, "模型与能力");
        const defaultRow = dialog.locator('[data-routing-purpose="default"]');
        await defaultRow.locator(".routing-mode").click(); await f.page.getByText("由指挥体分配", { exact: true }).last().click();
        await dialog.getByRole("tab", { name: /多模态与检索/ }).click();
        const speechRow = dialog.locator('[data-routing-purpose="speech"]');
        await speechRow.locator(".routing-mode").click(); await f.page.getByText("关闭此能力", { exact: true }).last().click();
        await dialog.locator(".routing-purpose-tabs .ant-tabs-tab").nth(2).click();
        await dialog.getByRole("textbox", { name: "给指挥体的分配说明", exact: true }).fill("Routine tasks use the economy model.");
        await dialog.getByRole("button", { name: "保存", exact: true }).click();
        await eventually(() => f.state.requests.some((r) => r.path === "/singles/machina/model-routing" && r.method === "PUT"), "Agent allocation was not saved");
        const saved = f.state.requests.findLast((r) => r.path === "/singles/machina/model-routing" && r.method === "PUT")!.body as { default: { mode: string }; purposes: { speech: { mode: string } }; instructions: string };
        assert.equal(saved.default.mode, "auto"); assert.equal(saved.purposes.speech.mode, "disabled"); assert.ok(saved.instructions.includes("economy"));
        assert.equal(f.state.requests.filter((r) => r.path === "/llm/capabilities" && r.method === "PUT").length, 0);
        assert.equal(f.state.requests.filter((r) => r.path === "/target" && r.method === "PUT").length, 0);
        await screenshot(f.page, `${desktop ? "desktop" : "webui"}-agent-owned-model-settings`);
      } finally { await f.close(); }
    });
    await test(`${desktop ? "Desktop" : "WebUI"} client identity saves, reloads, validates and resets`, async () => {
      const f = await fixture(desktop);
      try {
        let saved = { ...profile, clientIdentity: { preset: "default", userAgent: "", headers: {} } as ClientIdentity };
        f.state.overrides.set("/llm/profiles", (route, fulfill) => {
          if (route.request().method() === "POST") {
            saved = { ...saved, ...route.request().postDataJSON() };
            return fulfill({ ok: true, id: profile.id });
          }
          return fulfill({ active: profile.id, mock: true, profiles: [saved] });
        });
        const preview = (body: { clientIdentity: ClientIdentity; apiFormat?: string }): ClientIdentityPreview => ({
          preset: body.clientIdentity.preset, version: body.clientIdentity.version ?? "0.169.0", requestMode: body.clientIdentity.requestMode ?? "native",
          configuredFormat: body.apiFormat ?? "openai", effectiveFormat: body.clientIdentity.requestMode === "headers" ? "openai" : body.clientIdentity.preset === "codex" ? "responses" : "anthropic",
          path: body.clientIdentity.requestMode === "headers" ? "/chat/completions" : body.clientIdentity.preset === "codex" ? "/responses" : "/v1/messages",
          headers: { "user-agent": `${body.clientIdentity.preset === "codex" ? "codex_cli_rs" : "claude-cli"}/${body.clientIdentity.version || "0.169.0"}`, originator: "codex_cli_rs" },
          metadata: body.clientIdentity.preset === "claude-code", nativeCompatible: body.clientIdentity.requestMode !== "headers", upstreamVerified: false,
        });
        f.state.overrides.set("/llm/identity", (route, fulfill) => fulfill(preview(route.request().postDataJSON())));
        f.state.overrides.set("/llm/test", (route, fulfill) => fulfill({ ok: true, status: 200, identity: preview(route.request().postDataJSON()) }));
        if (desktop) {
          await f.page.getByRole("button", { name: "设置", exact: true }).click();
          await f.page.getByRole("tab", { name: "模型", exact: true }).click();
        } else {
          await f.page.evaluate(() => { location.hash = "#/models"; });
        }
        await f.page.locator(".model-card").first().waitFor();
        await f.page.locator(".provider-workspace .settings-detail-actions").getByRole("button", { name: "编辑", exact: true }).click();
        const modal = f.page.locator(".ant-modal:not(.desk-settings)").last();
        await modal.getByText("客户端伪装", { exact: true }).first().click();
        await modal.getByTestId("client-identity-preset").click();
        await f.page.getByText("Claude Code", { exact: true }).last().click();
        await modal.getByTestId("client-identity-version").fill("2.1.326");
        await modal.getByTestId("client-identity-user-agent").fill("fixture-cli/1.2");
        const headers = modal.getByTestId("client-identity-headers");
        await headers.fill('{"Authorization":"forbidden"}');
        await f.page.locator(".ant-modal-footer .ant-btn-primary").last().click();
        await modal.getByText(/请输入最多 32 项的 JSON 对象/).waitFor();
        assert.equal(f.state.requests.filter((r) => r.path === "/llm/profiles" && r.method === "POST").length, 0);
        await headers.fill('{"x-client-name":"fixture","version":"2.1.326","X-OpenRouter-Title":"Fixture"}');
        await f.page.locator(".ant-modal-footer .ant-btn-primary").last().click();
        await eventually(() => saved.clientIdentity.preset === "claude-code", "Client identity was not saved");
        assert.deepEqual(saved.clientIdentity, { preset: "claude-code", version: "2.1.326", requestMode: "native", userAgent: "fixture-cli/1.2", headers: { "x-client-name": "fixture", version: "2.1.326", "X-OpenRouter-Title": "Fixture" } });
        await modal.waitFor({ state: "hidden" });
        await f.page.locator(".provider-workspace .settings-detail-actions").getByRole("button", { name: "编辑", exact: true }).click();
        await modal.getByText("客户端伪装", { exact: true }).first().click();
        assert.equal(await modal.getByTestId("client-identity-user-agent").inputValue(), "fixture-cli/1.2");
        assert.ok((await headers.inputValue()).includes("x-client-name"));
        assert.equal(await modal.getByTestId("client-identity-version").inputValue(), "2.1.326");
        await modal.getByTestId("client-identity-preset").click();
        await f.page.getByText("Codex CLI", { exact: true }).last().click();
        assert.equal(await modal.getByTestId("client-identity-user-agent").inputValue(), "");
        assert.equal(await headers.inputValue(), "");
        assert.equal(await modal.getByTestId("client-identity-version").inputValue(), "");
        await modal.getByTestId("client-identity-version").fill("0.169.0");
        await modal.getByTestId("client-identity-preview-button").click();
        await modal.getByTestId("client-identity-preview").getByText("/responses", { exact: true }).waitFor();
        const previewText = await modal.getByTestId("client-identity-preview").textContent();
        assert.ok(previewText?.includes("codex_cli_rs/0.169.0"), JSON.stringify({previewText, request: f.state.requests.findLast((r) => r.path === "/llm/identity")}));
        await modal.getByTestId("client-identity-version").fill("0.170.0");
        await modal.getByTestId("client-identity-preview").waitFor({ state: "hidden" });
        await modal.getByTestId("client-identity-test-button").click();
        await modal.getByTestId("client-identity-preview").getByText("/responses", { exact: true }).waitFor();
        const tested = f.state.requests.findLast((r) => r.path === "/llm/test")!.body as { id: string; clientIdentity: ClientIdentity };
        assert.equal(tested.id, "test"); assert.equal(tested.clientIdentity.version, "0.170.0");
        assert.equal(saved.clientIdentity.preset, "claude-code", "Draft probes must not save changes");
        await modal.getByTestId("client-identity-mode").click();
        await f.page.getByText("仅覆盖请求头", { exact: true }).last().click();
        await modal.getByTestId("client-identity-preview-button").click();
        await modal.getByTestId("client-identity-preview").getByText("/chat/completions", { exact: true }).waitFor();
        assert.ok((await modal.getByTestId("client-identity-preview").innerText()).includes("当前协议与所选客户端不同"));
        await screenshot(f.page, `${desktop ? "desktop" : "webui"}-client-identity`);
        await modal.getByRole("button", { name: "恢复默认身份", exact: true }).click();
        await f.page.locator(".ant-modal-footer .ant-btn-primary").last().click();
        await eventually(() => saved.clientIdentity.preset === "default", "Client identity was not disabled");
        assert.deepEqual(saved.clientIdentity, { preset: "default" });
      } catch (error) {
        await screenshot(f.page, `${desktop ? "desktop" : "webui"}-client-identity-failure`);
        if (screenshotDir) await fs.writeFile(path.join(screenshotDir, `${desktop ? "desktop" : "webui"}-client-identity-failure.txt`), await f.page.locator("body").innerText());
        throw error;
      } finally { await f.close(); }
    });
  }
  await test("WebUI rejected send retains editable text and images", async () => {
    const f = await fixture();
    try {
      f.state.chat = (_, fulfill) => fulfill({ error: "fixture rejection" }, 400);
      const input = f.page.locator(".chat-composer textarea");
      await input.fill("retry this");
      await f.page.locator('.chat-composer input[type="file"]').setInputFiles({ name: "test.png", mimeType: "image/png", buffer: png });
      await f.page.locator(".composer-send").click();
      await f.page.waitForFunction(() => document.body.textContent?.includes("fixture rejection"));
      assert.equal(await input.inputValue(), "retry this");
      assert.equal(await f.page.locator(".attach-thumb").count(), 1);
      const state = await webState(f.page); assert.equal(state.running, false); assert.equal(state.messages.length, 0);
    } finally { await f.close(); }
  });
  await test("WebUI pending send preserves a newer draft", async () => {
    const f = await fixture();
    try {
      let finish!: () => void;
      f.state.chat = async (_, fulfill) => { await new Promise<void>((resolve) => { finish = resolve; }); await fulfill({ accepted: true }, 202); };
      const input = f.page.locator(".chat-composer textarea"); await input.fill("first"); await f.page.locator(".composer-send").click(); await input.fill("next draft"); await eventually(() => Boolean(finish), "Chat request did not start"); finish();
      await f.page.waitForFunction(() => document.querySelector<HTMLTextAreaElement>(".chat-composer textarea")?.value === "next draft");
      assert.equal(f.state.requests.filter((r) => r.path.endsWith("/chat")).length, 1);
    } finally { await f.close(); }
  });
  await test("Desktop opens a project, edits and saves a file", async () => {
    const f = await fixture(true);
    try {
      await f.page.getByRole("button", { name: "查看代码", exact: true }).click();
      await f.page.getByText("main.rs").click();
      await f.page.waitForSelector(".cm-content");
      await f.page.locator(".cm-content").click(); await f.page.keyboard.press("Control+End"); await f.page.keyboard.type("// changed");
      await f.page.getByRole("button", { name: "保存文件", exact: true }).click();
      await eventually(() => f.state.saved.includes("// changed"), "Editor save did not reach API");
      await screenshot(f.page, "desktop-editor");
    } finally { await f.close(); }
  });
  await test("Desktop Git discard creates an approval without executing it", async () => {
    const f = await fixture(true);
    try {
      await f.page.getByRole("button", { name: "查看变更", exact: true }).click();
      await f.page.locator(".desk-change summary").click();
      await f.page.getByRole("button", { name: "丢弃修改", exact: true }).click();
      await f.page.getByRole("button", { name: "创建审批" }).click();
      await eventually(() => f.state.requests.some((r) => r.path === "/git/op"), "Git action was not sent");
      const operation = f.state.requests.filter((r) => r.path === "/git/op"); assert.equal(operation.length, 1);
    } finally { await f.close(); }
  });
  for (const desktop of [false, true]) {
    const name = desktop ? "Desktop" : "WebUI";
    await test(`${name} isolates drafts and attachments between sessions`, async () => {
      const f = await fixture(desktop);
      try {
        const input = f.page.locator(inputSelector(desktop));
        await input.fill("draft A"); await f.page.locator(fileSelector(desktop)).setInputFiles({ name: "a.png", mimeType: "image/png", buffer: png });
        await f.page.waitForSelector(".attach-thumb");
        await selectSession(f.page, "b");
        assert.equal(await input.inputValue(), ""); assert.equal(await f.page.locator(".attach-thumb").count(), 0);
        await input.fill("draft B"); await selectSession(f.page, "a");
        await eventually(async () => await input.inputValue() === "draft A", "Session A draft was not restored");
        assert.equal(await f.page.locator(".attach-thumb").count(), 1);
        await selectSession(f.page, "b"); assert.equal(await input.inputValue(), "draft B");
      } finally { await f.close(); }
    });
    await test(`${name} restores running direct chat without graph nodes and stops it`, async () => {
      const f = await fixture(desktop);
      try {
        f.state.sessions[1].running = true; await selectSession(f.page, "b");
        await f.page.locator(stop(desktop)).waitFor({ state: "visible" });
        await f.page.locator(stop(desktop)).click();
        if (!desktop) await f.page.locator(".ant-popconfirm-buttons .ant-btn-primary").click();
        await eventually(() => f.state.requests.some((request) => request.path === "/sessions/b/stop"), "Stop request missing");
        f.emit("unit.finished", { direct: true, agentId: "machina" }, "b");
        await f.page.locator(stop(desktop)).waitFor({ state: "detached" });
      } finally { await f.close(); }
    });
    await test(`${name} old message requests cannot replace the selected session`, async () => {
      const f = await fixture(desktop);
      let release!: () => void;
      try {
        const held = new Promise<void>((resolve) => { release = resolve; }); let entered = 0;
        f.state.overrides.set("/sessions/b/messages", async (_, fulfill) => { entered += 1; await held; await fulfill([message("b", "stale B result")]); });
        const pending = selectSession(f.page, "b");
        await eventually(() => entered > 0, "Delayed request did not start");
        f.state.messages.a = [message("a", "latest A result")]; await selectSession(f.page, "a"); release(); await pending;
        const current = await webState(f.page); assert.equal(current.sessionId, "a"); assert.equal(current.messages[0].statements[0].text, "latest A result");
      } finally { release?.(); await f.close(); }
    });
    if (!desktop) await test(`${name} stale approval refresh cannot resurrect a resolved request`, async () => {
      const f = await fixture(desktop);
      let release!: () => void;
      try {
        const held = new Promise<void>((resolve) => { release = resolve; });
        let intercepted = false;
        f.state.overrides.set("/approvals", async (_, fulfill) => {
          intercepted = true; f.state.overrides.delete("/approvals");
          await held; await fulfill([{ id: "late", sessionId: "a", agentId: "agent", command: "echo stale" }]);
        });
        const pending = f.page.evaluate(async (url) => { const { useExm } = await import(url) as typeof import("../webui/src/store"); await useExm.getState().refreshPendingApprovals(); }, storeUrl(f.page));
        await eventually(() => intercepted, "Approval request did not start");
        f.emit("approval.required", { approvalId: "late", agentId: "agent", command: "echo stale" }); await f.page.waitForSelector(".approval-card");
        f.state.overrides.delete("/approvals"); f.emit("approval.resolved", { approvalId: "late" });
        await f.page.waitForSelector(".approval-card", { state: "detached" }); release(); await pending;
        assert.equal((await webState(f.page)).approvals.length, 0);
      } finally { release?.(); await f.close(); }
    });
    await test(`${name} restores missed messages and clears resolved approvals`, async () => {
      const f = await fixture(desktop);
      try {
        f.state.approvals = [{ id: "ap", sessionId: "a", agentId: "agent", command: "echo pending" }];
        f.emit("approval.required", { approvalId: "ap", agentId: "agent", command: "echo pending" });
        await f.page.waitForSelector(".approval-card");
        f.state.messages.a = [message("a", "completed while disconnected")]; f.state.approvals = [];
        await f.state.sockets.at(-1)!.close({ code: 1012, reason: "fixture restart" });
        await f.page.waitForFunction(() => document.body.textContent?.includes("completed while disconnected"));
        await f.page.waitForSelector(".approval-card", { state: "detached" });
      } finally { await f.close(); }
    });
    await test(`${name} heartbeat replaces a silent socket`, async () => {
      const f = await fixture(desktop, undefined, true);
      try {
        const before = f.state.sockets.length;
        for (let i = 0; i < 3; i += 1) { const pings = f.state.pings; await f.page.clock.runFor(21_000); await eventually(() => f.state.pings > pings, "Ping not sent"); await new Promise((resolve) => setTimeout(resolve, 50)); }
        assert.equal(f.state.sockets.length, before);
        f.state.pong = false; await f.page.clock.runFor(61_000);
        await eventually(() => f.state.sockets.length > before, "Silent socket not replaced");
      } finally { await f.close(); }
    });
  }
  await test("WebUI file mention is visible above the narrow composer", async () => {
    const f = await fixture(false, { width: 420, height: 820 });
    try {
      f.state.overrides.set("/workbench/tree", (_, fulfill) => fulfill({ root: "/fixture", nodes: [{ path: "src/main.rs", type: "file", name: "main.rs" }] }));
      const input = f.page.locator(".chat-composer textarea"); await input.fill("read @src"); await f.page.locator(".mention-pop-item.on").click();
      assert.equal(await input.inputValue(), "read src/main.rs ");
    } finally { await f.close(); }
  });
  await test("Desktop rejected sends preserve text and image attachments", async () => {
    const f = await fixture(true);
    try {
      f.state.chat = (_, fulfill) => fulfill({ error: "desktop rejection" }, 400);
      await f.page.locator("#input").fill("retry desktop"); await f.page.locator("#file-pick").setInputFiles({ name: "a.png", mimeType: "image/png", buffer: png });
      await f.page.waitForSelector(".attach-thumb"); await f.page.locator("#btn-send").click();
      await eventually(async () => !(await webState(f.page)).running, "Rejected send remained running");
      assert.equal(await f.page.locator("#input").inputValue(), "retry desktop"); assert.equal(await f.page.locator(".attach-thumb").count(), 1);
    } finally { await f.close(); }
  });
  await test("Desktop pending send preserves a newer draft and prevents duplicate requests", async () => {
    const f = await fixture(true); let release!: () => void;
    try {
      f.state.chat = async (_, fulfill) => { await new Promise<void>((resolve) => { release = resolve; }); await fulfill({ accepted: true }, 202); };
      await f.page.locator("#input").fill("first"); await f.page.locator("#btn-send").click();
      await eventually(() => Boolean(release), "Chat request did not start"); await f.page.locator("#input").fill("next draft"); await f.page.locator("#input").press("Enter");
      assert.equal(f.state.requests.filter((request) => request.path.endsWith("/chat")).length, 1); release();
      await eventually(async () => (await webState(f.page)).drafts.a === "next draft", "New draft lost");
      assert.equal(await f.page.locator("#input").inputValue(), "next draft");
    } finally { release?.(); await f.close(); }
  });
  await test("Desktop code navigation retains unsent images and text", async () => {
    const f = await fixture(true);
    try {
      await f.page.locator("#input").fill("unsent task"); await f.page.locator("#file-pick").setInputFiles({ name: "a.png", mimeType: "image/png", buffer: png }); await f.page.waitForSelector(".attach-thumb");
      await f.page.getByRole("button", { name: "查看代码", exact: true }).click(); await f.page.getByRole("button", { name: "查看对话", exact: true }).click();
      assert.equal(await f.page.locator("#input").inputValue(), "unsent task"); assert.equal(await f.page.locator(".attach-thumb").count(), 1);
    } finally { await f.close(); }
  });
  await test("Desktop save conflict retains local edits until an explicit reload", async () => {
    const f = await fixture(true);
    try {
      await f.page.getByRole("button", { name: "查看代码", exact: true }).click(); await f.page.getByText("main.rs", { exact: true }).click();
      await f.page.locator(".cm-content").click(); await f.page.keyboard.press("Control+End"); await f.page.keyboard.type("// local edit");
      f.state.overrides.set("/fs/file", (route, fulfill) => route.request().method() === "PUT" ? fulfill({ error: "文件已被其他操作修改" }, 409) : fulfill({ path: "src/main.rs", content: "// external edit", size: 16, binary: false, truncated: false }));
      await f.page.getByRole("button", { name: "保存文件", exact: true }).click(); await f.page.getByText("文件已被其他操作修改", { exact: false }).waitFor();
      assert.ok((await f.page.locator(".cm-content").innerText()).includes("// local edit"));
      await f.page.getByRole("button", { name: "重新加载文件", exact: true }).click(); await f.page.getByRole("button", { name: "继续编辑", exact: true }).click();
      assert.ok((await f.page.locator(".cm-content").innerText()).includes("// local edit"));
      await f.page.getByRole("button", { name: "重新加载文件", exact: true }).click(); await f.page.getByRole("button", { name: "丢弃修改", exact: true }).click();
      await eventually(async () => (await f.page.locator(".cm-content").innerText()).includes("// external edit"), "External file not loaded");
    } finally { await f.close(); }
  });
  await test("Desktop keeps project conversations and drafts isolated while switching tabs", async () => {
    const f = await fixture(true);
    try {
      const input = f.page.locator("#input");
      await input.fill("draft in project one");
      await f.page.getByRole("button", { name: "项目与连接", exact: true }).click();
      const dialog = f.page.getByRole("dialog", { name: "项目与连接" });
      await dialog.getByRole("textbox", { name: "项目名称" }).fill("Project Two");
      await dialog.getByRole("textbox", { name: "项目目录" }).fill("/fixture/second");
      await dialog.getByRole("button", { name: "打开项目", exact: true }).click();
      await f.page.locator("#input").waitFor({ state: "visible" });
      const second = f.page.locator("#input");
      await eventually(async () => await f.page.locator(".desk-project-tabs").getByRole("button", { name: /Project Two/ }).count() === 1,
        `Second project tab did not appear: ${await f.page.locator("body").innerText()}`);
      await second.fill("draft in project two");
      const secondList = f.state.requests.findLast((request) => request.path === "/sessions" && request.method === "GET" && request.workspace === encodeURIComponent("/fixture/second"));
      assert.ok(secondList, `Project Two did not query its scoped session list: ${JSON.stringify(f.state.requests.filter((request) => request.path === "/sessions" && request.method === "GET"))}`);
      const secondCreate = f.state.requests.find((request) => request.path === "/sessions" && request.method === "POST" && (request.body as { workspace?: string } | null)?.workspace === "/fixture/second");
      assert.ok(secondCreate, "Project Two's new session did not persist its project directory");
      await f.page.locator(".desk-project-tabs").getByRole("button", { name: /project$/i }).click();
      await eventually(async () => (await f.page.locator("#input").inputValue()) === "draft in project one", "Project One draft changed after switching");
      await f.page.locator(".desk-project-tabs").getByRole("button", { name: /Project Two/ }).click();
      await eventually(async () => (await f.page.locator("#input").inputValue()) === "draft in project two", "Project Two draft changed after switching");
    } finally { await f.close(); }
  });
  await test("Desktop preserves unsaved editor changes when switching projects", async () => {
    const f = await fixture(true);
    try {
      await f.page.getByRole("button", { name: "查看代码", exact: true }).click();
      await f.page.getByText("main.rs", { exact: true }).click();
      await f.page.waitForSelector(".cm-content");
      await f.page.locator(".cm-content").click();
      await f.page.keyboard.press("Control+End");
      await f.page.keyboard.type("// unsaved project-one edit");
      await f.page.locator(".desk-editor header").getByText("src/main.rs · 未保存", { exact: true }).waitFor();

      await f.page.getByRole("button", { name: "项目与连接", exact: true }).click();
      const dialog = f.page.getByRole("dialog", { name: "项目与连接" });
      await dialog.getByRole("textbox", { name: "项目名称" }).fill("Project Two");
      await dialog.getByRole("textbox", { name: "项目目录" }).fill("/fixture/second");
      await dialog.getByRole("button", { name: "打开项目", exact: true }).click();

      const projects = f.page.locator(".desk-project-tabs");
      await projects.getByRole("button", { name: "Project Two", exact: true }).waitFor();
      await projects.getByRole("button", { name: "project", exact: true }).click();
      await f.page.locator(".cm-content").getByText("// unsaved project-one edit", { exact: true }).waitFor();
      await f.page.locator(".desk-editor header").getByText("src/main.rs · 未保存", { exact: true }).waitFor();
      assert.equal(f.state.requests.filter((request) => request.path === "/fs/file" && request.method === "PUT").length, 0);
    } finally { await f.close(); }
  });
  await test("Desktop collaboration routes selected work, recovers a rejected send and uses the member approval scope", async () => {
    const f = await fixture(true);
    try {
      const home = "/fixture/project", second = "/fixture/second";
      const updatedAt = "2026-11-19T00:00:00Z";
      const room: CollaborationRoom = { id: "mixed", title: "Release coordination", workspace: home, updatedAt, members: [
        { sessionId: "solo-alpha", target: "single:machina", label: "Fixture Agent", workspace: home },
        { sessionId: "group-beta", target: "default", label: "Default", workspace: second },
      ] };
      let created = false;
      let attempts = 0;
      const snapshot: CollaborationPage = { room, turns: [], activeTurnId: null, approvals: [], nextBefore: null };
      f.state.overrides.set("/health", (_, fulfill) => fulfill({ ok: true, features: ["session-workspace-v1", "collaboration-v1"] }));
      f.state.overrides.set("/collaborations", (route, fulfill) => {
        if (route.request().method() === "POST") {
          created = true;
          return fulfill(room, 201);
        }
        return fulfill(created && route.request().headers()["x-exm-workspace"] === encodeURIComponent(home) ? [room] : []);
      });
      f.state.overrides.set("/collaborations/mixed", (_, fulfill) => fulfill(snapshot));
      f.state.overrides.set("/collaborations/mixed/turns", (route, fulfill) => {
        if (++attempts === 1) return fulfill({ error: "temporary interruption" }, 503);
        const body = route.request().postDataJSON() as CollaborationTurnInput;
        snapshot.activeTurnId = body.requestId;
        snapshot.turns = [{ id: body.requestId, text: body.text, createdAt: updatedAt, deliveries: [
          { ...body.recipients[0], status: "done", messages: [message("solo-alpha", "Alpha result")] },
          { ...body.recipients[1], status: "running" },
        ] }];
        snapshot.approvals = [{ memberSessionId: "group-beta", id: "beta-approval", agentId: "unit", command: "echo review" }];
        f.state.overrides.set(`/collaborations/mixed/turns/${body.requestId}/stop`, (_, stopped) => {
          snapshot.turns[0].deliveries[1].status = "stopped"; snapshot.activeTurnId = null;
          return stopped({ stopped: 1 });
        });
        return fulfill({ id: body.requestId }, 202);
      });
      f.state.overrides.set("/approvals/beta-approval/approve", (_, fulfill) => {
        snapshot.approvals = [];
        return fulfill({ id: "beta-approval", status: "executed" });
      });

      await f.page.getByRole("button", { name: "项目与连接", exact: true }).click();
      const projectDialog = f.page.getByRole("dialog", { name: "项目与连接" });
      await projectDialog.getByRole("textbox", { name: "项目名称" }).fill("Project Two");
      await projectDialog.getByRole("textbox", { name: "项目目录" }).fill(second);
      await projectDialog.getByRole("button", { name: "打开项目", exact: true }).click();
      const projects = f.page.getByRole("navigation", { name: "项目切换" });
      await projects.getByRole("button", { name: "Project Two", exact: true }).waitFor();
      await projects.getByRole("button", { name: "project", exact: true }).click();
      await f.page.getByRole("button", { name: "协作群聊", exact: true }).click();
      await f.page.getByRole("button", { name: "新建协作群聊", exact: true }).click();
      const dialog = f.page.getByRole("dialog", { name: "新建协作群聊" });
      await dialog.getByRole("textbox", { name: "群聊名称" }).fill(room.title);
      await dialog.getByRole("combobox", { name: "成员 1 对象" }).click();
      await f.page.getByText("智能体 · Fixture Agent（machina）", { exact: true }).last().click();
      await dialog.getByRole("combobox", { name: "成员 2 对象" }).click();
      await f.page.getByText("组 · Default（default）", { exact: true }).last().click();
      await dialog.getByRole("button", { name: "创建群聊", exact: true }).click();
      const collab = f.page.getByRole("region", { name: "项目协作群聊" });
      const input = collab.getByRole("textbox", { name: "群聊消息" });
      const send = collab.getByRole("button", { name: "发送给所选成员" });
      await input.fill("Prepare release");
      assert.ok(await send.isDisabled(), "No default broadcast");
      await collab.getByRole("checkbox", { name: /Fixture Agent/ }).check();
      await collab.getByRole("checkbox", { name: /Project Two.*Default/ }).check();
      await collab.getByRole("textbox", { name: /Fixture Agent 的分工/ }).fill("check docs");
      await collab.getByRole("textbox", { name: /Default 的分工/ }).fill("verify tests");
      await send.click();
      await f.page.getByText(/temporary interruption/).waitFor();
      assert.equal(await input.inputValue(), "Prepare release");
      await send.click();
      await collab.getByText("Alpha result", { exact: true }).waitFor();
      const creation = f.state.requests.find((request) => request.path === "/collaborations" && request.method === "POST")!;
      assert.equal(creation.workspace, encodeURIComponent(home));
      assert.deepEqual(creation.body, { title: room.title, members: [{ workspace: home, target: "single:machina" }, { workspace: second, target: "default" }] });
      const sends = f.state.requests.filter((request) => request.path === "/collaborations/mixed/turns");
      assert.equal(sends.length, 2);
      assert.deepEqual(sends[0].body, sends[1].body, "Retry must keep the same request ID and payload");
      assert.deepEqual((sends[0].body as CollaborationTurnInput).recipients, [{ sessionId: "solo-alpha", instruction: "check docs" }, { sessionId: "group-beta", instruction: "verify tests" }]);
      await collab.getByRole("button", { name: "批准一次", exact: true }).click();
      assert.equal(f.state.requests.find((request) => request.path === "/approvals/beta-approval/approve")?.workspace, encodeURIComponent(second));
      await collab.getByRole("button", { name: /停止 Project Two/ }).click();
      await collab.getByText("已停止", { exact: true }).waitFor();
      const cancelled = f.state.requests.find((request) => request.path.startsWith("/collaborations/mixed/turns/") && request.path.endsWith("/stop"));
      assert.deepEqual(cancelled?.body, { sessionId: "group-beta" });
      await collab.getByRole("button", { name: "引用到草稿", exact: true }).click();
      assert.ok((await input.inputValue()).includes("> Alpha result"));
      assert.ok(await send.isDisabled());
      await projects.getByRole("button", { name: "Project Two", exact: true }).click();
      await projects.getByRole("button", { name: "project", exact: true }).click();
      assert.ok((await input.inputValue()).includes("> Alpha result"));
      assert.ok(!f.state.requests.some((request) => request.method === "PUT" && ["/target", "/workspace"].includes(request.path)));
      await screenshot(f.page, "desktop-collaboration");
    } finally { await f.close(); }
  });
  await test("Desktop collaboration leaves ordinary chat usable on an old gateway", async () => {
    const f = await fixture(true);
    try {
      await f.page.getByRole("button", { name: "协作群聊", exact: true }).click();
      await f.page.getByText("该网关不支持协作群聊", { exact: true }).waitFor();
      assert.ok(!f.state.requests.some((request) => request.path.startsWith("/collaborations")));
      await f.page.getByRole("button", { name: "对话", exact: true }).click();
      await f.page.locator("#input").fill("old gateway remains usable");
      assert.ok(await f.page.locator("#btn-send").isEnabled());
    } finally { await f.close(); }
  });
  await test("Desktop cross-session approvals navigate to their source", async () => {
    const f = await fixture(true);
    try {
      f.state.approvals = [{ id: "cross", sessionId: "b", agentId: "agent", command: "echo cross" }];
      f.emit("approval.required", { approvalId: "cross", agentId: "agent", command: "echo cross" }, "b");
      await eventually(async () => (await webState(f.page)).approvals.some((item) => item.approvalId === "cross"), "The server-filtered pending list contains B without rendering it in A");
      assert.equal(await f.page.locator('[data-approval-id="cross"]').count(), 0, "No cross-session inline decision is exposed in A");
      await f.page.evaluate(() => window.dispatchEvent(new Event("exm:tray-approvals", { cancelable: true })));
      await eventually(async () => (await webState(f.page)).sessionId === "b", "Explicit pending navigation selects the source session first");
      assert.deepEqual(nonAuthenticationWrites(f.state.requests), [], "Source navigation must not decide the pending approval");
      await f.page.getByRole("button", { name: "批准", exact: true }).click(); await f.page.waitForSelector(".approval-card", { state: "detached" });
    } finally { await f.close(); }
  });
  for (const viewport of [{ width: 1440, height: 900 }, { width: 420, height: 820 }, { width: 420, height: 480 }, { width: 680, height: 420 }]) {
    await test(`Desktop composer and session navigation fit ${viewport.width}x${viewport.height}`, async () => {
      const f = await fixture(true, viewport);
      try {
        await f.page.locator("#input").fill("compact task");
        const box = await f.page.locator("#btn-send").boundingBox(); assert.ok(box && box.x >= 0 && box.y >= 0 && box.x + box.width <= viewport.width + 1 && box.y + box.height <= viewport.height + 1);
        if (viewport.width >= 960) await f.page.getByRole("button", { name: "隐藏会话", exact: true }).click();
        await f.page.getByRole("button", { name: "显示会话", exact: true }).click();
        await f.page.locator(".desk-session-select").filter({ hasText: "Conversation b" }).click();
        await eventually(async () => (await webState(f.page)).sessionId === "b", "Session navigation did not finish");
        await screenshot(f.page, `desktop-${viewport.width}x${viewport.height}`);
      } finally { await f.close(); }
    });
  }
  for (const desktop of [false, true]) {
    await test(`${desktop ? "Desktop" : "WebUI"} file mention keyboard selection never sends the task`, async () => {
      const f = await fixture(desktop);
      try {
        f.state.overrides.set("/workbench/tree", (_, fulfill) => fulfill({ root: "/fixture", nodes: [{ path: "src/main.rs", type: "file", name: "main.rs" }] }));
        const input = f.page.locator(inputSelector(desktop)); await input.fill("read @src"); await f.page.locator(".mention-pop-item.on").waitFor(); await input.press("Enter");
        assert.equal(await input.inputValue(), "read src/main.rs "); assert.equal(f.state.requests.filter((request) => request.path.endsWith("/chat")).length, 0);
      } finally { await f.close(); }
    });
    await test(`${desktop ? "Desktop" : "WebUI"} streaming follows the bottom and preserves manual reading`, async () => {
      const f = await fixture(desktop);
      try {
        f.emit("orchestrator.token", { delta: "Long output\n\n".repeat(100) });
        const stream = f.page.locator(".chat-scroll");
        await eventually(async () => stream.evaluate((element) => element.scrollHeight - element.scrollTop - element.clientHeight < 100), "Streaming did not follow the bottom");
        await stream.evaluate((element) => { element.scrollTop = 0; element.dispatchEvent(new Event("scroll")); });
        f.emit("orchestrator.token", { delta: "more output\n\n".repeat(40) });
        await eventually(async () => (await webState(f.page)).liveOrch.includes("more output"), "Incremental output missing");
        assert.ok(await stream.evaluate((element) => element.scrollTop < 100));
      } finally { await f.close(); }
    });
    await test(`${desktop ? "Desktop" : "WebUI"} empty file mentions are cached and email addresses do not open the picker`, async () => {
      const f = await fixture(desktop);
      try {
        const input = f.page.locator(inputSelector(desktop)); await input.fill("email@example.com");
        assert.equal(await f.page.locator(".mention-pop").count(), 0);
        await input.fill("read @"); await f.page.locator(".mention-pop").waitFor();
        await eventually(() => f.state.requests.some((request) => request.path === "/workbench/tree"), "File tree request missing");
        await input.fill("read @src"); await input.press("Escape"); await input.fill("read @again");
        assert.equal(f.state.requests.filter((request) => request.path === "/workbench/tree").length, 1);
      } finally { await f.close(); }
    });
  }
  await test("Desktop direct agent tokens remain visible through completion", async () => {
    const f = await fixture(true);
    try {
      f.emit("unit.token", { direct: true, agentId: "machina", delta: "Direct answer" });
      await f.page.getByText("Direct answer", { exact: true }).waitFor(); await f.page.locator("#btn-stop").waitFor();
      f.state.messages.a = [message("a", "Saved direct answer")]; f.emit("unit.finished", { direct: true, agentId: "machina" });
      await f.page.getByText("Saved direct answer", { exact: true }).waitFor(); await f.page.locator("#btn-stop").waitFor({ state: "detached" });
    } finally { await f.close(); }
  });
  await test("Desktop message editing calls the history endpoint and refreshes the selected conversation", async () => {
    const f = await fixture(true);
    try {
      f.state.messages.a = [{ ...message("a", "old request"), role: "user", turn: 1 }];
      await selectSession(f.page, "a");
      f.state.overrides.set("/sessions/a/edit", (route, fulfill) => {
        const { text } = route.request().postDataJSON() as { text: string };
        f.state.messages.a = [{ ...message("a", text), role: "user", turn: 1 }]; return fulfill({ resent: true });
      });
      await f.page.getByRole("button", { name: "编辑并重发", exact: true }).click();
      const editor = f.page.getByRole("textbox", { name: "编辑消息", exact: true });
      await editor.fill("revised request");
      await f.page.locator(".ant-modal-footer .ant-btn-primary").click();
      await editor.waitFor({ state: "hidden" });
      const stream = f.page.locator("#stream");
      await stream.getByText("revised request", { exact: true }).waitFor();
      assert.equal(await stream.getByText("old request", { exact: true }).count(), 0);
      const edits = f.state.requests.filter((request) => request.path === "/sessions/a/edit");
      assert.deepEqual(edits.map(({ method, body }) => ({ method, body })), [{ method: "POST", body: { turn: 1, text: "revised request" } }]);
    } finally { await f.close(); }
  });
  await test("Desktop settings keep project and instance controls inside the workspace dialog", async () => {
    const f = await fixture(true);
    try {
      await f.page.getByRole("button", { name: "设置", exact: true }).click();
      for (const label of ["桌面", "手机连接", "实例配置"]) {
        await f.page.getByRole("tab", { name: label, exact: true }).click();
        await f.page.getByRole("tabpanel", { name: label, exact: true }).waitFor({ state: "visible", timeout: 30_000 });
        assert.ok(await f.page.locator(".desk-statusbar").count());
      }
      assert.equal(await f.page.getByRole("tab", { name: "模型", exact: true }).count(), 0);
      assert.equal(await f.page.getByRole("tab", { name: "智能体", exact: true }).count(), 0);
      await screenshot(f.page, "desktop-settings");
    } finally { await f.close(); }
  });
  for (const view of ["flows", "tasks"]) {
    await test(`WebUI ${view} ignores stale history and retains messages after refresh failures`, async () => {
      const f = await fixture();
      let release!: () => void;
      try {
        f.state.sessions.push({ ...makeSession("task-a"), title: "job-a" }, { ...makeSession("task-b"), title: "job-b" });
        f.state.messages["task-a"] = [message("task-a", "older task A")]; f.state.messages["task-b"] = [message("task-b", "new task B")];
        if (view === "flows") {
          f.state.overrides.set("/channels/flows", (_, fulfill) => fulfill([
            { id: "flow-a", channelId: "fixture", chatKey: "a", displayName: "flow A", activeSession: "task-a" },
            { id: "flow-b", channelId: "fixture", chatKey: "b", displayName: "flow B", activeSession: "task-b" },
          ]));
        }
        const held = new Promise<void>((resolve) => { release = resolve; });
        let intercepted = false;
        f.state.overrides.set("/sessions/task-a/messages", async (_, fulfill) => { intercepted = true; await held; await fulfill([message("task-a", "stale task A")]); });
        await f.page.evaluate((view) => { location.hash = `#/${view}`; }, view);
        await f.page.locator(".flow-item").filter({ hasText: view === "flows" ? "flow A" : "job-a" }).click();
        await eventually(() => intercepted, "History request did not start");
        await f.page.locator(".flow-item").filter({ hasText: view === "flows" ? "flow B" : "job-b" }).click();
        await f.page.locator(".flows-messages").getByText("new task B").waitFor(); release();
        assert.ok(!(await f.page.locator(".flows-messages").innerText()).includes("stale task A"));
        f.state.overrides.set("/sessions/task-b/messages", (_, fulfill) => fulfill({ error: "offline refresh" }, 503));
        await f.page.evaluate(() => window.dispatchEvent(new CustomEvent("exm:bound-refresh", { detail: "task-b" })));
        await eventually(() => f.state.requests.filter((request) => request.path === "/sessions/task-b/messages").length >= 3, "History refresh did not run");
        assert.ok((await f.page.locator(".flows-messages").innerText()).includes("new task B"));
        assert.equal(await f.page.locator(".flows-thread textarea").count(), 0);
        await screenshot(f.page, `webui-${view}`);
      } finally { release?.(); await f.close(); }
    });
  }
  await test("WebUI nested settings serialize paths as objects", async () => {
    const f = await fixture();
    try {
      await f.page.evaluate(() => { location.hash = "#/settings"; });
      await f.page.locator(".cfg-nav-item").filter({ hasText: "运行" }).first().click();
      const row = f.page.locator('[data-config-field="compaction.triggerRatio"]');
      await row.getByRole("spinbutton").fill("0.72");
      await f.page.locator(".settings-savebar-global .ant-btn-primary").click();
      await eventually(() => f.state.requests.some((request) => request.path === "/config" && request.method === "PUT"), "Settings update missing");
      const update = f.state.requests.findLast((request) => request.path === "/config" && request.method === "PUT")!.body as { compaction: { triggerRatio: number } };
      assert.equal(update.compaction.triggerRatio, 0.72); assert.ok(!Object.hasOwn(update, "compaction.triggerRatio"));
      await screenshot(f.page, "webui-settings");
    } finally { await f.close(); }
  });
  await test("WebUI keeps session management in chat and exposes Agent execution details in context", async () => {
    const f = await fixture();
    try {
      const store = storeUrl(f.page);
      await f.page.evaluate(async (url) => {
        const { useExm } = await import(url) as typeof import("../webui/src/store");
        useExm.setState({
          running: true,
          liveParts: { machina: [{ kind: "text", text: "正在检查工作区文件" }] },
          runToolCalls: [{ callId: "work-call", agentId: "machina", tool: "read", args: { path: "src/main.rs" }, status: "running" }],
          graph: { id: "graph-a", sessionId: "a", status: "running", createdAt: "2026-11-18T00:00:00Z", nodes: [{
            id: "node-a", sessionId: "a", graphId: "graph-a", agentIdentifier: "machina", title: "检查入口代码",
            objective: "确认当前工作区的主要执行路径", acceptance: ["找到入口"], priority: "normal", dependsOn: [], status: "running", retryCount: 0, createdAt: "2026-11-18T00:00:00Z",
          }] },
        });
      }, store);
      const menuItems = await f.page.locator(".nav-menu .ant-menu-item").allInnerTexts();
      assert.ok(!menuItems.some((item) => item.includes("会话管理")), "Session management should not occupy a navigation page");
      await f.page.getByRole("button", { name: "Agent 工作态势", exact: true }).click();
      const workDrawer = f.page.locator(".agent-work-drawer");
      await workDrawer.getByText("检查入口代码", { exact: true }).last().waitFor();
      await workDrawer.getByText("正在检查工作区文件", { exact: true }).waitFor();
      await workDrawer.getByText("src/main.rs", { exact: true }).waitFor();
      assert.equal(await workDrawer.locator(".agent-work-metrics").locator("strong").nth(1).innerText(), "1");
      await f.page.keyboard.press("Escape");

      await f.page.getByRole("button", { name: "管理会话", exact: true }).click();
      const manager = f.page.locator(".session-manager-drawer");
      await manager.getByText("会话管理", { exact: true }).waitFor();
      await manager.locator(".sessions-row").first().waitFor();
      assert.equal(await manager.locator(".sessions-row").count(), 2);
      await manager.locator(".sessions-search input").fill("does-not-match");
      await manager.getByText("没有匹配的会话（标题或最近 200 条消息）", { exact: true }).waitFor();
      await manager.locator(".sessions-search input").clear();
      await manager.locator(".sessions-row").first().getByRole("checkbox").check();
      await manager.getByText("已选 1 项", { exact: true }).waitFor();
      await manager.getByRole("button", { name: "取消选择", exact: true }).click();
      await manager.getByText("归档区", { exact: true }).click();
      await manager.getByText("归档区为空", { exact: true }).waitFor();
      await f.page.keyboard.press("Escape");
      assert.deepEqual(f.errors, []);
    } finally { await f.close(); }
  });
  await test("WebUI session management uses the console theme and straight edges", async () => {
    const f = await fixture(false, { width: 1916, height: 867 });
    try {
      f.state.sessions = f.state.sessions.map((session) => ({ ...session, origin: "console" }));
      f.state.sessions.push({ ...makeSession("style-subtask"), title: "sub:crawler-agent:fixture task", origin: "console" });
      await f.page.getByRole("button", { name: "管理会话", exact: true }).click();
      const drawer = f.page.locator(".session-manager-drawer");
      await drawer.locator(".sessions-row").first().waitFor();
      const subtask = drawer.locator('[data-session-id="style-subtask"]');
      await subtask.getByText("fixture task", { exact: true }).waitFor();
      assert.equal(await subtask.getAttribute("data-raw-title"), "sub:crawler-agent:fixture task");
      assert.equal(await subtask.getAttribute("data-session-kind"), "subtask");
      assert.equal(await subtask.locator(".sessions-title-text").getAttribute("title"), "sub:crawler-agent:fixture task");
      for (const preset of ["minimal", "graphite"] as const) {
        await f.page.evaluate(async ({ url, preset }) => {
          const { useTheme } = await import(url) as typeof import("../webui/src/theme");
          useTheme.getState().setPreset(preset);
        }, { url: `${base}/src/theme.ts`, preset });
        const theme = await drawer.evaluate((element) => {
          const header = element.querySelector<HTMLElement>(".sessions-th")!;
          const table = element.querySelector<HTMLElement>(".sessions-table")!;
          const tag = element.querySelector<HTMLElement>(".sessions-kind-tag")!;
          const probe = document.createElement("span");
          probe.style.backgroundColor = "var(--bg-raise)";
          element.append(probe);
          const expected = getComputedStyle(probe).backgroundColor;
          probe.remove();
          return { background: getComputedStyle(header).backgroundColor, expected,
            tableRadius: getComputedStyle(table).borderRadius, tagRadius: getComputedStyle(tag).borderRadius };
        });
        assert.equal(theme.background, theme.expected, `Session header ignores ${preset} theme: ${JSON.stringify(theme)}`);
        assert.equal(theme.tableRadius, "0px", "Table must follow console straight-edge styling");
        assert.equal(theme.tagRadius, "0px", "Type labels must not use unrelated pill styling");
        await screenshot(f.page, `webui-session-manager-${preset}`);
      }
      await drawer.locator(".sessions-row").first().getByRole("checkbox").check();
      assert.equal(await drawer.locator(".sessions-batchbar").evaluate((element) => getComputedStyle(element).borderRadius), "0px");
      await drawer.getByRole("button", { name: "取消选择", exact: true }).click();
      await drawer.getByRole("combobox", { name: "视图", exact: true }).click();
      await f.page.locator(".ant-select-dropdown:visible").getByText("按来源分组", { exact: true }).click();
      await drawer.locator(".sessions-group").first().waitFor();
      assert.equal(await drawer.locator(".sessions-group").first().evaluate((element) => getComputedStyle(element).borderRadius), "0px");
      await drawer.getByText("归档区", { exact: true }).click();
      await drawer.getByText("归档区为空", { exact: true }).waitFor();
    } finally { await f.close(); }
  });
  for (const viewport of [{ width: 1440, height: 900 }, { width: 420, height: 820 }]) {
    await test(`WebUI session manager preserves raw search and reachable controls ${viewport.width}x${viewport.height}`, async () => {
      const f = await fixture(false, viewport);
      try {
        f.state.sessions = f.state.sessions.map((session) => ({ ...session, origin: "console" }));
        f.state.sessions.push(
          { ...makeSession("child-view"), title: "sub:crawler-agent:Check video evidence·T1", origin: "console" },
          { ...makeSession("channel-view"), title: "channel:fixture:long-external-id", origin: "channel:fixture:long-external-id", originLabel: "Engineering room" },
          { ...makeSession("auto-view"), title: "job-fixture", origin: "console" },
          ...Array.from({ length: 35 }, (_, i) => ({ ...makeSession(`scroll-${i}`), origin: "console" })),
        );
        f.state.overrides.set("/channels", (_, fulfill) => fulfill([{ id: "fixture", type: "qqbot", enabled: true, config: {}, group: "default", capability: "tools", createdAt: "" }]));
        if (viewport.width <= 860) await f.page.locator(".rail-back").click();
        await f.page.getByRole("button", { name: "管理会话", exact: true }).click();
        const drawer = f.page.locator(".session-manager-drawer");
        const kind = drawer.locator(".sessions-kind-filter");
        await drawer.locator('[data-session-id="child-view"] .sessions-title-text').getByText("Check video evidence", { exact: true }).waitFor();
        await drawer.locator('[data-session-id="channel-view"] .sessions-title-text').getByText("Engineering room", { exact: true }).waitFor();
        await kind.getByText("子任务", { exact: true }).click();
        assert.equal(await drawer.locator(".sessions-row").count(), 1);
        assert.equal(await drawer.locator(".sessions-row").getAttribute("data-session-kind"), "subtask");
        await drawer.locator(".sessions-search input").fill("sub:crawler-agent");
        await drawer.locator('.search-result[data-session-id="child-view"]').waitFor();
        assert.equal(await drawer.locator(".search-result").count(), 1);
        assert.equal(await drawer.locator(".search-result").getAttribute("data-raw-title"), "sub:crawler-agent:Check video evidence·T1");
        await drawer.locator(".sessions-search input").clear();
        await kind.getByText("系统任务", { exact: true }).click();
        await drawer.locator('[data-session-id="auto-view"]').waitFor();
        assert.equal(await drawer.locator(".sessions-row").count(), 1);
        await kind.getByText("全部", { exact: true }).click();
        await drawer.locator(".sessions-row").first().getByRole("checkbox").check();
        const before = await drawer.getByTestId("sessions-controls").boundingBox();
        const scroll = await drawer.getByTestId("sessions-list-scroll").evaluate((element) => {
          element.scrollTop = element.scrollHeight;
          return { scrollHeight: element.scrollHeight, clientHeight: element.clientHeight, scrollTop: element.scrollTop };
        });
        assert.ok(scroll.scrollTop > 0 && scroll.scrollHeight > scroll.clientHeight, "Only the session list should scroll");
        const after = await drawer.getByTestId("sessions-controls").boundingBox();
        assert.equal(after?.y, before?.y, "Search and filters must stay in place while browsing sessions");
        const footer = await drawer.getByTestId("sessions-footer").boundingBox();
        assert.ok(footer && footer.y >= 0 && footer.y + footer.height <= viewport.height + 1, "Batch actions must remain inside the viewport");
        assert.ok(await drawer.getByRole("button", { name: "取消选择", exact: true }).isVisible());
        await drawer.getByRole("button", { name: "取消选择", exact: true }).click();
        await drawer.getByRole("combobox", { name: "视图", exact: true }).click();
        await f.page.locator(".ant-select-dropdown:visible").getByText("按来源分组", { exact: true }).click();
        await drawer.locator(".sessions-group").first().waitFor();
        assert.equal(await drawer.locator('[data-session-id="channel-view"]').getAttribute("data-session-kind"), "channel");
        assert.deepEqual(nonAuthenticationWrites(f.state.requests), [], "Browsing and filtering must not mutate sessions");
        await screenshot(f.page, `webui-session-controls-${viewport.width}x${viewport.height}`);
      } finally { await f.close(); }
    });
  }
  await test("WebUI session content search debounces and renders matching snippets", async () => {
    const f = await fixture();
    try {
      const targetMessage = message("b", "Needle appears in the matching historical message");
      let searches = 0;
      let releaseSlow: (() => void) | undefined;
      const slowResponse = new Promise<void>((resolve) => { releaseSlow = resolve; });
      f.state.overrides.set("/sessions/search", async (route, fulfill) => {
        const query = new URL(route.request().url()).searchParams.get("q") ?? "";
        searches += 1;
        if (query === "slow") await slowResponse;
        return fulfill({ query, hits: query === "needle" ? [makeSearchHit("b", "Conversation b", targetMessage.id, targetMessage.statements[0].text)] : [] });
      });
      await f.page.getByRole("button", { name: "管理会话", exact: true }).click();
      const manager = f.page.locator(".session-manager-drawer");
      const input = manager.locator(".sessions-search input");
      await input.fill("slow");
      await eventually(() => f.state.requests.some((request) => request.path === "/sessions/search" && request.query.q === "slow"), "Slow search request should be sent after debounce");
      assert.equal(await manager.locator(".sessions-list-scroll").getAttribute("aria-busy"), "true");
      await manager.locator(".sessions-loading").waitFor();
      releaseSlow?.();
      await manager.getByText("没有匹配的会话（标题或最近 200 条消息）", { exact: true }).waitFor();
      searches = 0;
      for (const partial of ["n", "ne", "nee", "need", "needle"]) await input.fill(partial);
      const result = manager.locator('.search-result[data-session-id="b"]');
      await result.waitFor();
      await result.locator(".search-result-snippet mark").getByText("Needle", { exact: true }).waitFor();
      await eventually(async () => (await result.locator(".search-result-meta").innerText()).includes("1 条消息命中"), "Result should display the matching-message count");
      await f.page.waitForTimeout(350);
      assert.equal(searches, 1, "Rapid typing must produce one debounced request with the final query");
      assert.equal(f.state.requests.find((request) => request.path === "/sessions/search" && request.query.q === "needle")?.query.q, "needle");
      await input.fill("absent");
      await manager.getByText("没有匹配的会话（标题或最近 200 条消息）", { exact: true }).waitFor();
      await input.clear();
      await eventually(async () => (await manager.locator(".sessions-row").count()) === 2, "Clearing search should restore the normal session list");
    } finally { await f.close(); }
  });
  await test("WebUI session content search falls back locally on errors and keeps archived filtering local", async () => {
    const f = await fixture();
    try {
      f.state.sessions.push({ ...makeSession("c"), title: "Offline fallback phrase" });
      f.state.archivedSessions = [{ ...makeSession("archived-needle"), title: "Archived needle session", archivedAt: "2026-11-18T00:00:00Z" }];
      f.state.overrides.set("/sessions/search", (route, fulfill) => {
        const query = new URL(route.request().url()).searchParams.get("q") ?? "";
        return query === "offline" ? fulfill({ error: "fixture offline" }, 503) : fulfill({ query, hits: [] });
      });
      await f.page.getByRole("button", { name: "管理会话", exact: true }).click();
      const reopened = f.page.locator(".session-manager-drawer");
      const offlineInput = reopened.locator(".sessions-search input");
      await offlineInput.fill("offline");
      await reopened.getByRole("status").getByText("内容检索不可用，已回退为标题/预览过滤", { exact: true }).waitFor();
      await reopened.locator('[data-session-id="c"].sessions-row').waitFor();
      await offlineInput.clear();
      await eventually(async () => (await reopened.locator(".sessions-row").count()) === 3, "Clearing search should restore the full active session list");
      const beforeArchiveSearch = f.state.requests.filter((request) => request.path === "/sessions/search").length;
      await reopened.getByText("归档区", { exact: true }).click();
      await reopened.locator(".sessions-search input").fill("archived needle");
      await reopened.locator('[data-session-id="archived-needle"].sessions-row').waitFor();
      assert.equal(f.state.requests.filter((request) => request.path === "/sessions/search").length, beforeArchiveSearch, "Archived view must retain local filtering without content-search requests");
    } finally { await f.close(); }
  });
  await test("WebUI session search results remain usable without horizontal overflow at 390x844", async () => {
    const f = await fixture(false, { width: 390, height: 844 });
    try {
      if (390 <= 860) await f.page.locator(".rail-back").click();
      const snippet = `narrow ${"long matching context ".repeat(18)}`;
      f.state.overrides.set("/sessions/search", (route, fulfill) => {
        const query = new URL(route.request().url()).searchParams.get("q") ?? "";
        const hit = makeSearchHit("a", "Narrow result", "narrow-message", snippet);
        hit.titleMatch = true;
        return fulfill({ query, hits: [hit] });
      });
      await f.page.getByRole("button", { name: "管理会话", exact: true }).click();
      const drawer = f.page.locator(".session-manager-drawer");
      const input = drawer.locator(".sessions-search input");
      await input.fill("narrow");
      const result = drawer.locator('.search-result[data-session-id="a"]');
      await result.waitFor();
      assert.equal(await drawer.locator(".search-results").evaluate((element) => getComputedStyle(element).flexDirection), "column");
      const geometry = await f.page.evaluate(() => ({ width: innerWidth, documentWidth: document.documentElement.scrollWidth }));
      assert.ok(geometry.documentWidth <= geometry.width, `Session search must not cause horizontal overflow: ${JSON.stringify(geometry)}`);
      const resultBox = await result.boundingBox();
      assert.ok(resultBox && resultBox.x >= 0 && resultBox.x + resultBox.width <= 390, `Search result must fit narrow viewport: ${JSON.stringify(resultBox)}`);
      assert.ok(await result.locator(".search-result-snippet mark").count() > 0);
      await screenshot(f.page, "webui-session-search-390x844");
      await input.clear();
      await drawer.getByRole("combobox", { name: "排序", exact: true }).click();
      await f.page.locator(".ant-select-dropdown:visible").getByText("创建时间", { exact: true }).click();
      assert.ok(await drawer.getByRole("combobox", { name: "排序", exact: true }).isVisible(), "Sort control should remain reachable on narrow layouts");
    } finally { await f.close(); }
  });
  await test("WebUI command palette supports shortcut, empty state, result cap, and keyboard selection", async () => {
    const f = await fixture();
    try {
      const paletteMessages = Array.from({ length: 14 }, (_, index) => message(`palette-${index}`, `needle body ${index}`));
      paletteMessages[1].id = "msg-needle-1";
      f.state.messages["palette-1"] = [paletteMessages[1]];
      f.state.overrides.set("/sessions/search", (route, fulfill) => {
        const url = new URL(route.request().url());
        const query = url.searchParams.get("q") ?? "";
        const hits = query === "needle"
          ? Array.from({ length: 14 }, (_, index) => makeSearchHit(`palette-${index}`, `Palette session ${index}`, `msg-needle-${index}`, `needle body ${index}`))
          : [];
        return fulfill({ query, hits: hits.slice(0, Number(url.searchParams.get("limit") ?? 20)) });
      });

      await f.page.keyboard.press("Control+k");
      const dialog = f.page.locator(".cmd-palette");
      await dialog.waitFor();
      const roleDialog = f.page.getByRole("dialog");
      await roleDialog.waitFor();
      assert.equal(await roleDialog.getAttribute("aria-modal"), "true");
      const input = dialog.getByRole("textbox", { name: "会话速查", exact: true });
      await eventually(() => input.evaluate((element) => document.activeElement === element), "Command palette input did not receive focus");
      assert.equal(await dialog.locator(".cmd-status").innerText(), "↑↓ 选择 · Enter 打开 · Esc 关闭 · / 唤起");
      await screenshot(f.page, "webui-command-palette-1440x900");
      await f.page.setViewportSize({ width: 390, height: 844 });
      const paletteBox = await dialog.boundingBox();
      assert.ok(paletteBox && paletteBox.x >= 0 && paletteBox.x + paletteBox.width <= 390, `Palette should fit narrow viewport: ${JSON.stringify(paletteBox)}`);
      await screenshot(f.page, "webui-command-palette-390x844");
      await input.fill("none");
      await dialog.getByText("无匹配会话", { exact: true }).waitFor();
      await f.page.keyboard.press("Escape");
      await dialog.waitFor({ state: "hidden" });
      assert.equal(await f.page.locator(".app-shell").getAttribute("data-view"), "chat", "Esc should close without navigating");

      await f.page.keyboard.press("Control+k");
      const reopened = f.page.locator(".cmd-palette");
      const search = reopened.getByRole("textbox", { name: "会话速查", exact: true });
      await search.fill("needle");
      await reopened.locator(".cmd-item").first().waitFor();
      assert.equal(await reopened.locator(".cmd-item").count(), 12, "Palette must cap visible results at twelve");
      const paletteSearch = f.state.requests.findLast((request) => request.path === "/sessions/search");
      assert.deepEqual(paletteSearch?.query, { q: "needle", limit: "12", target: "single:machina" }, "Palette should request the configured query and twelve-result cap within the selected object");
      await search.press("ArrowDown");
      assert.ok(await reopened.locator(".cmd-item").nth(1).evaluate((element) => element.classList.contains("on")), "Down arrow should select the next hit");
      await search.press("ArrowUp");
      assert.ok(await reopened.locator(".cmd-item").first().evaluate((element) => element.classList.contains("on")), "Up arrow should move selection to the previous hit");
      await search.press("Escape");
      await reopened.waitFor({ state: "hidden" });
      assert.equal(await f.page.locator(".app-shell").getAttribute("data-view"), "chat", "Closing the palette should not navigate");
      assert.ok(paletteSearch, "Palette search endpoint should be called");
    } finally { await f.close(); }
  });
  await test("WebUI session history menu shows ordered snapshots and performs undo and fork", async () => {
    const f = await fixture();
    try {
      f.state.overrides.set("/sessions/a/snapshots", (_, fulfill) => fulfill([
        makeSnapshot(2, { checkpointIds: ["file-a"] }),
        makeSnapshot(1, { status: "failed" }),
        makeSnapshot(3, { checkpointIds: ["file-a", "file-b"] }),
      ]));
      f.state.overrides.set("/sessions/a/undo", (route, fulfill) => {
        const body = route.request().postDataJSON() as { turn: number; restoreFiles: boolean };
        assert.deepEqual(body, { turn: 2, restoreFiles: true });
        return fulfill({ uptoTurn: 2, archived: 4, restored: ["src/main.rs"] });
      });
      f.state.overrides.set("/sessions/a/fork", (route, fulfill) => {
        assert.deepEqual(route.request().postDataJSON(), { turn: 1 });
        return fulfill({ id: "forked-a", title: "Conversation a · 分支·至第 1 轮" });
      });
      await f.page.getByRole("button", { name: "管理会话", exact: true }).click();
      const manager = f.page.locator(".session-manager-drawer");
      const row = manager.locator('[data-session-id="a"].sessions-row');
      await row.locator(".sessions-td-ops .ant-btn").nth(1).click();
      await f.page.getByText("历史检查点", { exact: true }).last().click();
      const modal = f.page.locator(".history-modal");
      await modal.waitFor();
      const items = modal.locator(".history-item");
      await items.first().waitFor();
      assert.deepEqual(await items.locator(".history-item-head b").allInnerTexts(), ["第 3 轮", "第 2 轮", "第 1 轮"]);
      await items.nth(0).getByText("2 个文件检查点", { exact: true }).waitFor();
      await items.nth(0).getByText("User input for turn 3", { exact: true }).waitFor();
      await items.nth(1).getByText("4 条消息", { exact: true }).waitFor();
      await items.nth(2).getByText("失败", { exact: true }).waitFor();

      await items.nth(1).getByRole("button", { name: "回到此轮", exact: true }).click();
      await f.page.locator(".ant-popconfirm-buttons .ant-btn-primary").last().click();
      await f.page.getByText("已回到第 2 轮（归档 4 条消息）", { exact: true }).waitFor();
      assert.deepEqual(f.state.requests.findLast((request) => request.path === "/sessions/a/undo")?.body, { turn: 2, restoreFiles: true });

      await items.nth(2).getByRole("button", { name: "从此轮分叉", exact: true }).click();
      await waitForSession(f.page, "forked-a");
      assert.deepEqual(f.state.requests.findLast((request) => request.path === "/sessions/a/fork")?.body, { turn: 1 });
      await f.page.getByText("已创建分支会话", { exact: true }).waitFor();
    } finally { await f.close(); }
  });
  await test("WebUI session history distinguishes empty, loading, and failed snapshot states", async () => {
    const f = await fixture();
    try {
      f.state.sessions.push(makeSession("history-failed"));
      f.state.overrides.set("/sessions/b/snapshots", (_, fulfill) => fulfill([]));
      let loadingStarted = false;
      let releaseFailure: (() => void) | undefined;
      const blocked = new Promise<void>((resolve) => { releaseFailure = resolve; });
      f.state.overrides.set("/sessions/history-failed/snapshots", async (_, fulfill) => {
        loadingStarted = true;
        await blocked;
        await fulfill({ error: "fixture unavailable" }, 503);
      });
      await f.page.getByRole("button", { name: "管理会话", exact: true }).click();
      const manager = f.page.locator(".session-manager-drawer");
      const openHistory = async (id: string) => {
        const row = manager.locator(`[data-session-id="${id}"].sessions-row`);
        await row.locator(".sessions-td-ops .ant-btn").nth(1).click();
        await f.page.getByText("历史检查点", { exact: true }).last().click();
        return f.page.locator(".history-modal");
      };
      let modal = await openHistory("b");
      await modal.getByText("该会话暂无轮次快照（快照自该功能上线后记录）", { exact: true }).waitFor();
      await modal.locator(".ant-modal-close").click();
      modal = await openHistory("history-failed");
      await eventually(() => loadingStarted, "Snapshot request should enter the loading state");
      await modal.locator(".history-status .ant-spin-spinning").waitFor();
      releaseFailure?.();
      await modal.getByText(/加载快照失败：/, { exact: false }).waitFor();
    } finally { await f.close(); }
  });
  await test("WebUI session history reports rejected undo and fork actions without closing", async () => {
    const f = await fixture();
    try {
      f.state.overrides.set("/sessions/a/snapshots", (_, fulfill) => fulfill([makeSnapshot(2)]));
      f.state.overrides.set("/sessions/a/undo", (_, fulfill) => fulfill({ error: "会话正在处理中" }, 409));
      f.state.overrides.set("/sessions/a/fork", (_, fulfill) => fulfill({ error: "轮次不存在" }, 400));
      await f.page.getByRole("button", { name: "管理会话", exact: true }).click();
      const manager = f.page.locator(".session-manager-drawer");
      const row = manager.locator('[data-session-id="a"].sessions-row');
      await row.locator(".sessions-td-ops .ant-btn").nth(1).click();
      await f.page.getByText("历史检查点", { exact: true }).last().click();
      const modal = f.page.locator(".history-modal");
      const item = modal.locator(".history-item");
      await item.waitFor();
      await item.getByRole("button", { name: "回到此轮", exact: true }).click();
      await f.page.locator(".ant-popconfirm-buttons .ant-btn-primary").last().click();
      await f.page.getByText("会话正在处理中", { exact: true }).waitFor();
      assert.ok(await modal.isVisible(), "Rejected undo should leave the history modal open");
      assert.deepEqual((await webState(f.page)).messages, [], "Rejected undo must not mutate local messages");

      await item.getByRole("button", { name: "从此轮分叉", exact: true }).click();
      await f.page.locator(".ant-message-notice-error").waitFor();
      assert.ok(await modal.isVisible(), "Rejected fork should leave the history modal open");
      assert.equal(f.state.requests.filter((request) => ["/sessions/a/undo", "/sessions/a/fork"].includes(request.path)).length, 2);
    } finally { await f.close(); }
  });
  await test("WebUI session history modal fits a 390x844 viewport and keeps its snapshot list scrollable", async () => {
    const f = await fixture(false, { width: 390, height: 844 });
    try {
      if (390 <= 860) await f.page.locator(".rail-back").click();
      f.state.overrides.set("/sessions/a/snapshots", (_, fulfill) => fulfill(Array.from({ length: 12 }, (_, index) => makeSnapshot(index + 1, {
        preview: `Narrow viewport checkpoint ${index + 1}: ${"long user input ".repeat(8)}`,
        checkpointIds: ["src/main.rs", "src/lib.rs"],
      }))));
      await f.page.getByRole("button", { name: "管理会话", exact: true }).click();
      const manager = f.page.locator(".session-manager-drawer");
      const row = manager.locator('[data-session-id="a"].sessions-row');
      await row.locator(".sessions-td-ops .ant-btn").nth(1).click();
      await f.page.getByText("历史检查点", { exact: true }).last().click();
      const modal = f.page.locator(".history-modal");
      await modal.locator(".history-item").last().waitFor();
      const bounds = await modal.boundingBox();
      assert.ok(bounds && bounds.x >= 0 && bounds.x + bounds.width <= 390, `History modal should fit the narrow viewport: ${JSON.stringify(bounds)}`);
      const list = modal.locator(".history-list");
      const scroll = await list.evaluate((element) => ({ clientHeight: element.clientHeight, scrollHeight: element.scrollHeight }));
      assert.ok(scroll.scrollHeight > scroll.clientHeight, `Long checkpoint lists should scroll inside the modal: ${JSON.stringify(scroll)}`);
      await screenshot(f.page, "webui-session-history-390x844");
    } finally { await f.close(); }
  });
  await test("WebUI flows auto-select their session and render scoped live run activity without duplicate final output", async () => {
    const f = await fixture();
    try {
      const flowA = makeSession("flow-a");
      const flowB = makeSession("flow-b");
      f.state.sessions.push(flowA, flowB);
      f.state.messages[flowA.id] = [];
      f.state.messages[flowB.id] = [];
      f.state.overrides.set("/channels/flows", (_, fulfill) => fulfill([
        { id: "flow-b", channelId: "fixture", chatKey: "b", displayName: "Flow B", activeSession: flowB.id },
        { id: "flow-a", channelId: "fixture", chatKey: "a", displayName: "Flow A", activeSession: flowA.id },
      ]));
      const terminal = {
        taskId: "bg-flow", command: "cargo test", status: "running" as const, startedAtMs: 1,
        outputPreview: "", outputBytes: 0, outputTruncated: false,
      };
      const activityEvents = [
        { type: "run.progress", sessionId: flowB.id, payload: { stage: "preparing", message: "Hidden long-task preamble", announce: false } },
        { type: "orchestrator.thinking", sessionId: flowB.id, payload: { delta: "Model-provided thought" } },
        { type: "orchestrator.token", sessionId: flowB.id, payload: { delta: "Snapshot body" } },
        { type: "tool.call", sessionId: flowB.id, payload: { callId: "flow-tool", agentId: "machina", tool: "terminal", args: { command: "echo live-tool" } } },
        { type: "spawn.started", sessionId: flowB.id, payload: { spawnId: "flow-spawn", taskPreview: "Background child task", background: true } },
        { type: "unit.thinking", sessionId: flowB.id, payload: { agentId: "child-agent", delta: "Finished child should disappear" } },
        { type: "unit.finished", sessionId: flowB.id, payload: { agentId: "child-agent", direct: false } },
        { type: "terminal.started", sessionId: flowB.id, payload: terminal },
      ];
      f.state.overrides.set("/sessions/flow-b", (_, fulfill) => fulfill({ ...flowB, running: true, activity: { events: activityEvents }, terminalJobs: [terminal] }));
      await f.page.evaluate(() => { location.hash = "#/flows"; });
      await waitForSession(f.page, "flow-b");
      await eventually(() => new URL(f.state.sockets.at(-1)!.url()).searchParams.get("sessionId") === flowB.id, "Initial, unclicked flow must own the shared websocket");
      assert.equal(new URL(f.state.sockets.at(-1)!.url()).searchParams.get("workspace"), flowB.workspace, "Flow websocket must use the selected session's persisted workspace");
      await f.page.locator(".flows-messages .run-progress-message").getByText("执行中", { exact: true }).waitFor();
      assert.ok(!(await f.page.locator(".flows-messages").innerText()).includes("Hidden long-task preamble"), "Preparing text with announce=false must stay hidden");
      assert.ok(!(await f.page.locator(".flows-messages").innerText()).includes("Finished child should disappear"), "Replayed unit.finished must remove the child's live card");
      const replayed = await f.page.evaluate(async (url) => {
        const { useExm } = await import(url) as typeof import("../webui/src/store");
        const state = useExm.getState();
        return { liveThinking: state.liveThinking, liveOrch: state.liveOrch, running: state.running, finishedChild: state.liveParts["child-agent"] };
      }, storeUrl(f.page));
      assert.equal(replayed.liveThinking, "Model-provided thought");
      assert.equal(replayed.liveOrch, "Snapshot body");
      assert.equal(replayed.running, true);
      assert.equal(replayed.finishedChild, undefined, "Completed child snapshot segments are removed, not merely hidden behind a collapsed control");
      await f.page.locator(".flows-messages .live-card .usage-bar-head").filter({ hasText: "思考" }).click();
      await f.page.locator(".flows-messages").getByText("Model-provided thought", { exact: true }).waitFor();
      await f.page.locator(".terminal-job-command").getByText("cargo test", { exact: true }).waitFor();
      await f.page.locator(".spawn-preview").getByText("Background child task", { exact: true }).waitFor();
      await f.page.locator(".flows-messages .live-card .usage-bar-head").filter({ hasText: "工具" }).click();
      await f.page.locator(".tool-title").getByText("echo live-tool", { exact: true }).waitFor();
      f.emit("run.progress", { stage: "preparing", message: "Visible long-task preamble", announce: true }, flowB.id);
      await f.page.locator(".run-progress-message").getByText("Visible long-task preamble", { exact: true }).waitFor();
      f.emit("orchestrator.thinking", { delta: " · streamed thinking" }, flowB.id);
      await f.page.locator(".flows-messages .usage-think").getByText("Model-provided thought · streamed thinking", { exact: true }).waitFor();
      f.emit("tool.result", { callId: "flow-tool", ok: true, durationMs: 12, summary: "Live tool result summary" }, flowB.id);
      await f.page.locator(".tool-card.tool-ok").click();
      await f.page.locator(".tool-summary").getByText("Live tool result summary", { exact: true }).waitFor();
      f.emit("terminal.updated", { ...terminal, outputPreview: "Live terminal output", outputBytes: 20 }, flowB.id);
      await f.page.locator(".terminal-job-head").click();
      await f.page.locator(".terminal-job-detail").getByText("Live terminal output", { exact: true }).waitFor();
      f.emit("terminal.finished", { ...terminal, status: "exited", outputPreview: "Terminal complete", outputBytes: 17, exitCode: 0, finishedAtMs: 3 }, flowB.id);
      await f.page.locator(".terminal-job-exited .terminal-job-detail").getByText("Terminal complete", { exact: true }).waitFor();
      f.emit("spawn.finished", { spawnId: "flow-spawn", status: "done", background: true, summaryPreview: "Live child result" }, flowB.id);
      await f.page.locator(".spawn-card.spawn-done .spawn-card-head").click();
      await f.page.locator(".spawn-result").getByText("Live child result", { exact: true }).waitFor();
      assert.equal((await webState(f.page)).running, true, "Thinking/tools/terminal/spawn activity must render before run.finished");
      await screenshot(f.page, "webui-flow-live-activity");

      f.emit("orchestrator.token", { delta: "Other-flow-only body" }, flowA.id);
      await f.page.waitForTimeout(60);
      assert.ok(!(await f.page.locator(".flows-messages").innerText()).includes("Other-flow-only body"), "Events from a different flow must not leak into this view");
      await f.page.locator(".flow-item").filter({ hasText: "Flow A" }).click();
      await waitForSession(f.page, "flow-a");
      assert.ok(!(await f.page.locator(".flows-messages").innerText()).includes("Snapshot body"), "Switching flows must clear the previous live body");
      assert.equal(await f.page.locator(".terminal-job").count(), 0, "Terminal jobs must remain scoped to their owning session");

      await f.page.evaluate(async (url) => {
        const { useExm } = await import(url) as typeof import("../webui/src/store"); const trace: unknown[] = [];
        (window as Window & { __EXM_REGRESSION_TRACE__?: unknown[] }).__EXM_REGRESSION_TRACE__ = trace;
        useExm.subscribe((state, previous) => {
          if (state.liveOrch !== previous.liveOrch || state.sessionSelectionRevision !== previous.sessionSelectionRevision || state.wsConnected !== previous.wsConnected) {
            if (trace.length >= 40) trace.shift(); trace.push({ at: performance.now(), id: state.sessionId, selection: state.sessionSelectionRevision, connected: state.wsConnected, body: state.liveOrch });
          }
        });
      }, storeUrl(f.page));
      const returnSocketStart = f.state.sockets.length;
      await f.page.locator(".flow-item").filter({ hasText: "Flow B" }).click();
      await waitForSession(f.page, "flow-b", { connected: true, liveOrch: "Snapshot body" });
      await eventually(() => f.state.sockets.slice(returnSocketStart).some((socket) => new URL(socket.url()).searchParams.get("sessionId") === flowB.id), "The returned B selection owns a new routed subscription, not an earlier route's arrival order");
      const returnedSocket = f.state.sockets.slice(returnSocketStart).findLast((socket) => new URL(socket.url()).searchParams.get("sessionId") === flowB.id)!;
      returnedSocket.send(JSON.stringify({ type: "orchestrator.token", payload: { delta: "Live body before finish" }, sessionId: flowB.id }));
      await f.page.locator(".flows-messages").getByText("Snapshot bodyLive body before finish", { exact: true }).waitFor();
      f.state.messages[flowB.id] = [message(flowB.id, "Final flow response")];
      returnedSocket.send(JSON.stringify({ type: "run.finished", payload: { statements: [{ tag: "报告", text: "Final flow response" }] }, sessionId: flowB.id }));
      await f.page.locator(".flows-messages").getByText("Final flow response", { exact: true }).waitFor();
      await eventually(async () => (await f.page.locator(".flows-messages").getByText("Final flow response", { exact: true }).count()) === 1, "Final history should replace rather than duplicate live output");
      assert.ok(!(await f.page.locator(".flows-messages").innerText()).includes("Live body before finish"));
    } finally { await f.close(); }
  });
  await test("WebUI flow reconnect replays the current activity snapshot and terminal status", async () => {
    const f = await fixture();
    try {
      const session = makeSession("flow-reconnect");
      f.state.sessions.push(session);
      f.state.overrides.set("/channels/flows", (_, fulfill) => fulfill([
        { id: "reconnect-flow", channelId: "fixture", chatKey: "reconnect", displayName: "Reconnect flow", activeSession: session.id },
      ]));
      const job = {
        taskId: "reconnect-job", command: "npm test", status: "running" as const, startedAtMs: 2,
        outputPreview: "", outputBytes: 0, outputTruncated: false,
      };
      let snapshot: { type: string; sessionId: string; payload: Record<string, unknown> }[] = [{ type: "unit.thinking", sessionId: session.id, payload: { agentId: "child", delta: "Child pre-finish state" } },
        { type: "unit.finished", sessionId: session.id, payload: { agentId: "child", direct: false } }];
      f.state.overrides.set("/sessions/flow-reconnect", (_, fulfill) => fulfill({ ...session, running: true, activity: { events: snapshot }, terminalJobs: [job] }));
      await f.page.evaluate(() => { location.hash = "#/flows"; });
      await waitForSession(f.page, "flow-reconnect");
      await f.page.locator(".terminal-job-command").getByText("npm test", { exact: true }).waitFor();
      assert.ok(!(await f.page.locator(".flows-messages").innerText()).includes("Child pre-finish state"), "Completed child output must not survive snapshot replay");

      const previousSockets = f.state.sockets.length;
      snapshot = [
        { type: "run.progress", sessionId: session.id, payload: { stage: "planning", message: "internal planning details" } },
        { type: "orchestrator.token", sessionId: session.id, payload: { delta: "Recovered after reconnect" } },
      ];
      await f.state.sockets.at(-1)!.close({ code: 1012, reason: "fixture reconnect" });
      await eventually(() => f.state.sockets.length > previousSockets, "The flow websocket should reconnect");
      await f.page.locator(".flows-messages").getByText("Recovered after reconnect", { exact: true }).waitFor();
      await f.page.locator(".run-progress-message").getByText("正在规划", { exact: true }).waitFor();
      const bodyCount = await f.page.locator(".flows-messages").getByText("Recovered after reconnect", { exact: true }).count();
      assert.equal(bodyCount, 1, "Activity snapshot deltas must not duplicate after reconnect replay");
      const current = await f.page.evaluate(async (url) => {
        const { useExm } = await import(url) as typeof import("../webui/src/store");
        const state = useExm.getState();
        return { running: state.running, liveOrch: state.liveOrch, runProgress: state.runProgress, terminalJobs: state.terminalJobs };
      }, storeUrl(f.page));
      assert.equal(current.running, true);
      assert.equal(current.liveOrch, "Recovered after reconnect");
      assert.equal(current.runProgress?.stage, "planning");
      assert.equal(current.terminalJobs[0]?.taskId, "reconnect-job");
    } finally { await f.close(); }
  });
  for (const desktop of [false, true]) {
    await test(`${desktop ? "Desktop" : "WebUI"} shared run activity separates public progress from thinking and scopes terminal jobs`, async () => {
      const f = await fixture(desktop);
      try {
        const currentSession = f.state.sessions[0];
        currentSession.running = true;
        currentSession.activity = { events: [
          { type: "run.progress", sessionId: "a", payload: { stage: "preparing", message: "Do not announce this short-chat preamble", announce: false } },
          { type: "orchestrator.thinking", sessionId: "a", payload: { delta: "Original model-only thinking" } },
          { type: "orchestrator.token", sessionId: "a", payload: { delta: "Active answer body" } },
          { type: "unit.token", sessionId: "a", payload: { agentId: "finished-child", delta: "Finished child should not stay live" } },
          { type: "unit.finished", sessionId: "a", payload: { agentId: "finished-child", direct: false } },
          { type: "dispatch.sent", sessionId: "a", payload: { agentIdentifier: "finished-child", nodeId: "child-node", childSessionId: "child-session-not-listed" } },
        ] };
        currentSession.terminalJobs = [{ taskId: "shared-bg", command: "Shared background command", status: "running", startedAtMs: 10, outputPreview: "Recovered terminal output", outputBytes: 25, outputTruncated: false }];
        const sessionListsBefore = f.state.requests.filter((request) => request.path === "/sessions" && request.method === "GET").length;
        await selectSession(f.page, "a");
        assert.equal(await f.page.evaluate(async (url) => { const { useExm } = await import(url) as typeof import("../webui/src/store"); return useExm.getState().liveParts["finished-child"]; }, storeUrl(f.page)), undefined, "Both clients discard completed child snapshot segments without fetching history");
        await f.page.locator(".run-progress-message").getByText("执行中", { exact: true }).waitFor();
        assert.ok(!(await f.page.locator("body").innerText()).includes("Do not announce this short-chat preamble"), "Non-announced preparing message must not become a public preamble");
        assert.ok(!(await f.page.locator("body").innerText()).includes("Finished child should not stay live"), "unit.finished replay must clear a child's stream");
        assert.equal(f.state.requests.filter((request) => request.path === "/sessions" && request.method === "GET").length, sessionListsBefore, "Snapshot replay must not fetch child sessions");
        const think = f.page.locator(desktop ? ".desk-thinking summary" : ".usage-bar-head").filter({ hasText: "思考" });
        await think.click();
        await f.page.getByText("Original model-only thinking", { exact: true }).waitFor();
        f.emit("run.progress", { stage: "preparing", message: "Announced public task preamble", announce: true });
        await f.page.locator(".run-progress-message").getByText("Announced public task preamble", { exact: true }).waitFor();
        f.emit("run.progress", { stage: "planning", message: "Private planning message" });
        await f.page.locator(".run-progress-message").getByText("正在规划", { exact: true }).waitFor();
        assert.ok(!(await f.page.locator("body").innerText()).includes("Private planning message"), "Planning status should remain generic rather than masquerade as an announced preamble");
        f.emit("run.progress", { stage: "working", message: "Tools: read, terminal" });
        await f.page.locator(".run-progress-message").getByText("Tools: read, terminal", { exact: true }).waitFor();
        const terminal = f.page.locator(".terminal-job");
        await terminal.locator(".terminal-job-head").click();
        await terminal.getByText("Recovered terminal output", { exact: true }).waitFor();
        f.emit("terminal.finished", { ...currentSession.terminalJobs[0], status: "exited", exitCode: 0, outputPreview: "Shared terminal complete", finishedAtMs: 20 });
        await f.page.locator(".terminal-job-exited").getByText("Shared terminal complete", { exact: true }).waitFor();
        await screenshot(f.page, `${desktop ? "desktop" : "webui"}-shared-run-activity`);
        await selectSession(f.page, "b");
        assert.equal(await f.page.locator(".terminal-job").count(), 0, "Background jobs must not leak to another session");
        assert.equal(await f.page.locator(".run-progress-message").count(), 0, "Progress must not leak to another session");
      } finally { await f.close(); }
    });
  }
  await test("WebUI late reconnect activity snapshots cannot resurrect a completed run", async () => {
    const f = await fixture();
    let release: (() => void) | undefined;
    try {
      const staleSession: Session = {
        ...makeSession("a"), running: true,
        activity: { events: [{ type: "orchestrator.token", sessionId: "a", payload: { delta: "Stale reconnect body" } }] },
        terminalJobs: [{ taskId: "stale-job", command: "Stale terminal command", status: "running", startedAtMs: 1, outputPreview: "", outputBytes: 0, outputTruncated: false }],
      };
      let intercepted = false;
      const held = new Promise<void>((resolve) => { release = resolve; });
      f.state.overrides.set("/sessions/a", async (_, fulfill) => { intercepted = true; await held; await fulfill(staleSession); });
      await f.state.sockets.at(-1)!.close({ code: 1012, reason: "late snapshot fixture" });
      await eventually(() => intercepted, "Reconnect should request a session-detail snapshot");
      f.state.messages.a = [message("a", "Completed before snapshot returned")];
      f.emit("run.finished", { statements: [{ tag: "报告", text: "Completed before snapshot returned" }] });
      await f.page.locator(".chat-scroll").getByText("Completed before snapshot returned", { exact: true }).waitFor();
      release?.();
      await f.page.waitForTimeout(100);
      const state = await f.page.evaluate(async (url) => {
        const { useExm } = await import(url) as typeof import("../webui/src/store");
        const current = useExm.getState();
        return { running: current.running, liveOrch: current.liveOrch, progress: current.runProgress, jobs: current.terminalJobs };
      }, storeUrl(f.page));
      assert.equal(state.running, false, "stateRevision must reject an older active-run snapshot after run.finished");
      assert.equal(state.liveOrch, "");
      assert.equal(state.progress, null);
      assert.deepEqual(state.jobs, []);
      assert.ok(!(await f.page.locator("body").innerText()).includes("Stale reconnect body"));
      assert.equal(await f.page.locator(".chat-scroll").getByText("Completed before snapshot returned", { exact: true }).count(), 1);
    } finally { release?.(); await f.close(); }
  });
  await test("WebUI narrow flows keep list navigation explicit during live updates and refreshes", async () => {
    const f = await fixture(false, { width: 390, height: 844 });
    try {
      const flow = { ...makeSession("narrow-flow"), title: "channel:fixture:narrow-room" };
      f.state.sessions.push(flow);
      f.state.overrides.set("/channels/flows", (_, fulfill) => fulfill([
        { id: "narrow-flow", channelId: "fixture", chatKey: "room", displayName: "Narrow flow", activeSession: flow.id },
      ]));
      await f.page.evaluate(() => { location.hash = "#/flows"; });
      await f.page.locator(".flows-back").waitFor();
      await waitForSession(f.page, "narrow-flow");
      await f.page.locator(".flows-back").click();
      const row = f.page.locator(".flow-item").filter({ hasText: "Narrow flow" });
      await row.waitFor({ state: "visible" });
      f.emit("run.progress", { stage: "preparing", message: "Narrow visible preparation", announce: true }, flow.id);
      await f.page.evaluate(() => window.dispatchEvent(new Event("exm:flows-refresh")));
      await f.page.waitForTimeout(100);
      assert.equal(await f.page.locator(".flows-shell").evaluate((element) => element.classList.contains("thread")), false, "Refreshing flows must not undo the explicit narrow back navigation");
      await row.click();
      await f.page.locator(".run-progress-message").getByText("Narrow visible preparation", { exact: true }).waitFor();
      f.emit("terminal.started", { taskId: "narrow-terminal", command: "Long narrow background command for the active flow", status: "running", startedAtMs: 2, outputPreview: "Narrow output", outputBytes: 13, outputTruncated: false }, flow.id);
      await f.page.locator(".terminal-job-head").click();
      await f.page.locator(".terminal-job-detail").getByText("Narrow output", { exact: true }).waitFor();
      const geometry = await f.page.evaluate(() => ({ width: innerWidth, documentWidth: document.documentElement.scrollWidth }));
      assert.ok(geometry.documentWidth <= geometry.width, `Live flow activity must fit the narrow viewport: ${JSON.stringify(geometry)}`);
      await screenshot(f.page, "webui-flow-live-activity-390x844");
    } finally { await f.close(); }
  });
  await test("WebUI chat-flow management can reopen archived flow history in the flow stream", async () => {
    const f = await fixture();
    try {
      const archived = { ...makeSession("archived-flow"), title: "channel:fixture:old-room", origin: "channel:fixture:old-room", originLabel: "Old room", archivedAt: "2026-11-18T00:00:00Z" };
      f.state.archivedSessions.push(archived);
      f.state.sessions.push({ ...makeSession("current-flow"), title: "channel:fixture:new-room" });
      f.state.overrides.set("/channels/flows", (_, fulfill) => fulfill([
        { id: "current-flow", channelId: "fixture", chatKey: "new-room", displayName: "Current room", activeSession: "current-flow" },
      ]));
      f.state.messages[archived.id] = [message(archived.id, "Archived flow transcript")];
      await f.page.evaluate(() => { location.hash = "#/flows"; });
      await f.page.locator(".flow-session-manager-trigger").waitFor();
      await f.page.locator(".flow-session-manager-trigger").click();
      const manager = f.page.locator(".session-manager-drawer");
      await manager.getByText("归档区", { exact: true }).click();
      const row = manager.locator('[data-session-id="archived-flow"]');
      await row.waitFor();
      await row.locator(".sessions-td-ops .ant-btn").last().click();
      await f.page.getByText("打开会话", { exact: true }).last().click();
      await waitForSession(f.page, "archived-flow");
      await f.page.waitForFunction(() => document.querySelector(".app-shell")?.getAttribute("data-view") === "flows");
      await f.page.getByText("历史通道会话 · 只读", { exact: true }).waitFor();
      await f.page.locator(".flows-messages").getByText("Archived flow transcript", { exact: true }).waitFor();
      await f.page.evaluate(() => window.dispatchEvent(new Event("exm:flows-refresh")));
      await f.page.waitForTimeout(100);
      assert.equal((await webState(f.page)).sessionId, archived.id, "Flow-list refresh must not replace an explicit archived-session selection");
      await f.page.locator(".flows-messages").getByText("Archived flow transcript", { exact: true }).waitFor();
      await f.page.locator(".flow-item").filter({ hasText: "Current room" }).click();
      await waitForSession(f.page, "current-flow");
      assert.ok(!(await f.page.locator(".flows-messages").innerText()).includes("Archived flow transcript"), "Opening the active flow should explicitly leave archived history");
      assert.deepEqual(f.errors, []);
    } finally { await f.close(); }
  });
  await test("WebUI clicking a content-search hit opens and flashes its matching message", async () => {
    const f = await fixture();
    try {
      const matching = message("b", "Needle is in this message");
      f.state.messages.b = [matching];
      f.state.overrides.set("/sessions/search", (route, fulfill) => {
        const query = new URL(route.request().url()).searchParams.get("q") ?? "";
        return fulfill({ query, hits: [makeSearchHit("b", "Conversation b", matching.id, "Needle is in this message")] });
      });
      await f.page.getByRole("button", { name: "管理会话", exact: true }).click();
      const manager = f.page.locator(".session-manager-drawer");
      await manager.locator(".sessions-search input").fill("needle");
      await manager.locator('.search-result[data-session-id="b"]').click();
      await waitForSession(f.page, "b");
      const target = f.page.locator(`[data-message-id="${matching.id}"]`);
      await target.waitFor();
      await eventually(() => target.evaluate((element) => element.classList.contains("msg-flash")), "Search navigation must flash the matching message");
      const bounds = await target.boundingBox();
      assert.ok(bounds && bounds.y + bounds.height > 0 && bounds.y < 900, "Target message should be in the visible chat area");
      await eventually(() => target.evaluate((element) => !element.classList.contains("msg-flash")), "The matching-message flash should clear");
    } finally { await f.close(); }
  });
  await test("WebUI command palette Enter opens the selected session and focuses its matching message", async () => {
    const f = await fixture();
    try {
      const matching = message("palette-1", "Needle palette message");
      matching.id = "needle-palette-message";
      f.state.messages["palette-1"] = [matching];
      f.state.overrides.set("/sessions/search", (route, fulfill) => {
        const query = new URL(route.request().url()).searchParams.get("q") ?? "";
        return fulfill({ query, hits: [makeSearchHit("palette-1", "Palette session", matching.id, "Needle palette message")] });
      });
      await f.page.keyboard.press("Control+k");
      const dialog = f.page.locator(".cmd-palette");
      const input = dialog.getByRole("textbox", { name: "会话速查", exact: true });
      await input.fill("needle");
      await dialog.locator(".cmd-item").waitFor();
      await input.press("Enter");
      await waitForSession(f.page, "palette-1");
      const target = f.page.locator(`[data-message-id="${matching.id}"]`);
      await target.waitFor();
      await eventually(() => target.evaluate((element) => element.classList.contains("msg-flash")), "Palette navigation must flash the matching message");
    } finally { await f.close(); }
  });
  await test("WebUI command palette clicking a result opens its session and focuses the matching message", async () => {
    const f = await fixture();
    try {
      const matching = message("palette-click", "Needle clicked result message");
      f.state.messages[matching.sessionId] = [matching];
      f.state.overrides.set("/sessions/search", (route, fulfill) => {
        const query = new URL(route.request().url()).searchParams.get("q") ?? "";
        return fulfill({ query, hits: [makeSearchHit(matching.sessionId, "Clicked session", matching.id, "Needle clicked result message")] });
      });
      await f.page.keyboard.press("Control+k");
      const dialog = f.page.locator(".cmd-palette");
      await dialog.getByRole("textbox", { name: "会话速查", exact: true }).fill("needle");
      await dialog.locator(".cmd-item").click();
      await waitForSession(f.page, "palette-click");
      const target = f.page.locator(`[data-message-id="${matching.id}"]`);
      await target.waitFor();
      await eventually(() => target.evaluate((element) => element.classList.contains("msg-flash")), "Clicking a palette result must flash the matching message");
    } finally { await f.close(); }
  });
  assert.ok(passed + failures.length > 0, "A filter matching no browser regressions cannot pass");
  console.log(`${passed} browser regressions passed; ${failures.length} failed; ${notRun} not run`);
  if (failures.length || notRun) process.exitCode = 1;
} finally {
  let shutdownFailed = false;
  const shutdownSeconds = prewarm ? 30 : 5;
  try { await within(browser.close(), shutdownSeconds * 1_000, () => "Browser shutdown did not finish within " + shutdownSeconds + " seconds"); }
  catch (error) { shutdownFailed = true; process.exitCode = 1; console.error(error); }
  try { await within(stopServers(), shutdownSeconds * 1_000, () => "Fixture server shutdown did not finish within " + shutdownSeconds + " seconds"); }
  catch (error) { shutdownFailed = true; process.exitCode = 1; console.error(error); }
  if (unmockedApiRequests.length) {
    console.error(`Unmocked backend requests (fail-closed): ${JSON.stringify({ requests: unmockedApiRequests,
      observedBrowserRequests: observedApiRequests.filter((request) => unmockedApiRequests.some((entry) => entry.includes(request.path.split("?")[0]))) })}`);
  }
  try {
    assert.deepEqual(unmockedApiRequests, [], "No request may bypass the isolated UI fixture and reach a real or configured API backend");
    if (!shutdownFailed) console.log("UI fixture shutdown complete; HTTP/WS bypasses: 0");
  }
  catch (error) { process.exitCode = 1; console.error(error); }
  // Playwright的进程exit钩子仅回收本runner启动的浏览器；不得留活跃任务或假报成功。
  if (shutdownFailed) process.exit(1);
}
