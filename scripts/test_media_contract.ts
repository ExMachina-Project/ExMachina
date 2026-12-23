#!/usr/bin/env -S npx tsx
/** 编写后暂不执行；全部change开发结束后统一运行，不调用模型或真实平台。 */
import assert from "node:assert/strict";
import { createHash, webcrypto } from "node:crypto";
import { createMediaApi, MediaApiError, mediaError, parseMediaInventory, parseMediaRecord } from "../client/src/api/media";
import type { RequestJson } from "../client/src/api/core";
import { gatewayAssetUrl } from "../client/src/api/core";
import { mediaArtifact, mediaFixture, mediaRecord, mediaSession, mediaWorkspace } from "./fixtures/media";

assert.equal(parseMediaInventory(mediaFixture(), mediaWorkspace, mediaSession).deliveries[0].state, "awaiting_user_confirmation");
const deliveryLost = { code: "media_delivery_unconfirmed", requestId: "original-request", commitUnconfirmed: false,
  deliveryUnconfirmed: true, actionMayHaveCompleted: true, retryAutomatically: false, replayAllowed: false,
  error: "原动作可能已完成，旧正文未交付；先核验，不重发" };
const lost = mediaError(deliveryLost, 503);
assert.equal(lost.deliveryUnconfirmed, true); assert.equal(lost.commitUnconfirmed, false);
assert.equal(lost.actionMayHaveCompleted, true); assert.equal(lost.replayAllowed, false); assert.equal(lost.retryAutomatically, false);
assert.equal(mediaError({ ...deliveryLost, actionMayHaveCompleted: false }, 503).actionMayHaveCompleted, false, "只读交付失败不伪造写动作");
for (const invalid of [{ ...deliveryLost, deliveryUnconfirmed: false }, { ...deliveryLost, replayAllowed: true },
  { ...deliveryLost, retryAutomatically: true }, { ...deliveryLost, actionMayHaveCompleted: "false" }]) {
  assert.equal(mediaError(invalid, 503).commitUnconfirmed, true, "不完整或自相矛盾的503不能降格为已确认提交");
}
const commitLost = mediaError({ ...deliveryLost, code: "media_commit_unconfirmed", commitUnconfirmed: true, deliveryUnconfirmed: false }, 503);
assert.equal(commitLost.commitUnconfirmed, true); assert.equal(commitLost.deliveryUnconfirmed, false);
for (const mutate of [
  (v: any) => { v.schemaVersion = 2; },
  (v: any) => { v.status.taskStopped = "false"; },
  (v: any) => { v.status.actor = "forged-owner"; },
  (v: any) => { v.artifacts[0].artifact.sourceSession = "other-session"; },
  (v: any) => { v.artifacts[0].artifact.projectRoot = "/other-project"; },
  (v: any) => { v.artifacts[0].artifact.path = "../private.txt"; },
  (v: any) => { v.artifacts[0].artifact.path = "https://fake.invalid/file"; },
  (v: any) => { v.artifacts[0].artifact.bytes = 64 * 1024 * 1024 + 1; },
  (v: any) => { v.artifacts[0].artifact.path = "bad\u007fpath.txt"; },
  (v: any) => { v.artifacts[0].artifact.path = "bad\u0085path.txt"; },
  (v: any) => { v.artifacts[0].artifact.path = `${"界".repeat(170)}.txt`; },
  (v: any) => { v.artifacts[0].artifact.taskId = "not/a/reference"; },
  (v: any) => { v.artifacts[0].artifact.id += "\n"; },
  (v: any) => { v.artifacts[0].artifact.taskId += "\n"; },
  (v: any) => { v.artifacts[0].observed = true; },
  (v: any) => { v.artifacts.push(v.artifacts[0]); },
  (v: any) => { v.deliveries[0].artifact.taskId = "other-task"; },
  (v: any) => { v.deliveries[0].attempts = 1; },
  (v: any) => { v.deliveries[0].state = "published"; },
  (v: any) => { v.deliveries[0].caption = "坏\u007f说明"; },
  (v: any) => { v.deliveries[0].caption = "坏\u0085说明"; },
  (v: any) => { v.deliveries[0].caption = "界".repeat(2731); },
  (v: any) => { v.deliveries[0].caption = "\ud800"; },
  (v: any) => { v.deliveries.push(v.deliveries[0]); },
  (v: any) => { v.connectors[0].projectRoot = "/other-project"; },
  (v: any) => { v.connectors[0].sessions.push("private-member-session"); },
  (v: any) => { v.connectors[0].targets[0].credential = "must-not-leak"; },
  (v: any) => { v.connectors[0].id = "not/a/reference"; },
  (v: any) => { v.connectors[0].id += "\n"; },
  (v: any) => { v.connectors[0].targets[0].accountRef = "not/a/reference"; },
  (v: any) => { v.connectors[0].displayName = "界".repeat(86); },
]) {
  const invalid = structuredClone(mediaFixture()); mutate(invalid);
  assert.throws(() => parseMediaInventory(invalid, mediaWorkspace, mediaSession), MediaApiError);
}
for (const caption of ["", `${"界".repeat(2730)}ab`, "😀".repeat(2048)]) {
  const valid = mediaRecord(); valid.caption = caption;
  assert.equal(parseMediaRecord(valid, mediaWorkspace, mediaSession).caption, caption, "Core允许空说明与恰好8192 UTF-8字节");
}
for (const caption of ["坏\n说明", "坏\u007f说明", "坏\u0085说明", "界".repeat(2731), "\ud800"]) {
  let requests = 0;
  const uncalled: RequestJson = async <T>(): Promise<T> => { requests += 1; throw new Error("本地非法说明不得触发任何请求"); };
  const record = mediaRecord();
  await assert.rejects(createMediaApi(uncalled).command(mediaWorkspace, mediaSession, { op: "propose", request: {
    requestId: record.requestId, taskId: record.taskId, path: record.artifact.path, connectorId: record.connectorId,
    accountRef: record.accountRef, targetRef: record.targetRef, action: record.action, caption,
  } }), (error: unknown) => error instanceof MediaApiError && error.code === "invalid_args" && !error.commitUnconfirmed);
  assert.equal(requests, 0, "本地拒绝不误报提交未知，也不发送或静默裁剪草稿");
}

