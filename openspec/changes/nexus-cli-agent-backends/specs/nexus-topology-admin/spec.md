# Spec Delta

## ADDED Requirements

### Requirement: 智能连结来源编辑与能力发现

Nexus SHALL 在原连结体列表、编辑器和 `GET/POST /api/nexus/links` 上提供原生 CLI 设置。支持的网关 MUST 在清单顶层声明 `cliAgentBackend: true`。来源、个体绑定、统一目录展示关系和设备授权 MUST 各自保持独立。

#### Scenario: 在列表中编辑共享来源

- **WHEN** 用户为一条原生 CLI 连结设置模型和提供商后保存
- **THEN** 仅更新该条 `nexus.links` 记录，列表重新显示已保存设置，后续引用按新设置运行，不改全局模型档案、其他连结、CLI 用户配置、设备或目录关系

#### Scenario: 旧网关只支持原字段

- **WHEN** 网关未声明 `cliAgentBackend: true`
- **THEN** 新客户端保留原连结与外派操作，提示能力限制，不向旧网关提交新模型、提供商或用途字段

#### Scenario: 目录和拓扑浏览没有探测副作用

- **WHEN** 用户打开目录、跳转到 Nexus 来源或查看拓扑
- **THEN** 不启动 CLI、不请求模型 API、不切换交互目标、不建立新授权，物理设备和 Agent 绑定边仍分开显示

### Requirement: 连结配置与密钥更新

连结 SHALL 按 `kind` 校验 `command`、`cliModel`、`cliProvider`、`cliBaseUrl`、`cliProfile` 和 `cliEffort`。`apiKey` 只用于写入，列表与保存回执 MUST 只用 `apiKeyConfigured` 表示凭据存在性，图和个体定义 MUST NOT 复制凭据。

#### Scenario: 保留原程序和目的地

- **WHEN** 客户端只改名称、启用态或模型，原 ID、类型、端点、程序、协议和基址未变，密钥省略或为空
- **THEN** 保留旧密钥和未提交的可选字段，显式提交新密钥才替换

#### Scenario: 切换目的地或程序

- **WHEN** 改变类型、网关端点、可执行程序、提供商协议或 API 基址
- **THEN** 不沿用原密钥，仍指定自定义提供商且缺新密钥时拒绝保存，旧记录保持不变

#### Scenario: 退回本机默认认证

- **WHEN** 已配置提供商的 CLI 连结显式把 `cliProvider` 置空且未提交新密钥
- **THEN** 同时清除该连结的提供商地址和密钥，后续可沿用 CLI 默认认证，未清除的模型覆盖仍有效

#### Scenario: 静态探测

- **WHEN** 用户对已启用的原生 CLI 执行 `POST /api/nexus/links/:id/probe`
- **THEN** 只校验设置和本地程序位置，不启动进程、不测试模型或登录。停用、缺失和无效来源给出失败原因

### Requirement: 逐个体用途绑定与兼容

个体创建、编辑、拓扑和 `PUT /api/nexus/edges` SHALL 使用 `linkMode` 表达 `delegate`、`subagent` 或 `backend`。无连结、旧定义或首次绑定缺省用途为 `delegate`。新用途 MUST 要求启用且配置有效的原生 CLI 和非平级对象。

#### Scenario: 同一连结可分别担当不同用途

- **WHEN** 独立智能体选择直接后台，层级组成员对同一连结选择子代理
- **THEN** 拓扑按每条边展示实际用途，切换其中一条用途不修改另一条或来源配置

#### Scenario: 旧客户端更新与换绑

- **WHEN** 旧客户端省略 `linkMode` 更新原绑定或改绑另一个来源
- **THEN** 同一来源保留原用途，换绑或解绑清除旧用途并恢复 `delegate`，单独更新其他智能体字段不改绑定

#### Scenario: 陈旧解绑及重复绑定

- **WHEN** 重复绑定相同连结及用途，或解绑提交的原连结或显式用途与当前边不符
- **THEN** 返回 409 并保留现有绑定，不覆盖已更新的用途

#### Scenario: 停用和删除

- **WHEN** 用户先停用连结再删除
- **THEN** 停用保留绑定并阻止新的执行，删除清理独立智能体和组成员上的引用与用途，返回清理数量，清理未完成时明确报告部分结果。解绑不撤销另行授予的工具权限
