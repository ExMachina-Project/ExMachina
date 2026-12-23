import assert from "node:assert/strict";
import { test } from "node:test";
import { createModelsApi } from "../client/src/api/models";
import type { ProfileModelInput, RequestJson } from "../client/src/api/core";

/** 只对账共享请求封装；不能替代Gateway真实Router或跨入口验收。 */
function fixture(reply: unknown, failure?: Error) {
  const requests: Array<{ path: string; init?: RequestInit }> = [];
  const req: RequestJson = async <T>(path: string, init?: RequestInit): Promise<T> => {
    requests.push({ path, init });
    if (failure) throw failure;
    return reply as T;
  };
  return { api: createModelsApi(req), requests };
}

test("模型档案API：按原版本及完整目录提交策略，不增加激活、探测或推理请求", async () => {
  const f = fixture({ ok: true, id: "inactive", revision: "committed-version" });
  const body = {
    id: "inactive", expectedRevision: "original-read-version",
    models: [
      { model: "team/chat", compactionTrigger: { mode: "turns", every: 8 } } satisfies ProfileModelInput,
      { model: "other/chat", vision: true, audio: false } satisfies ProfileModelInput,
    ],
  };
  const before = structuredClone(body);
  const saved = await f.api.saveLlmProfile(body);
  assert.deepEqual(f.requests, [{
    path: "/llm/profiles", init: { method: "POST", body: JSON.stringify(before) },
  }]);
  assert.equal(saved.revision, "committed-version");
  assert.deepEqual(body, before);
});

test("模型档案API：省略保留与显式继承在JSON中保持可区分", async () => {
  const f = fixture({ ok: true, id: "one", revision: "same-definition-version" });
  const models: ProfileModelInput[] = [
    { model: "other/chat" },
    { model: "team/chat", compactionTrigger: { mode: "inherit" } },
  ];
  await f.api.saveLlmProfile({ id: "one", expectedRevision: "read-version", models });
  const sent = JSON.parse(String(f.requests[0].init?.body));
  assert.deepEqual(sent, { id: "one", expectedRevision: "read-version", models });
  assert.equal(Object.hasOwn(sent.models[0], "compactionTrigger"), false);
  assert.deepEqual(sent.models[1].compactionTrigger, { mode: "inherit" });
  assert.equal(Object.hasOwn(sent, "apiKey"), false);
  assert.equal(Object.hasOwn(sent, "apiKeys"), false);
  assert.equal(Object.hasOwn(sent, "model"), false);
});

test("模型档案API：冲突原样返回调用方，不重读版本或自动重放保存", async () => {
  const failure = Object.assign(new Error("synthetic conflict"), { status: 409 });
  const f = fixture(undefined, failure);
  const body = Object.freeze({
    id: "one", expectedRevision: "stale-read-version",
    models: [{ model: "team/chat", compactionTrigger: { mode: "inherit" } } satisfies ProfileModelInput],
  });
  await assert.rejects(f.api.saveLlmProfile(body), (error) => error === failure);
  assert.equal(f.requests.length, 1);
  assert.equal(f.requests[0].path, "/llm/profiles");
  assert.equal(JSON.parse(String(f.requests[0].init?.body)).expectedRevision, "stale-read-version");
  assert.equal(body.expectedRevision, "stale-read-version");
});

test("模型档案API：旧客户端局部更新不补签版本或注入新策略字段", async () => {
  const f = fixture({ ok: true, id: "one" });
  const body = { id: "one", name: "renamed by an older client" };
  await f.api.saveLlmProfile(body);
  assert.deepEqual(JSON.parse(String(f.requests[0].init?.body)), body);
  assert.equal(f.requests.length, 1);
});

test("模型档案API：读取两个档案的同名模型不合并版本或策略", async () => {
  const reply = { active: "one", mock: false, profiles: [
    { id: "one", revision: "one-read-version", models: [{ model: "team/chat", compactionTrigger: { mode: "turns", every: 8 } }] },
    { id: "two", revision: "two-read-version", models: [{ model: "team/chat", compactionTrigger: { mode: "context", ratio: 0.65 } }] },
  ] };
  const f = fixture(reply);
  const list = await f.api.llmProfiles();
  assert.deepEqual(list, reply);
  assert.deepEqual(f.requests, [{ path: "/llm/profiles", init: undefined }]);
  assert.equal(list.profiles[0].revision, "one-read-version");
  assert.equal(list.profiles[1].revision, "two-read-version");
});
