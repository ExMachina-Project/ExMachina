---
id: service-lifecycle
name: 开发服务启停
description: 在授权工作区内启动、检查、回收开发服务及其后台任务
triggers: [启动服务, 停止服务, 开发服务器, 本地服务, dev server, 服务进程, 端口]
---

## 依赖
- `terminal` 工具支持 `op=run`、`background=true`、`op=list`、`op=poll` 和 `op=kill`；后台任务归当前会话及工作区所有。
- 服务依赖已存在、用户指定或能力检查确认；访问 loopback 以外网络、安装依赖或写入工作区仍受原权限/审批约束。
- `browser` 可用于本地 HTTP 内容检查，但受浏览器就绪、会话和计划/审批策略限制。

## 步骤
1. 确认服务根目录、启动/健康端点、监听地址/端口、依赖、预期进程数与停止条件；读项目脚本/配置和 `git status --short`，不得操作生产或用户未指定的既有服务。
2. 先检查 `terminal op=list` 找当前会话已有任务；用 `terminal op=poll` 核对属于本会话/工作区的 taskId，避免重复启动。无法确认所有权时不杀进程。
3. 在授权工作区运行项目声明的启动命令，以 `terminal op=run` 设置 `background=true`（可请求更短 `timeoutSecs`），记录返回的 `taskId`。示例：项目根 `npm run dev -w @exmachina/webui`；只有项目确认有该 workspace 时使用。不要在命令中追加 shell `&` 或重定向。
4. 通过 `terminal op=poll` 检查启动日志/终态；若当前计划模式或动作审批尚未完成，先等待相应授权，再用本地 `browser op=open` 打开预期 loopback URL，并 `browser op=observe` 核对标题、页面内容或健康状态。页面可达不等于应用功能全部通过。
5. 任务结束或检查完成后，用 `terminal op=kill` 停止对应 taskId；再 `op=poll` 确认取消/终态和输出，检查页面/端口已不再响应。不要用全局 `pkill`、`killall` 或删除 pid 文件代替归属检查。

## 退出条件
- 仅在指定工作区内运行已授权服务；实际核验健康响应，随后停止本次 taskId 并确认进程/监听资源收敛。
- 报告启动命令、taskId、URL/内容证据、退出/停止状态及未覆盖的测试。

## 失败处理
- 命令被审批拦截时等待明确决定；拒绝、超时、权限不足或端口冲突时停止，不改用另一身份/端口/地址绕过策略。
- 终端任务重启中断、taskId 丢失或跨会话时，不自动重放启动/停止操作；仅使用当前会话 `op=list` 找回任务，所有权不明则报告受阻。
- 服务启动失败或浏览器不就绪时保留错误日志并停止相关任务；不声称服务可用。

## 可重复验收
- 在明确的开发项目中用 `terminal` `background=true` 启动其声明的本地服务，`poll` 记录启动结果；浏览器访问 loopback 并核对一个稳定响应，再 `kill` 对应 taskId 并 `poll` 确认终态。
- 没有可用项目服务时，可用 `python3 -m http.server 8765 --bind 127.0.0.1` 做本地静态服务示例（需 Python 和授权终端），以浏览器读取目录页后停止；报告命令不可用、端口占用或审批未完成等未执行项，不操作已有监听者。
