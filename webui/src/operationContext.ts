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

export const useOperationScope = create<{ key: string | null; loading: boolean; error: string | null }>(() => ({ key: null, loading: true, error: null }));
let scopeSequence = 0;
let selectedKey: string | null | undefined;
let scopeLoad: Promise<void> = Promise.resolve();
let sessionOpenSequence = 0;

export async function refreshOperationScope(): Promise<void> {
  const binding = operationBinding();
  const target = operationContext.getState().target;
  if (binding === undefined) return;
  const available = target && operationContext.getState().status === "ready"
    && operationContext.getState().directory.some((item) => targetKey(item) === targetKey(target));
  const sequence = ++scopeSequence;
  useExm.getState().clearSession();
  useExm.setState({ sessions: [], agents: [] });
  useOperationScope.setState({ key: target ? targetKey(target) : null, loading: Boolean(target), error: null });
  if (!available || !target || binding === null) {
    useOperationScope.setState({ loading: false });
    return;
  }
  const current = () => sequence === scopeSequence && operationBinding() === binding;
  try {
    const health = await req<{ features?: string[] }>("/health");
    if (!current()) return;
    if (!health.features?.includes("operation-scope-v1")) throw new Error(tr("operation.unsupported"));
    const [sessions, agents] = await Promise.all([
      api.listSessions(),
      api.agents(),
    ]);
    if (!current()) return;
    useExm.setState({ sessions, agents });
    // Opening a scope is read-only. An empty object does not silently create a session.
    const next = sessions.find((session) => !session.title.startsWith("channel:") && !/^(sub:|job-|心跳巡检)/.test(session.title));
    if (next) await useExm.getState().selectSession(next.id);
    if (current()) useOperationScope.setState({ loading: false });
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
  scopeLoad = refreshOperationScope();
});

/** An explicit resource link selects its owner first; a scope switch never rebinds it. */
export async function openOperationSession(id: string): Promise<Session | null> {
  const sequence = ++sessionOpenSequence;
  const initialRevision = operationContext.getState().revision;
  const focus = useExm.getState().focusMessage;
  const session = await api.getSession(id);
  if (sequence !== sessionOpenSequence || initialRevision !== operationContext.getState().revision) return null;
  const target = operationContext.getState().directory.find((item) =>
    (item.kind === "single" ? `single:${item.id}` : item.id) === session.groupId);
  if (!target) throw new Error(tr("operation.unavailable"));
  const key = targetKey(target);
  if (selectedKey !== key && !operationContext.getState().select(target)) throw new Error(tr("operation.unavailable"));
  const revision = operationContext.getState().revision;
  const current = () => sequence === sessionOpenSequence && revision === operationContext.getState().revision
    && operationBinding() === session.groupId;
  await scopeLoad;
  if (!current() || useOperationScope.getState().error) return null;
  await useExm.getState().selectSession(id);
  if (current() && focus?.sessionId === id) useExm.setState({ focusMessage: focus });
  return current() ? session : null;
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
      scopeLoad = refreshOperationScope();
    }
    await scopeLoad;
  } catch (error) {
    if (!directoryRequestGuard.isCurrent(scopeRequest)) return;
    operationContext.getState().failDirectory(request, String(error));
  }
}
