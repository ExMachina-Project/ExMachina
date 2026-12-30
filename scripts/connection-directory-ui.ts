#!/usr/bin/env -S npx tsx
/** Isolated real-browser regressions for the Nexus connection directory. */
import assert from "node:assert/strict";
import fs from "node:fs/promises";
import { createServer as createPortServer, type AddressInfo } from "node:net";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { chromium, type Browser, type BrowserContext, type Page, type WebSocketRoute } from "playwright-core";
import { createServer } from "vite";
import type { Session } from "../webui/src/types";
import { prepareArtifactDirectory } from "./artifact-output";
import { createUiFixtureCaches } from "./ui-fixture-cache";
import { settledModal } from "./fixtures/settled-modal";
import { runIsolatedUiCase } from "./ui-runner-lifecycle";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const screenshotDir = await prepareArtifactDirectory(process.env.UI_SCREENSHOT_DIR, root);
const fixtureCaches = await createUiFixtureCaches(root);
console.log(`Connection directory fixture cache (exclusive, retained): ${fixtureCaches.webui}`);
const unmockedApiRequests: string[] = [];

const randomPort = await new Promise<number>((resolve, reject) => {
  const probe = createPortServer();
  probe.once("error", reject);
  probe.listen(0, "127.0.0.1", () => {
    const port = (probe.address() as AddressInfo).port;
    probe.close((error) => error ? reject(error) : resolve(port));
  });
});

const server = await createServer({
  root: path.join(root, "webui"),
  configFile: path.join(root, "webui", "vite.config.ts"),
  cacheDir: fixtureCaches.webui,
  plugins: [{ name: "directory-fixture-no-backend", configResolved(config) { config.server.proxy = {}; }, configureServer(server) {
    server.httpServer?.prependListener("upgrade", (request, socket) => {
      if (!/^\/(?:api|ws)(?:\/|\?|$)/.test(request.url ?? "")) return;
      unmockedApiRequests.push(`upgrade:${request.url ?? ""}`);
      socket.end("HTTP/1.1 599 Unmocked fixture upgrade\r\nConnection: close\r\n\r\n");
    });
    server.middlewares.use((request, response, next) => {
      if (!/^\/(?:api|ws)(?:\/|\?|$)/.test(request.url ?? "")) return next();
      unmockedApiRequests.push(request.url ?? "");
      response.statusCode = 599; response.setHeader("Content-Type", "application/json");
      response.end(JSON.stringify({ error: "Unmocked fixture request; no backend is available" }));
    });
  } }],
  server: { host: "127.0.0.1", port: randomPort, strictPort: false },
  logLevel: "error",
});
await server.listen();
const base = `http://127.0.0.1:${(server.httpServer!.address() as AddressInfo).port}`;

const instanceId = "00000000-0000-4000-8000-000000000001";
const generation = (n: number) => `00000000-0000-4000-8000-${String(n).padStart(12, "0")}`;
const relationId = "00000000-0000-4000-8000-000000000099";
const nextCursor = "00000000-0000-4000-8000-000000000201";
const secretCanary = "connection-directory-private-canary-5f0d31";

type ConnectionKind = "software" | "external_agent" | "device";
type ConnectionRecord = {
  kind: ConnectionKind;
  displayName: string;
  reference: { instanceId: string; connectionId: string; generation: string; kind: ConnectionKind };
  sourceRef: {
    kind: string;
    sourceId: string;
    scope: { instanceId: string; authorityId: string; accountId: string; projectId?: string };
    subresourceId?: string;
    lifecycle: { state: "known" | "legacy_unresolved"; generation?: string };
    revision: string;
  };
  sourceEditTarget: { surface: string; sourceId: string };
  registrationState: string;
  registrationRevision: number;
  device?: { kind: string; status: string; pairing: string; backend: string; transport: string; experimentEnabled: boolean };
  readiness: {
    enabled: boolean;
    availability: string;
    handshake: string;
    freshness: string;
    reasons: string[];
  };
  capabilities: Array<{
    name: string;
    role: string;
    origin: string;
    effects: string[];
    verification: string;
    authorization: string;
  }>;
  capabilitiesTotal: number;
  capabilitiesTruncated: boolean;
  relations: Array<{
    id: string;
    kind: string;
    revision: number;
    from: { reference: NonNullable<ConnectionRecord["reference"]>; displayName: string };
    to: { reference: NonNullable<ConnectionRecord["reference"]>; displayName: string };
  }>;
  /** Deliberately unknown wire metadata; a view must not echo it. */
  privateFixtureMarker?: string;
};

type DirectoryResponse = {
  records: ConnectionRecord[];
  issues: Array<{ source: string; reason: string }>;
  total: number;
  limit: number;
  offset: number;
  truncated: boolean;
  nextOffset: number | null;
  nextCursor: string | null;
  managementOnly: true;
  executionAuthorization: "unknown";
  managementCapabilities?: { version: 1; relations: boolean; enrollment: boolean; probe: boolean };
};

type ApiReply = { status?: number; body: unknown; delayMs?: number };
type RequestRecord = { path: string; method: string; query: Record<string, string>; body?: unknown };
type FixtureState = {
  requests: RequestRecord[];
  pageErrors: string[];
  consoleErrors: string[];
  blockedExternal: string[];
  websocketCount: number;
  sockets: WebSocketRoute[];
  sessions: Session[];
  reads: Map<string, unknown>;
  scopeHeaders: string[];
  directoryCalls: number;
  directoryResponder: (url: URL, call: number) => Promise<ApiReply> | ApiReply;
  relationResponder?: (body: Record<string, unknown>) => Promise<ApiReply> | ApiReply;
};

function makeRecord(
  n: number,
  kind: ConnectionKind,
  displayName: string,
  sourceKind = "software",
  sourceId = `source-${n}`,
  accountId = `account-${n}`,
): ConnectionRecord {
  const ref = { instanceId, connectionId: generation(n + 1), generation: generation(n + 101), kind };
  return {
    kind,
    displayName,
    reference: ref,
    sourceRef: {
      kind: sourceKind,
      sourceId,
      scope: { instanceId, authorityId: "fixture-authority", accountId },
      lifecycle: { state: "known", generation: `source-generation-${n}` },
      revision: `source-revision-${n}`,
    },
    sourceEditTarget: { surface: ({ software: "software_registration", plugin: "plugins", mcp: "mcp_servers",
      nexus: "nexus_links", device: "device_registration" } as Record<string, string>)[sourceKind], sourceId },
    registrationState: "enabled",
    registrationRevision: 1,
    readiness: {
      enabled: true,
      availability: "available",
      handshake: "not_observed",
      freshness: "current",
      reasons: [],
    },
    capabilities: [{
      name: kind === "external_agent" ? "ask" : "read",
      role: kind === "external_agent" ? "task_executor" : "tool_provider",
      origin: "declared",
      effects: ["read"],
      verification: "unverified",
      authorization: "unknown",
    }],
    capabilitiesTotal: 1,
    capabilitiesTruncated: false,
    relations: [],
    privateFixtureMarker: secretCanary,
  };
}

const docsA = makeRecord(1, "software", "Same-name Docs", "software", "remote-docs", "account-alpha");
const docsB = makeRecord(2, "software", "Same-name Docs", "software", "remote-docs", "account-beta");
const embeddedAi = makeRecord(3, "external_agent", "Docs Assistant", "software", "remote-docs", "account-alpha");
embeddedAi.sourceRef.subresourceId = "assistant";
const relation = {
  id: relationId,
  kind: "embedded_in",
  revision: 1,
  from: { reference: embeddedAi.reference, displayName: embeddedAi.displayName },
  to: { reference: docsA.reference, displayName: docsA.displayName },
};
embeddedAi.relations = [relation];
docsA.relations = [relation];

const longRecordName = `Directory fixture with a deliberately long name ${"长名称 / external account ".repeat(9)}`;
const baseRecords: ConnectionRecord[] = [
  docsA,
  docsB,
  embeddedAi,
  makeRecord(4, "device", "Registered display only", "device", "device-4", "device-account"),
  ...Array.from({ length: 58 }, (_, index) => makeRecord(index + 10, "software", index === 0 ? longRecordName : `Software fixture ${index + 1}`, index % 3 === 0 ? "plugin" : "mcp")),
];

function pageFor(records: ConnectionRecord[], url: URL): DirectoryResponse {
  const search = (url.searchParams.get("search") ?? "").toLocaleLowerCase();
  const kind = url.searchParams.get("kind");
  const sourceKind = url.searchParams.get("sourceKind");
  const filtered = records.filter((record) =>
    (!kind || record.kind === kind)
    && (!sourceKind || record.sourceRef.kind === sourceKind)
    && (!search || record.displayName.toLocaleLowerCase().includes(search)
      || record.sourceRef.sourceId.toLocaleLowerCase().includes(search)
      || record.capabilities.some((capability) => capability.name.toLocaleLowerCase().includes(search))),
  );
  const limit = Number(url.searchParams.get("limit") ?? 50);
  const offset = Number(url.searchParams.get("offset") ?? 0);
  const pageRecords = filtered.slice(offset, offset + limit);
  const hasMore = offset + pageRecords.length < filtered.length;
  return {
    records: pageRecords,
    issues: [],
    total: filtered.length,
    limit,
    offset,
    truncated: hasMore,
    nextOffset: hasMore ? offset + pageRecords.length : null,
    nextCursor: hasMore ? nextCursor : null,
    managementOnly: true,
    executionAuthorization: "unknown",
  };
}

