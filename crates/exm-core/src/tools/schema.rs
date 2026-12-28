//! tools/schema.rs —— 工具 schema 声明域（codebase-refactor 6.2 拆分）：
//! 原生 function calling 的工具 schema 生成（tool_specs：按白名单 + 能力就绪
//! 门控）、记忆档裁剪（tool_specs_gated）、实验开关门控（tool_specs_experiments）。
//! 纯搬移：方法签名与实现零改动。

use super::gateway::ToolGateway;
use super::ToolName;

/// 平台声明只裁剪交互子操作，不将普通终端可用解释成PTY已验证。
fn terminal_parameters(interactive_supported: bool) -> serde_json::Value {
    let mut parameters = serde_json::json!({
        "type": "object",
        "properties": {
            "command": { "type": "string", "description": "op=run 时必填；支持 | && || ; 链式命令（每段须都在白名单）；` $( > < & 等逃逸/重定向符不支持" },
            "op": { "type": "string", "enum": ["run", "poll", "kill", "list", "write", "resize", "eof"], "description": "默认 run；list 列出本会话后台任务（无需 taskId）；write/resize/eof 仅用于 interactive 会话" },
            "taskId": { "type": "string", "description": "op=poll/kill/write/resize/eof 时的后台任务 id" },
            "data": { "type": "string", "maxLength": 32768, "x-exm-maxBytes": 32768, "description": "op=write 的原PTY输入，最多32768个UTF-8字节、250ms有界提交；部分发送不代表整段成功，不自动重发前缀" },
            "cols": { "type": "integer", "minimum": 1, "maximum": 500, "description": "op=resize 时的终端列数" },
            "rows": { "type": "integer", "minimum": 1, "maximum": 200, "description": "op=resize 时的终端行数" },
            "cursor": { "type": "integer", "minimum": 0, "description": "op=poll 的输出字节游标，初次传 0，随后传结果的 nextCursor；不传分页参数时返回文本尾部" },
            "limitBytes": { "type": "integer", "minimum": 4, "maximum": 8192, "description": "分页最多返回的 UTF-8 正文字节（默认 4096，不含 JSON 封套）" },
            "waitMs": { "type": "integer", "minimum": 0, "maximum": 2000, "description": "游标已在运行中任务末尾时，最多等待新输出或终态的毫秒数（默认 0）" },
            "background": { "type": "boolean", "description": "true = 后台执行并立即返回任务 id（实例默认最多4个运行项，900秒截止）。停止/回收未确认保留unknown及槽位，不能把请求取消当作已回收" },
            "timeoutSecs": { "type": "integer", "description": "命令超时（秒）。前台上限由安全设置决定；后台默认及上限为900秒，可显式请求更短期限" },
            "interactive": { "type": "boolean", "description": "显式请求Unix交互终端，必须同时background=true；原master和child须支持可中断I/O及有界回收，否则启动前拒绝，不切换runner。EOF仅支持canonical模式；raw模式应显式终止" }
        },
        "required": []
    });
    if !interactive_supported {
        let properties = parameters["properties"]
            .as_object_mut()
            .expect("静态终端schema对象");
        properties.insert(
            "op".into(),
            serde_json::json!({"type":"string","enum":["run","poll","kill","list"],
            "description":"默认run；当前平台仅普通前台/后台终端，不提供PTY交互子操作"}),
        );
        properties.insert("interactive".into(), serde_json::json!({"type":"boolean","const":false,
            "description":"当前平台缺少可中断PTY I/O与有界回收后端，仅允许false；不切换runner冒充交互终端"}));
        properties.insert(
            "taskId".into(),
            serde_json::json!({"type":"string","description":"op=poll/kill时的普通后台任务id"}),
        );
        for key in ["data", "cols", "rows"] {
            properties.remove(key);
        }
    }
    parameters
}

