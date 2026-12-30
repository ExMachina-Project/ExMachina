#!/usr/bin/env -S npx tsx
/** 仅编写，所有执行留到统一验收阶段。 */
import assert from "node:assert/strict";
import { createInstructionsApi, parseInstructionSnapshot } from "../client/src/api/instructions";
import type { RequestJson } from "../client/src/api/core";
import { instructionFixture } from "./fixtures/instructions";

const valid = instructionFixture(); const scope = ["a", "/fixture/project"] as const;
assert.equal(parseInstructionSnapshot(valid, ...scope).revision, 7);
assert.throws(() => parseInstructionSnapshot(valid, "b", scope[1]));
assert.throws(() => parseInstructionSnapshot(valid, scope[0], "/another-project"));
assert.throws(() => parseInstructionSnapshot({ ...valid, revision: Number.MAX_SAFE_INTEGER + 1 }, ...scope));
assert.throws(() => parseInstructionSnapshot({ ...valid, retryAutomatically: true }, ...scope));
assert.throws(() => parseInstructionSnapshot({ ...valid, entries: [...valid.entries, valid.entries[0]] }, ...scope));
assert.throws(() => parseInstructionSnapshot({ ...valid, entries: [{ ...valid.entries[0], text: "改动生产配置。" }] }, ...scope));
assert.throws(() => parseInstructionSnapshot({ ...valid, entries: [{ ...valid.entries[0], actor: "forged-author" }] }, ...scope));
assert.throws(() => parseInstructionSnapshot({ ...valid, sources: [valid.sources[0]] }, ...scope));
assert.throws(() => parseInstructionSnapshot({ ...valid, pendingInputs: [] }, ...scope));
assert.throws(() => parseInstructionSnapshot({ ...valid, sources: [{ ...valid.sources[0], authority: { ...valid.sources[0].authority, project: "/private" } }, valid.sources[1]] }, ...scope));
assert.throws(() => parseInstructionSnapshot({ ...valid, history: [{ ...valid.history[0], revision: 8 }] }, ...scope));
const reordered = { ...valid, pendingInputs: valid.pendingInputs.map((input) => Object.fromEntries(Object.entries(input).reverse())) };
assert.equal(parseInstructionSnapshot(reordered, ...scope).pendingInputs.length, 1, "JSON property order is not identity");

const calls: { path: string; init?: RequestInit }[] = [];
const request: RequestJson = async <T>(path: string, init?: RequestInit): Promise<T> => {
  calls.push({ path, init });
  if (path === "/health") return { features: ["instruction-memory-v1"] } as T;
  throw new Error("503 instruction_commit_unconfirmed");
};
const api = createInstructionsApi(request);
await assert.rejects(api.control(...scope, 7, { action: "revise", id: "i-rule", text: "保留草稿，不重复写入。" }));
assert.equal(calls.filter((call) => call.init?.method === "POST").length, 1);
assert.equal(new Headers(calls.at(-1)?.init?.headers).get("X-Exm-Workspace"), encodeURIComponent(scope[1]));
assert.deepEqual(JSON.parse(String(calls.at(-1)?.init?.body)), { expectedRevision: 7, command: { action: "revise", id: "i-rule", text: "保留草稿，不重复写入。" } });
const before = calls.length;
await assert.rejects(api.control(...scope, -1, { action: "pin", id: "i-rule" }));
await assert.rejects(api.control(...scope, 7, { action: "revise", id: "i-rule", text: "x".repeat(1001) }));
await assert.rejects(api.control(...scope, 7, { action: "reconcile", inputHead: valid.inputHead, keepIds: ["i-rule", "i-rule"], keepInputIds: [] }));
await assert.rejects(api.list("../private", scope[1])); await assert.rejects(api.history("a", ""));
assert.equal(calls.length, before, "Invalid parameters fail before feature negotiation or network writes");
let featureOnly = 0;
const unsupported: RequestJson = async <T>(): Promise<T> => { featureOnly += 1; return { features: [] } as T; };
await assert.rejects(createInstructionsApi(unsupported).list(...scope)); assert.equal(featureOnly, 1);
const abort = new AbortController(); let sends = 0;
const cancelled: RequestJson = async <T>(path: string): Promise<T> => {
  if (path === "/health") { abort.abort(); return { features: ["instruction-memory-v1"] } as T; }
  sends += 1; return valid as T;
};
await assert.rejects(createInstructionsApi(cancelled).control(...scope, 7, { action: "pin", id: "i-rule" }, abort.signal)); assert.equal(sends, 0);
for (const operation of ["list", "history", "control"] as const) {
  const lateAbort = new AbortController(); let sent = 0;
  const late: RequestJson = async <T>(path: string, init?: RequestInit): Promise<T> => {
    assert.equal(init?.signal, lateAbort.signal);
    if (path === "/health") return { features: ["instruction-memory-v1"] } as T;
    sent += 1; lateAbort.abort(); return valid as T;
  };
  const scoped = createInstructionsApi(late);
  await assert.rejects(operation === "control" ? scoped.control(...scope, 7, { action: "pin", id: "i-rule" }, lateAbort.signal)
    : scoped[operation](...scope, lateAbort.signal));
  assert.equal(sent, 1, "A returned but invalidated response does not publish original text or pretend the single send was undone");
}
