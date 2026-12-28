# Contributing Guide | 贡献指南

Thank you for your interest in EXMACHINA! | 感谢你关注 EXMACHINA！

## Getting Started | 快速上手

```bash
git clone https://github.com/ExMachina-Project/ExMachina.git
cd ExMachina
npm install && npm run build:webui
cargo install cargo-nextest --version 0.9.96 --locked --no-default-features --features default-no-update
npm test
npm run test:ui
```

All tests passing means you're ready to develop. | 全部测试通过即可开始开发。

模型协议和单次请求引擎在本仓内维护。可运行 `cargo test --locked -p exm-agent-core` 单独验证。
依赖方向和工作区检查见 [共享 Rust 依赖](docs/开发规范.md#共享-rust-依赖)。

Full Rust validation uses one process per test and serial scheduling via pinned nextest, with doc tests separately.
全量 Rust 验收使用固定版本 nextest 逐用例进程隔离并串行调度，再独立运行 doc tests。
来源协调器按宿主进程保留256根/1024别名和永久关闭闩；普通单进程全量 `cargo test` 会累积临时根，
仅 `--test-threads=1` 不能隔离这些状态。容量、ABA、Drop/重开用例内部仍保持同一进程，不清闩或提高生产限额。

`npm run test:ui` 使用 Playwright Core 与本机 Chromium，分别启动两端临时 Vite 服务，通过独立 HTTP/WS 夹具测试 WebUI 和 React 桌面。
它不连接正在运行的网关、不调用真实模型、不修改用户会话；运行结束关闭浏览器与测试服务。
Linux 默认浏览器路径为 `/usr/bin/chromium`，其它平台可用 `CHROMIUM=<浏览器可执行文件路径> npm run test:ui`。
没有系统 Chromium 时先运行 `npx playwright-core install chromium`，测试会回退到 Playwright 下载的浏览器；CI 自动安装并执行。

模型接口或机器契约变更后，用隔离夹具和标准 OpenAPI 3.1 校验器检查导出文件、示例与真实响应：

```bash
python3 -m venv .venv-openapi
.venv-openapi/bin/python -m pip install -r scripts/requirements-openapi.txt
EXM_OPENAPI_CONTRACT_EXCHANGES="$PWD/target/openapi-exchanges.json" cargo test -p exm-gateway --test openapi_contract --locked
cargo run -p exm-cli --bin exm --locked -- openapi --out target/openapi.json
.venv-openapi/bin/python scripts/check-openapi.py target/openapi.json --exchanges target/openapi-exchanges.json
```

夹具仅在临时目录使用固定测试密钥，不访问真实模型或生产网关；校验器依赖只用于开发与 CI。

## Code Style | 代码风格

- **Rust**: Standard rustfmt defaults; comments in Chinese or English, whichever expresses the intent best | 标准 rustfmt 默认配置；注释中文英文皆可，以清晰达意为先
- **TypeScript**: React function components + Hooks; state via zustand | React 函数组件 + Hooks；状态用 zustand
- **Commit messages**: `type: description——motivation` format; description in Chinese or English (type 用英文小写：feat / fix / perf / refactor / docs / test / chore / ui / copy / rename / build / ci / revert) | 「`类型: 描述——动机`」格式，type 用英文小写；描述中文英文皆可，项目惯例用中文但不强制
- **Workflow**: Branch model, release process, CI policy → [docs/开发规范.md](./docs/开发规范.md) | 分支模型、发版流程与工作流纪律见开发规范

## Architecture Principles | 架构原则

1. **Contract first | 契约先行** — Update `docs/` contracts before changing data structures | 改动数据结构前先更新契约文档
2. **Zero anthropomorphism | 零拟人化** — AI output follows structured statement protocol | AI 的输出遵循结构化陈述协议
3. **Roster as data | 编制即数据** — Agent definitions live in `entities/`, not hardcoded | 智能体定义放在 `entities/` 目录
4. **Performance first | 性能优先** — Targets low-power devices; avoid heavy dependencies | 面向低性能设备，避免重量级依赖

## Directory Structure | 目录结构

```
crates/exm-agent-core/ # Model protocol and engine | 模型协议与请求引擎
crates/exm-core/     # Core runtime (scheduler / contracts / memory / tools) | 核心运行时
crates/exm-gateway/   # HTTP/WS gateway (REST API + WebUI hosting) | 网关
crates/exm-cli/       # CLI (exm / exmachina dual entry) | 命令行工具
webui/                # WebUI (React 19 + antd 6 + Vite)
desktop/src/          # 独立桌面编程工作区（React + TypeScript + CodeMirror）
entities/             # Agent roster, skills and group data | 智能体、技能与组数据
docs/                 # Contract docs (single source of truth) | 契约文档
scripts/              # Build, validation, UI regression and install tools | 构建、验证、UI 回归与安装工具
```

## Submitting a Pull Request | 提交 PR

1. Fork this repository | Fork 本仓库
2. Create a feature branch: `git checkout -b feat/your-feature` | 创建特性分支
3. Ensure tests pass: `npm test` and `npm run build:webui` | 确保测试通过
4. Submit a PR targeting `dev` with a clear description | 提交 PR 并描述改动，**目标分支为 `dev`**

### PR Checklist | PR 检查清单

- [ ] `npm test` passes (isolated Rust tests plus doc tests) | 进程隔离 Rust 及文档测试通过
- [ ] `cargo check --workspace` no warnings | 无警告
- [ ] `npm run build:webui` passes | WebUI 构建通过
- [ ] Data structure changes documented in `docs/` | 数据结构变更已更新文档
- [ ] New config items added to `config_schema()` | 新配置项已入 schema

## Reporting Issues | 报告 Issue

- **Bug report**: Reproduction steps + expected vs actual behavior | 描述复现步骤 + 预期行为 + 实际行为
- **Feature request**: Use case + desired interaction | 描述使用场景 + 期望交互方式
- **Security issues**: Do NOT file publicly — see [SECURITY.md](./SECURITY.md) | 请勿公开提交

## Code of Conduct | 行为准则

- Be respectful to all participants | 尊重所有参与者
- Keep technical discussions focused | 保持技术讨论聚焦
