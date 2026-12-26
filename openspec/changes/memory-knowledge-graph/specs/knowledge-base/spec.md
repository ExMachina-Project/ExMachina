# Spec Delta

## MODIFIED Requirements

### Requirement: 知识管理面（REST / CLI / WebUI）

系统 SHALL 提供知识库管理三面，口径一致：

- REST：`GET /api/knowledge`（清单 + `q=` 检索参数）、`POST /api/knowledge`（新增）、`DELETE /api/knowledge/:id`（删除）；
- CLI：`exm knowledge list/search/add/delete` 同套语义；
- WebUI：知识库面板（清单 / 检索调试 / 新增 / 删除），交互风格与记忆图管理一致；中文导航和页面标题 MUST 为“知识库”，主侧边栏按“自动化 → 记忆图 → 知识库”相邻排列；
- 改名和重排 MUST 不改变 `knowledge` 路由、接口、工具名、全局共享集合及其权限，不把私有记忆图合入知识库；
- 新端点 MUST 收录 OpenAPI 清单与《协议与契约》文档。

#### Scenario: REST 全链路
- **WHEN** 经 `POST /api/knowledge` 新增一条知识，再 `GET /api/knowledge?q=<关键词>`
- **THEN** 清单含新条目（source 标注 manual），检索按相关性与热度合排

#### Scenario: CLI 与 REST 同源
- **WHEN** `exm knowledge add` 与 REST POST 写入同题内容
- **THEN** 两者落同一存储，去重语义一致（后者去重提升而非新建）

#### Scenario: 只改导航呈现
- **WHEN** 用户通过“知识库”菜单或旧 knowledge 路由打开页面
- **THEN** 进入同一知识集合，菜单紧跟记忆图，不改变已存条目的共享和检索行为
