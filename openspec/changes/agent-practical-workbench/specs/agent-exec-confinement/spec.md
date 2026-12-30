# Spec Delta

## MODIFIED Requirements

### Requirement: Linux 执行身份约束
系统 SHALL 支持（且仅限 Linux）将 Agent 终端子进程的执行身份约束到指定的非 root 用户（`security.execUser`，用户名或数字 uid），子进程工作目录与 HOME SHALL 圈禁在该用户主目录（`security.execHome`，默认 `/home/<execUser>`）内。存在已绑定项目时，cwd MUST 保持为该边界内的规范化项目目录；未绑定项目时默认 cwd 为 execHome，HOME 仍为 execHome。项目在允许边界外 MUST 明确拒绝，不得静默改到其他目录执行。

#### Scenario: 配置 execUser 后子进程降权执行
- **WHEN** Linux 下配置 `security.execUser = "exm"`，网关以 root 运行且未绑定项目目录
- **THEN** Agent 终端命令经审批或白名单放行后，以 exm 的 uid/gid 执行，cwd 为 `/home/exm`，环境 `HOME=/home/exm`

#### Scenario: execUser 为空时不约束（默认零回归）
- **WHEN** `security.execUser` 未配置或为空
- **THEN** 保持未启用该身份约束时的行为，不自动降权或扩大权限；既有工作区与审批边界仍适用

#### Scenario: 约束用户不存在时显式失败
- **WHEN** 配置 `execUser` 为用户名但系统无该用户，且未提供可用回落
- **THEN** 终端工具返回明确错误并提示修复方式，不静默降级为原身份执行

#### Scenario: 数字 uid 直接生效
- **WHEN** 配置 `execUser = "1000"` 且网关 root
- **THEN** 子进程以 uid 1000 执行，无需 `/etc/passwd` 条目

#### Scenario: 项目子目录作为真实工作目录
- **WHEN** execHome 为 `/home/exm`，会话绑定项目 `/home/exm/projects/demo`
- **THEN** 文件工具与终端命令都针对该项目执行，HOME 和缓存仍保持在允许边界内

## ADDED Requirements

### Requirement: 所有受管执行入口采用同一边界
前台命令、后台命令、审批代执行、浏览器及本地扩展进程 MUST 遵循其适用的同一执行身份、环境净化、工作区与网络策略。某运行方式不支持所请求约束时 MUST 明确拒绝，不得静默以网关或 root 身份运行。系统 MUST 区分路径作用域校验、环境净化与真实操作系统隔离，不得将前两者宣传为后者。

#### Scenario: 后台执行不绕过降权
- **WHEN** 相同会话分别以前台、后台和审批后方式运行身份及目录探测
- **THEN** 三者均使用所批准的身份与项目目录，不继承网关的无关敏感环境

#### Scenario: 真实隔离未生效时如实报告
- **WHEN** 当前环境没有可用的操作系统隔离支持
- **THEN** 能力信息明确当前有效边界，不伪称已隔离宿主文件系统或网络，也不自动授予更高容器权限
