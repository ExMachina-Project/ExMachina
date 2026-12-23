#!/usr/bin/env -S npx tsx
/** 客户端契约与单次发送边界。 */
import assert from "node:assert/strict";
import { createContextPruningApi, parsePruneOriginal, parsePruneSnapshot } from "../client/src/api/contextPruning";
import type { RequestJson } from "../client/src/api/core";
import { contextPruningFixture, contextPruningOriginal, contextRecoveryFixture } from "./fixtures/context-pruning";

const valid = contextPruningFixture();
assert.equal(parsePruneSnapshot(valid, "a").revision, 7);
assert.throws(() => parsePruneSnapshot(valid, "other-session"));
assert.throws(() => parsePruneSnapshot({ ...valid, revision: Number.MAX_SAFE_INTEGER + 1 }, "a"));
assert.throws(() => parsePruneSnapshot({ ...valid, fragments: [...valid.fragments, valid.fragments[0]] }, "a"));
assert.throws(() => parsePruneSnapshot({ ...valid, enabled: false }, "a"));
assert.throws(() => parsePruneSnapshot({ ...valid, storageUnconfirmed: true }, "a"));
assert.throws(() => parsePruneSnapshot({ ...valid, fragments: [{ ...valid.fragments[0], source: { ...valid.fragments[0].source, protection: ["required_evidence"] } }, valid.fragments[1]] }, "a"));
assert.throws(() => parsePruneSnapshot({ ...valid, fragments: [valid.fragments[0]] }, "a"));
for (const index of [0, 1]) {
  const missing = contextPruningFixture();
  missing.fragments[index].originalAvailable = false;
  assert.throws(() => parsePruneSnapshot(missing, "a"), "Missing source or replacement cannot prove an applied decision");
}
const recovery = contextRecoveryFixture();
assert.deepEqual(parsePruneSnapshot(recovery.snapshot, "a"), recovery.snapshot);
assert.deepEqual(parsePruneOriginal(recovery.detail, "a", recovery.legacy.source.fragmentId), recovery.detail);
assert.throws(() => parsePruneOriginal({ ...recovery.detail, originalAvailable: true }, "a", recovery.legacy.source.fragmentId));
assert.throws(() => parsePruneOriginal({ ...recovery.detail, fragment: recovery.missing.source }, "a", recovery.missing.source.fragmentId));
assert.throws(() => parsePruneSnapshot({ ...recovery.snapshot, fragments: [{ ...recovery.legacy, originalAvailable: true }] }, "a"));
for (const override of [{ sourceRef: "not-the-summary" }, { fragmentId: recovery.kept.source.fragmentId },
  { sourceVersion: "f".repeat(64) }, { protection: [] }, { role: "assistant" }, { toolEnvelope: true }]) {
  const source = { ...recovery.legacy.source, ...override };
  assert.throws(() => parsePruneSnapshot({ ...recovery.snapshot, fragments: [{ ...recovery.legacy, source }] }, "a"));
  assert.throws(() => parsePruneOriginal({ ...recovery.detail, fragment: source }, "a", source.fragmentId));
}
assert.throws(() => parsePruneOriginal({ ...recovery.detail, messages: [...recovery.detail.messages, ...recovery.detail.messages] }, "a", recovery.legacy.source.fragmentId));
assert.throws(() => parsePruneSnapshot({ ...valid, fragments: [valid.fragments[0], { ...valid.fragments[1], source: { ...valid.fragments[1].source, protection: [] } }] }, "a"));
assert.throws(() => parsePruneSnapshot({ ...valid, attempts: [{ ...valid.attempts[0], actualTokens: 0 }] }, "a"));
assert.throws(() => parsePruneSnapshot({ ...valid, attempts: [{ ...valid.attempts[0], actualTokens: 12001 }] }, "a"));
assert.throws(() => parsePruneSnapshot({ ...valid, history: [{ ...valid.history[0], revision: 8 }] }, "a"));
assert.throws(() => parsePruneSnapshot({ ...valid, messages: [{ content: "unexpected implicit originals" }] }, "a"));
assert.equal(parsePruneOriginal(contextPruningOriginal(valid), "a", valid.fragments[0].source.fragmentId).messages.length, 1);
assert.throws(() => parsePruneOriginal(contextPruningOriginal(valid), "b", valid.fragments[0].source.fragmentId));
assert.throws(() => parsePruneOriginal(contextPruningOriginal(valid), "a", "other-fragment"));
assert.throws(() => parsePruneOriginal({ ...contextPruningOriginal(valid), messages: [{ role: "tool", content: "orphan", tool_call_id: "unknown" }] }, "a", valid.fragments[0].source.fragmentId));
assert.throws(() => parsePruneOriginal({ ...contextPruningOriginal(valid), messages: [{ role: "assistant", content: "", tool_calls: [{ id: "call", name: "read", arguments: {} }] }] }, "a", valid.fragments[0].source.fragmentId));