const published = mediaRecord(); published.state = "published"; published.attempts = 1; published.revision = 5;
published.decision = { actor: "fixture-user", decision: "approve", taskId: published.taskId, fingerprint: published.fingerprint, at: published.updatedAt };
published.remoteId = "fixture-remote-id";
published.receipt = { deliveryId: published.id, requestId: published.requestId, requestFingerprint: published.fingerprint,
  connectorId: published.connectorId, accountRef: published.accountRef, targetRef: published.targetRef, action: published.action,
  artifactSha256: published.artifact.sha256, remoteId: published.remoteId, activityComplete: true };
assert.equal(parseMediaRecord(published, mediaWorkspace, mediaSession).receipt?.remoteId, "fixture-remote-id");
for (const field of ["deliveryId", "requestId", "requestFingerprint", "connectorId", "accountRef", "targetRef", "action", "artifactSha256", "remoteId", "activityComplete"]) {
  const invalid: any = structuredClone(published); invalid.receipt[field] = field === "activityComplete" ? false : "wrong-binding";
  assert.throws(() => parseMediaRecord(invalid, mediaWorkspace, mediaSession), MediaApiError, field);
}
for (const mutate of [
  (record: any) => { record.connectorRevision = 0; },
  (record: any) => { record.connectorRevision = 0; record.connectorFingerprint = ""; },
  (record: any) => { record.remoteId = null; },
  (record: any) => { record.receipt = null; record.state = "needs_verification"; },
  (record: any) => { record.state = "awaiting_user_confirmation"; record.attempts = 0; },
  (record: any) => { record.requestId = "not/a/reference"; record.receipt.requestId = record.requestId; },
  (record: any) => { record.state = "rejected"; record.attempts = 0; record.receipt = null; record.remoteId = null; },
]) {
  const invalid: any = structuredClone(published); mutate(invalid);
  assert.throws(() => parseMediaRecord(invalid, mediaWorkspace, mediaSession), MediaApiError);
}
assert.throws(() => gatewayAssetUrl("http://isolated.invalid", "fixture-key", "result.png"), /original session/);
const legacyUrl = new URL(gatewayAssetUrl("http://isolated.invalid", "fixture-key", "result.png", mediaSession));
assert.equal(legacyUrl.searchParams.get("sessionId"), mediaSession);

