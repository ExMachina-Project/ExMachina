// 仅编写的开发夹具，留待最终统一门禁执行；观察标签不构成验收证据。
import assert from "node:assert/strict";
import test from "node:test";
import { latestSuperHalt, superHaltFromPayload } from "../client/src/superAgent";

const event = (type: string, payload: unknown = {}) => ({ payload: { type, payload } });

test("halt payload accepts only the three observational labels and bounds Unicode preview", () => {
  for (const kind of ["delivered", "needs_decision", "blocked"] as const) {
    const halt = superHaltFromPayload("a", { haltKind: kind, preview: "🧭".repeat(130), accepted: true });
    assert.equal(halt?.kind, kind);
    assert.equal(Array.from(halt!.preview).length, 120);
    assert.deepEqual(Object.keys(halt!).sort(), ["kind", "preview", "sessionId"]);
  }
  for (const value of [null, [], "delivered", { haltKind: "accepted" }, { haltKind: 1 }]) {
    assert.equal(superHaltFromPayload("a", value), null);
  }
});

test("reload recovers the last halt but a newer run, failure or invalid label cannot revive it", () => {
  const old = [event("run.progress"), event("super.halt", { haltKind: "delivered", preview: "artifact" }), event("run.finished")];
  assert.equal(latestSuperHalt("a", old)?.kind, "delivered");
  assert.equal(latestSuperHalt("a", [...old, event("run.finished")]), null, "A later ordinary finish cannot revive an older halt");
  for (const boundary of ["run.started", "run.progress", "user.message", "run.error"]) {
    assert.equal(latestSuperHalt("a", [...old, event(boundary)]), null);
  }
  assert.equal(latestSuperHalt("a", [...old, event("super.halt", { haltKind: "invalid" })]), null);
  assert.equal(latestSuperHalt("b", [event("run.error", { haltKind: "blocked" })])?.sessionId, "b");
});

test("a same-run terminal without preview retains only the same session and kind's preview", () => {
  for (const kind of ["delivered", "needs_decision", "blocked"] as const) {
    const previous = superHaltFromPayload("a", { haltKind: kind, preview: "当前轮可核验线索 🧭" })!;
    for (const value of [undefined, "", "  ", null, 12]) {
      const merged = superHaltFromPayload("a", { haltKind: kind, preview: value }, previous);
      assert.deepEqual(merged, previous);
      assert.notEqual(merged, previous, "解析不会修改或直接复用旧对象");
    }
    assert.equal(superHaltFromPayload("a", { haltKind: kind, preview: "较新的预览" }, previous)?.preview, "较新的预览");
    assert.equal(superHaltFromPayload("b", { haltKind: kind }, previous)?.preview, "");
    assert.equal(superHaltFromPayload("a", { haltKind: kind })?.preview, "", "两参数调用不从隐藏缓存借预览");
    assert.equal(superHaltFromPayload("a", { haltKind: kind }, null)?.preview, "", "运行边界清空后不恢复旧预览");
    const other = kind === "blocked" ? "delivered" : "blocked";
    assert.equal(superHaltFromPayload("a", { haltKind: other }, previous)?.preview, "");
    assert.equal(superHaltFromPayload("a", { haltKind: kind, sessionId: "b" }, previous), null);
    assert.equal(superHaltFromPayload("a", { haltKind: "invalid" }, previous), null);
  }
});

test("reload merges halt and finish/error within the current run instead of preferring an empty terminal", () => {
  for (const kind of ["delivered", "needs_decision", "blocked"] as const) {
    for (const terminal of ["run.finished", "run.error"]) {
      const events = [event("user.message"), event("run.started"),
        event("super.halt", { haltKind: kind, preview: "本轮产物或阻塞说明" }), event(terminal, { haltKind: kind })];
      assert.deepEqual(latestSuperHalt("a", events), { sessionId: "a", kind, preview: "本轮产物或阻塞说明" });
      assert.equal(latestSuperHalt("a", [...events.slice(0, -1), event(terminal, { haltKind: kind, preview: "新说明" })])?.preview, "新说明");
    }
  }
});

