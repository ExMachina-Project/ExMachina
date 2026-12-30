import fs from "node:fs/promises";
import path from "node:path";

function within(directory: string, root: string): boolean {
  const relative = path.relative(root, directory);
  return relative === "" || (!relative.startsWith(`..${path.sep}`) && relative !== ".." && !path.isAbsolute(relative));
}

async function resolveWithMissingParents(directory: string): Promise<string> {
  try {
    return await fs.realpath(directory);
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
    // 悬空链接不可被当作普通的待创建目录。
    try {
      await fs.lstat(directory);
      throw new Error("产物目录不能使用悬空符号链接");
    } catch (entryError) {
      if ((entryError as NodeJS.ErrnoException).code !== "ENOENT") throw entryError;
    }
    return path.join(await resolveWithMissingParents(path.dirname(directory)), path.basename(directory));
  }
}

/** 截图和诊断只写仓库外；不因目录已被 Git 忽略而放行。 */
export async function prepareArtifactDirectory(directory: string | undefined, repository: string): Promise<string | undefined> {
  if (!directory) return undefined;
  const root = await fs.realpath(repository);
  const requested = path.resolve(directory);
  const output = await resolveWithMissingParents(requested);
  if (within(requested, path.resolve(repository)) || within(output, root)) {
    throw new Error("截图与验收产物必须写在仓库外，请使用 /tmp/opencode 下的专用目录");
  }
  await fs.mkdir(output, { recursive: true, mode: 0o700 });
  const canonical = await fs.realpath(output);
  if (within(canonical, root)) throw new Error("产物目录解析到仓库内，已拒绝写入");
  return canonical;
}
