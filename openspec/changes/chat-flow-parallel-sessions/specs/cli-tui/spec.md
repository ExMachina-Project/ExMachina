# Spec Delta

## MODIFIED Requirements

### Requirement: TUI 聊天流视图

TUI SHALL 保留 `/flows` 斜杠命令，列出外部通道流的通道、显示名、预览、主聊天绑定和未读数，选中即打开对应绑定视图；流内切换可见会话只影响查看对象，MUST NOT 将后续通道入站改投某个子会话。流状态与 WebUI、通道侧同源。

#### Scenario: 流列表与切换
- **WHEN** 用户在 TUI 输入 `/flows`
- **THEN** 呈现含绑定与未读信息的流列表，选中进入原聊天绑定视图，与 WebUI 读取相同的流状态

#### Scenario: 查看不改绑
- **WHEN** 用户在终端查看某项工作或返回原流，通道同时收到一条普通消息
- **THEN** 消息仍由主聊天接收，查看行为不创建会话、不改变通道投递或任务目录