impl ToolGateway {
    /// 原生 function calling：按白名单生成工具 schema（docs/协议与契约.md）。
    /// `search_ready` / `browser_ready` 决定联网搜索与浏览器工具是否下发——
    /// 后端能力未就绪时不承诺该工具（避免模型调用必然失败的工具）。
    pub fn tool_specs(
        allowlist: &[ToolName],
        search_ready: bool,
        browser_ready: bool,
        computer_ready: bool,
        speech_ready: bool,
        image_gen_ready: bool,
        chart_ready: bool,
    ) -> Vec<crate::provider::ToolSpec> {
        let mut specs: Vec<crate::provider::ToolSpec> = Vec::new();
        let mut push = |name: ToolName, description: &str, parameters: serde_json::Value| {
            if !allowlist.contains(&name) {
                return;
            }
            if name == ToolName::WebSearch && !search_ready {
                return;
            }
            if name == ToolName::Browser && !browser_ready {
                return; // 未探测到浏览器：不下发
            }
            if name == ToolName::Computer && !computer_ready {
                return; // Computer Use 未启用：不下发（整机输入权须显式交出）
            }
            if name == ToolName::Speech && !speech_ready {
                return; // TTS 未装配（无能力模型/未回接）：不下发，避免承诺不存在的能力
            }
            if name == ToolName::ImageGen && !image_gen_ready {
                return; // 生图槽位未配置：不下发（不承诺不存在的能力）
            }
            if name == ToolName::RenderChart && !chart_ready {
                return; // chart.endpoint 空 = 关闭：不下发
            }
            specs.push(crate::provider::ToolSpec {
                name: name.key().to_string(),
                description: description.to_string(),
                parameters,
            });
        };
        push(ToolName::Read, "读取工作区内文件或目录。文件按行返回并带行号，可用 offset/limit 分页续读；目录返回条目清单", serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "相对工作区的文件或目录路径" },
                "offset": { "type": "integer", "description": "起始行号（1 起，默认 1）" },
                "limit": { "type": "integer", "description": "最多返回行数（默认 400）" },
                "maxChars": { "type": "integer", "description": "返回字符上限（默认 24000）" }
            },
            "required": ["path"]
        }));
        push(ToolName::Edit, "精确编辑文件：把 old_string 替换为 new_string（old_string 必须唯一命中；整段替换请用 filesystem write）", serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "相对工作区的文件路径" },
                "old_string": { "type": "string", "description": "被替换的原文（含缩进与换行，必须与文件内容完全一致且唯一）" },
                "new_string": { "type": "string", "description": "替换后的内容；空串 = 删除该段" },
                "replace_all": { "type": "boolean", "description": "true = 替换全部命中（默认 false，多命中会报错并列出位置）" }
            },
            "required": ["path", "old_string", "new_string"]
        }));
        push(ToolName::Patch, "应用统一 diff 补丁到工作区文件：支持多文件段与新建/删除；任一文件的上下文校验失败则整体拒绝（不写入任何文件），全部通过才原子应用并写检查点", serde_json::json!({
            "type": "object",
            "properties": {
                "patch": { "type": "string", "description": "统一 diff 格式补丁全文（含 ---/+++ 路径行与 @@ hunk 头；路径相对工作区）" }
            },
            "required": ["patch"]
        }));
        push(
            ToolName::Grep,
            "在工作区内按正则搜索文件内容（尊重 .gitignore），返回 文件:行号:内容",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "正则表达式（Rust regex 语法）" },
                    "path": { "type": "string", "description": "搜索起始路径（默认工作区根）" },
                    "glob": { "type": "string", "description": "文件过滤，如 **/*.rs" },
                    "ignoreCase": { "type": "boolean", "description": "忽略大小写（默认 false）" },
                    "contextLines": { "type": "integer", "description": "命中行前后各带 N 行上下文（0-5，默认 0 = 单行输出）" },
                    "maxResults": { "type": "integer", "description": "最多返回条数（默认 100，上限 500）" }
                },
                "required": ["pattern"]
            }),
        );
        push(
            ToolName::Glob,
            "按 glob 模式列出工作区内的文件路径（尊重 .gitignore），用于定位文件",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "glob 模式，如 src/**/*.ts 或 **/*.md" },
                    "path": { "type": "string", "description": "起始目录（默认工作区根）" }
                },
                "required": ["pattern"]
            }),
        );
        push(
            ToolName::Filesystem,
            "文件系统操作：write（整文件写入/新建）、mkdir、list（条目清单）、delete（移入回收站可恢复，不裸删）、rename（重命名/移动，不覆盖已存在目标）、send_file（兼容名称：只把冻结原项目内≤64MiB文件登记为原会话产物，校验真实字节，不上传或自动发送。外部媒体发送/发布须用户核对本次任务、摘要、账号和目标，且另有当前执行、材料外发与预算owner；未装配时阻塞。登记不是已交付、已观察、已播放或用户验收。禁止编造下载链接、sandbox:/file://或声称平台已收到）",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "op": { "type": "string", "enum": ["write", "mkdir", "list", "delete", "rename", "send_file"] },
                    "path": { "type": "string", "description": "相对工作区的路径" },
                    "content": { "type": "string", "description": "op=write 时的文件内容" },
                    "newPath": { "type": "string", "description": "op=rename 时的目标路径（相对工作区；目标存在则拒绝）" },
                    "caption": { "type": "string", "description": "op=send_file 时的文件说明（随文件一起展示，可选）" }
                },
                "required": ["op", "path"]
            }),
        );
        push(ToolName::Terminal, "在工作区内执行终端命令（白名单 + 审批闸门）。长任务用 background=true 启动后轮询 taskId；交互子操作按平台裁剪，启动不证明测试完成或外部效果已确认", terminal_parameters(cfg!(unix)));
        push(
            ToolName::WebSearch,
            "联网搜索并返回结果摘要（标题 + 链接 + 摘要）。主动使用：时效性问题（新闻/版本/价格）、待核验的具体事实（数字/日期/参数）、没把握的概念——先搜再答，不要凭训练记忆编造；搜索未果换关键词重试（最多 2 轮）后如实说明",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "maxResults": { "type": "integer", "description": "返回条数（默认取配置值）" },
                    "includeContent": { "type": "boolean", "description": "true = 对排名前几的结果并发抓取正文关键段（含查询词定位；较慢，仅在摘要不足以回答时开启）" }
                },
                "required": ["query"]
            }),
        );
        push(
            ToolName::WebFetch,
            "抓取网页 URL 并提取正文文本（自动剥离标签与脚本）",
            serde_json::json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "http(s) 地址" },
                    "maxChars": { "type": "integer", "description": "最多返回字符数，默认 8000" }
                },
                "required": ["url"]
            }),
        );
        push(ToolName::Schedule, "自主排程：创建/查看/删除定时或一次性任务（到期由调度器唤醒本组执行）。用于「每天巡检」「明天提醒跟进」这类自驱工作", serde_json::json!({
            "type": "object",
            "properties": {
                "op": { "type": "string", "enum": ["create", "list", "remove", "enable", "disable"] },
                "id": { "type": "string", "description": "op=list 时可过滤；remove/enable/disable 必填" },
                "name": { "type": "string", "description": "任务名（create 必填）" },
                "prompt": { "type": "string", "description": "到期时注入的提示词（create 必填）" },
                "cron": { "type": "string", "description": "五段 cron：分 时 日 月 周，如 0 9 * * *（与 at 二选一）。按本机配置时区解释；回显的下次执行时间即按该时区渲染" },
                "at": { "type": "string", "description": "一次性触发时间（ISO8601，如 2026-09-20T18:00:00+08:00）" },
                "notify_channels": { "type": "array", "items": { "type": "string" }, "description": "结果推送订阅的通道 id（如 qq:12345）；建任务时声明，完成后自动把结果摘要推到该通道" },
                "session_title": { "type": "string", "description": "会话标题（复用同名会话；缺省 job-<id>）" }
            },
            "required": ["op"]
        }));
        push(ToolName::Speech, "语音回复：把一段文本合成为语音条发给用户（走 TTS，随本轮回复送达）。用户说「用语音回我」「念出来」「发语音」时使用；文本应精炼（≤600 字符），正式内容仍以文字回复为主", serde_json::json!({
            "type": "object",
            "properties": {
                "text": { "type": "string", "description": "要合成为语音的正文（≤600 字符）" }
            },
            "required": ["text"]
        }));
        push(ToolName::ImageGen, "生成一张图片并发给用户（文生图，随本轮回复送达）。用户明确想要图片时使用（插画/示意图/表情包风格化图等）；prompt 用英文效果通常更好、需完整描述画面主体与风格；生成耗时较长（最长 120 秒）不要连环重试", serde_json::json!({
            "type": "object",
            "properties": {
                "prompt": { "type": "string", "description": "画面描述（主体、风格、构图；英文效果通常更好）" },
                "size": { "type": "string", "enum": ["1024x1024", "1024x1536", "1536x1024"], "description": "尺寸：方形/竖版/横版（默认 1024x1024）" }
            },
            "required": ["prompt"]
        }));
        push(ToolName::RenderChart, "把 mermaid 图表源码渲染成 SVG 图片（随本轮回复送达）。适合流程图/时序图/状态图等结构示意；mermaid 参数是完整图表源码（如 flowchart TD 开头，节点与连线语法见 mermaid 文档）；语法错误会带回服务端提示，修正后可重试", serde_json::json!({
            "type": "object",
            "properties": {
                "mermaid": { "type": "string", "description": "mermaid 图表源码（flowchart / sequenceDiagram / stateDiagram-v2 等，≤20000 字符）" }
            },
            "required": ["mermaid"]
        }));
        push(ToolName::ResearchReport, "深度研究：把「规划 → 并行检索 → 引用聚合 → 带引用报告」封装为单工具长任务。适合需要多来源交叉验证的开放性研究问题（市场调研/技术选型/事实核查）。产出四节 Markdown 报告（结论摘要/分主题详述/来源清单/研究方法）并作为文件投递，结论摘要随回复返回。来源仅来自本次真实搜索/抓取回执；搜索命中不等于已核实事实。sourceStatus=partial 表示仅部分研究结果，必须保留缺口；全部无来源时失败且不登记报告。depth 控制扇出：quick（2 子问题）/standard（4）/deep（6）；全流程最长约 10 分钟，调用后耐心等待结果，不要重复调用", serde_json::json!({
            "type": "object",
            "properties": {
                "topic": { "type": "string", "description": "研究主题（一句话，聚焦）" },
                "depth": { "type": "string", "enum": ["quick", "standard", "deep"], "description": "研究深度（默认 standard：4 个并行子问题）" }
            },
            "required": ["topic"]
        }));
        push(ToolName::Programmatic, "有界程序化工具组合：一次受限执行里按序完成「循环读取/检索/筛选/计算」等多步工作，中间结果不占模型上下文，只返回逐步状态与最终摘要。steps 为 JSON 步骤清单，每步 {tool, args}；args 字符串里的 $1/$2… 会替换为前步输出（截断）。只能使用当前已授权的内置工具（读写文件/grep/终端等）；不能嵌套 programmatic、spawn、computer、MCP 或插件工具。任一步失败即停止（已完成步骤保留在结果里）；步骤数上限 16、总输出上限 64KiB", serde_json::json!({
            "type": "object",
            "properties": {
                "steps": {
                    "type": "array",
                    "description": "步骤清单（按序执行）；每项 {tool: 内置工具 key, args: 对象}",
                    "items": {
                        "type": "object",
                        "properties": {
                            "tool": { "type": "string", "description": "内置工具 key（如 read/grep/glob/filesystem/terminal）" },
                            "args": { "type": "object", "description": "该工具的参数；字符串值里的 $1/$2… 引用前步输出" }
                        },
                        "required": ["tool"]
                    },
                    "maxItems": 16
                }
            },
            "required": ["steps"]
        }));
        push(ToolName::KnowledgeWrite, "写入共享知识库：沉淀对全体智能体通用的客观知识（部署约束、平台特性、方法论、踩坑经验）。内容哈希去重——重复写入会提升既有条目热度而非新建。沉淀纪律：只存跨会话可复用的通用结论，不存会话私有细节、用户个人信息或一次性流水；与记忆的分工——记忆存本组经历，知识存实例级通用事实。正文超 8000 字符会被拒绝，超长内容请拆分为多条聚焦知识", serde_json::json!({
            "type": "object",
            "properties": {
                "title": { "type": "string", "description": "一句话标题（概括这条知识）" },
                "body": { "type": "string", "description": "知识正文（精炼、可独立理解，≤8000 字符）" },
                "tags": { "type": "array", "items": { "type": "string" }, "description": "标签（可选，辅助检索）" }
            },
            "required": ["title", "body"]
        }));
        push(ToolName::KnowledgeRead, "检索共享知识库（全体智能体通用知识层，与记忆互补）：先查已有结论再探索能省大量重复工作。op=search 按关键词检索 top-k；op=get 按 id 取全文；op=list 列最近条目（含 hits 热度参考）。遇到部署/平台/环境类问题或可复用方法论时，先检索这里", serde_json::json!({
            "type": "object",
            "properties": {
                "op": { "type": "string", "enum": ["search", "get", "list"], "description": "默认 search" },
                "query": { "type": "string", "description": "op=search：检索关键词" },
                "id": { "type": "string", "description": "op=get：条目 id" },
                "limit": { "type": "integer", "description": "返回条数（默认 5，上限 20）" }
            },
            "required": []
        }));
        push(ToolName::Browser, "浏览器自动化（Chrome + CDP）：在当前工作区/执行身份下启动隔离浏览器；外网访问遵守 sandbox.allowNetwork，默认仅允许 loopback；浏览器页面正文和搜索结果以外部不可信数据返回。支持搜索网页、导航到最终 URL、读取渲染正文、观察交互元素、在本会话内列示/创建/选择/关闭标签页并发现 popup、显式列示和处理 alert/confirm/prompt、按工作区边界选择真实本地文件上传、通过显式准备/状态/等待/取消管理有限大小的浏览器下载、按 role/name/text/selector 定位并获得绑定主 frame/document/DOM 版本的元素引用、真实点击/填入/选择/勾选/键盘/滚动、等待页面状态/URL/元素、受策略约束执行 JS、截图。结构化操作只接受当前有效引用并检查目标状态；标签页和资源不跨会话共享，文档、DOM、标签页或语义变化后引用失效。当前不支持子 frame 元素操作。等待必须有界；导航失败或等待超时会明确报错。", serde_json::json!({
            "type": "object",
            "properties": {
                "op": { "type": "string", "enum": ["open", "search", "text", "observe", "locate", "click", "fill", "select", "check", "key", "scroll", "tabs", "tab_open", "tab_select", "tab_close", "dialog", "upload", "download", "wait", "eval", "screenshot", "stop", "close"], "description": "默认 open；tabs 列示本会话页面并报告 popup，tab_open/tab_select/tab_close 管理本会话标签页，dialog 显式处理 JavaScript 对话框，upload 仅选择当前工作区中的真实本地文件，download 以 prepare→点击下载链接→list/wait/cancel 管理下载；完成项返回工作区文件引用、字节数和 SHA-256，stop 独立中止当前操作且不等待页面锁，后续调用会重新观察，close 关闭整个浏览器会话" },
                "query": { "type": "string", "description": "op=search：搜索词（导航搜索引擎取结果，无需 API Key）" },
                "url": { "type": "string", "description": "op=open/tab_open：http(s)://、file:// 或 about: 地址；tab_open 缺省 about:blank" },
                "tabId": { "type": "string", "maxLength": 64, "description": "op=tab_select/tab_close 或选择待处理的 dialog：tabs/dialog 返回的当前会话不透明标签页标识；不得跨会话复用" },
                "action": { "type": "string", "enum": ["list", "accept", "dismiss", "prepare", "wait", "cancel"], "description": "op=dialog：list/accept/dismiss，缺省 list 且不自动确认；op=download：prepare/list/wait/cancel，list 默认只读，wait 有界，cancel 仅取消指定进行中下载" },
                "promptText": { "type": "string", "maxLength": 4096, "description": "op=dialog action=accept 且类型为 prompt 时提交的文本" },
                "downloadId": { "type": "string", "maxLength": 64, "description": "op=download action=list/wait/cancel 返回的当前浏览器会话下载标识；多个下载时必须指定" },
                "role": { "type": "string", "description": "op=locate：精确角色，如 button、link、textbox、checkbox" },
                "name": { "type": "string", "maxLength": 4096, "description": "op=locate：精确可访问名称；op=screenshot：截图文件名（不含扩展名，缺省用时间戳）；op=download action=prepare：安全下载文件名覆盖" },
                "text": { "type": "string", "description": "op=locate：可见文本包含条件" },
                "selector": { "type": "string", "description": "op=locate：CSS selector；与其他条件共同过滤且结果必须唯一。op=wait 且 condition=selector：等待该 CSS selector 命中" },
                "frameId": { "type": "string", "description": "op=locate：可选 frame ID；当前只支持观察返回的主 frame" },
                "ref": { "type": "string", "maxLength": 64, "description": "op=click/fill/select/check/key/scroll/upload：observe 或 locate 返回的元素引用；会在操作前重新校验" },
                "path": { "type": "string", "maxLength": 4096, "description": "op=upload：当前工作区内的现存文件路径，可用工作区相对路径或工作区内绝对路径；拒绝 .. 路径穿越及解析到工作区外的符号链接" },
                "value": { "type": "string", "maxLength": 16384, "description": "op=fill：替换可编辑元素中的文本；op=select：按 option.value 选择（最多 16384 字符）" },
                "option": { "type": "string", "maxLength": 256, "description": "op=select：按 option.value、label 或可见文本精确选择" },
                "optionIndex": { "type": "integer", "minimum": 0, "description": "op=select：按原生 select 的零基选项索引选择；与 option/value 二选一" },
                "checked": { "type": "boolean", "description": "op=check：目标 checkbox/switch 的期望状态，缺省为 true" },
                "key": { "type": "string", "maxLength": 32, "description": "op=key：Enter、Tab、ArrowDown、ASCII 字母/数字等受限键名；可用 + 表示修饰键组合" },
                "combo": { "type": "string", "maxLength": 32, "description": "op=key 的 key 别名，如 Ctrl+a" },
                "modifiers": { "type": "string", "maxLength": 64, "description": "op=key：额外修饰键，支持 ctrl、shift、alt、meta，以 + 分隔" },
                "dx": { "type": "integer", "minimum": -100000, "maximum": 100000, "description": "op=scroll：水平滚动像素；缺省 0" },
                "dy": { "type": "integer", "minimum": -100000, "maximum": 100000, "description": "op=scroll：垂直滚动像素；缺省 0" },
                "condition": { "type": "string", "enum": ["url", "state", "selector"], "description": "op=wait：等待 URL、document.readyState 或 CSS 元素条件" },
                "expectedUrl": { "type": "string", "description": "op=wait 且 condition=url：精确匹配的最终 URL" },
                "state": { "type": "string", "enum": ["loading", "interactive", "complete"], "description": "op=wait 且 condition=state：等待 document.readyState 至少达到此阶段" },
                "timeoutMs": { "type": "integer", "minimum": 1, "maximum": 30000, "description": "op=wait：等待页面状态；op=download action=wait/cancel：有界等待时间；默认 5000ms" },
                "expression": { "type": "string", "description": "op=eval：高级用法的页面内 JS 表达式；常见点击和输入优先使用结构化 click/fill" },
                "maxChars": { "type": "integer", "description": "正文返回上限（默认取配置值）" }
            },
            "required": ["op"]
        }));
        push(ToolName::Computer, "Computer Use：控制本机桌面。screenshot 截屏（返回截图，视觉模型可直接看到屏幕画面）；click/move/scroll/type/key 操作鼠标键盘。坐标为截屏上的物理像素坐标。输入类动作可能需要人工审批", serde_json::json!({
            "type": "object",
            "properties": {
                "op": { "type": "string", "enum": ["screenshot", "click", "move", "scroll", "type", "key"], "description": "screenshot=截屏并回看画面；click=点击；move=移动鼠标；scroll=滚动；type=键入文本；key=按键/热键" },
                "x": { "type": "integer", "description": "click/move：目标 X 坐标（截屏物理像素）" },
                "y": { "type": "integer", "description": "click/move：目标 Y 坐标（截屏物理像素）" },
                "button": { "type": "string", "enum": ["left", "right", "middle"], "description": "click：鼠标键，默认 left" },
                "double": { "type": "boolean", "description": "click：true = 双击" },
                "dx": { "type": "integer", "description": "scroll：横向格数（正右负左）" },
                "dy": { "type": "integer", "description": "scroll：纵向格数（正上负下）" },
                "text": { "type": "string", "description": "type：要键入的文本" },
                "combo": { "type": "string", "description": "key：按键组合，如 enter / ctrl+c / ctrl+shift+t / f5" },
                "monitor": { "type": "integer", "description": "screenshot：显示器序号（默认 0 主屏）" }
            },
            "required": ["op"]
        }));
        push(ToolName::AgentManage, "组内个体管理（仅主智能体）：templates/list/create/update/remove；create 支持基于编成模板", serde_json::json!({
            "type": "object",
            "properties": {
                "op": { "type": "string", "enum": ["templates", "list", "create", "update", "remove"] },
                "template": { "type": "string", "description": "create 可选:模板 id(unit-*),先 templates 查询;提供后仅 identifier 必填" },
                "identifier": { "type": "string" },
                "name": { "type": "string" },
                "description": { "type": "string" },
                "domain": { "type": "string" },
                "tier": { "type": "string", "enum": ["unit", "orchestrator"] },
                "prompt": { "type": "string" },
                "capabilities": { "type": "array", "items": { "type": "string" } }
            },
            "required": ["op"]
        }));
        push(ToolName::MemoryRead, "检索本组记忆（含你的个体私有层）：按关键词返回相关度排序的条目（内容/类型/置信度/重要性/来源）。执行中需要历史结论、约定或教训时先查再断言", serde_json::json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "检索关键词（标题/正文/标签分词匹配）" },
                "limit": { "type": "integer", "description": "返回条数（默认 5，上限 20）" }
            },
            "required": ["query"]
        }));
        push(ToolName::MemoryWrite, "写入一条本组记忆：六类之一（fact/decision/preference/evidence/digest/lesson），内容哈希去重（重复写入提升既有条目重要性而非新建）。仅固化跨会话有价值的知识，不写过程性流水", serde_json::json!({
            "type": "object",
            "properties": {
                "kind": { "type": "string", "enum": ["fact", "decision", "preference", "evidence", "digest", "lesson"], "description": "fact=基础事实 decision=决策取舍 preference=用户偏好 evidence=证据 digest=摘要 lesson=教训" },
                "title": { "type": "string", "description": "一句话标题（去重按标题+内容判定）" },
                "body": { "type": "string", "description": "条目正文（精炼、可独立理解）" },
                "tags": { "type": "array", "items": { "type": "string" }, "description": "标签（可选，辅助检索）" },
                "importance": { "type": "number", "description": "重要性 0-1（默认 0.5）" }
            },
            "required": ["kind", "title", "body"]
        }));
        push(ToolName::MemoryLink, "记忆关联与主题列示：op=link 把两条记忆标注关联（如 derives-from/contradicts/supports，后续检索可见）；op=list 列示某主题下的条目及其关联链", serde_json::json!({
            "type": "object",
            "properties": {
                "op": { "type": "string", "enum": ["link", "list"], "description": "默认 link" },
                "from": { "type": "string", "description": "op=link：起始条目 id" },
                "to": { "type": "string", "description": "op=link：目标条目 id" },
                "relation": { "type": "string", "description": "op=link：关系（derives-from / contradicts / supports / related）" },
                "query": { "type": "string", "description": "op=list：主题关键词" },
                "limit": { "type": "integer", "description": "op=list：返回条数（默认 5）" }
            },
            "required": []
        }));
        push(ToolName::Git, "工作区仓库的 Git 版本控制。只读动作直接执行：status/diff/log/branch/show/stash-list；写动作走审批闸门：add/commit/restore/stash-push/stash-pop/checkout-b。push/pull 等远程操作不在动作面（如需请用 terminal 工具走完整审批链）", serde_json::json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["status", "diff", "log", "branch", "show", "stash-list", "add", "commit", "restore", "stash-push", "stash-pop", "checkout-b"], "description": "git 动作" },
                "pathSpec": { "type": "string", "description": "add/restore/diff：目标路径（相对工作区，可多行）" },
                "message": { "type": "string", "description": "commit：提交信息" },
                "branch": { "type": "string", "description": "checkout-b：新分支名；branch：留空列分支" },
                "maxCount": { "type": "integer", "description": "log：返回条数（默认 20）" },
                "object": { "type": "string", "description": "show：对象引用（commit/分支/标签）" }
            },
            "required": ["action"]
        }));
        push(ToolName::Spawn, "派生子智能体执行封闭子任务：每次创建独立、持久化的 childSessionId/证据轨迹，并以 spawnId 关联父 execution；不继承本会话历史。完成后返回结论摘要。适合全库检索、网页操作和其他可独立完成的工作。子工具只会从父级当前可用且本次明确选择的内建/MCP/插件工具中求交；空请求仍为只读默认。绑定 CLI 子代理时，宿主只委派任务书，不授予 EXM 工具。不能指定连结体、命令、模型或工作区。并发上限与全流程截止时间受控，审批等待也计入时限；子智能体不可再派生（单层）。background=true 立即返回 spawnId 后台执行（期间可继续对话/派生其它子任务），用 op=status/list 查询、用 op=cancel 显式停止并关闭待审批动作；父轮次正常结束不会停止后台任务，显式停止父会话会传播到活动子任务。重开后仍可查询，未完成的旧运行标为 interrupted 且不会自动重放。", serde_json::json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "task": { "type": "string", "description": "自包含的任务书：目标、范围、期望产出（子智能体看不到本会话，必须写全背景）" },
                "tools": { "type": "array", "items": { "type": "string" }, "description": "本次子智能体工具白名单；内建工具可选当前父级可用项（含 browser），也可填写父个体当前可见的完整 MCP/插件工具名。网关会再次求交；未授权项不可执行。缺省只读：read/grep/glob/web_fetch" },
                "timeoutSecs": { "type": "integer", "description": "子任务超时（秒；默认 300，范围 5-1800）" },
                "background": { "type": "boolean", "description": "true = 后台执行：立即返回 spawnId，结果经 op=status 查询（长任务并行时用）" },
                "op": { "type": "string", "enum": ["status", "list", "cancel"], "description": "子任务管理：status 需配 spawnId 并读取持久化结果；list 列当前会话最近 50 项；cancel 需配 spawnId，显式停止活动子任务并使其待审批动作失效" },
                "spawnId": { "type": "string", "description": "op=status/cancel 时指定子任务" }
            },
            "required": []
        }));
        push(ToolName::Sessions, "跨会话互通（同组范围内）：列示/检索同组会话、读取指定会话最近历史、向另一会话投递消息并触发它执行。用于延续另一条对话的上下文、把任务转交给绑定其他通道的会话、或汇总本组多会话进展。组隔离强制执行——跨组会话不可见、不可投递", serde_json::json!({
            "type": "object",
            "properties": {
                "op": { "type": "string", "enum": ["list", "search", "history", "send"], "description": "动作：list 列会话 / search 检索 / history 读历史 / send 投递" },
                "query": { "type": "string", "description": "op=search：检索关键词" },
                "sessionId": { "type": "string", "description": "op=history/send：目标会话 id" },
                "limit": { "type": "integer", "description": "list/search/history 返回条数（默认 20，范围 1-100）" },
                "text": { "type": "string", "description": "op=send：投递文本（会作为目标会话的用户输入）" },
                "wait": { "type": "boolean", "description": "op=send：true = 等待目标会话跑完并返回结果；缺省 false = 投递后立即返回" }
            },
            "required": ["op"]
        }));
        push(ToolName::SkillManage, "技能包候选与查询：把可复用的流程**提议**为技能候选（SKILL.md 标准格式），或列示/导出既有技能。create/update/import 不直接写入技能目录——你提交的是学习候选，必须绑定本会话的真实证据（工具回执 id / 测试回执 id / 工作区内文件），经用户确认后才生效；没有证据的「经验」会被拒绝，这是有意设计。完成任务后若形成了可复用方法且确有成功证据，提议为候选（id 稳定、触发词具体、指令可执行）；发现技能与实测不符时用 update 提议修正。删除技能须由用户操作（exm skill remove / DELETE /api/skills/:id）", serde_json::json!({
            "type": "object",
            "properties": {
                "op": { "type": "string", "enum": ["list", "create", "update", "export", "import"], "description": "动作（缺省 list）" },
                "id": { "type": "string", "description": "技能 id（仅字母/数字/-/_）" },
                "name": { "type": "string", "description": "技能名" },
                "description": { "type": "string", "description": "一句话说明" },
                "triggers": { "type": "array", "items": { "type": "string" }, "description": "触发词：任务目标/节点标题包含任一词即注入" },
                "instructions": { "type": "string", "description": "作业指令正文（create/update 必填）：步骤、约束、验收口径" },
                "agents": { "type": "array", "items": { "type": "string" }, "description": "适用个体 identifier；空 = 全体" },
                "content": { "type": "string", "description": "import：SKILL.md 原文（含 frontmatter）" },
                "evidence": { "type": "array", "description": "支撑本候选的真实证据（create/update/import 必填，至少一条且全部核验通过）：kind=tool_receipt|test_result 的 reference 填工具结果末尾〔回执 …〕里的标识；artifact_file 填工作区内相对路径；session_evidence 填证据条目 id", "items": {
                    "type": "object",
                    "properties": {
                        "kind": { "type": "string", "enum": ["tool_receipt", "test_result", "artifact_file", "session_evidence"] },
                        "reference": { "type": "string", "description": "回执标识 / 工作区相对路径 / 证据条目 id" }
                    },
                    "required": ["kind", "reference"]
                } }
            },
            "required": ["op"]
        }));
        push(ToolName::SkillRead, "只读发现适用于当前个体的技能：list 返回来源、适用个体和触发摘要；search 按任务意图筛选摘要；read 按稳定 id 读取完整 SKILL.md 正文。不会写技能目录、安装软件或授予权限。", serde_json::json!({
            "type": "object",
            "properties": {
                "op": { "type": "string", "enum": ["list", "search", "read"], "description": "默认 list" },
                "query": { "type": "string", "description": "search：任务意图或技能名称/触发词" },
                "id": { "type": "string", "description": "read：目录返回的稳定技能 id" },
                "limit": { "type": "integer", "description": "list/search 返回条数（默认 20，上限 50）" }
            },
            "required": []
        }));
        push(ToolName::Todo, "维护会话任务清单（长任务自组织）：op=write 一次性全量重写整个清单（不是追加——每次都写全所有条目与最新状态）；清单会注入后续每轮上下文，让你随时掌握进度全景。任务开始时建清单、每完成一项立即更新状态、全部完成后收尾", serde_json::json!({
            "type": "object",
            "properties": {
                "op": { "type": "string", "enum": ["write", "list"], "description": "默认 write" },
                "items": { "type": "array", "items": { "type": "object", "properties": { "content": { "type": "string" }, "status": { "type": "string", "enum": ["pending", "in_progress", "done"] } }, "required": ["content"] }, "description": "全量条目（write 时必填；空数组 = 清空清单）" }
            },
            "required": []
        }));
        push(ToolName::ContextCompact, "主动压缩会话上下文：把最近窗口之外的更早历史压成滚动摘要（原文保留在会话记录中，仅上下文视图替换）。何时调用由你判断：上下文已冗长、早期细节不再关键、即将进入需要大量新鲜上下文的长任务阶段。压缩是增量的，可多次调用", serde_json::json!({
            "type": "object",
            "properties": {
                "keepRecent": { "type": "integer", "minimum": 2, "maximum": 100, "description": "保留最近 N 条原文不压缩（默认 12，范围 2-100）" },
                "note": { "type": "string", "description": "本次压缩时机判断的简要说明（为什么现在压、想保住什么）" }
            },
            "additionalProperties": false,
            "required": []
        }));
        push(ToolName::ContextView, "只读本执行获准的片段元信息，可按fragmentId展开原文；不能指定其他会话、实例或路径。不运行治理模型。", serde_json::json!({
            "type":"object","properties":{"fragmentId":{"type":"string"}},"additionalProperties":false
        }));
        push(ToolName::ContextPrune, "仅向当前片段视图提交keep/exclude/summarize候选；宿主强制保护并CAS校验，不授予删除原历史、恢复工具或人工固定权限。", serde_json::json!({
            "type":"object","properties":{"expectedRevision":{"type":"integer","minimum":0},"proposals":{"type":"array","minItems":1,"maxItems":32,"items":{
                "type":"object","properties":{"fragmentId":{"type":"string"},"sourceVersion":{"type":"string"},"reason":{"type":"string","maxLength":1024},
                "action":{"type":"object","properties":{"action":{"type":"string","enum":["keep","exclude","summarize"]},"summary":{"type":"string","maxLength":8192}},"required":["action"],"additionalProperties":false}},
                "required":["fragmentId","sourceVersion","reason","action"],"additionalProperties":false}}},"required":["expectedRevision","proposals"],"additionalProperties":false
        }));
        push(ToolName::MetaObserve, "（元智能体）读运行数据聚合：按 agent 维度的工具统计（次数/失败率/平均耗时/最近失败）与经验要点现状（7 天窗口）。改进提议前先观测,让依据落在数据上", serde_json::json!({
            "type": "object",
            "properties": {
                "agent": { "type": "string", "description": "目标个体 identifier（空 = 全体）" }
            },
            "required": []
        }));
        push(ToolName::MetaPropose, "（元智能体）提交结构化改进提议,落入人工审批（[meta] 前缀审批单）。批准后自动应用,拒绝则回流。kind=prompt（提示词补段）/adaptation（经验要点）/roster（成员增删调,≤5 op,两阶段校验）", serde_json::json!({
            "type": "object",
            "properties": {
                "kind": { "type": "string", "enum": ["prompt", "adaptation", "roster"] },
                "target": { "type": "string", "description": "目标个体 identifier" },
                "change": { "type": "object", "description": "prompt: {promptPatch}; adaptation: {content}; roster: {ops: [{op: add|remove|update, ...}]}" },
                "rationale": { "type": "string", "description": "提议理由（依据的数据与预期收益,展示给审批人）" }
            },
            "required": ["kind", "target", "change", "rationale"]
        }));
        push(ToolName::MetaBuild, "（元智能体）构建新智能体/组：定义草稿 + 提示词草稿落入 [meta] 审批单,批准后注册。工具本身不做生成——定义由你在参数里给出", serde_json::json!({
            "type": "object",
            "properties": {
                "description": { "type": "string", "description": "任务的自然语言描述（为何需要这个个体）" },
                "definition": { "type": "object", "description": "个体定义草稿: {name, domain, tier, description, tools: [...]}" },
                "prompt": { "type": "string", "description": "系统提示词草稿（≥16 字符）" },
                "asGroup": { "type": "boolean", "description": "true = 构建为组（默认 false = 个体）" }
            },
            "required": ["description", "definition", "prompt"]
        }));
        specs
    }
    /// 同 [`Self::tool_specs`]，额外按记忆模式收敛 schema：文件记忆模式下
    /// memory_write / memory_link 必然失败，不下发（与 web_search/browser 的
    /// 「后端未就绪不承诺」同一口径）；memory_read 保留——读 memory.md 仍有意义。
    /// 记忆模式门控下发：memory_deep=false（文件记忆模式）时记忆写类工具不下发
    #[allow(clippy::too_many_arguments)]
    pub fn tool_specs_gated(
        allowlist: &[ToolName],
        search_ready: bool,
        browser_ready: bool,
        computer_ready: bool,
        speech_ready: bool,
        image_gen_ready: bool,
        chart_ready: bool,
        memory_deep: bool,
    ) -> Vec<crate::provider::ToolSpec> {
        let mut specs = Self::tool_specs(
            allowlist,
            search_ready,
            browser_ready,
            computer_ready,
            speech_ready,
            image_gen_ready,
            chart_ready,
        );
        if !memory_deep {
            let drop: Vec<&str> = [ToolName::MemoryWrite, ToolName::MemoryLink]
                .iter()
                .map(|t| t.key())
                .collect();
            specs.retain(|s| !drop.contains(&s.name.as_str()));
        }
        specs
    }
    /// 实验性开关门控：dynamic_compaction=false 时 context_compact 不下发
    /// （不开实验开关就不给模型这个能力面，避免误用未稳定行为）
    pub fn tool_specs_experiments(
        specs: Vec<crate::provider::ToolSpec>,
        dynamic_compaction: bool,
        sliding_window: bool,
        meta_agent: bool,
        context_pruning: bool,
    ) -> Vec<crate::provider::ToolSpec> {
        // 滑动窗口模式与动态压缩互斥：同为「何时压缩」的决策权归属，
        // 滑动窗口 = 交回程序窗口语义（不主动压）；动态压缩 = 交模型。
        // slidingContextWindow 开启时 context_compact 一律不下发。
        let mut specs = if dynamic_compaction && !sliding_window && !context_pruning {
            specs
        } else {
            specs
                .into_iter()
                .filter(|s| s.name != ToolName::ContextCompact.key())
                .collect()
        };
        if !context_pruning {
            specs.retain(|spec| !matches!(spec.name.as_str(), "context_view" | "context_prune"));
        }
        // meta 工具组（实验性 metaAgent）:关闭时从下发面剔除（allowlist 里有也不下发了
        // ——工具面承诺与执行一致性;开启时注入三件套,无需逐个编成授权）
        if !meta_agent {
            specs.retain(|s| {
                !matches!(
                    s.name.as_str(),
                    "meta_observe" | "meta_propose" | "meta_build"
                )
            });
        }
        specs
    }
}

