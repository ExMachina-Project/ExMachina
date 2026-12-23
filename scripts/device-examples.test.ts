/** 设备指南的两个 DeviceCommand 示例。传输层只接受固定的内存设备，没有网络实现。 */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { createDevicesApi, DeviceApiError, type DeviceCommand, type DeviceSnapshot } from "../client/src/api/devices";
import { deviceFixture, pairedSpeaker } from "./fixtures/devices";

const guide = readFileSync(new URL("../docs/设备连接.md", import.meta.url), "utf8").replaceAll("\r\n", "\n");
const examples = [...guide.matchAll(/^```json\n([\s\S]*?)^```$/gm)].map(([, body]) => {
  const commands: DeviceCommand[] = JSON.parse(body);
  // 保持每行一个对象，拒绝会被 JSON.parse 静默覆盖的同名字段。
  assert.equal(body.trim(), `[\n${commands.map((step) => `  ${JSON.stringify(step)}`).join(",\n")}\n]`);
  return commands;
});
assert.equal(examples.length, 2);
const workspace = "/fixture/设备示例";
const who = { agentId: "machina", sessionId: "a" };
const asset = ".exmachina/outbox/voice.wav";
const silence = Buffer.from("UklGRiYAAABXQVZFZm10IBAAAAABAAEAQB8AAIA+AAACABAAZGF0YQIAAAAAAA==", "base64");
const pixel = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGMQjD0JAAG6ATiGpB8nAAAAAElFTkSuQmCC", "base64");

function simulatedAdapter(camera: boolean) {
  const item: DeviceSnapshot = camera ? deviceFixture().devices[0] : pairedSpeaker();
  const { id, name, transport, kind, capabilities } = item.record;
  const [grant] = item.record.grants;
  const scope = camera ? "https://camera.invalid/frame.jpg" : "fixture-bt";
  const outbox = new Map([[asset, silence]]);
  const played: Buffer[] = [];
  const staged = new Map<string, Buffer[]>();
  const paths: string[] = [];
  let discovered = false, paired = false, confirmed = false;
  item.record.grants = [];
  item.runtime.status = "disconnected";
  const api = createDevicesApi(async <T>(path: string, init?: RequestInit): Promise<T> => {
    if (path === "/health") return { features: ["device-connectivity-v1"] } as T;
    assert.ok(init && init.method === "POST");
    assert.equal(init.redirect, "error");
    assert.equal(new Headers(init.headers).get("X-Exm-Workspace"), encodeURIComponent(workspace));
    paths.push(path);
    const body = init.body === undefined ? null : JSON.parse(String(init.body));
    const requestId = `demo-${paths.length}`;
    const header = { experimental: true, status: "succeeded", requestId };
    const receipt = (result: unknown) => structuredClone({ ...header, result }) as T;
    const reject = (): never => { throw new DeviceApiError("forbidden", requestId, false, "模拟设备未授权"); };
    const base = `/nexus/devices/${id}`;
    if (path === "/nexus/devices/discover") {
      assert.deepEqual(body, { request: { transport, scope, durationSecs: 2, maxResults: 1 }, confirmed: true });
      assert.ok(!discovered && !paired);
      discovered = true;
      return receipt({ candidates: [{ id, name, transport, kind, capabilities }] });
    }
    if (path === `${base}/pair`) {
      assert.ok(discovered && !paired);
      assert.deepEqual(body, { ...who, capabilities: camera ? capabilities : [], confirmed: true });
      paired = true;
      item.runtime.requestId = requestId;
      if (camera) item.record.grants.push(grant);
      return receipt(item);
    }
    assert.ok(paired);
    if (!camera && path === `${base}/grants`) {
      assert.deepEqual(body, { ...who, capabilities, confirmed: true });
      assert.equal(item.record.grants.length, 0);
      item.record.grants.push(grant);
      return receipt(item);
    }
    if (!camera && (path === `${base}/connect` || path === `${base}/disconnect`)) {
      assert.equal(body, null);
      item.runtime.status = path === `${base}/connect` ? "connected" : "disconnected";
      item.runtime.requestId = requestId;
      return receipt(item);
    }
    if (path === `${base}/revoke`) {
      assert.equal(body, null);
      assert.equal(item.record.grants.length, 1);
      grant.revokedAt = "2026-12-15T00:00:00Z";
      confirmed = false;
      return receipt(item);
    }
    if (!item.record.grants.includes(grant) || grant.revokedAt || body.agentId !== grant.agentId || body.sessionId !== grant.sessionId) reject();
    if (!camera && path === `${base}/actions/audio-play`) {
      assert.deepEqual(body, { ...who, asset });
      const bytes = outbox.get(body.asset);
      assert.ok(bytes && item.runtime.status === "connected");
      played.push(Buffer.from(bytes));
      const summary = JSON.stringify({ requestId, deviceId: id, status: "connected", activityComplete: true, summary: "模拟播放结束", bytes: bytes.length });
      return { ...header, imageCount: 0, stagedForSession: body.sessionId, summary } as T;
    }
    if (camera && path === `${base}/camera-confirmation`) {
      assert.deepEqual(body, { ...who, confirmed: true });
      assert.ok(!confirmed);
      confirmed = true;
      return receipt({ confirmationPending: true, oneUse: true, expiresInSecs: 60 });
    }
    assert.ok(camera && path === `${base}/actions/camera-capture`);
    assert.deepEqual(body, who);
    if (!confirmed) reject();
    confirmed = false;
    staged.set(body.sessionId, [...(staged.get(body.sessionId) ?? []), Buffer.from(pixel)]);
    return { ...header, imageCount: 1, stagedForSession: body.sessionId, summary: `单帧已验证，requestId=${requestId}` } as T;
  });
  const send = async (command: DeviceCommand) => {
    // 客户端只投影允许的字段；示例本身也不得夹带会被投影丢弃的确认或身份字段。
    const fields: Record<string, string[]> = {
      discover: ["request", "confirmed"], pair: ["deviceId", "subject", "capabilities", "confirmed"],
      grant: ["deviceId", "subject", "capabilities", "confirmed"], connect: ["deviceId"],
      audio_play: ["deviceId", "subject", "asset"], confirm_camera: ["deviceId", "subject", "confirmed"],
      camera_capture: ["deviceId", "subject"], revoke: ["deviceId"], disconnect: ["deviceId"],
    };
    assert.deepEqual(Object.keys(command).sort(), ["kind", ...fields[command.kind]].sort());
    if ("subject" in command) assert.deepEqual(Object.keys(command.subject).sort(), ["agentId", "sessionId"]);
    if (command.kind === "discover") assert.deepEqual(Object.keys(command.request).sort(), ["durationSecs", "maxResults", "scope", "transport"]);
    const before = paths.length;
    const receipt = await api.command(workspace, command);
    assert.equal(paths.length, before + 1);
    assert.equal(receipt.requestId, `demo-${paths.length}`);
    for (const secret of [silence.toString("base64"), pixel.toString("base64"), "camera.invalid"]) {
      assert.ok(!JSON.stringify(receipt).includes(secret));
    }
    return receipt;
  };
  return { send, item, played, staged, paths };
}

