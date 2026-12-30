import type { OperationTarget } from "../../client/src/operationContext";

export interface OperationTargetDraft {
  target: OperationTarget | null;
  source: "default" | "override";
}

function copyTarget(target: OperationTarget | null): OperationTarget | null {
  return target ? { ...target } : null;
}

/** Capture a default when a form opens; later sidebar changes cannot mutate this value. */
export function beginOperationTargetDraft(target: OperationTarget | null): OperationTargetDraft {
  return { target: copyTarget(target), source: "default" };
}

/** Apply only an explicit form choice, including an explicit no-target choice. */
export function overrideOperationTargetDraft(
  draft: OperationTargetDraft,
  target: OperationTarget | null,
): OperationTargetDraft {
  return { ...draft, target: copyTarget(target), source: "override" };
}

/** Reset the draft to the current default, not the value that was present at form-open time. */
export function resetOperationTargetDraft(
  _draft: OperationTargetDraft,
  currentDefault: OperationTarget | null,
): OperationTargetDraft {
  return { target: copyTarget(currentDefault), source: "default" };
}
