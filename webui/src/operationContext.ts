/** WebUI browsing scope; resource bindings and the server's active target stay immutable. */
import { create } from "zustand";
import { targetKey, type OperationTarget } from "../../client/src/operationContext";
import { api, req, serverBase } from "./api";
import { useExm } from "./store";
import { createOperationRequestGuard } from "./operationRequestScope";
import { operationContext, operationBinding } from "./operationState";
import { tr } from "./i18n/core";
import type { Session } from "./types";
export { operationContext, operationBinding, useOperationContext } from "./operationState";

export const useOperationScope = create<{ key: string | null; hasData: boolean; loading: boolean; error: string | null }>(() => ({ key: null, hasData: false, loading: true, error: null }));
let scopeSequence = 0;
let selectedKey: string | null | undefined;
let sessionOpenSequence = 0;

export async function refreshOperationScope(): Promise<void> {
  const binding = operationBinding();
  const selection = operationContext.getState();
  const target = selection.target;
  if (binding === undefined) return;
  // 目录重新核验不是候选查询的新结果；未就绪时既不查询，也不抹掉同对象已成功读取的空快照/错误。
  // 新操作的可用性仍由目录状态控制，保留旧读取事实不是续签权限或自动重试。
  if (target && selection.status !== "ready") return;
  const available = target && selection.directory.some((item) => targetKey(item) === targetKey(target));
  const sequence = ++scopeSequence;
  const key = target ? targetKey(target) : null;
  useOperationScope.setState((previous) => ({ key, hasData: previous.key === key && previous.hasData, loading: Boolean(target), error: null }));
  if (!available || !target || binding === null) {
    useOperationScope.setState({ hasData: false, loading: false });
    return;
  }
  const current = () => sequence === scopeSequence && operationBinding() === binding;
  try {
    const health = await req<{ features?: string[] }>("/health");
    if (!current()) return;
    if (!health.features?.includes("operation-scope-v1")) throw new Error(tr("operation.unsupported"));
    const sessions = await api.listSessions();
    if (!current()) return;
    // 只刷新候选目录，保留已打开但不匹配新默认的资源及其 WS/草稿/实时活动。
    useExm.setState((state) => ({ sessions: state.selectedSession && !sessions.some((item) => item.id === state.selectedSession!.id)
      ? [state.selectedSession, ...sessions] : sessions }));
    if (current()) useOperationScope.setState({ hasData: true, loading: false });
  } catch (error) {
    if (current()) useOperationScope.setState({ loading: false, error: String(error) });
  }
}

operationContext.subscribe((state) => {
  if (!state.chosen || (state.target && state.status !== "ready")) return;
  const key = state.target ? targetKey(state.target) : state.chosen ? null : undefined;
  const available = !state.target || state.directory.some((item) => targetKey(item) === key);
  const scopeKey = available ? key : null;
  if (scopeKey === selectedKey) return;
  selectedKey = scopeKey;
  void refreshOperationScope();
});

/** 显式资源链接只打开该资源，不顺带修改侧栏默认。 */
export async function openOperationSession(id: string): Promise<Session | null> {
  const sequence = ++sessionOpenSequence;
  const selection = useExm.getState().sessionSelectionRevision;
  const focus = useExm.getState().focusMessage;
  const session = await api.getSession(id);
  if (sequence !== sessionOpenSequence || selection !== useExm.getState().sessionSelectionRevision) return null;
  await useExm.getState().selectSession(id);
  if (sequence !== sessionOpenSequence || useExm.getState().sessionId !== id) return null;
  useExm.setState((state) => ({ sessions: state.sessions.some((item) => item.id === id) ? state.sessions : [session, ...state.sessions],
    ...(focus?.sessionId === id ? { focusMessage: focus } : {}) }));
  return session;
}

