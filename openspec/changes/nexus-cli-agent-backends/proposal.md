# Proposal

## Why

用户希望在 ExMachina 里继续对话、管理智能体、查看任务并停止执行，同时让网关主机上的 Codex、Claude Code 或 OpenCode 实际调用模型 API。旧连结只表达外派，无法区分整轮交给 CLI 与本地智能体按需派生子任务，也无法在同一管理页为不同连结指定不同的模型与提供商。

## What Changes

- 在“智能连结 → 智能接入 → 列表”沿用连结体编辑器，为原生 CLI 增加模型、提供商协议、API 地址与只写密钥。保留使用本机 CLI 默认认证的路径。设置仅由 ExMachina 保存并按次传给进程，不改 CLI 的全局配置文件。
- 每个独立智能体、层级组主智能体和成员通过 `link` 选连结体，通过 `linkMode` 选外派、子代理或直接后台。同一连结可有不同用途。旧定义保持外派，远程网关、自定义命令和旧带参数命令保留原外派入口。
- 沿用既有会话、派发、派生任务、取消及结果回流。仅授权的本机文本执行可以走 CLI，拒绝错用项目、工具权限或模型路由，也不因 CLI 失败而自动重发给本地模型。

## Capabilities

### New Capabilities

- `nexus-cli-execution` 覆盖原生进程、协议、三种用途、会话边界、终态及限制。

### Modified Capabilities

- `nexus-topology-admin` 增加来源级配置、用途绑定、兼容和凭据管理要求，保留原节点、绑定边与设备分区。

## Impact

- Core 使用 `LinkTarget`、`AgentDefinition`、原编排器与 `spawn`。Gateway、共享客户端与 WebUI 在原 Nexus、独立智能体和成员接口增量表达能力。
- `universal-connectivity-fabric` 继续负责管理目录、连接授权和外部任务协议。此变更不新增目录写入口、设备权限、平级协作成员、通用外部操作、全局模型档案或登录流程。
- 原生进程由网关系统账户启动，CLI 可向其提供商传送文本并产生费用。仅对隔离工作区和本机模拟 API 记录证据，真实商业服务、生产凭据和硬件不在验收范围内。
