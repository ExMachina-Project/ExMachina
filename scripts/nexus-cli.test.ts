import assert from "node:assert/strict";
import test from "node:test";
import { createGroupsApi } from "../client/src/api/groups";
import type { RequestJson } from "../client/src/api/core";
import { canUseCli, matchesNexusLink, nativeCli, needsLegacyRemoteKey, nexusLinkInput, resetNexusTargetFields, retainCliKey, validCliBaseUrl } from "../webui/src/nexus";

const codex = { id: "cli", name: "Local", enabled: true, kind: "codex" };
const saved = { ...codex, apiKeyConfigured: true, cliProvider: "responses", cliBaseUrl: "https://example.invalid/v1", cliModel: "team/model" };

test("Only enabled native CLIs can take non-delegate roles on a capable gateway", () => {
  for (const kind of ["codex", "claude", "opencode"]) {
    for (const command of ["", kind, kind + ".exe", "/opt/cli/" + kind, "C:\\Program Files\\cli\\" + kind + ".exe"]) {
      assert.ok(nativeCli(kind, command), command);
    }
    for (const command of ["./" + kind, kind + " exec", kind + ".cmd", "/tmp/other", "C:\\other.exe", "env " + kind]) {
      assert.equal(nativeCli(kind, command), false, command);
    }
  }
  for (const link of [codex, { ...codex, kind: "custom" }, { ...codex, kind: "exmachina" }, { ...codex, enabled: false }, { ...codex, command: "codex exec" }]) {
    assert.equal(canUseCli({ links: [link], cliAgentBackend: true }, link.id), link === codex);
    assert.equal(canUseCli({ links: [link], cliAgentBackend: false }, link.id), false);
  }
});

test("CLI provider URL validation allows only HTTPS and loopback HTTP without credentials, query or fragment", () => {
  for (const url of ["https://example.invalid/v1", "http://127.0.0.1:8090/v1", "http://[::1]:8000/", "http://localhost"]) assert.ok(validCliBaseUrl(url), url);
  for (const url of ["", "http://proxy.invalid", "https://@example.invalid", "https://a:b@example.invalid", "https://x?", "https://x#a", "https://exa mple.invalid", "file:///tmp/key", "https://x/{model}"]) {
    assert.equal(validCliBaseUrl(url), false, url);
  }
});

test("Key retention is bound to the saved provider, executable and URL", () => {
  assert.ok(retainCliKey(saved, { ...saved, cliModel: "other" }));
  for (const change of [{ id: "other" }, { kind: "claude" }, { command: "/bin/codex" }, { cliProvider: "anthropic" }, { cliBaseUrl: "https://other.invalid" }]) {
    assert.equal(retainCliKey(saved, { ...saved, ...change }), false);
  }
  assert.equal(retainCliKey(null, saved), false);
  assert.equal(retainCliKey({ ...saved, apiKeyConfigured: false }, saved), false);
});

test("Draft keys never cross a change of destination or the default provider", () => {
  const draft = { ...saved, apiKey: "fixture-key", cliEffort: "high" };
  for (const change of [{ id: "other" }, { command: "/bin/codex" }, { cliProvider: "anthropic" }, { cliProvider: "" },
    { cliBaseUrl: "https://other.invalid" }, { endpoint: "https://remote.invalid" }, { kind: "exmachina" }]) {
    const next = { ...draft, ...change, ...resetNexusTargetFields(change) };
    assert.equal(next.apiKey, "");
    assert.equal("apiKey" in nexusLinkInput(next, true), false);
    if ("cliProvider" in change || "kind" in change) assert.equal(next.cliBaseUrl, "");
    if ("kind" in change) assert.equal(next.cliEffort, "");
  }
  for (const change of [{ name: "Different" }, { cliModel: "team/other" }, { cliEffort: "medium" }, { enabled: false }]) {
    assert.equal(resetNexusTargetFields(change), undefined);
  }
});

test("Older gateways must not forward the old key to a different remote URL", () => {
  const remote = { ...codex, kind: "exmachina", endpoint: "https://old.invalid", apiKeyConfigured: true };
  const next = "https://other.invalid";
  assert.equal(needsLegacyRemoteKey(remote, next, false), true);
  assert.equal(needsLegacyRemoteKey(remote, remote.endpoint, false), false);
  assert.equal(needsLegacyRemoteKey(remote, next, true), false);
  assert.equal(needsLegacyRemoteKey({ ...remote, apiKeyConfigured: false }, next, false), false);
  assert.equal(needsLegacyRemoteKey(null, next, false), false);
});

test("Only matching write receipts confirm CLI settings, including a key reset", () => {
  const input = nexusLinkInput(saved, true);
  assert.ok(matchesNexusLink(input, saved));
  for (const change of [{ id: "other" }, { enabled: false }, { name: "Other" }, { kind: "claude" }, { command: "codex" },
    { cliProvider: "" }, { cliModel: "" }, { cliBaseUrl: "" }, { apiKeyConfigured: false }, { apiKeyConfigured: undefined }]) {
    assert.equal(matchesNexusLink(input, { ...saved, ...change }), false);
  }
  const reset = nexusLinkInput(codex, true);
  assert.ok(matchesNexusLink(reset, { ...codex, apiKeyConfigured: false }));
  assert.equal(matchesNexusLink(reset, { ...codex, apiKeyConfigured: true }), false);
  assert.ok(matchesNexusLink(nexusLinkInput(codex, false), codex));
});