const calls: { path: string; init?: RequestInit }[] = [];
const request: RequestJson = async <T>(path: string, init?: RequestInit): Promise<T> => {
  calls.push({ path, init });
  if (path === "/health") return { features: ["context-pruning-v1"] } as T;
  throw new Error("503 context_prune_commit_unconfirmed");
};
const api = createContextPruningApi(request);
await assert.rejects(api.control("a", "/fixture/original-project", 7, { action: "restore", fragmentId: valid.fragments[0].source.fragmentId }));
assert.equal(calls.filter((call) => call.init?.method === "POST").length, 1);
assert.equal(new Headers(calls.at(-1)?.init?.headers).get("X-Exm-Workspace"), encodeURIComponent("/fixture/original-project"));
assert.deepEqual(JSON.parse(String(calls.at(-1)?.init?.body)), { expectedRevision: 7, command: { action: "restore", fragmentId: valid.fragments[0].source.fragmentId } });
const beforeInvalid = calls.length;
await assert.rejects(api.control("a", "/fixture/original-project", -1, { action: "pin", fragmentId: "id" }));
await assert.rejects(api.control("a", "", 7, { action: "pin", fragmentId: "id" }));
await assert.rejects(api.show("a", "/fixture/original-project", "../../private-session"));
assert.equal(calls.length, beforeInvalid, "Invalid scope/versions fail before any network request");
let unsupportedCalls = 0;
const unsupported: RequestJson = async <T>(): Promise<T> => { unsupportedCalls += 1; return { features: [] } as T; };
await assert.rejects(createContextPruningApi(unsupported).list("a", "/fixture/original-project"));
assert.equal(unsupportedCalls, 1, "No legacy fallback or governance endpoint on unsupported gateways");
const controller = new AbortController(); let sends = 0;
const cancelled: RequestJson = async <T>(path: string): Promise<T> => {
  if (path === "/health") { controller.abort(); return { features: ["context-pruning-v1"] } as T; }
  sends += 1; return valid as T;
};
await assert.rejects(createContextPruningApi(cancelled).control("a", "/fixture/original-project", 7, { action: "pin", fragmentId: "id" }, controller.signal));
assert.equal(sends, 0, "A selection invalidated during feature negotiation cannot send the old control");
for (const operation of ["list", "show"] as const) {
  const abort = new AbortController(); let sends = 0;
  const cancelledRead: RequestJson = async <T>(path: string, init?: RequestInit): Promise<T> => {
    assert.equal(init?.signal, abort.signal);
    if (path === "/health") { abort.abort(); return { features: ["context-pruning-v1"] } as T; }
    sends += 1; return (operation === "list" ? valid : contextPruningOriginal(valid)) as T;
  };
  const scoped = createContextPruningApi(cancelledRead);
  await assert.rejects(operation === "list" ? scoped.list("a", "/fixture/project", abort.signal)
    : scoped.show("a", "/fixture/project", valid.fragments[0].source.fragmentId, abort.signal));
  assert.equal(sends, 0, "Invalidated reads do not expand original text after the feature wait");
}
const lateAbort = new AbortController(); let lateSends = 0;
const lateControl: RequestJson = async <T>(path: string): Promise<T> => {
  if (path === "/health") return { features: ["context-pruning-v1"] } as T;
  lateSends += 1; lateAbort.abort(); return valid as T;
};
await assert.rejects(createContextPruningApi(lateControl).control("a", "/fixture/project", 7,
  { action: "pin", fragmentId: valid.fragments[0].source.fragmentId }, lateAbort.signal));
assert.equal(lateSends, 1, "Already sent controls remain uncertain; a late invalid response is not delivered or replayed");