const forbidden = (error: unknown) => error instanceof DeviceApiError && error.code === "forbidden" && !error.replayAllowed;

test("设备指南：先配对再授权，模拟播放一次 46 字节 WAV，撤权后拒绝并断开", async () => {
  const steps = examples[0];
  assert.deepEqual(steps.map((s) => s.kind), ["discover", "pair", "grant", "connect", "audio_play", "revoke", "disconnect"]);
  const { send, item, played, paths } = simulatedAdapter(false);
  for (const step of steps) {
    await send(step);
    if (step.kind === "pair") assert.deepEqual(item.record.grants, []);
    if (step.kind === "connect") assert.deepEqual(played, []);
    if (step.kind === "revoke") await assert.rejects(send(steps[4]), forbidden);
  }
  assert.equal(silence.length, 46);
  assert.deepEqual(played, [silence]);
  assert.ok(item.record.grants[0].revokedAt);
  assert.equal(item.runtime.status, "disconnected");
  assert.equal(paths.length, steps.length + 1);
});

test("设备指南：逐次确认只暂存一帧，换会话、复用确认和撤权后请求均被拒绝", async () => {
  const steps = examples[1];
  assert.deepEqual(steps.map((s) => s.kind), ["discover", "pair", "confirm_camera", "camera_capture", "revoke"]);
  const capture = steps[3];
  assert.ok(capture.kind === "camera_capture");
  const { send, item, staged, paths } = simulatedAdapter(true);
  for (const step of steps) {
    const receipt = await send(step);
    if (step.kind === "pair") await assert.rejects(send(capture), forbidden);
    if (step.kind === "confirm_camera") {
      assert.equal(staged.size, 0);
      await assert.rejects(send({ ...capture, subject: { ...who, sessionId: "b" } }), forbidden);
    }
    if (step.kind === "camera_capture") {
      assert.equal(receipt.imageCount, 1);
      assert.equal(receipt.stagedForSession, "a");
      await assert.rejects(send(capture), forbidden);
    }
  }
  await assert.rejects(send(steps[2]), forbidden);
  assert.deepEqual(staged, new Map([["a", [pixel]]]));
  assert.ok(item.record.grants[0].revokedAt);
  assert.equal(paths.length, steps.length + 4);
});