test("Clearing CLI settings sends explicit empty fields and never forwards hidden values", () => {
  const draft = { ...saved, apiKey: "fixture-key", cliProfile: "dev", cliEffort: "high" };
  assert.deepEqual(nexusLinkInput({ ...draft, cliProvider: "", cliModel: "", cliEffort: "" }, true), {
    ...codex, command: "", cliProvider: "", cliBaseUrl: "", cliModel: "", cliProfile: "dev", cliEffort: "",
  });
  assert.deepEqual(nexusLinkInput({ ...draft, kind: "claude", cliProvider: "anthropic-bearer" }, true), {
    ...codex, kind: "claude", command: "", cliModel: "team/model", cliProvider: "anthropic-bearer", cliBaseUrl: saved.cliBaseUrl, apiKey: "fixture-key",
  });
  assert.deepEqual(nexusLinkInput({ ...draft, command: "codex exec" }, true), { ...codex, command: "codex exec" });
  assert.deepEqual(nexusLinkInput(draft, false), { ...codex, command: "" });
});

test("Shared agent API carries the binding through creation and updates without changing unrelated fields", async () => {
  const calls: unknown[] = [];
  const req: RequestJson = async <T>(path: string, init?: RequestInit) => {
    calls.push([path, init?.method, JSON.parse(String(init?.body))]);
    return {} as T;
  };
  const api = createGroupsApi(req);
  const body = { name: "Demo", identifier: "demo", description: "Fixture", link: "cli", linkMode: "backend" } as const;
  await api.createSingle(body);
  await api.createAgent({ ...body, group: "g", template: "example" });
  await api.updateAgent("demo", { target: "g", link: "cli", linkMode: "subagent", tools: ["read", "spawn"] });
  await api.updateAgent("demo", { target: "other", link: "cli", linkMode: "backend" });
  await api.updateAgent("demo", { link: "legacy" });
  await api.updateSingle("demo", { link: "", linkMode: "delegate" });
  await api.updateSingle("demo", { description: "Unrelated" });
  assert.deepEqual(calls, [
    ["/singles", "POST", body],
    ["/agents", "POST", { ...body, group: "g", template: "example" }],
    ["/agents/demo", "PUT", { target: "g", link: "cli", linkMode: "subagent", tools: ["read", "spawn"] }],
    ["/agents/demo", "PUT", { target: "other", link: "cli", linkMode: "backend" }],
    ["/agents/demo", "PUT", { link: "legacy" }],
    ["/singles/demo", "PUT", { link: "", linkMode: "delegate" }],
    ["/singles/demo", "PUT", { description: "Unrelated" }],
  ]);
});

test("WebUI isolates old keys and rejects unconfirmed writes without retrying or echoing errors", async (t) => {
  const requests: { path: string; body: unknown }[] = [];
  let reply: unknown;
  let status = 200;
  for (const [key, value] of Object.entries({
    location: { origin: "https://fixture.invalid" },
    localStorage: { getItem: () => null },
    fetch: async (path: string, init: RequestInit) => {
      requests.push({ path, body: init.body && JSON.parse(String(init.body)) });
      return Response.json(reply, { status });
    },
  })) {
    const descriptor = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, { configurable: true, value });
    t.after(() => { if (descriptor) Object.defineProperty(globalThis, key, descriptor); else Reflect.deleteProperty(globalThis, key); });
  }
  const { apiNexus } = await import("../webui/src/api/nexus");
  reply = { links: [{ ...codex, apiKey: "old-fixture-key" }] };
  assert.deepEqual(await apiNexus.nexusLinks(), { links: [{ ...codex, apiKeyConfigured: true }], cliAgentBackend: false });
  const draft = nexusLinkInput({ ...saved, apiKey: "replacement-key" }, true);
  status = 400;
  reply = { error: "replacement…" };
  await assert.rejects(apiNexus.saveNexusLink(draft), { message: "nexus_private_save_failed" });
  status = 200;
  reply = { ok: true, link: { ...codex, apiKeyConfigured: false } };
  await assert.rejects(apiNexus.saveNexusLink(draft), { message: "invalid_nexus_link_receipt" });
  reply = { ok: true, link: { ...saved, apiKey: "replacement-key" } };
  assert.deepEqual(await apiNexus.saveNexusLink(draft), { ok: true, link: saved });
  assert.equal(requests.length, 4);
  const edge = { agentId: "demo", linkId: "cli", linkMode: "backend", target: "g" };
  const receipt = { ok: true, agentId: "demo", linkId: null, linkMode: "delegate", target: "g" };
  reply = { nodes: [codex], edges: [{ ...edge, agentName: "Demo" }, { ...edge, agentName: "Demo", target: "single:demo" }] };
  assert.deepEqual((await apiNexus.nexusGraph()).edges.map((item) => item.target), ["g", "single:demo"]);
  const unbind = () => apiNexus.editNexusEdge("unbind", "demo", "cli", "backend", "g");
  for (const mismatch of [{ ok: false }, { target: "single:demo" }, { agentId: "other" }, { linkId: "cli" }, { linkMode: "backend" }]) {
    reply = { ...receipt, ...mismatch };
    await assert.rejects(unbind(), { message: "invalid_nexus_edge_receipt" });
  }
  reply = receipt;
  assert.deepEqual(await unbind(), receipt);
  assert.equal(requests.length, 11);
  assert.deepEqual(requests.at(-1), { path: "/api/nexus/edges", body: { action: "unbind", ...edge } });
});
