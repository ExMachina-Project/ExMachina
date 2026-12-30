/** 仅编写未运行。由隔离 DOM 测试宿主显式调用；不挂自动测试/轮询、不接真实网关。 */
import React, { act } from "react";
import { createRoot } from "react-dom/client";
import { MemoryGraphScopeRepairPanel } from "./MemoryGraphScopeRepairPanel";
import { memoryForTarget, validateMemoryGraphScopeRepairInput, validateMemoryGraphScopeRepairPlan,
  type MemoryGraphScopeRepairPrepared } from "../../api/memory";

function check(value: unknown, reason: string): asserts value { if (!value) throw new Error(reason); }
const projectId = `workspace-${"a".repeat(64)}`;
const fixture: MemoryGraphScopeRepairPrepared = { target: "fixture-target", projectId, committed: false, replayAllowed: false,
  plan: { expectedRevision: 1, targets: [{ id: "source-a", expectedRevision: 1 }, { id: "source-b", expectedRevision: 1 }],
    projectId, sourceVersions: [{ id: "source-a", expectedVersion: 1 }, { id: "source-b", expectedVersion: 3 }], fingerprint: "b".repeat(64) } };

export function memoryGraphScopeRepairProtocolRegression() {
  const input = { expectedRevision: 1, targets: fixture.plan.targets };
  validateMemoryGraphScopeRepairInput(input); validateMemoryGraphScopeRepairPlan(fixture.plan);
  const badInputs = [
    { ...input, projectId: "guessed-project" }, { ...input, expectedRevision: Number.MAX_SAFE_INTEGER },
    { ...input, targets: [...input.targets, input.targets[0]] }, { ...input, targets: Array.from({ length: 257 }, () => input.targets[0]) },
  ];
  for (const value of badInputs) {
    let denied = false; try { validateMemoryGraphScopeRepairInput(value); } catch { denied = true; }
    check(denied, "坏目标、精度上限或客户端项目字段不能被截断接纳");
  }
  for (const value of [{ ...fixture.plan, sourceVersions: [] }, { ...fixture.plan, fingerprint: "guessed" },
    { ...fixture.plan, sourceVersions: [{ id: "unapproved", expectedVersion: 1 }] },
    { ...fixture.plan, sourceVersions: [{ id: "source-a", expectedVersion: Number.MAX_SAFE_INTEGER + 1 }] }]) {
    let denied = false; try { validateMemoryGraphScopeRepairPlan(value); } catch { denied = true; }
    check(denied, "完整来源/精确版本/计划摘要格式无效时必须拒绝");
  }
}

/** 验证 API 单次发送和冻结 project/target；模拟 503 后不自动重试或切换项目。 */
export async function memoryGraphScopeRepairRequestRegression() {
  const previous = globalThis.fetch; const calls: { url: string; init?: RequestInit }[] = [];
  globalThis.fetch = async (url, init) => {
    calls.push({ url: String(url), init });
    if (String(url).endsWith("/health")) return new Response(JSON.stringify({ features: ["operation-scope-v1", "memory-graph-scope-repair-v1"] }), { status: 200 });
    if (String(url).includes("/scope-repair/plan?")) return new Response(JSON.stringify(fixture), { status: 200 });
    return new Response(JSON.stringify({ code: "scope_repair_unconfirmed", error: "隔离提交未知", replayAllowed: false }), { status: 503 });
  };
  try {
    const api = memoryForTarget(fixture.target); const workspace = "/approved-explicit-project";
    const prepared = await api.planMemoryGraphScopeRepair(workspace, { expectedRevision: 1, targets: fixture.plan.targets });
    let failed = false; try { await api.confirmMemoryGraphScopeRepair(workspace, prepared, true); } catch { failed = true; }
    check(failed, "503 不得报告保存成功");
    const writes = calls.filter((call) => call.url.includes("/scope-repair/")); check(writes.length === 2, "计划和确认各发送一次，不自动重试");
    check(writes.every((call) => call.url.includes("target=fixture-target") && new Headers(call.init?.headers).get("X-Exm-Workspace") === encodeURIComponent(workspace)), "请求冻结明确对象与项目");
    check(Object.keys(JSON.parse(String(writes[0].init?.body))).sort().join(",") === "expectedRevision,targets", "计划不发送任意 projectId");
    check(Object.keys(JSON.parse(String(writes[1].init?.body))).sort().join(",") === "confirmed,plan", "确认使用固定闭合契约");
  } finally { globalThis.fetch = previous; }
}

/** 390px/键盘宿主可复用本夹具：范围撤下后保留已输入草稿且无请求。 */
export async function memoryGraphScopeRepairDraftRegression(host: HTMLElement) {
  const previous = globalThis.fetch; let requests = 0;
  globalThis.fetch = async () => { requests += 1; throw new Error("本回归未点击计划，不应请求网关"); };
  const root = createRoot(host); let commits = 0;
  try {
    await act(async () => { root.render(<MemoryGraphScopeRepairPanel target="fixture-target" available sourceVersion={1} onCommitted={() => { commits += 1; }} />); });
    const open = host.querySelector("button"); check(open && !open.disabled, "独立能力声明后才可打开");
    await act(async () => { open.click(); });
    const project = document.getElementById("memory-graph-repair-project") as HTMLInputElement | null;
    const targets = document.getElementById("memory-graph-repair-targets") as HTMLTextAreaElement | null;
    check(project && targets, "手工项目和完整目标 JSON 输入可由键盘定位");
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!.call(project, "/approved-project"); project.dispatchEvent(new Event("input", { bubbles: true }));
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")!.set!.call(targets, JSON.stringify({ expectedRevision: 1, targets: fixture.plan.targets })); targets.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => { root.render(<MemoryGraphScopeRepairPanel target="other-target" available={false} sourceVersion={2} onCommitted={() => { commits += 1; }} />); });
    check(project.value === "/approved-project" && targets.value.includes("source-b"), "范围失效不删除旧草稿");
    const dialog = document.querySelector("[role=dialog]"); check(dialog, "范围失效不卸载旧修复编辑器");
    const confirm = dialog.querySelector(".ant-btn-dangerous") as HTMLButtonElement | null;
    check(confirm?.disabled, "范围失效禁止旧计划提交"); check(requests === 0 && commits === 0, "打开编辑器和范围切换不自动计划、查询或提交");
  } finally { await act(async () => { root.unmount(); }); globalThis.fetch = previous; }
}
