import assert from "node:assert/strict";
import fs from "node:fs/promises";
import path from "node:path";
import { test, type TestContext } from "node:test";
import { prepareArtifactDirectory } from "./artifact-output";

async function fixture(t: TestContext) {
  const directory = await fs.mkdtemp("/tmp/opencode/artifact-path-test-");
  t.after(() => fs.rm(directory, { recursive: true, force: true }));
  const repository = path.join(directory, "repo");
  await fs.mkdir(repository);
  return { directory, repository };
}

test("不指定截图目录时不创建默认产物", async (t) => {
  const { directory, repository } = await fixture(t);
  assert.equal(await prepareArtifactDirectory(undefined, repository), undefined);
  assert.deepEqual(await fs.readdir(directory), ["repo"]);
});

test("仓库外多层新目录可写且不混淆同名前缀", async (t) => {
  const { directory, repository } = await fixture(t);
  const output = path.join(directory, "repo-evidence", "screenshots");
  assert.equal(await prepareArtifactDirectory(output, repository), output);
  await fs.writeFile(path.join(output, "fixture.txt"), "real fixture output");
  assert.equal(await fs.readFile(path.join(output, "fixture.txt"), "utf8"), "real fixture output");
  assert.deepEqual(await fs.readdir(repository), []);
});

test("仓库根、docs 和被忽略的产物目录均在创建前拒绝", async (t) => {
  const { repository } = await fixture(t);
  for (const output of [repository, path.join(repository, "docs", "shots"), path.join(repository, "out"), path.join(repository, ".artifacts")]) {
    await assert.rejects(prepareArtifactDirectory(output, repository), /仓库外/);
  }
  assert.deepEqual(await fs.readdir(repository), []);
});

test("目录穿越不能将仓库外目标重新指向仓库内", async (t) => {
  const { directory, repository } = await fixture(t);
  await assert.rejects(prepareArtifactDirectory(path.join(directory, "outside", "..", "repo", "shots"), repository), /仓库外/);
  assert.deepEqual(await fs.readdir(repository), []);
});

test("仓库外符号链接指向仓库时在创建子目录前拒绝", async (t) => {
  const { directory, repository } = await fixture(t);
  const alias = path.join(directory, "evidence-link");
  await fs.symlink(repository, alias);
  await assert.rejects(prepareArtifactDirectory(path.join(alias, "not-created", "shots"), repository), /仓库外/);
  assert.deepEqual(await fs.readdir(repository), []);
});

test("仓库内符号链接指向外部也不能作为输出入口", async (t) => {
  const { directory, repository } = await fixture(t);
  const outside = path.join(directory, "outside");
  await fs.mkdir(outside);
  await fs.symlink(outside, path.join(repository, "out"));
  await assert.rejects(prepareArtifactDirectory(path.join(repository, "out", "shots"), repository), /仓库外/);
  assert.deepEqual(await fs.readdir(outside), []);
});

test("悬空符号链接不被作为待创建目录放行", async (t) => {
  const { directory, repository } = await fixture(t);
  const alias = path.join(directory, "dangling");
  await fs.symlink(path.join(repository, "missing"), alias);
  await assert.rejects(prepareArtifactDirectory(path.join(alias, "shots"), repository), /悬空符号链接/);
  assert.deepEqual(await fs.readdir(repository), []);
});