/** 仅由点击调用；固定本次目标，不用全局切换兼容旧网关。 */
export async function openOperationTargetSession(create: boolean): Promise<boolean> {
  const state = operationContext.getState();
  const target = state.target;
  if (!target || state.status !== "ready" || !state.directory.some((item) => targetKey(item) === targetKey(target))) {
    throw new Error(tr("operation.unavailable"));
  }
  const sequence = ++sessionOpenSequence;
  const revision = state.revision;
  const binding = target.kind === "single" ? `single:${target.id}` : target.id;
  const selected = useExm.getState().sessionId;
  const selection = useExm.getState().sessionSelectionRevision;
  const current = () => sequence === sessionOpenSequence && revision === operationContext.getState().revision
    && useExm.getState().sessionId === selected && selection === useExm.getState().sessionSelectionRevision;
  const health = await req<{ features?: string[] }>("/health");
  if (!current()) return false;
  if (!health.features?.includes("session-target-v1")) throw new Error(tr("operation.unsupported"));
  let session: Session;
  if (create) session = await api.createSession(tr("session.new"), { target: binding });
  else {
    const sessions = await req<Session[]>(`/sessions?${new URLSearchParams({ target: binding })}`);
    if (sessions.some((item) => item.groupId !== binding)) throw new Error(tr("operation.scopeMismatch"));
    const existing = sessions.find((item) => !item.archivedAt && !item.title.startsWith("channel:") && !/^(sub:|job-|心跳巡检)/.test(item.title));
    if (!existing) throw new Error(tr("operation.noSession"));
    session = existing;
  }
  if (session.groupId !== binding) throw new Error(tr("operation.scopeMismatch"));
  if (!current()) return false;
  return Boolean(await openOperationSession(session.id));
}

function currentRequestScope() {
  const state = operationContext.getState();
  return {
    instance: serverBase() || location.origin,
    // The WebUI currently has no project switcher; keep the project axis
    // explicit so project-scoped callers can supply it when one is selected.
    project: null,
    target: state.target ? targetKey(state.target) : null,
    targetGeneration: state.revision,
  };
}

const directoryRequestGuard = createOperationRequestGuard(currentRequestScope);

export function suggestBoundTarget(): void {
  const binding = useExm.getState().selectedSession?.groupId;
  if (!binding) return;
  const kind = binding.startsWith("single:") ? "single" : "group";
  const id = kind === "single" ? binding.slice(7) : binding;
  const item = operationContext.getState().directory.find((target) => target.kind === kind && target.id === id);
  if (item) operationContext.getState().suggest(item);
}

export async function refreshOperationDirectory(): Promise<void> {
  // Directory data is instance/project scoped, not scoped to the selected
  // default. A refresh started under A may complete after B is selected; the
  // store reconciles it against the current choice and never replaces B.
  const scopeRequest = directoryRequestGuard.begin({ targetSensitive: false });
  const request = operationContext.getState().beginDirectory();
  try {
    const [groups, singles, active] = await Promise.all([api.groups(), api.listSingles(), api.getTarget()]);
    if (!Array.isArray(groups.groups) || !Array.isArray(singles.singles)) throw new Error("Invalid object directory");
    if (!directoryRequestGuard.isCurrent(scopeRequest)) return;
    const targets: OperationTarget[] = [
      ...singles.singles.map((agent) => ({ kind: "single" as const, id: agent.identifier, name: agent.name })),
      ...groups.groups.map((group) => ({ kind: "group" as const, id: group.id, name: group.name })),
    ];
    operationContext.getState().receiveDirectory(request, targets);
    suggestBoundTarget();
    if (!operationContext.getState().chosen) {
      const initial = targets.find((target) => target.kind === active.mode && target.id === active.id);
      if (initial) operationContext.getState().suggest(initial);
    }
    // Restored selections need an initial load after the directory validates them.
    if (selectedKey === undefined && operationContext.getState().chosen) {
      selectedKey = operationContext.getState().target ? targetKey(operationContext.getState().target!) : null;
      await refreshOperationScope();
    }
  } catch (error) {
    if (!directoryRequestGuard.isCurrent(scopeRequest)) return;
    operationContext.getState().failDirectory(request, String(error));
  }
}