for (const delta of [2, 3, 4]) {
  const result = structuredClone(published); result.revision = 2 + delta;
  const dispatchReq: RequestJson = async <T>(path: string): Promise<T> => (path === "/health"
    ? { features: ["media-delivery-v1"] }
    : { schemaVersion: 1, record: result, userAccepted: false, retryAutomatically: false }) as T;
  const request = createMediaApi(dispatchReq).command(mediaWorkspace, mediaSession, { op: "dispatch", id: result.id, revision: 2 });
  if (delta === 3) assert.equal((await request).revision, 5);
  else await assert.rejects(request, MediaApiError, "dispatch must include marker, durable receipt and settled publication revisions");
}

const calls: Array<{ path: string; init?: RequestInit }> = [];
const req: RequestJson = async <T>(path: string, init?: RequestInit): Promise<T> => {
  calls.push({ path, init });
  if (path === "/health") return { features: ["media-delivery-v1"] } as T;
  if (!init?.method) return mediaFixture() as T;
  throw new TypeError("isolated disconnect after request admission");
};
const api = createMediaApi(req);
await api.list(mediaWorkspace, mediaSession);
assert.equal(new Headers(calls.at(-1)?.init?.headers).get("X-Exm-Workspace"), encodeURIComponent(mediaWorkspace));
const command = { op: "decide" as const, id: "delivery-fixture", revision: 1, fingerprint: "d".repeat(64), decision: "approve" as const };
await assert.rejects(api.command(mediaWorkspace, mediaSession, command), (error: unknown) => error instanceof MediaApiError && error.commitUnconfirmed);
assert.equal(calls.filter((call) => call.init?.method === "POST").length, 1, "unknown outcome must not replay");
await api.list(mediaWorkspace, mediaSession);
assert.equal(calls.filter((call) => call.init?.method === "POST").length, 1, "reread must never submit an old decision");

let unsupportedWrites = 0;
const old: RequestJson = async <T>(_path: string, init?: RequestInit): Promise<T> => { if (init?.method === "POST") unsupportedWrites += 1; return { features: [] } as T; };
await assert.rejects(createMediaApi(old).command(mediaWorkspace, mediaSession, command), MediaApiError);
assert.equal(unsupportedWrites, 0, "no fallback to generic assets or another platform");

if (!globalThis.crypto?.subtle) Object.defineProperty(globalThis, "crypto", { value: webcrypto, configurable: true });
const bytes = new TextEncoder().encode("fixture bytes"); const artifact = mediaArtifact(); artifact.sha256 = createHash("sha256").update(bytes).digest("hex"); artifact.bytes = bytes.length;
const previewReq: RequestJson = async <T>(path: string): Promise<T> => (path === "/health" ? { features: ["media-delivery-v1"] }
  : { schemaVersion: 1, artifact, observed: false, played: false, published: false }) as T;
const safePreview = createMediaApi(previewReq, async (_path, init) => {
  assert.equal(new Headers(init.headers).get("X-Exm-Workspace"), encodeURIComponent(mediaWorkspace));
  return new Response(bytes, { headers: { "x-content-sha256": artifact.sha256, "content-length": String(bytes.length) } });
});
assert.equal((await safePreview.preview(mediaWorkspace, mediaSession, artifact.path)).blob.size, bytes.length);
const forgedPreview = createMediaApi(previewReq, async () => new Response(new TextEncoder().encode("forged bytes!"), { headers: { "x-content-sha256": artifact.sha256 } }));
await assert.rejects(forgedPreview.preview(mediaWorkspace, mediaSession, artifact.path), MediaApiError);
console.log("media contract fixtures complete (not real publication or user acceptance)");