function defaultDirectoryReply(url: URL): ApiReply {
  const offset = Number(url.searchParams.get("offset") ?? 0);
  if (url.searchParams.has("cursor") && offset === 0) {
    return { status: 409, body: { error: "fixture offset required with cursor" } };
  }
  if (offset > 0 && url.searchParams.get("cursor") !== nextCursor) {
    return { status: 409, body: { error: "fixture cursor required" } };
  }
  return { body: pageFor(baseRecords, url) };
}

const testConfig = {
  mock: true,
  llm: { apiKey: "", baseUrl: "", model: "fixture" },
  memory: { enabled: false, recallLimit: 6, halfLifeDays: 30, semanticModel: "" },
  security: { execApproval: "risky", execAllowlist: "" },
  automation: {}, maxSessionTokens: 0, maxConcurrency: 2, tools: {}, trash: {},
  experiments: {}, identity: {}, limits: {}, triggers: { fileWatch: {}, eventWebhook: {} },
  mcpServe: {}, notify: {},
};

const fixtureSession: Session = {
  id: "directory-observed-session",
  title: "Existing observed session",
  groupId: "single:fixture",
  workspace: "/fixture",
  status: "active",
  running: false,
  ledger: {
    task: { goal: "fixture", acceptance: [], constraints: [], forbidden: [], priorities: [] },
    evidence: { confirmed: [], gaps: [] },
    risk: { openAssertions: [], impact: [], revertPaths: [], blockers: [] },
  },
  createdAt: "2026-11-26T00:00:00Z",
  updatedAt: "2026-11-26T00:00:00Z",
};

const otherSession: Session = { ...fixtureSession, id: "directory-project-b", workspace: "/fixture-b", groupId: "default", title: "Project B" };
const ownedContexts = new Set<BrowserContext>();
async function fixture(viewport = { width: 1440, height: 900 }) {
  assert.ok(browser, "Browser process must be launched before creating fixtures");
  const context: BrowserContext = await browser.newContext({ viewport, storageState: { cookies: [], origins: [] }, serviceWorkers: "block" });
  ownedContexts.add(context);
  context.on("close", () => ownedContexts.delete(context));
  const page = await context.newPage();
  page.setDefaultTimeout(10_000);
  page.setDefaultNavigationTimeout(30_000);
  const state: FixtureState = {
    requests: [],
    pageErrors: [],
    consoleErrors: [],
    blockedExternal: [],
    websocketCount: 0,
    sockets: [], sessions: [fixtureSession, otherSession], reads: new Map(), scopeHeaders: [],
    directoryCalls: 0,
    directoryResponder: (url) => defaultDirectoryReply(url),
  };
  page.on("pageerror", (error) => state.pageErrors.push(error.stack ?? error.message));
  page.on("console", (message) => {
    if (message.type() === "error") state.consoleErrors.push(message.text());
  });
  await page.addInitScript(() => {
    localStorage.setItem("exm.key", "isolated-directory-fixture");
    localStorage.setItem("exm.sfx", "0");
    window.__EXM_GATEWAY__ = { url: location.origin, key: "isolated-directory-fixture", remote: true };
  });

  // Every browser context has its own isolated storage and cannot reach external hosts.
  await context.route("**/*", async (route) => {
    const url = new URL(route.request().url());
    if (url.origin !== base) {
      state.blockedExternal.push(url.origin);
      await route.abort();
      return;
    }
    await route.continue();
  });

  await page.route("**/api/**", async (route) => {
    const requestUrl = new URL(route.request().url());
    if (!requestUrl.pathname.startsWith("/api/")) return route.continue();
    const apiPath = requestUrl.pathname.replace(/^\/api/, "");
    if (apiPath === "/connections" || apiPath.startsWith("/connections/")) {
      state.scopeHeaders.push(...Object.keys(route.request().headers()).filter((name) => /^x-exm-(workspace|session|project|actor)$/.test(name)));
    }
    state.requests.push({
      path: apiPath,
      method: route.request().method(),
      query: Object.fromEntries(requestUrl.searchParams.entries()),
      ...(route.request().method() === "PUT" ? { body: route.request().postDataJSON() as unknown } : {}),
    });
    const fulfill = async (body: unknown, status = 200) => route.fulfill({
      status,
      contentType: "application/json",
      body: JSON.stringify(body),
    });
    if (apiPath === "/connections" && route.request().method() === "GET") {
      const call = ++state.directoryCalls;
      const reply = await state.directoryResponder(requestUrl, call);
      if (reply.delayMs) await new Promise((resolve) => setTimeout(resolve, reply.delayMs));
      return fulfill(reply.body, reply.status ?? 200);
    }
    if (apiPath === "/auth/verify" && route.request().method() === "POST") return fulfill({ ok: true });
    if (/^\/connections\/[^/]+\/relations$/.test(apiPath) && route.request().method() === "PUT" && state.relationResponder) {
      const reply = await state.relationResponder(route.request().postDataJSON() as Record<string, unknown>);
      if (reply.delayMs) await new Promise((resolve) => setTimeout(resolve, reply.delayMs));
      return fulfill(reply.body, reply.status ?? 200);
    }
    if (route.request().method() !== "GET") return fulfill({ error: "unexpected mutation in read-only browser fixture" }, 405);

    if (state.reads.has(apiPath)) return fulfill(state.reads.get(apiPath));
    if (apiPath === "/sessions") {
      const target = requestUrl.searchParams.get("target");
      return fulfill(state.sessions.filter((item) => !target || item.groupId === target));
    }
    for (const session of state.sessions) {
      if (apiPath === `/sessions/${session.id}`) return fulfill(session);
      if (apiPath === `/sessions/${session.id}/graph`) return fulfill({ nodes: [] });
      if (apiPath === `/sessions/${session.id}/plan`) return fulfill({ sessionId: session.id, mode: "execute", items: [], count: 0 });
      if (apiPath === `/sessions/${session.id}/tokens`) return fulfill({ estimate: 0, budget: 0, unlimited: true });
    }

    const responses: Record<string, unknown> = {
      "/auth/status": { keyConfigured: true },
      "/auth/verify": { ok: true },
      "/config": testConfig,
      "/config/schema": { configVersion: 1, groups: [] },
      "/target": { mode: "single", id: "fixture", name: "Fixture", primary: "fixture" },
      "/groups": { active: "default", groups: [{ id: "default", name: "Fixture group", builtin: true, createdAt: "" }] },
      "/singles": { active: "fixture", singles: [{ identifier: "fixture", name: "Fixture", description: "", domain: "" }] },
      "/agents": [],
      "/llm/profiles": { active: "fixture", mock: true, profiles: [] },
      "/llm/effort": { effort: "default" },
      "/llm/capabilities": { speech: "", transcribe: "", embedding: "", visionRelay: "" },
      "/workspace": { workspace: "/fixture", explicit: null, scoped: false },
      "/health": { ok: true, mock: true, agents: 0, features: ["session-workspace-v1", "session-target-v1", "operation-scope-v1", "approval-target-v1"] },
      "/version": { version: "fixture", gitHash: "fixture" },
      "/approvals": [],
      "/plugins": { plugins: [] },
      "/channels": [{ id: "channel-a", account: "Directory channel A", type: "webhook", group: fixtureSession.groupId,
        enabled: false, config: {}, createdAt: fixtureSession.createdAt }],
      "/channels/status": {},
      "/channels/flows": [],
      "/nexus/links": { links: [] },
      "/nexus/edges": { edges: [] },
      "/nexus/status": { links: [], edges: [] },
      "/nexus/graph": { nodes: [], edges: [] },
      "/identity/list": { identities: [], codes: [], identityRequired: false },
      "/templates": { templates: [] },
      "/plugins/index": { entries: [], indexUrl: "fixture" },
    };
    return fulfill(responses[apiPath] ?? []);
  });
  await page.routeWebSocket(/\/ws(?:\?|$)/, (socket) => {
    const url = new URL(socket.url());
    if (url.host !== new URL(base).host || url.pathname !== "/ws") {
      state.blockedExternal.push(url.origin);
      void socket.close();
      return;
    }
    state.websocketCount += 1;
    state.sockets.push(socket);
    socket.onMessage((message) => {
      if (message === "ping") socket.send("pong");
    });
  });

  try {
    // Match the existing UI regression fixture: boot the shell first, then use the
    // hash router so startup effects cannot race the initial view selection.
    await page.goto(base, { waitUntil: "domcontentloaded" });
    await page.waitForSelector(".app-shell", { state: "attached" });
    await page.evaluate(async ({ url, id }) => {
      const { useExm } = await import(url) as typeof import("../webui/src/store");
      await useExm.getState().selectSession(id);
    }, { url: `${base}/src/store.ts`, id: fixtureSession.id });
    await eventually(async () => (await observed(page)).connected, "The selected session opened its original WebSocket");
    await page.evaluate(() => { location.hash = "#/nexus"; });
    await page.waitForFunction(() => document.querySelector(".app-shell")?.getAttribute("data-view") === "nexus");
  } catch (error) {
    const body = (await page.locator("body").innerText().catch(() => "")).slice(0, 500);
    const html = (await page.content().catch(() => "")).slice(0, 1_000);
    await context.close();
    throw new Error(`WebUI fixture failed to boot: ${body}\nURL=${page.url()}\nHTML=${html}\nRequests=${JSON.stringify(state.requests)}\n${state.pageErrors.join("\n")}`, { cause: error });
  }

  return {
    page,
    context,
    state,
    async enterDirectory() {
      await page.locator(".pane-wrap .page-head").waitFor({ state: "visible" });
      const headerTabs = page.locator(".pane-wrap .page-head .ant-segmented-item");
      await headerTabs.nth(1).click();
      await page.locator(".pane-wrap .ant-segmented").nth(1).waitFor({ state: "visible" });
      const nexusTabs = page.locator(".pane-wrap .ant-segmented").nth(1).locator(".ant-segmented-item");
      await nexusTabs.nth(2).click();
      await page.getByRole("searchbox").first().waitFor({ state: "visible" });
      await page.locator(".connection-directory").waitFor({ state: "visible" });
      await page.locator(".connection-directory-records, .connection-directory .brand-empty-desc, .connection-directory-error").first().waitFor({ state: "visible" });
    },
    async close() {
      await context.close();
      assert.deepEqual(state.pageErrors, [], "No uncaught browser page errors");
      assert.deepEqual(state.scopeHeaders, [], "Installation directory calls never forward workspace, project, actor or session headers");
      assert.deepEqual(state.blockedExternal, [], "Directory navigation remains local");
    },
    async screenshot(name: string) {
      if (!screenshotDir) return;
      await page.screenshot({ path: path.join(screenshotDir, `${name}.png`), animations: "disabled" });
    },
  };
}

