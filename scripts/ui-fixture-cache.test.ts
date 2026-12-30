import assert from "node:assert/strict";
import fs from "node:fs/promises";
import path from "node:path";
import { test } from "node:test";
import { createServer, type ViteDevServer } from "vite";
import { createUiFixtureCaches } from "./ui-fixture-cache";
import { within } from "./ui-runner-lifecycle";

test("自选缓存父目录仍按命令隔离，实际或别名指向仓库时写前拒绝", async (t) => {
  const root = await fs.mkdtemp("/tmp/opencode/ui-cache-parent-test-");
  t.after(() => fs.rm(root, { recursive: true, force: true }));
  const repo = path.join(root, "repo"); const alias = path.join(root, "alias");
  await fs.mkdir(repo); await fs.symlink(repo, alias, "dir");
  for (const target of [repo, path.join(alias, "new")]) await assert.rejects(createUiFixtureCaches(repo, target), /仓库/);
  assert.deepEqual(await fs.readdir(repo), []);
  const parent = path.join(root, "outside");
  const [a,b] = await Promise.all([createUiFixtureCaches(repo, parent), createUiFixtureCaches(repo, parent)]);
  assert.notEqual(a.root, b.root);
  for (const cache of [a,b]) assert.equal(path.dirname(cache.root), await fs.realpath(parent));
});

test("独立浏览器命令与两客户端不共享Vite缓存，仓库旧缓存不被清理", async (t) => {
  const repository = await fs.mkdtemp("/tmp/opencode/ui-cache-path-test-");
  t.after(() => fs.rm(repository, { recursive: true, force: true }));
  const old = path.join(repository, "webui", "node_modules", ".vite");
  await fs.mkdir(old, { recursive: true }); await fs.writeFile(path.join(old, "sentinel"), "unknown cache remains");
  const first = await createUiFixtureCaches(repository); const second = await createUiFixtureCaches(repository);
  t.after(() => Promise.all([first, second].map(({ root }) => fs.rm(root, { recursive: true, force: true }))));
  assert.notEqual(first.root, second.root); assert.notEqual(first.webui, first.desktop); assert.notEqual(first.webui, second.webui);
  assert.equal(first.webui, path.join(first.root, "webui", "node_modules", ".vite"));
  assert.equal(first.desktop, path.join(first.root, "desktop", "node_modules", ".vite"));
  assert.equal(await fs.readFile(path.join(old, "sentinel"), "utf8"), "unknown cache remains");
  assert.equal(path.relative(repository, first.root).startsWith(".."), true);
});

