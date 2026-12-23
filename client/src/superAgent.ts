/** 仅为输出观察标签，不代表验收通过，也不授予执行能力。 */
export interface SuperHalt {
  sessionId: string;
  kind: "delivered" | "needs_decision" | "blocked";
  preview: string;
}

function record(value: unknown): Record<string, unknown> | null {
  return value && typeof value === "object" && !Array.isArray(value) ? value as Record<string, unknown> : null;
}

function previewText(value: unknown): string {
  return typeof value === "string" ? Array.from(value).slice(0, 120).join("") : "";
}

/** previous 只能来自调用方当前运行边界；新输入/新运行/推进时必须先清空，不能传上一轮标签。 */
export function superHaltFromPayload(sessionId: string, payload: unknown, previous?: SuperHalt | null): SuperHalt | null {
  const value = record(payload);
  if (!sessionId || !value || (value.sessionId !== undefined && value.sessionId !== sessionId)) return null;
  if (value.haltKind !== "delivered" && value.haltKind !== "needs_decision" && value.haltKind !== "blocked") return null;
  const preview = previewText(value.preview);
  const priorPreview = previous?.sessionId === sessionId && previous.kind === value.haltKind ? previewText(previous.preview) : "";
  return { sessionId, kind: value.haltKind, preview: preview.trim() ? preview : priorPreview };
}

/** 按会话接口的时间正序回放；边界和第二个终态都阻止沿用旧轮预览。 */
export function latestSuperHalt(sessionId: string, events: readonly { payload?: unknown; sessionId?: unknown }[]): SuperHalt | null {
  let halt: SuperHalt | null = null;
  let finished = false;
  for (const stored of events) {
    if (stored.sessionId !== undefined && stored.sessionId !== sessionId) continue;
    const event = record(stored.payload);
    if (!event || (event.sessionId !== undefined && event.sessionId !== sessionId)) continue;
    if (event.type === "run.started" || event.type === "run.progress" || event.type === "user.message") {
      halt = null;
      finished = false;
    } else if (event.type === "super.halt") {
      halt = superHaltFromPayload(sessionId, event.payload, finished ? null : halt);
      finished = false;
    } else if (event.type === "run.finished" || event.type === "run.error"
      || (event.type === "unit.finished" && record(event.payload)?.direct === true)) {
      const value = record(event.payload);
      // 旧事件可能没有 haltKind；只兼容本轮紧邻的 halt，不跨过上一个终态，
      // 显式空/非法 haltKind 或无标签错误也不能复活此前标签。
      const legacyFinish = (event.type === "run.finished" || event.type === "unit.finished") && !finished && value
        && (value.sessionId === undefined || value.sessionId === sessionId) && !("haltKind" in value);
      if (!legacyFinish) halt = superHaltFromPayload(sessionId, event.payload, finished ? null : halt);
      finished = true;
    }
  }
  return halt;
}
