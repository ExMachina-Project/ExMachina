/** 有界等待不代表取消；只有原用例结束且资源回收完成，runner 才能复用。 */
export async function within<T>(operation: Promise<T>, milliseconds: number, message: () => string, onTimeout?: () => void): Promise<T> {
  let timer: ReturnType<typeof setTimeout> | undefined;
  const deadline = new Promise<never>((_, reject) => {
    timer = setTimeout(() => {
      reject(new Error(message()));
      onTimeout?.();
    }, milliseconds);
  });
  try { return await Promise.race([operation, deadline]); }
  finally { clearTimeout(timer); }
}

interface FixturePage {
  isClosed(): boolean;
  goto(url: string, options: { waitUntil: "load"; timeout: number }): Promise<unknown>;
  close(): Promise<void>;
}

export async function retireFixturePage(page: FixturePage, phase: (value: string) => void): Promise<void> {
  if (page.isClosed()) return;
  // commit 只确认导航提交，尚可能在创建新 execution context；不要同时关闭仍在导航的 target。
  phase("teardown: retire document");
  await page.goto("about:blank", { waitUntil: "load", timeout: 5_000 });
  phase("teardown: close page");
  await within(page.close(), 5_000, () => "Fixture page did not close within 5 seconds after its blank document loaded");
}

type Outcome = { ok: true } | { ok: false; error: unknown };
const observe = async (operation: () => Promise<void>): Promise<Outcome> => {
  try { await operation(); return { ok: true }; }
  catch (error) { return { ok: false, error }; }
};

export async function runIsolatedUiCase(options: {
  run: () => Promise<void>;
  cleanup: () => Promise<void>;
  diagnose: () => Promise<void>;
  timeoutMessage: () => string;
  onTimeout: () => void;
  testMs?: number;
  cleanupMs?: number;
  diagnosticMs?: number;
  settleMs?: number;
}): Promise<{ errors: unknown[]; reusable: boolean }> {
  const errors: unknown[] = [];
  let settled = false;
  const running = observe(options.run).then((outcome) => { settled = true; return outcome; });
  let timedOut = false;
  const result = await observe(async () => {
    const outcome = await within(running, options.testMs ?? 90_000, options.timeoutMessage, () => {
      timedOut = true;
      options.onTimeout();
    });
    if (!outcome.ok) throw outcome.error;
  });
  if (!result.ok) {
    errors.push(result.error);
    const diagnostic = await observe(() => within(observe(options.diagnose).then((outcome) => {
      if (!outcome.ok) throw outcome.error;
    }), options.diagnosticMs ?? 3_000, () => "Browser failure diagnostics did not finish within their deadline"));
    if (!diagnostic.ok) errors.push(diagnostic.error);
  }
  // 失败后的止损不延长原测试的通过期限，也不把超时 promise 当已取消。
  const cleanup = await observe(() => within(observe(options.cleanup).then((outcome) => {
    if (!outcome.ok) throw outcome.error;
  }), options.cleanupMs ?? 5_000, () => "Browser fixture cleanup did not finish within its deadline"));
  if (!cleanup.ok) errors.push(cleanup.error);
  if (!settled) {
    const stopped = await observe(async () => {
      await within(running, options.settleMs ?? 1_000, () => "The timed-out browser case is still running after fixture cleanup");
    });
    if (!stopped.ok) errors.push(stopped.error);
  }
  if (timedOut && settled) {
    const late = await running;
    if (!late.ok) errors.push(late.error);
  }
  return { errors, reusable: settled && cleanup.ok };
}
