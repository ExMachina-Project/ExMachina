/** Per-tab browsing scope. Selecting it never changes the gateway's active target. */
import { useStore } from "zustand";
import { createOperationContext, type OperationContextState } from "../../client/src/operationContext";
import { tr } from "./i18n/core";

let storage: Storage | undefined;
try { storage = sessionStorage; } catch { /* Browser storage is optional. */ }
export const operationContext = createOperationContext({ instance: location.origin, storage });
export const useOperationContext = <T,>(selector: (state: OperationContextState) => T): T => useStore(operationContext, selector);

/** undefined is initialization only; null is an explicit empty scope, never all targets. */
export function operationBinding(): string | null | undefined {
  const { target, chosen } = operationContext.getState();
  return target ? target.kind === "single" ? `single:${target.id}` : target.id : chosen ? null : undefined;
}

export function targetQuery(path: string, binding = operationBinding()): string {
  if (binding == null) throw new Error(tr("operation.pickTarget"));
  return `${path}${path.includes("?") ? "&" : "?"}${new URLSearchParams({ target: binding })}`;
}