test("replay never merges through a new boundary, an earlier terminal, or a different halt kind", () => {
  const old = [event("super.halt", { haltKind: "delivered", preview: "上一轮，不得借用" }),
    event("run.finished", { haltKind: "delivered" })];
  for (const boundary of ["run.started", "run.progress", "user.message"]) {
    const newer = [...old, event(boundary)];
    assert.equal(latestSuperHalt("a", newer), null);
    assert.equal(latestSuperHalt("a", [...newer, event("run.finished", { haltKind: "delivered" })])?.preview, "");
  }
  assert.equal(latestSuperHalt("a", [...old, event("run.finished", { haltKind: "delivered" })])?.preview, "");
  assert.equal(latestSuperHalt("a", [...old, event("super.halt", { haltKind: "delivered" })])?.preview, "");
  assert.deepEqual(latestSuperHalt("a", [event("super.halt", { haltKind: "delivered", preview: "不同状态的预览" }),
    event("run.finished", { haltKind: "blocked" })]), { sessionId: "a", kind: "blocked", preview: "" });
  for (const payload of [null, { haltKind: null }, { haltKind: "invalid" }]) {
    assert.equal(latestSuperHalt("a", [...old.slice(0, -1), event("run.finished", payload)]), null);
  }
});

test("replay respects both stored-envelope and nested-event session ownership", () => {
  const owned = { sessionId: "a", payload: { type: "super.halt", sessionId: "a", payload: { haltKind: "blocked", preview: "A 的说明" } } };
  const foreign = { sessionId: "b", payload: { type: "super.halt", sessionId: "b", payload: { haltKind: "delivered", preview: "B 的说明" } } };
  const conflict = { sessionId: "a", payload: { type: "run.finished", sessionId: "b", payload: { haltKind: "delivered" } } };
  assert.equal(latestSuperHalt("a", [foreign]), null);
  assert.equal(latestSuperHalt("a", [owned, foreign, conflict])?.preview, "A 的说明");
  assert.equal(latestSuperHalt("a", [{ ...foreign, sessionId: "a" }]), null);
  assert.equal(latestSuperHalt("a", [{ ...owned, sessionId: "b" }]), null);
  assert.equal(latestSuperHalt("a", [owned, { payload: { type: "run.finished", sessionId: "a", payload: { haltKind: "blocked" } } }])?.preview, "A 的说明");
});

test("merged observational labels remain Unicode bounded and never carry acceptance or capability claims", () => {
  const previous = superHaltFromPayload("a", { haltKind: "delivered", preview: "🧭".repeat(150) })!;
  const halt = superHaltFromPayload("a", { haltKind: "delivered", accepted: true, canExecute: true }, previous)!;
  assert.equal(Array.from(halt.preview).length, 120);
  assert.deepEqual(Object.keys(halt).sort(), ["kind", "preview", "sessionId"]);
  const restored = latestSuperHalt("a", [event("super.halt", { haltKind: "delivered", preview: "🧭".repeat(150) }),
    event("run.finished", { haltKind: "delivered", accepted: true })])!;
  assert.deepEqual(restored, halt);
});

test("定向个体正常终态与根终态共用本轮预览_普通派发完成不消费根标签", () => {
  const halt = event("super.halt", { haltKind: "delivered", preview: "本次定向交付" });
  const terminal = event("unit.finished", { direct: true, haltKind: "delivered" });
  assert.equal(latestSuperHalt("a", [halt, terminal])?.preview, "本次定向交付");
  assert.equal(latestSuperHalt("a", [halt, terminal, terminal])?.preview, "");
  assert.equal(latestSuperHalt("a", [halt, event("unit.finished", { direct: false }), terminal])?.preview, "本次定向交付");
});
