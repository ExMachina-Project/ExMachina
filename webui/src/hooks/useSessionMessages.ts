import { useEffect } from "react";
import { api } from "../api";
import type { ChatMessage } from "../types";
import { useReadResource } from "./useReadResource";

/** Read-only session views share one request generation for initial and event refreshes. */
export function useSessionMessages(sessionId?: string, refreshIntervalMs?: number) {
  const id = sessionId ?? "";
  const resource = useReadResource<ChatMessage[]>(`session-messages:${JSON.stringify(sessionId ?? null)}`, () => api.messages(id), Boolean(id));
  const { refresh } = resource;
  useEffect(() => {
    if (!id) return;
    const load = () => { if (document.visibilityState === "visible") void refresh(); };
    const onRefresh = (event: Event) => {
      const changed = (event as CustomEvent<string | undefined>).detail;
      if (!changed || changed === id) load();
    };
    window.addEventListener("exm:bound-refresh", onRefresh);
    document.addEventListener("visibilitychange", load);
    const timer = refreshIntervalMs ? window.setInterval(load, refreshIntervalMs) : undefined;
    return () => {
      if (timer) window.clearInterval(timer);
      window.removeEventListener("exm:bound-refresh", onRefresh);
      document.removeEventListener("visibilitychange", load);
    };
  }, [id, refreshIntervalMs, refresh]);
  return { messages: resource.data ?? [], hasData: resource.hasData, loading: resource.loading, error: resource.error, refresh };
}
