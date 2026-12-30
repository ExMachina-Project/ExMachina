/** 只用于只读状态：可见时串行拉取，隐藏/卸载中止，迟到回执不可发布。 */
interface VisibilitySource {
  readonly visibilityState: DocumentVisibilityState;
  addEventListener(type: "visibilitychange", listener: () => void): void;
  removeEventListener(type: "visibilitychange", listener: () => void): void;
}

export function pollWhileVisible<T>({ read, onData, onError, intervalMs }: {
  read: (signal: AbortSignal) => Promise<T>;
  onData: (value: T) => void;
  onError: (error: unknown) => void;
  intervalMs: number;
}, visibility: VisibilitySource = document): () => void {
  let stopped = false;
  let visible = visibility.visibilityState === "visible";
  let request: AbortController | null = null;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let resumePending = false;
  const clear = () => { clearTimeout(timer); timer = undefined; };
  const active = () => !stopped && visible && visibility.visibilityState === "visible";
  const pull = async () => {
    if (!active() || request) return;
    const abort = new AbortController();
    request = abort;
    resumePending = false;
    try {
      const value = await read(abort.signal);
      if (active() && !abort.signal.aborted) onData(value);
    } catch (error) {
      if (active() && !abort.signal.aborted) onError(error);
    } finally {
      request = null;
      if (active()) {
        // 即使旧读取不理会 abort，也等它退出再发恢复读取，不制造重叠请求。
        if (resumePending) void pull();
        else timer = setTimeout(() => { timer = undefined; void pull(); }, intervalMs);
      }
    }
  };
  const onVisibility = () => {
    const next = visibility.visibilityState === "visible";
    if (next === visible) return;
    visible = next;
    clear();
    if (!visible) {
      resumePending = false;
      request?.abort();
    } else if (request) {
      resumePending = true;
    } else void pull();
  };
  visibility.addEventListener("visibilitychange", onVisibility);
  // StrictMode 同轮挂载/清理/重挂载时，已退休实例不得发出首个GET。
  queueMicrotask(() => { void pull(); });
  return () => {
    stopped = true;
    clear();
    request?.abort();
    visibility.removeEventListener("visibilitychange", onVisibility);
  };
}
