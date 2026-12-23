import { useEffect, useId } from "react";
import { Modal } from "antd";
import { tr } from "./i18n/core";

const pending = new Set<string>();
const saving = new Set<string>();

/** Guard shared WebUI navigation and the desktop settings window. Drafts stay in memory. */
export function useUnsavedChanges(dirty: boolean, saveInProgress = false) {
  const id = useId();
  useEffect(() => {
    if (!dirty && !saveInProgress) return;
    pending.add(id);
    if (saveInProgress) saving.add(id);
    const unload = (event: BeforeUnloadEvent) => { event.preventDefault(); event.returnValue = ""; };
    window.addEventListener("beforeunload", unload);
    return () => { pending.delete(id); saving.delete(id); window.removeEventListener("beforeunload", unload); };
  }, [dirty, saveInProgress, id]);
}

export function canLeaveSettings(): boolean {
  return !saving.size && (!pending.size || window.confirm(tr("ux.discardBody")));
}

export function hasUnsavedChanges(): boolean { return pending.size > 0; }

export function confirmDiscard(dirty: boolean, action: () => void) {
  if (saving.size) return; // An in-flight write cannot be discarded or retargeted.
  if (!dirty) { action(); return; }
  Modal.confirm({
    title: tr("ux.discardTitle"), content: tr("ux.discardBody"),
    okText: tr("ux.discard"), cancelText: tr("ux.keepEditing"), onOk: () => { if (!saving.size) action(); },
  });
}
