# Spec Delta

## ADDED Requirements

### Requirement: 三字导航聚合与记忆图命名

WebUI 主侧边栏的中文名称 SHALL 使用“记忆图”和“知识库”，并以“自动化 → 记忆图 → 知识库”连续相邻排列，其间不插入其他导航项。页面标题、命令面板、折叠提示、窄屏菜单与可访问名称 MUST 使用同一命名和顺序；其他项目的相对顺序、内部 memory/knowledge 路由及历史入口保持兼容。视觉调整不改变数据权限。

#### Scenario: 桌面侧边栏顺序
- **WHEN** 用户在中文 WebUI 中打开主导航
- **THEN** 三项从上到下依次显示为自动化、记忆图、知识库，具有一致的行高、图标槽和文字对齐

#### Scenario: 折叠与窄屏
- **WHEN** 侧边栏折叠或以 390px 窄屏打开菜单
- **THEN** 相同顺序和可访问名称保留，焦点可达，不因三字标签产生横向溢出

#### Scenario: 旧路由和语言切换
- **WHEN** 打开原 memory/knowledge 页面或切换到英文
- **THEN** 原路由仍可访问，英文使用 Memory Graph / Knowledge Base，不出现旧的中文两字标签或重复菜单