for (const shared of [true, false]) test(`真实Vite并发优化：${shared ? "共享缓存会丢失旧实例尚未读取的依赖" : "独占缓存保留旧实例的依赖并让两个实例各自完成"}`, { timeout: 20_000 }, async (t) => {
  const repository = await fs.mkdtemp("/tmp/opencode/ui-cache-server-test-");
  const firstCache = await createUiFixtureCaches(repository); const secondCache = await createUiFixtureCaches(repository);
  const servers: ViteDevServer[] = [];
  const buildCounts = [0, 0];
  let loading: Promise<{ ok: true; source: string } | { ok: false; error: unknown }> | undefined;
  let release = () => {}; const barrier = new Promise<void>((resolve) => { release = resolve; });
  let entered = () => {}; const building = new Promise<void>((resolve) => { entered = resolve; });
  t.after(async () => {
    release(); await Promise.all(servers.map((server) => within(server.close(), 5_000, () => "Fixture Vite server did not close")));
    const result = await within(Promise.resolve(loading), 5_000, () => "The original fixture request did not settle after Vite closed");
    if (result && !result.ok) throw result.error;
    // 仅删除此测试刚创建并持有的精确目录，不触碰仓库或未知缓存。
    await Promise.all([repository, firstCache.root, secondCache.root].map((root) => fs.rm(root, { recursive: true, force: true })));
  });
  await fs.writeFile(path.join(repository, "package.json"), JSON.stringify({ type: "module" }));
  await fs.writeFile(path.join(repository, "index.html"), '<script type="module" src="/main.js"></script>');
  await fs.writeFile(path.join(repository, "main.js"), 'import value from "fixture-cached"; console.log(value);');
  for (const name of ["fixture-cached", "fixture-later-view"]) {
    const directory = path.join(repository, "node_modules", name); await fs.mkdir(directory, { recursive: true });
    await fs.writeFile(path.join(directory, "package.json"), JSON.stringify({ name, main: "index.cjs" }));
    await fs.writeFile(path.join(directory, "index.cjs"), `module.exports = ${JSON.stringify({ name })};`);
  }
  const server = async (second: boolean) => {
    const vite = await createServer({ configFile: false, root: repository,
      cacheDir: second && !shared ? secondCache.webui : firstCache.webui, logLevel: "silent",
      server: { host: "127.0.0.1", port: 0 }, plugins: [{ name: second ? "second-fixture" : "first-fixture" }],
      // 本实验的全部依赖已显式include；关闭crawl尾部的额外优化，而非把首次HTTP200当作优化已退休。
      // 只约束此隔离反例，不修改真实App的依赖发现或缓存替换行为。
      optimizeDeps: { include: ["fixture-cached", "fixture-later-view"], noDiscovery: true, holdUntilCrawlEnd: false,
        esbuildOptions: { plugins: [{ name: second ? "second-fixture-barrier" : "first-fixture-barrier", setup(build) {
          build.onStart(async () => {
            buildCounts[second ? 1 : 0] += 1;
            if (second) { entered(); await barrier; }
          });
        } }] } },
    });
    servers.push(vite); await vite.listen();
    const address = vite.httpServer!.address(); assert.ok(address && typeof address !== "string");
    return { vite, origin: `http://127.0.0.1:${address.port}` };
  };
  const first = await server(false);
  const source = await (await fetch(`${first.origin}/main.js`)).text();
  const optimized = source.match(/"([^"\n]+fixture-cached\.js\?v=[^"\n]+)"/)?.[1]; assert.ok(optimized, source);
  const firstDependency = await fetch(new URL(optimized, first.origin));
  assert.equal(firstDependency.status, 200); await firstDependency.text();
  await within(first.vite.waitForRequestsIdle(), 5_000, () => "The first fixture static crawl did not finish");
  assert.deepEqual(buildCounts, [1, 0], "The first optimizer must not have another cache writer pending after its static crawl");
  const metadata = path.join(firstCache.webui, "deps", "_metadata.json");
  const info = JSON.parse(await fs.readFile(metadata, "utf8")) as { browserHash: string; optimized: Record<string, { file: string }> };
  const later = new URL(optimized, first.origin); later.pathname = `${path.posix.dirname(later.pathname)}/${info.optimized["fixture-later-view"].file}`;
  later.searchParams.set("v", info.browserHash);
  const second = await server(true);
  // 立即观察原请求的拒绝；断言失败时先释放屏障，等真实关闭与原promise收束后才删除自己创建的目录。
  loading = fetch(`${second.origin}/main.js`).then((response) => response.text())
    .then((source) => ({ ok: true as const, source }), (error: unknown) => ({ ok: false as const, error }));
  await within(building, 5_000, () => "The independent optimizer did not reach its barrier");
  assert.equal(await fs.access(metadata).then(() => true, () => false), !shared);
  const oldDependency = await fetch(later);
  assert.equal(oldDependency.status, shared ? 504 : 200); await oldDependency.text();
  release();
  const result = await loading; if (!result.ok) throw result.error;
  const secondSource = result.source;
  const secondDependency = secondSource.match(/"([^"\n]+fixture-cached\.js\?v=[^"\n]+)"/)?.[1]; assert.ok(secondDependency, secondSource);
  const committedDependency = await fetch(new URL(secondDependency, second.origin));
  assert.equal(committedDependency.status, 200, "The second optimizer actually commits before cleanup"); await committedDependency.text();
  await within(second.vite.waitForRequestsIdle(), 5_000, () => "The second fixture static crawl did not finish");
  assert.deepEqual(buildCounts, [1, 1], "Both original optimizers finish once; no extra crawl writer can invalidate the controlled barrier");
});
