#!/usr/bin/env node
import { execFileSync } from "node:child_process";
import { checkConnectionDocs } from "./check-connection-docs.mjs";

// New long-lived documents must be reviewed with the index and ignore rules.
const allowed = new Set([
  "docs/README.md",
  "docs/开发规范.md",
  "docs/安装指南.md",
  "docs/架构与设计.md",
  "docs/协议与契约.md",
  "docs/安全模型.md",
  "docs/插件开发指南.md",
  "docs/元智能体.md",
  "docs/客户端兼容身份.md",
  "docs/智能体模型分配.md",
  "docs/设备连接.md",
  "docs/记忆图.md",
  "docs/平级组.md",
  "docs/上下文片段投影.md",
  "docs/会话临时指令.md",
  "docs/桌面对话能力对齐.md",
  "docs/execution-backends.md",
  "docs/媒体预览与交付.md",
  "docs/连接事件订阅.md",
  "docs/连接器参考协议.md",
  "docs/外部任务协议.md",
  "docs/command-directory.md",
  "docs/command-entry-matrix.md",
  "docs/生产环境验证手册.md",
  "docs/prompts/README.md",
  "docs/prompts/AGENTS.md",
  "docs/prompts/AGENTS.en.md",
]);
const args = process.argv.slice(2);
if (args.some((arg) => !["--staged", "--history"].includes(arg)) || args.length > 1) {
  console.error("Usage: node scripts/check-docs.mjs [--staged|--history]");
  process.exit(2);
}
const gitArgs = args.includes("--history")
  ? ["log", "--all", "--format=", "--name-only", "-z", "--", "docs/"]
  : args.includes("--staged")
    ? ["diff", "--cached", "--name-only", "--diff-filter=ACMR", "-z", "--", "docs/"]
    : ["ls-files", "--cached", "-z", "--", "docs/"];
const paths = new Set(execFileSync("git", gitArgs, { encoding: "utf8", maxBuffer: 16 * 1024 * 1024 })
  .split("\0").map((name) => name.replace(/^\n+/, "")).filter(Boolean));
const rejected = [...paths].filter((name) => !allowed.has(name)).sort();
if (rejected.length) {
  console.error("docs/ only accepts maintained development/design documents. Rejected paths:");
  for (const name of rejected) console.error(`  ${name}`);
  console.error("Keep screenshots, audit/acceptance reports and execution artifacts outside the repository.");
  process.exit(1);
}
console.log(`Documentation policy passed (${paths.size} paths${args.includes("--history") ? ", all local refs" : ""}).`);
// 暂存与历史模式只审查对应 Git 路径，不拿工作区的内容为它们背书。
if (!args.length) console.log(`连接器支持矩阵与示例检查通过（${checkConnectionDocs()} 条接入路径）。`);