async function eventually(check: () => boolean | Promise<boolean>, note: string, timeoutMs = 5_000): Promise<void> {
  const until = Date.now() + timeoutMs;
  while (!(await check())) {
    assert.ok(Date.now() < until, note);
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
}

function directoryRequests(state: FixtureState): RequestRecord[] {
  return state.requests.filter((request) => request.path === "/connections");
}

function assertReadOnlySince(state: FixtureState, start: number): void {
  const requests = state.requests.slice(start);
  assert.ok(requests.length > 0, "Expected a directory read request");
  assert.deepEqual(requests.filter((request) => request.method !== "GET"), [], "Directory browsing and filtering must remain GET-only");
  const prohibited = requests.filter((request) =>
    /(?:^|\/)(?:discover(?:y)?|probe|login|pair(?:ing)?|task(?:s)?|target|config|stop|credential(?:s)?|secret(?:s)?)(?:\/|$)/i.test(request.path)
    || request.path === "/auth/verify"
    || request.path.startsWith("/llm/"),
  );
  assert.deepEqual(prohibited, [], "Directory browsing must not probe, log in, pair, invoke tasks, switch target/config, stop, or call model APIs");
}

async function checkNoCanary(f: Awaited<ReturnType<typeof fixture>>): Promise<void> {
  const visibleText = await f.page.locator("body").innerText();
  assert.equal(visibleText.includes(secretCanary), false, "Unknown private wire metadata must not be rendered");
  assert.equal([...f.state.pageErrors, ...f.state.consoleErrors].join("\n").includes(secretCanary), false, "Private canary must not leak into browser errors or logs");
}

function directoryCards(page: Page) {
  return page.locator(".connection-directory-records > .connection-directory-card");
}

function cardNamed(page: Page, recordName: string) {
  const name = page.locator(".connection-directory-name").filter({ hasText: recordName });
  return directoryCards(page).filter({ has: name }).first();
}

async function openRecordDetails(page: Page, recordName: string): Promise<void> {
  const card = cardNamed(page, recordName);
  await card.waitFor({ state: "visible" });
  const summary = card.locator("summary");
  await summary.focus();
  await summary.press("Enter");
}

async function observed(page: Page) {
  return page.evaluate(async (origin) => {
    const { useExm } = await import(`${origin}/src/store.ts`) as typeof import("../webui/src/store");
    const { operationContext } = await import(`${origin}/src/operationState.ts`) as typeof import("../webui/src/operationState");
    const s = useExm.getState(); const op = operationContext.getState();
    return { session: s.sessionId, project: s.selectedSession?.workspace, group: s.selectedSession?.groupId,
      selection: s.sessionSelectionRevision, connected: s.wsConnected, running: s.running, live: s.liveOrch,
      target: op.target?.id, targetRevision: op.revision, loading: s.sessionLoading };
  }, base);
}

async function selectProject(page: Page, session: Session) {
  await page.evaluate(async ({ origin, id }) => {
    const { useExm } = await import(`${origin}/src/store.ts`) as typeof import("../webui/src/store");
    await useExm.getState().selectSession(id);
  }, { origin: base, id: session.id });
  await eventually(async () => {
    const state = await observed(page);
    return state.session === session.id && state.project === session.workspace && !state.loading && state.connected;
  }, `The selected session and subscription must both belong to ${session.id}`);
}

function barrier() {
  let release = () => {};
  const wait = new Promise<void>((resolve) => { release = resolve; });
  return { wait, release };
}

function managementPage(records: ConnectionRecord[], url: URL): DirectoryResponse {
  return { ...pageFor(records, url), managementCapabilities: { version: 1, relations: true, enrollment: false, probe: false } };
}

const relationEditor = (page: Page) => page.getByRole("dialog").filter({ has: page.locator(".connection-relation-form") });
const saveRelation = (page: Page) => settledModal(relationEditor(page)).getByRole("button", { name: /^(?:保\s*存|Save)$/ });
async function openRelation(page: Page) {
  await openRecordDetails(page, embeddedAi.displayName);
  await cardNamed(page, embeddedAi.displayName).getByRole("button", { name: "添加展示关系", exact: true }).click();
  const editor = settledModal(relationEditor(page));
  await editor.waitFor();
  return editor;
}

async function selectCandidate(page: Page, account: string) {
  const target = relationEditor(page).locator("#connection-relation-target");
  await eventually(() => target.isEnabled(), "The candidate page is ready");
  await target.click();
  await page.locator(".ant-select-dropdown:visible .ant-select-item-option").filter({ hasText: account }).click();
  await eventually(() => saveRelation(page).isEnabled(), "The explicit selection belongs to this candidate page");
}

async function closeRelation(page: Page, discard: boolean) {
  const editor = relationEditor(page);
  await settledModal(editor).getByRole("button", { name: /^取\s*消$/ }).click();
  const confirm = page.locator(".ant-modal-confirm");
  await settledModal(confirm).getByRole("button", { name: discard ? "放弃修改" : "继续编辑", exact: true }).click();
  await confirm.waitFor({ state: "hidden" });
  await editor.waitFor({ state: discard ? "hidden" : "visible" });
}

// Hold the already received JSON, not the HTTP request. An AbortController alone cannot
// prevent a handler from committing this result when a later selection has taken over.
async function delayNextDirectoryBody(page: Page) {
  const received = barrier();
  const release = barrier();
  const delivered = barrier();
  await page.exposeFunction("holdDirectoryBody", async () => { received.release(); await release.wait; });
  await page.exposeFunction("directoryBodyDelivered", delivered.release);
  await page.evaluate(() => {
    const json = Response.prototype.json;
    Response.prototype.json = async function () {
      if (!this.url || new URL(this.url).pathname !== "/api/connections") return json.call(this);
      Response.prototype.json = json;
      const result = await json.call(this);
      const fixture = window as typeof window & { holdDirectoryBody(): Promise<void>; directoryBodyDelivered(): void };
      await fixture.holdDirectoryBody();
      requestAnimationFrame(() => requestAnimationFrame(() => fixture.directoryBodyDelivered()));
      return result;
    };
  });
  return { received: received.wait, release: release.release, delivered: delivered.wait };
}

function assertSocket(socket: WebSocketRoute, session: Session) {
  const url = new URL(socket.url());
  assert.equal(url.searchParams.get("sessionId"), session.id);
  assert.equal(url.searchParams.get("workspace"), session.workspace);
}

const failures: Array<{ name: string; error: unknown }> = [];
let passed = 0;
let unavailable = false;
let notRun = 0;
async function test(name: string, run: () => Promise<void>): Promise<void> {
  if (process.env.UI_TEST_FILTER && !name.includes(process.env.UI_TEST_FILTER)) return;
  if (unavailable) { notRun++; console.error(`NOT RUN: ${name}`); return; }
  const result = await runIsolatedUiCase({
    run, timeoutMessage: () => `Directory case exceeded its 90-second deadline: ${name}`,
    onTimeout: () => console.error(`Timed out: ${name}`),
    diagnose: async () => { console.error(`Directory contexts remaining: ${ownedContexts.size}`); },
    cleanup: async () => {
      await Promise.all(Array.from(ownedContexts, (context) => context.close()));
      assert.equal(ownedContexts.size, 0);
    },
  });
  unavailable = !result.reusable || !browser?.isConnected();
  if (!result.errors.length) {
    passed += 1;
    console.log(`✓ ${name}`);
  } else {
    failures.push({ name, error: result.errors });
    console.error(`✗ ${name}`, ...result.errors);
  }
}

let browser: Browser | undefined;
try {
  const chromiumPath = process.env.CHROMIUM || await fs.access("/usr/bin/chromium").then(() => "/usr/bin/chromium", () => chromium.executablePath());
  browser = await chromium.launch({ executablePath: chromiumPath, args: ["--no-sandbox", "--disable-dev-shm-usage"] });

  await test("directory loads only a local read-only snapshot and keeps same-name accounts and software AI distinct", async () => {
    const f = await fixture();
    try {
      const before = f.state.requests.length;
      const websocketBefore = f.state.websocketCount;
      await f.enterDirectory();
      await eventually(() => directoryRequests(f.state).length > 0, "Selecting the unified directory should request its snapshot");
      await eventually(async () => (await f.page.locator("body").innerText()).includes("Docs Assistant"), "Directory records did not render");
      assert.equal(f.state.requests.slice(before).some((request) => request.path === "/connections"), true);
      assert.equal(await directoryCards(f.page).locator(".connection-directory-name").filter({ hasText: "Same-name Docs" }).count(), 2,
        "Same source ID in distinct accounts must remain two records");
      assert.equal(await directoryCards(f.page).locator(".connection-directory-name").filter({ hasText: "Docs Assistant" }).count(), 1,
        "Embedded AI must remain an independently typed record");
      assert.ok(directoryRequests(f.state).every((request) => request.query.limit === "50" && Number(request.query.offset ?? "0") === 0),
        "Initial snapshot requests must be bounded to page one");
      assert.equal(f.state.websocketCount, websocketBefore, "Opening the directory must not start another WebSocket activity channel");
      assertReadOnlySince(f.state, before);
      assert.equal(f.state.blockedExternal.length, 0, "Fixture must not attempt external network access");
      await checkNoCanary(f);
    } finally {
      await f.close();
    }
  });

  await test("support matrix separates simulations from hardware and members without loading or granting access 390px", async () => {
    const f = await fixture({ width: 390, height: 844 });
    const { page, state } = f;
    try {
      state.directoryResponder = () => ({ status: 404, body: { error: "unsupported" } });
      await f.enterDirectory();
      await page.locator(".connection-directory-error").getByText(/不支持只读连接目录接口/).waitFor();
      const original = await observed(page);
      const requests = state.requests.length, sockets = state.websocketCount;
      const matrix = page.locator(".connection-directory-support");
      const toggle = matrix.locator("summary");
      assert.match(await toggle.innerText(), /连接器支持矩阵/);
      await toggle.focus();
      await toggle.press("Enter");
      await matrix.locator("dl").waitFor({ state: "visible" });
      const rows = await matrix.locator("dt").evaluateAll((terms) => Object.fromEntries(terms.map((term) => {
        const description = term.nextElementSibling;
        if (description?.tagName !== "DD" || !description.textContent?.trim()) {
          throw new Error(`Missing support description for ${term.textContent}`);
        }
        return [term.textContent, description.textContent];
      })));
      assert.equal(Object.keys(rows).length, 5);
      assert.match(rows["目录管理"], /登记、探测与执行未开放/);
      assert.match(rows["协议设计"], /需要各自的执行授权/);
      assert.match(rows["模拟验证"], /脚本 AI 独立任务.+层级成员与平级成员调度均不可用/);
      assert.match(rows["真实产品与硬件"], /未验证.+不支持音频播放和摄像头采集/);
      assert.match(rows["后续范围"], /GUI、新厂商和额外设备协议.+不在本次支持范围/);
      assert.equal(await matrix.locator("a,button,input").count(), 0);
      assert.ok(await matrix.evaluate((e) => e.scrollWidth <= e.clientWidth + 1));
      await matrix.evaluate((e) => e.scrollIntoView({ block: "start" }));
      await f.screenshot("directory-support-matrix-390");
      await toggle.press("Space");
      await matrix.locator("dl").waitFor({ state: "hidden" });
      assert.deepEqual(await observed(page), original);
      assert.equal(state.websocketCount, sockets);
      assert.equal(state.requests.length, requests);
      assert.equal(directoryRequests(state).length, 1);
      assert.equal(await directoryCards(page).count(), 0);
    } finally { await f.close(); }
  });

  await test("type/source filters and search issue bounded GET queries and restore defaults", async () => {
    const f = await fixture();
    try {
      await f.enterDirectory();
      await eventually(() => directoryRequests(f.state).length >= 1, "Initial directory request missing");
      const baseline = f.state.requests.length;
      const search = f.page.getByRole("searchbox").first();
      await search.fill("Docs Assistant");
      await search.press("Enter");
      await eventually(() => directoryRequests(f.state).some((request) => request.query.search === "Docs Assistant"), "Search request was not issued");
      await eventually(async () => await directoryCards(f.page).count() === 1, "Search results did not settle");
      const filters = f.page.locator(".connection-directory-filters").getByRole("combobox");
      await filters.nth(0).click();
      await f.page.locator(".ant-select-dropdown:visible .ant-select-item-option").filter({ hasText: /软件 \/ 服务|Software/ }).click();
      await eventually(() => directoryRequests(f.state).some((request) => request.query.kind === "software"), "Type filter request was not issued");
      await f.page.locator(".connection-directory .brand-empty-desc").waitFor({ state: "visible" });
      await filters.nth(1).click();
      await f.page.locator(".ant-select-dropdown:visible .ant-select-item-option").filter({ hasText: /软件登记|software/i }).click();
      await eventually(() => directoryRequests(f.state).some((request) => request.query.sourceKind === "software"), "Source filter request was not issued");
      const reset = f.page.getByRole("button", { name: /恢复默认|清除筛选|reset filters|clear filters/i });
      await reset.click();
      await eventually(() => {
        const query = directoryRequests(f.state).at(-1)?.query ?? {};
        return !query.search && !query.kind && !query.sourceKind && query.offset === "0";
      }, "Restoring defaults must clear filters and return to the first page");
      assertReadOnlySince(f.state, baseline);
      await checkNoCanary(f);
    } finally {
      await f.close();
    }
  });

  await test("details show typed identity and explicit software-AI relation without implying authorization", async () => {
    const f = await fixture();
    try {
      const baseline = f.state.requests.length;
      await f.enterDirectory();
      await eventually(async () => (await f.page.locator("body").innerText()).includes("Docs Assistant"), "AI record did not render");
      await openRecordDetails(f.page, "Docs Assistant");
      const detail = cardNamed(f.page, "Docs Assistant").locator(".connection-directory-detail");
      await detail.waitFor({ state: "visible" });
      await detail.getByText("Same-name Docs", { exact: false }).waitFor();
      const detailText = await detail.innerText();
      assert.match(detailText, /external_agent|software|外部|软件/i, "Details must distinguish the AI resource type and source");
      assert.match(detailText, /unknown|未知|not authorized|未授权/i, "No directory row or relation may imply execution authorization");
      assert.match(detailText, /embedded_in|embedded-in|内置|嵌入/i, "Relationship type should be visible in details");
      assertReadOnlySince(f.state, baseline);
      await checkNoCanary(f);
    } finally {
      await f.close();
    }
  });

  await test("unverified display-only records do not invent capabilities and legacy Nexus list stays available", async () => {
    const f = await fixture();
    try {
      f.state.directoryResponder = (url) => {
        const record = makeRecord(801, "software", "Unverified display-only service", "software", "unverified-service");
        record.capabilities = [];
        record.capabilitiesTotal = 0;
        return { body: pageFor([record], url) };
      };
      await f.enterDirectory();
      await eventually(async () => (await f.page.locator("body").innerText()).includes("Unverified display-only service"),
        "Display-only connection did not render");
      await openRecordDetails(f.page, "Unverified display-only service");
      const details = cardNamed(f.page, "Unverified display-only service").locator(".connection-directory-detail");
      await details.getByText(/没有可显示的能力声明|no capability declarations/i).waitFor();
      assert.equal(await details.locator(".connection-directory-capabilities li").count(), 0,
        "A product/source name cannot synthesize a capability");

      const beforeOpeningLegacyList = f.state.requests.length;
      const nexusTabs = f.page.locator(".pane-wrap .ant-segmented").nth(1).locator(".ant-segmented-item");
      assert.equal(await nexusTabs.count(), 3, "Legacy topology/list tabs must remain alongside the directory");
      await nexusTabs.nth(1).click();
      await f.page.locator(".pane-wrap .ant-segmented").nth(1).waitFor({ state: "visible" });
      await eventually(() => f.state.requests.some((request) => request.path === "/nexus/links" && request.method === "GET"),
        "The existing Nexus source list must remain reachable");
      assertReadOnlySince(f.state, beforeOpeningLegacyList);
    } finally {
      await f.close();
    }
  });

  await test("pagination follows the server cursor and returns to its previous page", async () => {
    const f = await fixture();
    try {
      f.state.directoryResponder = (url) => defaultDirectoryReply(url);
      await f.enterDirectory();
      await eventually(() => directoryRequests(f.state).length > 0, "First page was not loaded");
      const baseline = f.state.requests.length;
      const next = f.page.getByRole("button", { name: /下一页|next/i });
      await next.waitFor({ state: "visible" });
      await next.click();
      await eventually(() => directoryRequests(f.state).some((request) => request.query.offset === "50"), "Next page request missing");
      const second = directoryRequests(f.state).find((request) => request.query.offset === "50");
      assert.equal(second?.query.cursor, nextCursor, "Offset pagination must be bound to the server-issued cursor");
      await eventually(async () => (await f.page.locator("body").innerText()).includes("Software fixture 58"), "Second page contents did not render");
      const previous = f.page.getByRole("button", { name: /上一页|previous/i });
      await previous.click();
      await eventually(() => directoryRequests(f.state).some((request) => request.query.offset === "0"), "Previous page request missing");
      assertReadOnlySince(f.state, baseline);
    } finally {
      await f.close();
    }
  });

  await test("empty directory state is explicit and contains no phantom records", async () => {
    const f = await fixture();
    try {
      f.state.directoryResponder = (url) => ({ body: pageFor([], url) });
      await f.enterDirectory();
      await f.page.locator(".brand-empty-desc").waitFor({ state: "visible" });
      assert.equal(await directoryCards(f.page).count(), 0);
      assert.equal(await f.page.locator(".connection-directory-error").count(), 0);
    } finally {
      await f.close();
    }
  });

  await test("initial failure, stale refresh failure, and retry preserve truthful directory state", async () => {
    const f = await fixture();
    try {
      let mode: "fail-first" | "normal" | "fail-refresh" = "fail-first";
      f.state.directoryResponder = (url, call) => {
        if (mode === "fail-first") return { status: 503, body: { error: "fixture initial failure" } };
        if (mode === "fail-refresh") return { status: 503, body: { error: "fixture refresh failure" } };
        return { body: pageFor([docsA], url) };
      };
      await f.enterDirectory();
      await eventually(() => f.page.locator(".connection-directory-error").count().then((count) => count > 0), "Initial read failure should be visible");
      assert.equal(await directoryCards(f.page).count(), 0, "A first-load failure has no stale records to invent");
      mode = "normal";
      await f.page.locator(".connection-directory-error").getByRole("button").click();
      await eventually(async () => (await f.page.locator("body").innerText()).includes("Same-name Docs"), "Retry did not load current records");
      mode = "fail-refresh";
      const refresh = f.page.locator(".connection-directory-actions").getByRole("button").first();
      await refresh.click();
      await eventually(() => f.page.locator(".connection-directory-error").count().then((count) => count > 0), "Refresh failure should be visible");
      assert.equal(await directoryCards(f.page).filter({ hasText: "Same-name Docs" }).count(), 1, "Refresh failure must retain the last successful records");
      mode = "normal";
      await f.page.locator(".connection-directory-error").getByRole("button").click();
      await eventually(() => f.page.locator(".connection-directory-error").count().then((count) => count === 0), "Successful retry should clear the refresh error");
      assert.equal(await directoryCards(f.page).filter({ hasText: "Same-name Docs" }).count(), 1);
      await checkNoCanary(f);
    } finally {
      await f.close();
    }
  });

  await test("late search response A cannot replace the newer response B", async () => {
    const f = await fixture();
    try {
      f.state.directoryResponder = (url) => {
        const query = url.searchParams.get("search") ?? "";
        const record = makeRecord(query === "A" ? 701 : 702, "software", query === "A" ? "Result A" : "Result B");
        return { body: pageFor([record], url), delayMs: query === "A" ? 700 : 40 };
      };
      await f.enterDirectory();
      await eventually(() => directoryRequests(f.state).length > 0, "Initial request missing");
      const baseline = f.state.requests.length;
      const search = f.page.getByRole("searchbox").first();
      await search.fill("A");
      await search.press("Enter");
      await eventually(() => directoryRequests(f.state).some((request) => request.query.search === "A"), "A request missing");
      await search.fill("B");
      await search.press("Enter");
      await eventually(() => directoryRequests(f.state).some((request) => request.query.search === "B"), "B request missing");
      await f.page.getByText("Result B", { exact: true }).waitFor();
      await f.page.waitForTimeout(850);
      assert.equal(await f.page.getByText("Result B", { exact: true }).count(), 1);
      assert.equal(await f.page.getByText("Result A", { exact: true }).count(), 0, "Stale response must not overwrite the current filter result");
      assertReadOnlySince(f.state, baseline);
    } finally {
      await f.close();
    }
  });

  await test("expired pagination cursor keeps stale records until explicit first-page recheck", async () => {
    const f = await fixture();
    let release = () => {};
    const recheckResponse = new Promise<void>((resolve) => { release = resolve; });
    try {
      let rechecking = false;
      let held = false;
      f.state.directoryResponder = async (url) => {
        if (Number(url.searchParams.get("offset") ?? 0) > 0) return { status: 409, body: { error: "fixture cursor expired" } };
        if (rechecking) { held = true; await recheckResponse; }
        return { body: pageFor(baseRecords, url) };
      };
      await f.enterDirectory();
      await eventually(() => directoryRequests(f.state).length > 0, "First page was not loaded");
      const firstPageNames = await directoryCards(f.page).locator(".connection-directory-name").allTextContents();
      await f.page.getByRole("button", { name: /下一页|next/i }).click();
      await eventually(() => f.page.getByText(/游标.*失效|cursor.*expired/i).count().then((count) => count > 0),
        "A stale cursor conflict should be visible without exposing its response body");
      assert.deepEqual(
        await directoryCards(f.page).locator(".connection-directory-name").allTextContents(),
        firstPageNames,
        "A cursor failure must preserve the last successful page",
      );
      assert.equal(await f.page.getByRole("button", { name: /重查当前筛选|recheck/i }).count() > 0, true,
        "A cursor conflict needs an explicit recheck action");
      const beforeRecheck = directoryRequests(f.state).length;
      rechecking = true;
      const returned = f.page.waitForResponse((response) => {
        const url = new URL(response.url());
        return url.pathname === "/api/connections" && url.searchParams.get("offset") === "0" && !url.searchParams.has("cursor");
      });
      await f.page.getByRole("button", { name: /重查当前筛选|recheck/i }).first().click();
      await eventually(() => held && directoryRequests(f.state).length === beforeRecheck + 1
        && directoryRequests(f.state).at(-1)?.query.offset === "0"
        && directoryRequests(f.state).at(-1)?.query.cursor === undefined,
      "Explicit recheck must discard the old cursor and return to page one");
      assert.deepEqual(await directoryCards(f.page).locator(".connection-directory-name").allTextContents(), firstPageNames,
        "An in-flight recheck must keep the last successful page instead of inventing fresh data");
      await f.page.locator(".connection-directory-error").waitFor({ state: "visible" });
      assert.equal(await f.page.getByRole("button", { name: /下一页|next/i }).isDisabled(), true,
        "Paging remains disabled while retained records are stale and the new snapshot is pending");
      release();
      const response = await returned;
      assert.equal(response.status(), 200);
      await response.finished();
      await f.page.locator(".connection-directory-error").waitFor({ state: "hidden" });
      await eventually(() => f.page.getByRole("button", { name: /下一页|next/i }).isEnabled(),
        "Only the completed current snapshot enables its next-page cursor");
      assert.deepEqual(await directoryCards(f.page).locator(".connection-directory-name").allTextContents(), firstPageNames);
      assert.equal(await f.page.locator(".connection-directory-error").count(), 0);
      assert.equal(directoryRequests(f.state).length, beforeRecheck + 1, "The explicit recheck sends once, without automatic retries");
    } finally {
      release();
      await f.close();
    }
  });

  await test("malformed directory payload fails closed instead of rendering partial records", async () => {
    const f = await fixture();
    try {
      f.state.directoryResponder = (url) => {
        const malformed = structuredClone(pageFor([docsA], url));
        malformed.records[0].capabilitiesTotal = 0;
        return { body: malformed };
      };
      await f.enterDirectory();
      await eventually(() => f.page.locator(".connection-directory-error").count().then((count) => count > 0),
        "Malformed record totals should be rejected");
      assert.equal(await directoryCards(f.page).count(), 0, "Invalid records must not be partially displayed");
      assert.equal(await f.page.locator(".brand-empty-desc").count(), 0, "Invalid data must not be presented as an empty directory");
      await checkNoCanary(f);
    } finally {
      await f.close();
    }
  });

  await test("old gateway without management capability never exposes a relation write fallback", async () => {
    const f = await fixture();
    try {
      const baseline = f.state.requests.length;
      await f.enterDirectory();
      await openRecordDetails(f.page, "Docs Assistant");
      const button = cardNamed(f.page, "Docs Assistant").getByRole("button", { name: /添加展示关系|Add display relation/ });
      assert.equal(await button.isDisabled(), true);
      assert.equal(await f.page.locator(".connection-directory-relations").getByRole("button").count(), 0);
      assertReadOnlySince(f.state, baseline);
    } finally { await f.close(); }
  });

  await test("relation draft survives discard cancellation and rejects conflict without replay", async () => {
    const f = await fixture();
    try {
      f.state.directoryResponder = (url) => ({ body: { ...pageFor([docsA, docsB, embeddedAi], url),
        managementCapabilities: { version: 1, relations: true, enrollment: false, probe: false } } });
      f.state.relationResponder = () => ({ status: 409, body: { error: "fixture concurrent relation revision", code: "revision_conflict" } });
      await f.enterDirectory();
      await openRecordDetails(f.page, "Docs Assistant");
      await cardNamed(f.page, "Docs Assistant").getByRole("button", { name: /移除展示关系|Remove display relation/ }).click();
      const editor = settledModal(relationEditor(f.page));
      await editor.getByRole("button", { name: /^(?:取\s*消|Cancel)$/ }).click();
      const confirm = f.page.locator(".ant-modal-confirm");
      await confirm.waitFor({ state: "visible" });
      await settledModal(confirm).getByRole("button", { name: /继续编辑|Keep editing/, exact: true }).click();
      await confirm.waitFor({ state: "hidden" });
      assert.equal(await editor.isVisible(), true);
      assert.ok((await editor.innerText()).includes(embeddedAi.reference.connectionId));
      await editor.getByRole("button", { name: /移除展示关系|Remove display relation/, exact: true }).click();
      await eventually(() => f.state.requests.some((request) => request.method === "PUT"), "Explicit relation removal missing");
      await editor.locator(".ant-alert-error").waitFor({ state: "visible" });
      assert.equal(await editor.getByRole("button", { name: /移除展示关系|Remove display relation/, exact: true }).isDisabled(), true);
      const writes = f.state.requests.filter((request) => request.method === "PUT");
      assert.equal(writes.length, 1, "Conflict must not automatically retry or rebase");
      const body = writes[0].body as { connection: unknown; action: string; relation: { id: string; revision: number }; expectedRevision: number };
      assert.deepEqual(body.connection, embeddedAi.reference);
      assert.equal(body.action, "remove");
      assert.equal(body.relation.id, relationId);
      assert.equal(body.expectedRevision, 1);
      assert.equal(f.state.requests.some((request) => request.method !== "GET" && /(?:target|config|nexus\/edges|probe|pair|credential)/.test(request.path)), false);
      await checkNoCanary(f);
    } finally { await f.close(); }
  });

  await test("plugin source navigation delegates locally without credential, probe, or lifecycle writes", async () => {
    const f = await fixture();
    try {
      const plugin = structuredClone(docsA);
      plugin.sourceRef.kind = "plugin";
      plugin.sourceRef.sourceId = "fixture-plugin";
      plugin.sourceRef.scope = { instanceId, authorityId: "core.plugins", accountId: "local_configuration" };
      plugin.relations = [];
      plugin.sourceEditTarget = { surface: "plugins", sourceId: "fixture-plugin" };
      f.state.reads.set("/plugins", { plugins: ["fixture-plugin", "fixture-plugin-extra"].map((id) => ({
        id, name: "Shared plugin", description: id, version: "1", form: "builtin", enabled: false,
        capabilities: { tools: 0, watch: false, resources: 0, process: false },
      })) });
      plugin.readiness = { ...plugin.readiness, enabled: false, availability: "disabled", reasons: ["source_disabled"] };
      f.state.directoryResponder = (url) => ({ body: pageFor([plugin], url) });
      await f.enterDirectory();
      await openRecordDetails(f.page, plugin.displayName);
      const baseline = f.state.requests.length;
      await cardNamed(f.page, plugin.displayName).getByRole("button", { name: /前往原插件管理|Open original plugin manager/ }).click();
      await eventually(() => f.page.url().endsWith("#/plugins/source/fixture-plugin"), "Plugin source deep link missing");
      await f.page.locator(".plugins-pane").waitFor({ state: "visible" });
      assert.equal(await f.page.locator(".plugins-pane input").first().inputValue(), "fixture-plugin");
      const plugins = f.page.locator(".plugins-pane .card-grid");
      await plugins.getByText("fixture-plugin", { exact: true }).waitFor();
      assert.equal(await plugins.getByRole("switch").count(), 1);
      assert.equal(await plugins.getByRole("switch").getAttribute("aria-checked"), "false");
      await f.page.evaluate(() => { location.hash = "#/plugins/source/fixture-plugin-extra"; });
      await plugins.getByText("fixture-plugin-extra", { exact: true }).waitFor();
      assert.equal(await plugins.getByRole("switch").count(), 1);
      await f.page.getByRole("link", { name: "返回连接目录" }).press("Enter");
      await cardNamed(f.page, plugin.displayName).getByText("已停用", { exact: true }).first().waitFor();
      assert.equal(await directoryCards(f.page).count(), 1);
      assert.equal(new URL(f.page.url()).hash, "#/nexus/directory");
      assert.equal(f.state.directoryCalls, 2);
      assert.deepEqual(f.state.requests.slice(baseline).filter((request) => request.method !== "GET"), []);
      assert.equal(f.state.requests.slice(baseline).some((request) => /(?:credentials|probe|install|update|target)/.test(request.path)), false);
    } finally { await f.close(); }
  });

  await test("device navigation and sidebar changes preserve A live socket, channel and global target", async () => {
    const f = await fixture();
    const { page, state } = f;
    try {
      const channel = page.locator('tr[data-row-key="channel-a"]');
      await channel.getByText(/Fixture/).waitFor();
      const binding = await channel.locator(".ant-tag").allTextContents();
      const device = makeRecord(603, "device", "Local unpaired camera", "device", "candidate-b", "local_configuration");
      device.sourceRef.scope.authorityId = "core.devices";
      device.sourceEditTarget.surface = "device_pairing";
      device.device = { kind: "camera", transport: "wifi_http_jpeg", pairing: "unpaired", status: "unpaired", backend: "not_observed", experimentEnabled: true };
      device.sourceRef.lifecycle = { state: "legacy_unresolved" };
      device.sourceRef.revision = "unversioned";
      device.capabilities = [{ name: "device.image_capture", role: "sensor", origin: "device_declaration", effects: ["privacy", "unknown"], verification: "unverified", authorization: "unknown" }];
      const { reference: _ref, registrationState: _state, ...candidate } = device;
      state.directoryResponder = (url) => ({ body: { ...pageFor([device], url), records: [candidate] } });
      const socket = state.sockets.at(-1)!;
      assertSocket(socket, fixtureSession);
      const emit = (delta: string) => socket.send(JSON.stringify({ type: "orchestrator.token", sessionId: fixtureSession.id, payload: { delta } }));
      emit("A-before");
      await eventually(async () => (await observed(page)).live === "A-before", "The original WS carries live session A");
      const original = await observed(page);
      assert.equal(original.target, "fixture");
      const start = state.requests.length;
      await f.enterDirectory();
      await openRecordDetails(page, device.displayName);
      await cardNamed(page, device.displayName).getByRole("button", { name: "前往原设备管理" }).press("Enter");
      const hint = page.getByTestId("device-panel").getByText(/目录来源：candidate-b/);
      await hint.waitFor();
      assert.ok(await hint.evaluate((el) => el === document.activeElement));
      assert.deepEqual(await observed(page), original);
      assertReadOnlySince(state, start);
      await page.locator(".operation-target-trigger").click();
      await page.locator('[data-target-key="group:default"]:enabled').click();
      await eventually(async () => (await observed(page)).target === "default" && state.requests.some((r) => r.path === "/sessions" && r.query.target === "default"), "Default B refreshes only the candidate list");
      const changed = await observed(page);
      assert.ok(changed.targetRevision > original.targetRevision);
      assert.deepEqual(changed, { ...original, target: "default", targetRevision: changed.targetRevision });
      assert.equal(state.directoryCalls, 1);
      await page.locator(".channels-pane .page-head .ant-segmented-item").filter({ hasText: "账号通道" }).click();
      await channel.waitFor();
      assert.deepEqual(await channel.locator(".ant-tag").allTextContents(), binding);
      emit("-after");
      await eventually(async () => (await observed(page)).live === "A-before-after", "A's original subscription is still delivering while browsing B");
      assert.deepEqual(await observed(page), { ...changed, live: "A-before-after", running: true });
      assert.equal(state.sockets.at(-1), socket);
      assert.deepEqual(state.requests.slice(start).filter((r) => r.method !== "GET" || r.path.startsWith("/nexus/devices")), []);
      assert.deepEqual(directoryRequests(state).map((r) => r.query), [{ limit: "50", offset: "0" }]);
      await page.evaluate((id) => { location.hash = `#/chat/${id}`; }, otherSession.id);
      await eventually(async () => {
        const s = await observed(page);
        return s.session === otherSession.id && s.project === otherSession.workspace && s.connected && !s.loading;
      }, "Explicit chat deep links still open the selected workspace");
      assertSocket(state.sockets.at(-1)!, otherSession);
      assert.equal((await observed(page)).targetRevision, changed.targetRevision);
      assert.deepEqual(state.requests.slice(start).filter((r) => r.method !== "GET"), []);
    } finally { await f.close(); }
  });

  await test("Nexus source routing selects the exact local ID and refuses an identically named remote source 390px", async () => {
    const f = await fixture({ width: 390, height: 844 });
    const { page, state } = f;
    try {
      const before = state.requests.length;
      const local = makeRecord(604, "external_agent", "Local source", "nexus", "agent-a", "local_configuration");
      local.sourceRef.scope.authorityId = "core.nexus.links";
      const remote = makeRecord(605, "external_agent", "Other account", "nexus", "agent-a", "remote");
      remote.sourceRef.scope.authorityId = "core.nexus.links";
      state.reads.set("/nexus/links", { links: ["agent-a-extra", "agent-a"].map((id) => ({ id, name: "agent-a", enabled: false, kind: "custom" })) });
      state.directoryResponder = (url) => ({ body: managementPage([local, remote], url) });
      await f.enterDirectory();
      await page.getByText(/探测可能访问外部服务或启动本机进程/).waitFor();
      await openRecordDetails(page, remote.displayName);
      assert.ok(await cardNamed(page, remote.displayName).locator(".connection-directory-source-action button").isDisabled());
      await openRecordDetails(page, local.displayName);
      assert.equal(await page.locator('.connection-directory input[type="password"], .connection-directory textarea').count(), 0);
      await cardNamed(page, local.displayName).getByRole("button", { name: "前往现有 Nexus 列表" }).press("Enter");
      const links = page.locator(".nexus-link-card");
      await links.locator("span.mono").filter({ hasText: /^agent-a$/ }).waitFor();
      assert.equal(await links.count(), 1);
      assert.equal(await links.getByText("agent-a-extra", { exact: true }).count(), 0);
      await page.locator(".nexus-panel .ant-segmented-item").filter({ hasText: "连接目录" }).click();
      await cardNamed(page, local.displayName).waitFor();
      assert.equal(await directoryCards(page).count(), 2);
      assertReadOnlySince(state, before);
    } finally { await f.close(); }
  });

  await test("project switch rejects late A directory after B has opened a relation draft", async () => {
    const f = await fixture();
    const { page, state } = f;
    const hold = await delayNextDirectoryBody(page);
    try {
      const before = state.requests.length;
      const late = makeRecord(610, "software", "Original A only");
      state.directoryResponder = (url, call) => ({ body: managementPage(call === 1 ? [late] : [embeddedAi, docsB], url) });
      await page.evaluate(() => { location.hash = "#/nexus/directory"; });
      await hold.received;
      await selectProject(page, otherSession);
      assertSocket(state.sockets.at(-1)!, otherSession);
      const draft = await openRelation(page);
      await selectCandidate(page, "account-beta");
      const original = await draft.locator("code").allTextContents();
      assert.deepEqual(original.map((line) => JSON.parse(line)), [embeddedAi.reference, docsB.reference]);
      hold.release(); await hold.delivered;
      assert.deepEqual(await directoryCards(page).locator(".connection-directory-name").allTextContents(), [embeddedAi.displayName, docsB.displayName]);
      assert.deepEqual(await draft.locator("code").allTextContents(), original);
      assert.equal(await saveRelation(page).isEnabled(), true);
      assert.equal(state.directoryCalls, 3);
      assertReadOnlySince(state, before);
      await closeRelation(page, true);
    } finally { hold.release(); await f.close(); }
  });

  await test("candidate responses cannot restore a former choice or override a newer draft 390px", async () => {
    const f = await fixture({ width: 390, height: 844 });
    const { page, state } = f;
    let delayed: Awaited<ReturnType<typeof delayNextDirectoryBody>> | undefined;
    try {
      const start = state.requests.length;
      const alpha = { ...docsA, displayName: "First source" };
      const beta = { ...docsB, displayName: "Second source" };
      state.directoryResponder = (url) => ({ body: managementPage([embeddedAi, alpha, beta], url) });
      await f.enterDirectory();
      const editor = await openRelation(page);
      await selectCandidate(page, "account-alpha");
      const search = editor.getByRole("searchbox");
      delayed = await delayNextDirectoryBody(page);
      await search.fill("First"); await search.press("Enter"); await delayed.received;
      assert.equal(await saveRelation(page).isDisabled(), true);
      await search.fill("Second"); await search.press("Enter");
      await editor.getByText(/本页没有原先选中的登记版本/).waitFor();
      assert.equal(await saveRelation(page).isDisabled(), true);
      await selectCandidate(page, "account-beta");
      delayed.release(); await delayed.delivered;
      assert.deepEqual(JSON.parse(await editor.locator("code").last().innerText()), beta.reference);
      assert.equal(await saveRelation(page).isEnabled(), true);
      await search.press("Enter");
      await editor.getByText(/候选清单已更新/).waitFor();
      assert.equal(await saveRelation(page).isDisabled(), true, "A byte-identical successful search still requires a new choice");
      await selectCandidate(page, "account-beta");
      await closeRelation(page, false);
      assert.equal(await search.inputValue(), "Second");
      assert.deepEqual(JSON.parse(await editor.locator("code").last().innerText()), beta.reference);
      assert.equal(await saveRelation(page).isEnabled(), true);
      await f.screenshot("directory-candidate-original-390");
      await closeRelation(page, true);
      assertReadOnlySince(state, start);
    } finally { delayed?.release(); await f.close(); }
  });

  await test("project ABA retires the original draft through late candidate reads and cancelled navigation", async () => {
    const f = await fixture();
    const { page, state } = f;
    let delayed: Awaited<ReturnType<typeof delayNextDirectoryBody>> | undefined;
    try {
      const before = state.requests.length;
      state.directoryResponder = (url) => ({ body: managementPage([docsA, docsB, embeddedAi], url) });
      await page.evaluate(() => { location.hash = "#/nexus/directory"; });
      const editor = await openRelation(page);
      await selectCandidate(page, "account-beta");
      const anchor = await editor.locator("code").allTextContents();
      const original = await observed(page);
      const cancelled = barrier();
      page.once("dialog", async (prompt) => { await prompt.dismiss(); cancelled.release(); });
      await page.evaluate(() => { location.hash = "#/nexus"; });
      await cancelled.wait;
      await eventually(() => new URL(page.url()).hash === "#/nexus/directory", "Cancelled navigation must restore the accepted deep link");
      assert.deepEqual(await editor.locator("code").allTextContents(), anchor);
      delayed = await delayNextDirectoryBody(page);
      await editor.getByRole("searchbox").press("Enter"); await delayed.received;
      await selectProject(page, otherSession);
      await editor.getByText(/原草稿仅供核对/).waitFor();
      await eventually(() => state.directoryCalls === 4, "B loads its own page, with no candidate reads on the stale draft");
      await selectProject(page, fixtureSession);
      await eventually(() => state.directoryCalls === 5, "A must start at a fresh first page after ABA");
      delayed.release(); await delayed.delivered;
      assertSocket(state.sockets.at(-1)!, fixtureSession);
      assert.ok((await observed(page)).selection > original.selection);
      assert.equal((await observed(page)).targetRevision, original.targetRevision);
      assert.equal(await saveRelation(page).isDisabled(), true);
      assert.equal(await editor.locator("#connection-relation-target").isDisabled(), true);
      assert.deepEqual(await editor.locator("code").allTextContents(), anchor);
      await closeRelation(page, false);
      assert.equal(await saveRelation(page).isDisabled(), true);
      await closeRelation(page, true);
      await cardNamed(page, embeddedAi.displayName).waitFor();
      assertReadOnlySince(state, before);
    } finally { delayed?.release(); await f.close(); }
  });

  await test("late relation receipt stays on A after switching to B during an edit", async () => {
    const f = await fixture();
    const { page, state } = f;
    const held = barrier();
    try {
      const start = state.requests.length;
      const b = makeRecord(615, "software", "B current directory");
      let switched = false;
      state.directoryResponder = (url) => ({ body: managementPage(switched ? [b] : [docsA, docsB, embeddedAi], url) });
      state.relationResponder = async () => {
        await held.wait;
        return { body: { relationId, revision: 2, removed: false, managementOnly: true, executionAuthorization: "unknown" } };
      };
      await f.enterDirectory();
      await openRecordDetails(page, embeddedAi.displayName);
      await cardNamed(page, embeddedAi.displayName).getByRole("button", { name: "编辑展示关系" }).click();
      const editor = settledModal(relationEditor(page));
      await editor.waitFor();
      await selectCandidate(page, "account-beta");
      await saveRelation(page).click();
      const writes = () => state.requests.slice(start).filter((r) => r.method !== "GET");
      await eventually(() => writes().length === 1, "A's edit must actually be submitted before leaving");
      assert.equal(await saveRelation(page).getAttribute("aria-busy"), "true");
      assert.equal(await saveRelation(page).isDisabled(), true);
      assert.deepEqual(writes(), [{ method: "PUT", path: `/connections/${embeddedAi.reference.connectionId}/relations`, query: {}, body: {
        connection: embeddedAi.reference, action: "upsert", expectedRevision: 1,
        relation: { id: relationId, revision: 2, kind: "embedded_in", from: embeddedAi.reference, to: docsB.reference },
      } }]);
      switched = true;
      await selectProject(page, otherSession);
      await cardNamed(page, b.displayName).waitFor();
      await editor.getByText(/原草稿仅供核对/).waitFor();
      const calls = state.directoryCalls;
      held.release();
      await editor.getByText(/已收到原关系的保存回执/).waitFor();
      assert.ok(await saveRelation(page).isDisabled());
      assert.deepEqual((await editor.locator("code").allTextContents()).map((line) => JSON.parse(line)), [embeddedAi.reference, docsB.reference]);
      await closeRelation(page, true);
      assert.deepEqual(await directoryCards(page).locator(".connection-directory-name").allTextContents(), [b.displayName]);
      assert.equal(state.directoryCalls, calls, "A must not issue a refresh using B's page or query");
      assert.equal(writes().length, 1);
      assertSocket(state.sockets.at(-1)!, otherSession);
    } finally { held.release(); await f.close(); }
  });

  await test("unconfirmed and mismatched relation receipts require a fresh read and never replay", async () => {
    const f = await fixture({ width: 420, height: 480 });
    const { page, state } = f;
    try {
      const start = state.requests.length;
      state.directoryResponder = (url) => ({ body: managementPage([docsB, embeddedAi], url) });
      await f.enterDirectory();
      for (const [index, scenario] of [
        { status: 202, match: /保存结果未确认/ },
        { status: 200, match: /保存回执与本次关系不符/ },
        { status: 503, match: /关系已保存.*审计未确认/ },
      ].entries()) {
        state.relationResponder = (request) => ({ status: scenario.status, body: scenario.status === 503
          ? { error: secretCanary, code: "audit_unconfirmed", committed: true }
          : { relationId: scenario.status === 200 ? relationId : (request.relation as { id: string }).id,
            revision: 1, removed: false, managementOnly: true, executionAuthorization: "unknown" } });
        const card = cardNamed(page, embeddedAi.displayName);
        if (!await card.locator("details").evaluate((e) => e.hasAttribute("open"))) await openRecordDetails(page, embeddedAi.displayName);
        const add = card.getByRole("button", { name: "添加展示关系" });
        await add.click();
        const editor = settledModal(relationEditor(page));
        await editor.waitFor();
        await selectCandidate(page, "account-beta");
        const reads = state.directoryCalls;
        await saveRelation(page).click();
        await editor.getByText(scenario.match).waitFor();
        assert.equal(await saveRelation(page).getAttribute("aria-busy"), "false");
        assert.equal(await saveRelation(page).isDisabled(), true);
        await closeRelation(page, false);
        assert.equal(await saveRelation(page).isDisabled(), true);
        await checkNoCanary(f);
        await closeRelation(page, true);
        await page.locator(".connection-directory-error").waitFor();
        assert.ok(await add.isDisabled());
        assert.equal(state.directoryCalls, reads);
        await page.locator(".connection-directory-error").getByRole("button").click();
        await eventually(() => add.isEnabled(), "An explicit recheck restores only the fresh page");
        assert.equal(state.directoryCalls, reads + 1);
        const writes = state.requests.slice(start).filter((r) => r.method !== "GET");
        assert.equal(writes.length, index + 1);
        assert.equal(new Set(writes.map((r) => (r.body as { relation: { id: string } }).relation.id)).size, writes.length);
      }
    } finally { await f.close(); }
  });

  await test("foreign scopes, malformed relations and conflicting source routes fail closed before rendering", async () => {
    const f = await fixture();
    const { page, state } = f;
    try {
      const start = state.requests.length;
      const corruptions: Array<(r: ConnectionRecord) => void> = [
        (r) => { r.sourceRef.scope.projectId = "private-project"; },
        (r) => { r.sourceEditTarget.sourceId = "other-source"; },
        (r) => { r.sourceEditTarget.surface = "plugins"; },
        (r) => { r.sourceRef.scope.instanceId = generation(807); },
        (r) => { r.reference.generation = "00000000-0000-1000-8000-000000000123"; },
        (r) => { r.relations[0].to.reference = docsB.reference; },
        (r) => { r.relations[0].from.reference = { ...embeddedAi.reference, instanceId: generation(803) }; },
        (r) => { Object.assign(r.relations[0], { relation: { from: embeddedAi.reference, to: docsB.reference } }); },
        (r) => { Object.assign(r.reference, { token: secretCanary }); },
        (r) => { r.capabilities[0].authorization = "authorized"; },
      ];
      state.directoryResponder = (url, call) => {
        const bad = structuredClone(docsA);
        bad.displayName = secretCanary;
        corruptions[call - 1](bad);
        return { body: managementPage([bad, embeddedAi], url) };
      };
      await f.enterDirectory();
      const error = page.locator(".connection-directory-error");
      for (let i = 0; i < corruptions.length; i++) {
        if (i > 0) {
          const delivered = page.waitForResponse((r) => new URL(r.url()).pathname === "/api/connections");
          await error.getByRole("button").click();
          await (await delivered).finished();
        }
        await error.getByText(/目录格式或分页协议不兼容/).waitFor();
        assert.equal(state.directoryCalls, i + 1);
        assert.equal(await directoryCards(page).count(), 0);
        await checkNoCanary(f);
      }
      assertReadOnlySince(state, start);
    } finally { await f.close(); }
  });

  for (const viewport of [{ width: 1440, height: 900 }, { width: 390, height: 844 }, { width: 420, height: 480 }]) {
    await test(`relation fixed-target creation and keyboard reachability ${viewport.width}x${viewport.height}`, async () => {
      const f = await fixture(viewport);
      try {
        f.state.directoryResponder = (url) => ({ body: { ...pageFor([docsA, docsB, embeddedAi], url),
          managementCapabilities: { version: 1, relations: true, enrollment: false, probe: false } } });
        f.state.relationResponder = (body) => {
          const relation = body.relation as { id: string; revision: number };
          return { body: { relationId: relation.id, revision: relation.revision, removed: false, managementOnly: true, executionAuthorization: "unknown" } };
        };
        await f.enterDirectory();
        const card = directoryCards(f.page).filter({ hasText: "account-beta" });
        // Account identity is in the closed details, so identify its card by full reference.
        const anchor = card.first();
        await anchor.locator("summary").focus();
        await anchor.locator("summary").press("Enter");
        await anchor.getByRole("button", { name: /添加展示关系|Add display relation/ }).click();
        const editor = relationEditor(f.page);
        await settledModal(editor).waitFor({ state: "visible" });
        await eventually(() => directoryRequests(f.state).some((request) => request.query.kind === "external_agent"), "Bounded candidate read missing");
        const target = editor.locator("#connection-relation-target");
        await eventually(() => target.isEnabled(), "Candidate selector must become ready");
        await target.focus(); await target.press("ArrowDown"); await target.press("Enter");
        await f.page.evaluate(async (url) => {
          const { operationContext } = await import(url) as typeof import("../webui/src/operationState");
          const state = operationContext.getState();
          const other = { kind: "single" as const, id: "other-default", name: "Other default" };
          const request = state.beginDirectory();
          state.receiveDirectory(request, [...state.directory, other]);
          state.select(other);
        }, `${base}/src/operationState.ts`);
        assert.ok((await editor.innerText()).includes(docsB.reference.connectionId), "An external default change must not retarget the draft");
        const save = editor.getByRole("button", { name: /^(?:保\s*存|Save)$/ });
        await save.scrollIntoViewIfNeeded(); await save.focus();
        await f.screenshot(`connection-relation-${viewport.width}x${viewport.height}`);
        const size = await editor.evaluate((element) => ({ width: element.scrollWidth, client: element.clientWidth }));
        assert.ok(size.width <= size.client + 1, "Relation dialog must not overflow horizontally");
        await save.press("Enter");
        await eventually(() => f.state.requests.some((request) => request.method === "PUT"), "Relation save missing");
        await editor.waitFor({ state: "hidden" });
        const refresh = f.page.locator(".connection-directory-actions").getByRole("button", { name: /^(?:刷\s*新|Refresh)$/ });
        await eventually(async () => !(await refresh.getAttribute("class"))?.includes("ant-btn-loading")
          && await f.page.locator(".connection-directory-records").count() === 1, "The post-save original directory refresh has settled before fixture teardown");
        const writes = f.state.requests.filter((request) => request.method === "PUT");
        assert.equal(writes.length, 1);
        const body = writes[0].body as { connection: unknown; relation: { from: unknown; to: unknown }; expectedRevision: number };
        assert.deepEqual(body.connection, docsB.reference);
        assert.deepEqual(body.relation.from, embeddedAi.reference);
        assert.deepEqual(body.relation.to, docsB.reference);
        assert.equal(body.expectedRevision, 0);
        assert.equal(writes[0].path, `/connections/${docsB.reference.connectionId}/relations`);
        assert.equal(f.state.requests.some((request) => request.method !== "GET" && /(?:target|config|nexus\/edges|probe|pair|credential)/.test(request.path)), false);
        assert.equal(f.state.blockedExternal.length, 0);
      } finally { await f.close(); }
    });
  }

  for (const viewport of [{ width: 1440, height: 900 }, { width: 390, height: 844 }, { width: 420, height: 480 }]) {
    await test(`directory keyboard, scroll, long-name and overflow ${viewport.width}x${viewport.height}`, async () => {
      const f = await fixture(viewport);
      try {
        await f.enterDirectory();
        await eventually(() => directoryRequests(f.state).length > 0, "Directory load missing");
        const start = f.state.requests.length;
        const search = f.page.getByRole("searchbox").first();
        await search.focus();
        const searchRequestCount = directoryRequests(f.state).length;
        await search.fill("fixture");
        await search.press("Enter");
        await eventually(() => directoryRequests(f.state).length > searchRequestCount
          && directoryRequests(f.state).at(-1)?.query.search === "fixture", "Keyboard search did not submit");
        await f.page.getByText(longRecordName, { exact: true }).waitFor({ state: "visible" });
        const clearRequestCount = directoryRequests(f.state).length;
        await search.fill("");
        await search.press("Enter");
        await eventually(() => directoryRequests(f.state).length > clearRequestCount
          && directoryRequests(f.state).at(-1)?.query.search === undefined, "Clearing search did not restore unfiltered records");
        await f.page.getByText(longRecordName, { exact: true }).waitFor({ state: "visible" });
        const geometry = await f.page.evaluate(() => {
          const content = document.querySelector<HTMLElement>(".app-content")!;
          const cards = Array.from(document.querySelectorAll<HTMLElement>(".connection-directory-card, [data-connection-record], .nexus-directory-record, .nexus-links > .nexus-link-card"));
          return {
            viewportWidth: innerWidth,
            documentWidth: document.documentElement.scrollWidth,
            contentWidth: content.scrollWidth,
            contentClientWidth: content.clientWidth,
            contentCanScroll: content.scrollHeight > content.clientHeight,
            cardOverflow: cards.some((card) => card.scrollWidth > card.clientWidth + 1),
          };
        });
        assert.ok(geometry.documentWidth <= geometry.viewportWidth, `Document horizontal overflow: ${JSON.stringify(geometry)}`);
        assert.ok(geometry.contentWidth <= geometry.contentClientWidth + 1, `Content horizontal overflow: ${JSON.stringify(geometry)}`);
        assert.equal(geometry.cardOverflow, false, `A connection card overflows horizontally: ${JSON.stringify(geometry)}`);
        assert.equal(geometry.contentCanScroll, true, `Directory must expose a reachable content scroll region: ${JSON.stringify(geometry)}`);
        await f.page.locator(".app-content").evaluate((element) => { element.scrollTop = element.scrollHeight; });
        assert.ok(await f.page.locator(".app-content").evaluate((element) => element.scrollTop > 0), "Directory content must be scroll reachable");
        await f.page.locator(".app-content").evaluate((element) => { element.scrollTop = 0; });
        await openRecordDetails(f.page, longRecordName);
        const detail = cardNamed(f.page, longRecordName).locator(".connection-directory-detail");
        await detail.waitFor({ state: "visible" });
        await detail.scrollIntoViewIfNeeded();
        const detailBounds = await detail.boundingBox();
        assert.ok(detailBounds && detailBounds.x >= 0 && detailBounds.width <= viewport.width + 1,
          `Keyboard-opened details must fit viewport width: ${JSON.stringify(detailBounds)}`);
        assertReadOnlySince(f.state, start);
        await checkNoCanary(f);
        await f.screenshot(`connection-directory-${viewport.width}x${viewport.height}`);
      } finally {
        await f.close();
      }
    });
  }

  assert.ok(passed + failures.length > 0, "No directory cases matched");
  console.log(`Connection directory UI regressions: ${passed} passed, ${failures.length} failed.`);
  console.log(`Directory cases not run: ${notRun}`);
  if (failures.length || notRun) process.exitCode = 1;
} finally {
  if (browser) await browser.close();
  await server.close();
  assert.deepEqual(unmockedApiRequests, [], "No request may bypass browser fixtures and reach a real or configured API backend");
  console.log("Directory fixture shutdown complete; HTTP/WS bypasses: 0");
}
