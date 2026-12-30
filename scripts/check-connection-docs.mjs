import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { posix } from "node:path";

const guide = "docs/连接器参考协议.md";
const matrix = "连接器支持矩阵-v1";
const examples = "安全接入示例";
const references = new Map([
  ["软件文档 API", "documents"], ["软件事件", "events"], ["外部 AI 独立任务", "ai"],
]);
const future = new Set(["通用 GUI", "新厂商", "额外设备协议"]);
const paths = new Set(["目录与展示关系", "Nexus 旧链接", "MCP", "插件", "受管 CLI", ...references.keys(),
  "层级成员", "平级成员", "音响与摄像头", ...future]);

export function readProjectFile(name) {
  return readFileSync(new URL(`../${name}`, import.meta.url), "utf8").replaceAll("\r\n", "\n");
}

// 只静态校对命令；CI 另用 Python 固定参数调用，不把 Markdown 交给 shell。
function checkExamples(text, names) {
  const commands = [...text.matchAll(/^```(?:bash|sh|shell|python|console)[ \t]*\n([\s\S]*?)^```$/gm)]
    .flatMap((block) => block[1].trim().split("\n"));
  assert.deepEqual(commands, names.map((name) => `python3 -B scripts/connection_reference_examples.py ${name}`),
    "连接器命令必须逐一对应本机示例，不能带额外端点或参数");
}

export function checkConnectionDocs(read = readProjectFile) {
  const text = read(guide);
  const section = text.split("\n## 连接器支持矩阵 v1\n");
  assert.equal(section.length, 2, "必须有唯一的 v1 矩阵");
  assert.ok(text.includes(`\n## ${examples}\n`) && text.includes("127.0.0.1"), "缺少本机示例边界");
  const [header, separator, ...table] = section[1].split("\n## ")[0].split("\n").filter((line) => line.startsWith("|"));
  assert.equal(header, "| 接入路径 | 协议设计 | 模拟验证 | 真实产品/硬件验证 | 当前边界 |", "须分列三种证据");
  assert.match(separator, /^\|(?:-+\|){5}$/);
  const seen = new Set();
  for (const line of table) {
    const fields = line.split("|").map((field) => field.trim());
    assert.ok(fields.length === 7 && !fields[0] && !fields[6] && fields.slice(1, 6).every(Boolean), `矩阵缺列：${line}`);
    const [, path, design, simulated, real, boundary] = fields;
    assert.ok(paths.has(path) && !seen.has(path), `重复或未审定的接入路径：${path}`);
    seen.add(path);
    assert.equal(real, "未验证", `${path}：提升真实支持等级需要独立产品/硬件证据`);
    if (future.has(path)) {
      assert.equal(simulated, "无", `${path}：没有模拟证据`);
      assert.equal(boundary, "后续，非本次支持", `${path}：不得提前声明支持`);
    }
    if (path === "额外设备协议") for (const protocol of ["MQTT", "Matter", "串口"]) assert.ok(design.includes(protocol));
    if (path.endsWith("成员")) assert.match(boundary, /外部成员不可用/);
    if (path === "音响与摄像头") assert.match(boundary, /无后端.*播放和采集不支持/);
    if (references.has(path)) {
      const name = references.get(path);
      assert.ok(simulated.includes(`(../scripts/test_connection_reference_${name}.py)`) && simulated.includes("loopback"),
        `${path}：模拟证据须指向对应替身回归`);
      assert.match(boundary, /^仅协议替身/);
      read(`scripts/connection_reference_${name}_fixture.py`);
    }
    if (!simulated.startsWith("无")) {
      const source = simulated.match(/\]\(\.\.\/((?:crates|scripts)\/[\w./-]+)\)/)?.[1];
      assert.ok(source && !source.includes(".."), `${path}：缺少仓库内的证据入口`);
      read(source);
    }
  }
  assert.deepEqual(seen, paths, "连接器支持矩阵缺少路径");
  read("scripts/connection_reference_examples.py");
  checkExamples(text, [...references.values()]);
  for (const file of ["README.md", "README_EN.md", "docs/README.md", "docs/架构与设计.md", "docs/协议与契约.md",
    "docs/连接事件订阅.md", "docs/外部任务协议.md"]) {
    const document = read(file);
    const link = posix.relative(posix.dirname(file), guide);
    for (const anchor of [matrix, examples]) assert.ok(document.includes(`](${link}#${anchor})`), `${file} 缺少 ${anchor} 链接`);
    if (["README.md", "docs/架构与设计.md", "docs/协议与契约.md"].includes(file)) {
      const summary = document.split("\n").find((line) => line.includes(`](${link}#${matrix})`));
      assert.match(summary, /loopback.*真实产品与硬件未验证.*通用 GUI、新厂商和额外设备协议属后续范围/,
        `${file} 必须同步模拟与真实支持范围`);
    }
    if (file === "docs/连接事件订阅.md") checkExamples(document, ["events"]);
    if (file === "docs/外部任务协议.md") checkExamples(document, ["ai"]);
  }
  return seen.size;
}