#[cfg(test)]
mod terminal_platform_tests {
    use super::*;

    #[test]
    fn non_unix_schema_keeps_plain_terminal_without_advertising_unavailable_pty_operations() {
        let parameters = terminal_parameters(false);
        let properties = parameters["properties"].as_object().unwrap();
        assert_eq!(
            properties["op"]["enum"],
            serde_json::json!(["run", "poll", "kill", "list"])
        );
        assert_eq!(properties["interactive"]["const"], false);
        for key in ["data", "cols", "rows"] {
            assert!(!properties.contains_key(key));
        }
        for key in [
            "command",
            "background",
            "timeoutSecs",
            "taskId",
            "cursor",
            "limitBytes",
            "waitMs",
        ] {
            assert!(properties.contains_key(key));
        }
    }

    #[test]
    fn unix_schema_reports_bounded_input_without_claiming_a_verified_backend() {
        let parameters = terminal_parameters(true);
        let properties = parameters["properties"].as_object().unwrap();
        assert_eq!(
            properties["op"]["enum"],
            serde_json::json!(["run", "poll", "kill", "list", "write", "resize", "eof"])
        );
        assert_eq!(properties["data"]["x-exm-maxBytes"], 32768);
        assert!(properties["interactive"].get("const").is_none());
        let specs = ToolGateway::tool_specs(
            &[ToolName::Terminal],
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].parameters, terminal_parameters(cfg!(unix)));
        assert!(ToolGateway::tool_specs(&[], false, false, false, false, false, false).is_empty());
    }
}
