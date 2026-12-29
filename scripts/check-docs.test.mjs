import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { checkConnectionDocs, readProjectFile } from "./check-connection-docs.mjs";

const scripts = path.dirname(fileURLToPath(import.meta.url));
const checker = path.join(scripts, "check-docs.mjs");
test("设备指南的全部可执行示例只走固定的无硬件入口", () => {
  const guide = readProjectFile("docs/设备连接.md");
  const blocks = [...guide.matchAll(/^```(\w*)\n([\s\S]*?)^```$/gm)];
  assert.deepEqual(blocks.map(([, language]) => language), ["sh", "json", "json"]);
  assert.equal(blocks[0][2].trim(), "npm run test:device-examples");
  assert.equal(JSON.parse(readProjectFile("package.json")).scripts["test:device-examples"],
    "node --import tsx --test scripts/device-examples.test.ts");
  for (const path of ["README.md", "README_EN.md", "docs/协议与契约.md", "docs/开发规范.md", "docs/README.md"]) {
    const text = readProjectFile(path);
    const link = path.startsWith("docs/") ? "设备连接.md" : "docs/设备连接.md";
    assert.ok(text.includes(`](${link}#无硬件示例)`), `${path} 缺少示例入口`);
  }
});

test("connector matrix separates real, simulated and future scope and pins loopback commands", () => {
  checkConnectionDocs();
  for (const [doc, before, after] of [
    ["docs/连接器参考协议.md", "| 未验证 |", "| 已验证 |"],
    ["docs/连接器参考协议.md", "| 后续，非本次支持 |", "| 可用 |"],
    ["docs/连接器参考协议.md", "| 平级成员 |", "| 层级成员 |"],
    ["docs/连接器参考协议.md", "test_connection_reference_ai.py", "test_connection_reference_events.py"],
    ["docs/连接事件订阅.md", "examples.py events", "examples.py events --serve"],
    ["docs/外部任务协议.md", "examples.py ai", "examples.py documents"],
    ["README.md", "#连接器支持矩阵-v1", "#旧矩阵"],
    ["docs/架构与设计.md", "真实产品与硬件未验证", "已支持所有厂商"],
  ]) {
    const changed = readProjectFile(doc).replace(before, after);
    assert.throws(() => checkConnectionDocs((file) => file === doc ? changed : readProjectFile(file)),
      assert.AssertionError, `${doc}: ${after}`);
  }
});

function fixture(t) {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), "exm-docs-policy-"));
  t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
  const git = (...args) => execFileSync("git", args, { cwd: directory, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] });
  git("init", "-q");
  git("config", "user.name", "Documentation policy fixture");
  git("config", "user.email", "fixture@example.invalid");
  git("config", "commit.gpgsign", "false");
  const add = (name) => {
    const file = path.join(directory, name);
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, "fixture\n");
    git("add", "-f", "--", name);
  };
  const check = (...args) => spawnSync(process.execPath, [checker, ...args], { cwd: directory, encoding: "utf8" });
  return { directory, git, add, check };
}

test("maintained development/design documents are accepted", (t) => {
  const f = fixture(t);
  for (const name of ["docs/README.md", "docs/开发规范.md", "docs/架构与设计.md", "docs/协议与契约.md", "docs/设备连接.md", "docs/连接事件订阅.md", "docs/连接器参考协议.md", "docs/外部任务协议.md"]) f.add(name);
  assert.equal(f.check().status, 0);
  assert.equal(f.check("--staged").status, 0);
});

test("forced screenshot additions are rejected", (t) => {
  const f = fixture(t);
  f.add("docs/审计/截图/chat.png");
  const result = f.check("--staged");
  assert.equal(result.status, 1);
  assert.match(result.stderr, /docs\/审计\/截图\/chat\.png/);
  assert.equal(f.check().status, 1);
});

test("markdown audit and acceptance reports are not treated as guides", (t) => {
  const f = fixture(t);
  f.add("docs/审计报告.md");
  f.add("docs/验收-模型.md");
  assert.equal(f.check("--staged").status, 1);
});

test("new documentation requires an explicit inclusion decision", (t) => {
  const f = fixture(t);
  f.add("docs/random notes.md");
  assert.equal(f.check("--staged").status, 1);
});

test("deleting existing artifacts is allowed, but does not count as history cleanup", (t) => {
  const f = fixture(t);
  f.add("docs/审计/old.json");
  f.git("commit", "-qm", "fixture artifact");
  f.git("rm", "-q", "--", "docs/审计/old.json");
  assert.equal(f.check("--staged").status, 0);
  assert.equal(f.check().status, 0);
  assert.equal(f.check("--history").status, 1);
});

test("untracked local artifacts are not confused with staged content", (t) => {
  const f = fixture(t);
  f.add("docs/开发规范.md");
  fs.writeFileSync(path.join(f.directory, "docs/local-result.json"), "{}");
  assert.equal(f.check("--staged").status, 0);
});

test("pre-commit rejects forced artifact staging without creating a commit", (t) => {
  const f = fixture(t);
  f.git("config", "core.hooksPath", path.resolve(scripts, "../.githooks"));
  f.add("docs/截图.png");
  const result = spawnSync("git", ["commit", "-qm", "must be rejected"], { cwd: f.directory, encoding: "utf8" });
  assert.equal(result.status, 1);
  assert.match(result.stderr, /Rejected paths/);
  assert.equal(spawnSync("git", ["rev-parse", "--verify", "HEAD"], { cwd: f.directory }).status, 128);
});

test("the screenshot tool refuses docs output before loading browser dependencies", (t) => {
  const f = fixture(t);
  const result = spawnSync(process.execPath, [path.join(scripts, "ui-shot.mjs"), "--out", path.resolve(scripts, "../docs/截图")], { cwd: f.directory, encoding: "utf8" });
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /UI artifacts must be written outside docs/);
});
