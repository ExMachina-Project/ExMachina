import fs from "node:fs/promises";
import path from "node:path";
import { prepareArtifactDirectory } from "./artifact-output";

/** 每次浏览器命令/客户端独占缓存；不读取、清理或复用工作区及其它runner的.vite。 */
export async function createUiFixtureCaches(repository: string, directory = process.env.UI_FIXTURE_CACHE_PARENT ?? "/tmp/opencode"): Promise<{ root: string; webui: string; desktop: string }> {
  const parent = await prepareArtifactDirectory(directory, repository);
  if (!parent) throw new Error("Missing isolated fixture cache parent");
  const root = await fs.mkdtemp(path.join(parent, "ui-fixture-cache-"));
  // 标准node_modules/.vite路径也让React/Babel跳过已优化三方模块，不把大vendor再次当业务源码转换。
  return { root, webui: path.join(root, "webui", "node_modules", ".vite"), desktop: path.join(root, "desktop", "node_modules", ".vite") };
}
