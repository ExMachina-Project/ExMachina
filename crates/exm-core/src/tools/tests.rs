//! tools/tests.rs —— 原 tools.rs 内联测试随拆分整体迁出（纯搬移）

use super::*;

fn synthetic_png() -> Vec<u8> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(2, 2)
        .write_to(&mut bytes, image::ImageFormat::Png)
        .unwrap();
    bytes.into_inner()
}

mod knowledge_tool_tests {
    use super::*;
    use crate::store::Store;
    use crate::types::{AgentDefinition, Tier};
    use std::sync::Arc;

    struct TestRig {
        gw: ToolGateway,
        no_knowledge_gw: ToolGateway,
    }

    fn rig() -> TestRig {
        let dir = std::env::temp_dir().join(format!("exm-ktool-{}", crate::types::new_id()));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let store = Arc::new(Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(LocalRegistry::new(dir.join("agents")).unwrap());
        registry
            .create_group(Some("t".into()), "测试组", "")
            .unwrap();
        let _ = registry.upsert_agent(
            "t",
            AgentDefinition {
                name: "orch-1".into(),
                identifier: "orch-1".into(),
                domain: "测试".into(),
                tier: Tier::Orchestrator,
                description: "测试主智能体".into(),
                capabilities: vec![],
                tools: vec![],
                when_to_call: String::new(),
                link: None,
                link_mode: Default::default(),
                max_steps: None,
                dependencies: vec![],
                composable_with: vec![],
                input_schema: Default::default(),
                output_schema: Default::default(),
                prompt_file: String::new(),
                model_hint: None,
                model_routing: None,
            },
            None,
        );
        registry.set_primary("t", "orch-1").unwrap();
        registry.set_active_group("t").unwrap();
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        let knowledge = Arc::new(crate::knowledge::KnowledgeStore::open(dir.join("data")).unwrap());
        let gw = ToolGateway::new(
            &dir,
            store.clone(),
            registry.clone(),
            events.clone(),
            SecurityConfig::default(),
        )
        .with_knowledge(knowledge);
        // 未装配对照组：恒下发但知识库未注入时应明确报错而非静默失败
        let no_knowledge_gw =
            ToolGateway::new(&dir, store, registry, events, SecurityConfig::default());
        TestRig {
            gw,
            no_knowledge_gw,
        }
    }

    #[test]
    fn 模型用量耐久写入失败返回错误_不静默继续为已结算() {
        let rig = rig();
        let session = rig.gw.store.create_session("usage fixture", "t").unwrap();
        rig.gw
            .record_usage(&session.id, 3, 2, "fixture/model")
            .unwrap();
        assert_eq!(
            rig.gw.store.usage_total_checked(&session.id).unwrap(),
            (3, 2, 1)
        );
        rig.gw
            .record_usage(&session.id, 4, 1, "fixture/other")
            .unwrap();
        let reopened = Store::open(rig.gw.store.root()).unwrap();
        assert_eq!(
            reopened.usage_total_checked(&session.id).unwrap(),
            (7, 3, 2)
        );
        let blocked = rig.gw.store.create_session("blocked usage", "t").unwrap();
        let path = std::path::PathBuf::from(rig.gw.store.root())
            .join("usage")
            .join(format!("{}.jsonl", blocked.id));
        std::fs::create_dir_all(&path).unwrap();
        let error = rig
            .gw
            .record_usage(&blocked.id, 3, 2, "fixture/model")
            .unwrap_err();
        assert!(error.to_string().contains("耐久提交待核验"));
        assert!(path.is_dir(), "不得删除未知证据目录或重建为零用量");
        assert!(rig.gw.store.usage_total_checked(&blocked.id).is_err());
    }

    async fn k_write(gw: &ToolGateway, title: &str, body: &str, tags: &[&str]) -> ToolResult {
        gw.execute(
            "t",
            "s-k",
            &[ToolName::KnowledgeWrite, ToolName::KnowledgeRead],
            ToolName::KnowledgeWrite,
            &serde_json::json!({ "title": title, "body": body, "tags": tags }),
        )
        .await
    }

    async fn k_read(gw: &ToolGateway, args: serde_json::Value) -> ToolResult {
        gw.execute(
            "t",
            "s-k",
            &[ToolName::KnowledgeWrite, ToolName::KnowledgeRead],
            ToolName::KnowledgeRead,
            &args,
        )
        .await
    }

    /// 三 op 全链路：write 回显状态与 id → search 命中并累加 hits → get 取全文 → list 列示
    #[tokio::test]
    async fn 知识工具_三op全链路() {
        let rig = rig();
        // 新建
        let w = k_write(
            &rig.gw,
            "napcat 图片直发约束",
            "QQ 官方机器人 files 上行仅支持 png/jpg，file_data 为 base64，≤20MB",
            &["qq", "media"],
        )
        .await;
        assert!(w.ok, "写入应成功：{}", w.error.unwrap_or_default());
        assert!(w.output.contains("新建"), "首写回显新建：{}", w.output);
        let id = w
            .output
            .lines()
            .find(|l| l.starts_with("id: "))
            .unwrap()
            .trim_start_matches("id: ")
            .to_string();
        assert!(!id.is_empty(), "回显条目 id");

        // search：命中且 hits 累加
        let s = k_read(
            &rig.gw,
            serde_json::json!({ "op": "search", "query": "napcat 直发", "limit": 5 }),
        )
        .await;
        assert!(s.ok);
        assert!(s.output.contains(&id), "检索应命中：{}", s.output);
        assert!(s.output.contains("hits: 1"), "命中累加 hits：{}", s.output);

        // get：取全文
        let g = k_read(&rig.gw, serde_json::json!({ "op": "get", "id": id })).await;
        assert!(g.ok);
        assert!(g.output.contains("file_data 为 base64"), "get 应含全文");

        // list：最近条目列示
        let l = k_read(&rig.gw, serde_json::json!({ "op": "list", "limit": 5 })).await;
        assert!(l.ok);
        assert!(l.output.contains(&id), "list 应列示：{}", l.output);

        // 重复写入：去重提升（回显既有 id 而非新建）
        let w2 = k_write(
            &rig.gw,
            "napcat 图片直发约束",
            "QQ 官方机器人 files 上行仅支持 png/jpg，file_data 为 base64，≤20MB",
            &[],
        )
        .await;
        assert!(w2.ok);
        assert!(
            w2.output.contains("去重提升"),
            "重复写入回显去重提升：{}",
            w2.output
        );
        assert!(w2.output.contains(&id), "去重回显原条目 id：{}", w2.output);
        // 来源标注：写入个体与会话
        let g2 = k_read(&rig.gw, serde_json::json!({ "op": "get", "id": id })).await;
        assert!(g2.output.contains("来源: t"), "来源标注写入个体");
        assert!(g2.output.contains("会话: s-k"), "来源标注会话");
    }

    /// body 超限拒绝（8000 字符护栏）：拒绝并引导拆分，不落库
    #[tokio::test]
    async fn 知识工具_正文超限拒绝() {
        let rig = rig();
        let long = "知".repeat(crate::knowledge::KNOWLEDGE_BODY_CAP_CHARS + 1);
        let w = k_write(&rig.gw, "超长", &long, &[]).await;
        assert!(!w.ok, "超限应拒绝");
        let err = w.error.unwrap_or_default();
        assert!(err.contains("拆分"), "拒绝信息引导拆分：{err}");
        // 库里没有残留
        let l = k_read(&rig.gw, serde_json::json!({ "op": "list" })).await;
        assert!(l.output.contains("知识库为空"), "拒绝不落库：{}", l.output);
    }

    /// 必填护栏：title/body 空拒绝；未知 op 拒绝
    #[tokio::test]
    async fn 知识工具_入参护栏() {
        let rig = rig();
        let w = k_write(&rig.gw, "", "有正文无标题", &[]).await;
        assert!(!w.ok && w.error.unwrap().contains("title"));
        let w = k_write(&rig.gw, "标题", "", &[]).await;
        assert!(!w.ok && w.error.unwrap().contains("body"));
        let r = k_read(&rig.gw, serde_json::json!({ "op": "wat" })).await;
        assert!(!r.ok && r.error.unwrap().contains("未知 op"));
        let r = k_read(&rig.gw, serde_json::json!({ "op": "search", "query": "" })).await;
        assert!(!r.ok && r.error.unwrap().contains("query"));
        let r = k_read(&rig.gw, serde_json::json!({ "op": "get", "id": "nope" })).await;
        assert!(!r.ok && r.error.unwrap().contains("不存在"));
    }

    /// 未装配对照：明确报错（不静默失败）
    #[tokio::test]
    async fn 知识工具_未装配明确报错() {
        let rig = rig();
        let w = rig
            .no_knowledge_gw
            .execute(
                "t",
                "s-k",
                &[ToolName::KnowledgeWrite],
                ToolName::KnowledgeWrite,
                &serde_json::json!({ "title": "t", "body": "b" }),
            )
            .await;
        assert!(!w.ok);
        assert!(w.error.unwrap().contains("未装配"));
    }
}

mod image_gen_tool_tests {
    use super::*;
    use crate::store::Store;
    use crate::types::Tier;
    use std::sync::Arc;

    struct TestRig {
        gw: ToolGateway,
        store: Arc<Store>,
        session: String,
    }

    fn rig() -> TestRig {
        let dir = std::env::temp_dir().join(format!("exm-imgtool-{}", crate::types::new_id()));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let store = Arc::new(Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(LocalRegistry::new(dir.join("agents")).unwrap());
        registry
            .create_group(Some("t".into()), "测试组", "")
            .unwrap();
        let _ = registry.upsert_agent(
            "t",
            crate::types::AgentDefinition {
                name: "orch-1".into(),
                identifier: "orch-1".into(),
                domain: "测试".into(),
                tier: Tier::Orchestrator,
                description: "测试主智能体".into(),
                capabilities: vec![],
                tools: vec![],
                when_to_call: String::new(),
                link: None,
                link_mode: Default::default(),
                max_steps: None,
                dependencies: vec![],
                composable_with: vec![],
                input_schema: Default::default(),
                output_schema: Default::default(),
                prompt_file: String::new(),
                model_hint: None,
                model_routing: None,
            },
            None,
        );
        registry.set_primary("t", "orch-1").unwrap();
        registry.set_active_group("t").unwrap();
        let session = store
            .create_session_in(
                "Synthetic media source",
                "t",
                Some(dir.canonicalize().unwrap().display().to_string()),
            )
            .unwrap()
            .id;
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        let gw = ToolGateway::new(
            &dir,
            store.clone(),
            registry,
            events,
            SecurityConfig::default(),
        );
        TestRig { gw, store, session }
    }

    async fn gen(rig: &TestRig, prompt: &str, size: &str) -> ToolResult {
        rig.gw
            .execute(
                "t",
                &rig.session,
                &[ToolName::ImageGen],
                ToolName::ImageGen,
                &serde_json::json!({ "prompt": prompt, "size": size }),
            )
            .await
    }

    /// 完整合成 PNG 经解码校验后登记，回显请求尺寸与实际产物来源。
    #[tokio::test]
    async fn 生图工具_成功登记() {
        let rig = rig();
        rig.gw
            .set_image_gen(Arc::new(|_p, _s| Box::pin(async { Ok(synthetic_png()) })));
        let r = gen(&rig, "a red cat", "1024x1024").await;
        assert!(r.ok, "成功态：{}", r.error.unwrap_or_default());
        assert!(r.output.contains("png"), "回显格式：{}", r.output);
        assert!(r.output.contains("1024"), "回显尺寸：{}", r.output);
        let outbox = rig.store.outbox_drain(&rig.session).unwrap();
        assert_eq!(outbox.len(), 1, "登记一条产物");
        assert_eq!(outbox[0]["kind"], "image");
        assert!(
            outbox[0]["path"].as_str().unwrap_or("").ends_with(".png"),
            "扩展名按魔数：{}",
            outbox[0]["path"]
        );
    }

    /// 三态之超时：120s 硬超时（测试里闭包睡 >120s 太慢——用极小超时不可行，
    /// 改验证「上游报错透传」与超时同一错误面；超时路径由 tokio timeout 保证）
    #[tokio::test]
    async fn 生图工具_上游错误透传() {
        let rig = rig();
        rig.gw.set_image_gen(Arc::new(|_p, _s| {
            Box::pin(async { Err(anyhow::anyhow!("上游生图端点 429: 额度耗尽")) })
        }));
        let r = gen(&rig, "x", "1024x1024").await;
        assert!(!r.ok);
        assert!(r.error.unwrap().contains("429"), "上游错误透传");
    }

    /// 三态之非法字节：HTML 错误页字节 → 魔数嗅探拒绝，不登记不落盘
    #[tokio::test]
    async fn 生图工具_非法字节拒绝() {
        let rig = rig();
        rig.gw.set_image_gen(Arc::new(|_p, _s| {
            Box::pin(async { Ok(b"<html>error page</html>".to_vec()) })
        }));
        let r = gen(&rig, "x", "1024x1024").await;
        assert!(!r.ok, "非图片字节应拒绝");
        let err = r.error.unwrap_or_default();
        assert!(err.contains("不是有效图片"), "拒绝话术：{err}");
        let outbox = rig.store.outbox_drain(&rig.session).unwrap();
        assert!(outbox.is_empty(), "拒绝不登记产物");
    }

    /// 未装配：明确报错；入参护栏：空 prompt / 非法 size 拒绝
    #[tokio::test]
    async fn 生图工具_未装配与入参护栏() {
        let rig = rig();
        let r = gen(&rig, "x", "1024x1024").await;
        assert!(!r.ok && r.error.unwrap().contains("未装配"));
        rig.gw.set_image_gen(Arc::new(|_p, _s| {
            Box::pin(async { Ok(vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) })
        }));
        let r = gen(&rig, "  ", "1024x1024").await;
        assert!(!r.ok && r.error.unwrap().contains("prompt"));
        let r = gen(&rig, "x", "800x600").await;
        assert!(!r.ok && r.error.unwrap().contains("size"));
    }
}

mod chart_tool_tests {
    use super::*;
    use crate::store::Store;
    use crate::types::Tier;
    use std::sync::Arc;

    struct TestRig {
        gw: ToolGateway,
        store: Arc<Store>,
        session: String,
    }

    fn rig() -> TestRig {
        let dir = std::env::temp_dir().join(format!("exm-charttool-{}", crate::types::new_id()));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let store = Arc::new(Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(LocalRegistry::new(dir.join("agents")).unwrap());
        registry
            .create_group(Some("t".into()), "测试组", "")
            .unwrap();
        let _ = registry.upsert_agent(
            "t",
            crate::types::AgentDefinition {
                name: "orch-1".into(),
                identifier: "orch-1".into(),
                domain: "测试".into(),
                tier: Tier::Orchestrator,
                description: "测试主智能体".into(),
                capabilities: vec![],
                tools: vec![],
                when_to_call: String::new(),
                link: None,
                link_mode: Default::default(),
                max_steps: None,
                dependencies: vec![],
                composable_with: vec![],
                input_schema: Default::default(),
                output_schema: Default::default(),
                prompt_file: String::new(),
                model_hint: None,
                model_routing: None,
            },
            None,
        );
        registry.set_primary("t", "orch-1").unwrap();
        registry.set_active_group("t").unwrap();
        let session = store
            .create_session_in(
                "Synthetic media source",
                "t",
                Some(dir.canonicalize().unwrap().display().to_string()),
            )
            .unwrap()
            .id;
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        let gw = ToolGateway::new(
            &dir,
            store.clone(),
            registry,
            events,
            SecurityConfig::default(),
        );
        TestRig { gw, store, session }
    }

    async fn render(rig: &TestRig, mermaid: &str) -> ToolResult {
        rig.gw
            .execute(
                "t",
                &rig.session,
                &[ToolName::RenderChart],
                ToolName::RenderChart,
                &serde_json::json!({ "mermaid": mermaid }),
            )
            .await
    }

    /// 最小 Kroki 兼容服务器：POST /mermaid/svg 回固定 SVG；?fail=1 回 400 错误体
    async fn spawn_kroki(fail: bool) -> String {
        use axum::response::IntoResponse;
        let app = axum::Router::new().route(
            "/mermaid/svg",
            axum::routing::post(move || {
                let fail = fail;
                async move {
                    if fail {
                        (
                            axum::http::StatusCode::BAD_REQUEST,
                            "Syntax Error (line 1): unknown diagram type",
                        )
                            .into_response()
                    } else {
                        (
                            [(axum::http::header::CONTENT_TYPE, "image/svg+xml")],
                            "<svg xmlns=\"http://www.w3.org/2000/svg\"><rect/></svg>",
                        )
                            .into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    /// 成功：SVG 落盘并登记 outbox（kind=file、.svg 扩展名）
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn 图表工具_成功登记() {
        let rig = rig();
        rig.gw.set_chart_endpoint(&spawn_kroki(false).await);
        let r = render(&rig, "flowchart TD\n  A --> B").await;
        assert!(r.ok, "成功态：{}", r.error.unwrap_or_default());
        assert!(r.output.contains("SVG"), "回显 SVG：{}", r.output);
        let outbox = rig.store.outbox_drain(&rig.session).unwrap();
        assert_eq!(outbox.len(), 1, "登记一条产物");
        assert_eq!(outbox[0]["kind"], "file");
        assert!(
            outbox[0]["path"].as_str().unwrap_or("").ends_with(".svg"),
            "扩展名 .svg：{}",
            outbox[0]["path"]
        );
    }

    /// 语法错误：400 带回服务端错误摘要，不登记产物（模型可修正重试）
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn 图表工具_语法错误带回摘要() {
        let rig = rig();
        rig.gw.set_chart_endpoint(&spawn_kroki(true).await);
        let r = render(&rig, "not valid mermaid").await;
        assert!(!r.ok);
        let err = r.error.unwrap_or_default();
        assert!(err.contains("400"), "状态码带回：{err}");
        assert!(err.contains("Syntax Error"), "服务端摘要带回：{err}");
        let outbox = rig.store.outbox_drain(&rig.session).unwrap();
        assert!(outbox.is_empty(), "失败不登记产物");
    }

    /// 空 endpoint：明确报错；且 chart_ready=false 时工具不在 spec 清单（不下发）
    #[tokio::test]
    async fn 图表工具_空endpoint不下发() {
        let rig = rig();
        assert!(!rig.gw.chart_ready(), "默认空 = 未启用");
        let specs = ToolGateway::tool_specs(
            &[ToolName::RenderChart],
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(
            specs.iter().all(|s| s.name != "render_chart"),
            "空 endpoint 不下发"
        );
        let r = render(&rig, "flowchart TD\n A-->B").await;
        assert!(!r.ok && r.error.unwrap().contains("未启用"));
    }

    /// 超长拒绝（20000 字符护栏）；非 SVG 响应拒绝
    #[tokio::test]
    async fn 图表工具_超长拒绝() {
        let rig = rig();
        rig.gw.set_chart_endpoint("http://127.0.0.1:1"); // 不可达也行——超长在请求前拒绝
        let long = format!("flowchart TD\n  {}", "A-->B".repeat(6000));
        let r = render(&rig, &long).await;
        assert!(!r.ok);
        assert!(r.error.unwrap().contains("过长"), "超长拒绝并引导精简");
    }
}
mod memory_tool_tests {
    use super::*;
    use crate::store::Store;
    use crate::types::{AgentDefinition, GroupMeta, Tier};
    use std::sync::Arc;

    struct TestRig {
        gw: ToolGateway,
        dir: std::path::PathBuf,
    }

    fn rig() -> TestRig {
        let dir = std::env::temp_dir().join(format!("exm-tools-{}", crate::types::new_id()));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let store = Arc::new(Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(LocalRegistry::new(dir.join("agents")).unwrap());
        // 自定义测试组（内置组定义受保护，不可增删个体）：注册主智能体与个体
        registry
            .create_group(Some("t".into()), "测试组", "")
            .unwrap();
        let _ = registry.upsert_agent(
            "t",
            crate::types::AgentDefinition {
                name: "orch-1".into(),
                identifier: "orch-1".into(),
                domain: "测试".into(),
                tier: Tier::Orchestrator,
                description: "测试主智能体".into(),
                capabilities: vec![],
                tools: vec![],
                when_to_call: String::new(),
                link: None,
                link_mode: Default::default(),
                max_steps: None,
                dependencies: vec![],
                composable_with: vec![],
                input_schema: Default::default(),
                output_schema: Default::default(),
                prompt_file: String::new(),
                model_hint: None,
                model_routing: None,
            },
            None,
        );
        registry.set_primary("t", "orch-1").unwrap();
        registry.set_active_group("t").unwrap();
        let mut unit = registry
            .agents_in_group("t")
            .into_iter()
            .find(|agent| agent.identifier == "orch-1")
            .unwrap();
        unit.identifier = "unit-1".into();
        unit.name = "unit-1".into();
        unit.tier = Tier::Unit;
        registry.upsert_agent("t", unit, None).unwrap();
        // 旧工具用例也使用真实的冻结会话；不存在的session不再借激活组读取或写入。
        let mut session = store.create_session("工具夹具会话", "t").unwrap();
        session.id = "test-session".into();
        crate::fsdb::FsDb::open(dir.join("data"))
            .unwrap()
            .put("sessions", &session.id, &session)
            .unwrap();
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        let memory = Arc::new(crate::memory::MemoryStore::open(dir.join("data")).unwrap());
        let gw = ToolGateway::new(&dir, store, registry, events, SecurityConfig::default())
            .with_memory(memory);
        TestRig { gw, dir }
    }

    /// 只编写不运行：缺独立owner时不需要Summary路由，更不能把一次工具来源
    /// 写入再当作模型活动重复扣根工具预算。派生会话仍用原根桶。
    #[tokio::test]
    async fn 图外发owner缺失时仅登记待处理且派生工具只计一次根预算() {
        use crate::memory::graph::*;
        let mut r = rig();
        r.gw.security.tool_call_budget = crate::config::ToolCallBudget {
            per_turn: 4,
            per_session: 8,
            per_window: 0,
            window_secs: 0,
        };
        assert!(r.gw.memory_graph_egress.read().is_none());
        let root = r.gw.store.create_session("根会话", "t").unwrap();
        let child = r.gw.store.create_session("派生证据会话", "t").unwrap();
        let _binding = r.gw.bind_child_budget(&root.id, &child.id);
        let args =
            serde_json::json!({"kind":"fact","title":"批准数据库来源","body":"项目A使用数据库B"});
        let write =
            r.gw.execute(
                "orch-1",
                &child.id,
                &[ToolName::MemoryWrite],
                ToolName::MemoryWrite,
                &args,
            )
            .await;
        assert!(write.ok, "{:?}", write.error);
        assert!(
            write
                .output
                .contains("缺少独立材料外发/硬费用预算owner，未选择或调用模型"),
            "{}",
            write.output
        );
        let budget = r.gw.tool_budget_snapshot(&root.id);
        assert_eq!(budget["turnUsed"], 1);
        assert_eq!(budget["sessionUsed"], 1);
        assert_eq!(
            r.gw.tool_budget_snapshot(&child.id),
            budget,
            "没有新开子预算桶"
        );
        struct Scope;
        impl GraphManagementAuthority for Scope {
            fn can_read_domain(&self, _: &GraphDomain) -> anyhow::Result<bool> {
                Ok(true)
            }
        }
        let memory = r.gw.memory.as_ref().unwrap();
        assert_eq!(
            memory.graph_processing_counts(&Scope).unwrap(),
            GraphProcessingCounts {
                pending: 1,
                running: 0,
                complete: 0,
                failed: 0
            }
        );
        let context = GraphAgentContext::for_session(&child, Some("orch-1")).unwrap();
        let graph = memory
            .graph_query_agent(
                &context,
                &GraphQuery {
                    seeds: vec![],
                    seed_scores: Default::default(),
                    search: Some("项目A".into()),
                    include_inactive: false,
                    at_ms: 100,
                    limits: GraphQueryLimits::default(),
                },
            )
            .unwrap();
        assert!(
            graph.entities.is_empty() && graph.assertions.is_empty(),
            "pending不伪造事实"
        );
        let read =
            r.gw.execute(
                "orch-1",
                &child.id,
                &[ToolName::MemoryRead],
                ToolName::MemoryRead,
                &serde_json::json!({"query":"数据库"}),
            )
            .await;
        assert!(read.ok);
        assert_eq!(r.gw.tool_budget_snapshot(&root.id)["turnUsed"], 2);
        assert_eq!(
            memory.graph_processing_counts(&Scope).unwrap().pending,
            1,
            "读取不触发抽取或改变状态"
        );
        assert_eq!(r.gw.store.usage_total(&child.id), (0, 0, 0));
    }

    /// send_file（文件投递）：工作区文件 → outbox 登记（收束时投递）；
    /// 目录拒绝；相对路径口径与 write→outbox 一致。
    #[tokio::test]
    async fn 文件投递_send_file_登记与护栏() {
        let rig = rig();
        let session = rig
            .gw
            .store
            .create_session_in(
                "Synthetic file delivery",
                "t",
                Some(rig.dir.canonicalize().unwrap().display().to_string()),
            )
            .unwrap();
        std::fs::write(rig.dir.join("report.md"), "# 报告\n内容").unwrap();
        let r = rig
            .gw
            .execute(
                "t",
                &session.id,
                &[ToolName::Filesystem],
                ToolName::Filesystem,
                &serde_json::json!({ "op": "send_file", "path": "report.md", "caption": "周报" }),
            )
            .await;
        assert!(r.ok, "send_file 应成功: {:?}", r.error);
        assert!(r.output.contains("已登记原会话产物"));
        // outbox 有登记（kind=file + 相对路径 + caption）
        let items = rig.gw.store.outbox_drain(&session.id).unwrap();
        assert_eq!(items.len(), 1, "应登记一条");
        assert_eq!(items[0]["kind"], "file");
        assert_eq!(items[0]["path"], "report.md", "登记必须为工作区相对路径");
        assert_eq!(items[0]["caption"], "周报");
        // 图片扩展名 → kind=image（IM 平台原生内嵌展示走直发）
        std::fs::write(rig.dir.join("chart.png"), synthetic_png()).unwrap();
        let rp = rig
            .gw
            .execute(
                "t",
                &session.id,
                &[ToolName::Filesystem],
                ToolName::Filesystem,
                &serde_json::json!({ "op": "send_file", "path": "chart.png" }),
            )
            .await;
        assert!(rp.ok, "send_file png 应成功: {:?}", rp.error);
        let items_p = rig.gw.store.outbox_drain(&session.id).unwrap();
        assert_eq!(items_p[0]["kind"], "image", "png 应登记为 image");
        // svg 保持 file（QQ 无法内嵌渲染 web 图片格式）
        std::fs::write(rig.dir.join("figure.svg"), "<svg></svg>").unwrap();
        let rs = rig
            .gw
            .execute(
                "t",
                &session.id,
                &[ToolName::Filesystem],
                ToolName::Filesystem,
                &serde_json::json!({ "op": "send_file", "path": "figure.svg" }),
            )
            .await;
        assert!(rs.ok, "send_file svg 应成功: {:?}", rs.error);
        let items_s = rig.gw.store.outbox_drain(&session.id).unwrap();
        assert_eq!(items_s[0]["kind"], "file", "svg 应保持 file");
        // 目录 → 拒绝
        let r2 = rig
            .gw
            .execute(
                "t",
                &session.id,
                &[ToolName::Filesystem],
                ToolName::Filesystem,
                &serde_json::json!({ "op": "send_file", "path": "." }),
            )
            .await;
        assert!(!r2.ok, "目录不得投递");
        // 不存在 → 拒绝
        let r3 = rig
            .gw
            .execute(
                "t",
                &session.id,
                &[ToolName::Filesystem],
                ToolName::Filesystem,
                &serde_json::json!({ "op": "send_file", "path": "no-such.bin" }),
            )
            .await;
        assert!(!r3.ok, "不存在文件不得投递");
    }

    /// 通道记忆隔离（memory_isolation）：memory_write/read 必须跟随会话分区，
    /// 否则隔离平台的会话会把知识写进共享组、或读到共享组的记忆——隔离形同虚设。
    #[test]
    fn 记忆隔离_工具读写跟随会话分区() {
        let r = rig();
        let mk = |title: &str, body: &str| serde_json::json!({ "kind": "fact", "title": title, "body": body });
        // 两个会话同组：shared 共享记忆；iso 开了隔离（模拟通道写入分区键）
        let shared = r.gw.store.create_session("共享会话", "t").unwrap();
        let iso = r.gw.store.create_session("隔离会话", "t").unwrap();
        r.gw.store
            .set_session_memory_partition(&iso.id, Some("t::channel:iso"))
            .unwrap();

        let a =
            r.gw.tool_memory_write("orch-1", &shared.id, &mk("共享暗号", "shared-secret"));
        assert!(a.ok, "{}", a.error.unwrap_or_default());
        let b =
            r.gw.tool_memory_write("orch-1", &iso.id, &mk("隔离暗号", "iso-secret"));
        assert!(b.ok, "{}", b.error.unwrap_or_default());

        // 写入落进各自命名空间（组键不同），互不可见
        let sees_shared = r.gw.tool_memory_read(
            "orch-1",
            &shared.id,
            &serde_json::json!({ "query": "暗号" }),
        );
        assert!(
            sees_shared.output.contains("共享暗号"),
            "共享会话应读到共享条目"
        );
        assert!(
            !sees_shared.output.contains("隔离暗号"),
            "共享会话不得读到隔离条目"
        );
        let sees_iso =
            r.gw.tool_memory_read("orch-1", &iso.id, &serde_json::json!({ "query": "暗号" }));
        assert!(
            sees_iso.output.contains("隔离暗号"),
            "隔离会话应读到隔离条目"
        );
        assert!(
            !sees_iso.output.contains("共享暗号"),
            "隔离会话不得读到共享条目"
        );

        // 关闭隔离立即回到共享：分区键被清除，随后写入/读取都归组
        r.gw.store
            .set_session_memory_partition(&iso.id, None)
            .unwrap();
        let back =
            r.gw.tool_memory_read("orch-1", &iso.id, &serde_json::json!({ "query": "暗号" }));
        assert!(back.output.contains("共享暗号"), "关闭隔离后应回到共享记忆");
    }

    fn def(identifier: &str, tier: Tier, tools: &[ToolName]) -> AgentDefinition {
        AgentDefinition {
            name: identifier.into(),
            identifier: identifier.into(),
            domain: "测试".into(),
            tier,
            description: "测试个体".into(),
            capabilities: vec![],
            link: None,
            link_mode: Default::default(),
            max_steps: None,
            tools: tools.to_vec(),
            when_to_call: String::new(),
            dependencies: vec![],
            composable_with: vec![],
            input_schema: Default::default(),
            output_schema: Default::default(),
            prompt_file: String::new(),
            model_hint: None,
            model_routing: None,
        }
    }

    fn group_meta(primary: &str, builtin: bool) -> GroupMeta {
        GroupMeta {
            group_type: Default::default(),
            id: "exmachina".into(),
            name: "测试组".into(),
            description: String::new(),
            primary: Some(primary.into()),
            workspace: None,
            model: None,
            model_routing: None,
            capabilities: None,
            self_optimize: None,
            builtin,
            created_at: String::new(),
        }
    }

    #[test]
    fn 工具面快照_主智能体默认可见记忆三工具() {
        let primary = def("orch-1", Tier::Orchestrator, &[ToolName::Read]);
        let allow = ToolGateway::runtime_allowlist(&primary, Some(&group_meta("orch-1", true)));
        for t in [
            ToolName::MemoryRead,
            ToolName::MemoryWrite,
            ToolName::MemoryLink,
        ] {
            assert!(allow.contains(&t), "主智能体应默认获得 {t:?}（内置组）");
        }
        assert!(
            !allow.contains(&ToolName::AgentManage),
            "内置组主智能体不获得个体管理工具"
        );

        // 自定义组主智能体：记忆三工具 + 个体管理
        let allow2 = ToolGateway::runtime_allowlist(&primary, Some(&group_meta("orch-1", false)));
        assert!(allow2.contains(&ToolName::AgentManage));
        assert!(allow2.contains(&ToolName::MemoryWrite));
    }

    #[test]
    fn 工具面快照_个体未经编成授权不可见() {
        let unit = def("unit-1", Tier::Unit, &[ToolName::Read, ToolName::Terminal]);
        let allow = ToolGateway::runtime_allowlist(&unit, Some(&group_meta("orch-1", true)));
        assert!(
            !allow.contains(&ToolName::MemoryRead),
            "未授权个体不应看到记忆检索"
        );
        assert!(
            !allow.contains(&ToolName::MemoryWrite),
            "未授权个体不应看到记忆写入"
        );
        assert!(!allow.contains(&ToolName::MemoryLink));
        assert!(
            allow.contains(&ToolName::SkillRead),
            "所有可调工具个体都应获得只读技能发现"
        );

        // 编成 JSON 显式授权：仅授权的工具可见（memory_write 授权但 memory_read 未授权）
        let granted = def(
            "unit-2",
            Tier::Unit,
            &[ToolName::Read, ToolName::MemoryWrite],
        );
        let allow2 = ToolGateway::runtime_allowlist(&granted, Some(&group_meta("orch-1", true)));
        assert!(allow2.contains(&ToolName::MemoryWrite));
        assert!(
            !allow2.contains(&ToolName::MemoryRead),
            "逐工具授权，不整组放行"
        );
        assert!(
            allow2.contains(&ToolName::SkillRead),
            "只读技能发现不应依赖 skill_manage 写权限"
        );
        assert!(!allow2.contains(&ToolName::SkillManage));
    }

    #[test]
    fn 共享权限解析_仅为_machina和交互专家开放浏览器并保留通道收窄() {
        let read_definition = |relative: &str| {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join(relative);
            serde_json::from_slice::<AgentDefinition>(&std::fs::read(path).unwrap()).unwrap()
        };
        let machina = read_definition("entities/agents/machina/agent.json");
        let interaction =
            read_definition("entities/groups/exmachina/agents/interaction-agent.json");
        let coding = read_definition("entities/groups/exmachina/agents/coding-agent.json");

        let machina_tools =
            ToolGateway::scoped_runtime_allowlist(&machina, None, crate::types::ToolScope::Tools);
        assert!(machina_tools.contains(&ToolName::Browser));
        assert!(machina_tools.contains(&ToolName::SkillRead));
        assert!(!ToolGateway::scoped_runtime_allowlist(
            &machina,
            None,
            crate::types::ToolScope::Chat,
        )
        .contains(&ToolName::Browser));

        let interaction_tools = ToolGateway::scoped_runtime_allowlist(
            &interaction,
            None,
            crate::types::ToolScope::Tools,
        );
        assert!(interaction_tools.contains(&ToolName::Browser));
        assert!(!ToolGateway::scoped_runtime_allowlist(
            &coding,
            None,
            crate::types::ToolScope::Tools,
        )
        .contains(&ToolName::Browser));
    }

    #[test]
    fn 工具面快照_schema按白名单下发() {
        let primary = def("orch-1", Tier::Orchestrator, &[ToolName::Read]);
        let allow = ToolGateway::runtime_allowlist(&primary, Some(&group_meta("orch-1", true)));
        let specs = ToolGateway::tool_specs(&allow, false, false, false, false, false, false);
        let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
        assert!(
            names.contains(&"memory_read")
                && names.contains(&"memory_write")
                && names.contains(&"memory_link")
        );
        assert!(
            !names.contains(&"web_search"),
            "后端未就绪不下发（口径不因新工具改变）"
        );

        // 未授权个体：schema 不含记忆工具
        let unit = def("unit-1", Tier::Unit, &[ToolName::Read]);
        let specs2 = ToolGateway::tool_specs(
            &ToolGateway::runtime_allowlist(&unit, None),
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(specs2.iter().all(|s| !s.name.starts_with("memory_")));
        assert!(specs2.iter().any(|s| s.name == "skill_read"));
        assert!(!specs2.iter().any(|s| s.name == "skill_manage"));
    }

    #[test]
    fn 浏览器schema_暴露观察定位和有限等待参数() {
        let specs = ToolGateway::tool_specs(
            &[ToolName::Browser],
            false,
            true,
            false,
            false,
            false,
            false,
        );
        let browser = specs.iter().find(|spec| spec.name == "browser").unwrap();
        let properties = browser.parameters["properties"].as_object().unwrap();
        for key in [
            "op",
            "action",
            "role",
            "name",
            "text",
            "selector",
            "frameId",
            "condition",
            "expectedUrl",
            "state",
            "timeoutMs",
            "ref",
            "tabId",
            "promptText",
            "path",
            "downloadId",
            "value",
            "option",
            "optionIndex",
            "checked",
            "key",
            "combo",
            "modifiers",
            "dx",
            "dy",
        ] {
            assert!(properties.contains_key(key), "browser schema 缺少 {key}");
        }
        assert_eq!(properties["timeoutMs"]["minimum"], 1);
        assert_eq!(properties["timeoutMs"]["maximum"], 30000);
        assert_eq!(properties["promptText"]["maxLength"], 4096);
        assert_eq!(properties["path"]["maxLength"], 4096);
        assert_eq!(properties["downloadId"]["maxLength"], 64);
        assert_eq!(properties["name"]["maxLength"], 4096);
        assert_eq!(properties["ref"]["maxLength"], 64);
        assert_eq!(properties["value"]["maxLength"], 16384);
        let operations = properties["op"]["enum"].as_array().unwrap();
        for operation in [
            "observe",
            "locate",
            "click",
            "fill",
            "select",
            "check",
            "key",
            "scroll",
            "tabs",
            "tab_open",
            "tab_select",
            "tab_close",
            "dialog",
            "upload",
            "download",
            "wait",
            "stop",
        ] {
            assert!(operations.iter().any(|value| value == operation));
        }
        let actions = properties["action"]["enum"].as_array().unwrap();
        for action in ["list", "accept", "dismiss", "prepare", "wait", "cancel"] {
            assert!(actions.iter().any(|value| value == action));
        }
        assert_eq!(properties["key"]["maxLength"], 32);
        assert_eq!(properties["dx"]["minimum"], -100000);
        assert_eq!(properties["dy"]["maximum"], 100000);
        assert_eq!(
            properties.keys().filter(|key| *key == "selector").count(),
            1
        );
        assert_eq!(properties.keys().filter(|key| *key == "name").count(), 1);
    }

    #[test]
    fn 记忆写入_哈希去重提升既有条目() {
        let r = rig();
        let args = serde_json::json!({ "kind": "fact", "title": "部署约定", "body": "生产环境用 docker compose 部署", "tags": ["deploy"], "importance": 0.4 });
        let out = r.gw.tool_memory_write("orch-1", "test-session", &args);
        assert!(out.ok, "{}", out.error.unwrap_or_default());
        let again = r.gw.tool_memory_write("orch-1", "test-session", &args);
        assert!(again.ok);
        // 同内容二次写入：库内仅一条，重要性按既有规则提升（+0.08）
        let entries = r.gw.memory.as_ref().unwrap().list(None, 100).unwrap();
        assert_eq!(entries.len(), 1, "哈希去重：相同内容不得产生重复条目");
        assert!(
            entries[0].importance > 0.4,
            "重复写入应提升重要性：{}",
            entries[0].importance
        );
        assert_eq!(
            entries[0].source_ref.as_deref(),
            Some("agent"),
            "来源标注 source=agent"
        );
        assert_eq!(
            entries[0].agent_id.as_deref(),
            Some("orch-1"),
            "归属调用个体"
        );
        assert_eq!(entries[0].group_id.as_deref(), Some("t"), "归属激活组");
    }

    #[test]
    fn 记忆检索_相关度排序与来源标注() {
        let r = rig();
        let mk = |t: &str, b: &str| serde_json::json!({ "kind": "fact", "title": t, "body": b });
        r.gw.tool_memory_write(
            "orch-1",
            "test-session",
            &mk("redis 部署手册", "redis 用 compose 起单实例"),
        );
        r.gw.tool_memory_write(
            "orch-1",
            "test-session",
            &mk("前端构建", "npm run build:webui 产出 dist"),
        );
        r.gw.tool_memory_write(
            "unit-1",
            "test-session",
            &mk("redis 持久化教训", "redis 未开 AOF 重启丢数据"),
        );
        // 群体共享条目（无个体归属）：来源应标 "组:t"
        let mut shared = crate::memory::MemoryDraft::new(
            crate::memory::MemoryKind::Fact,
            "redis 端口约定",
            "统一用 6379",
        )
        .group("t");
        shared.scope = "global".into();
        r.gw.memory.as_ref().unwrap().remember(&shared).unwrap();

        let out = r.gw.tool_memory_read(
            "orch-1",
            "test-session",
            &serde_json::json!({ "query": "redis", "limit": 5 }),
        );
        assert!(out.ok, "{}", out.error.unwrap_or_default());
        let text = out.output;
        assert!(text.contains("redis 部署手册"), "标题命中应排前：{text}");
        assert!(
            !text.contains("redis 持久化教训"),
            "主智能体不是管理投影，不读取另一个体的私有来源：{text}"
        );
        assert!(text.contains("redis 端口约定"), "共享来源可见：{text}");
        // 个体视角：只见自己私有 + 群体，不见他体私有
        let unit_view = r.gw.tool_memory_read(
            "unit-1",
            "test-session",
            &serde_json::json!({ "query": "redis" }),
        );
        assert!(
            unit_view.output.contains("redis 持久化教训"),
            "自己的私有层可见"
        );
        let _ = std::fs::remove_dir_all(&r.dir);
    }

    #[test]
    fn 记忆检索_越组隔离() {
        let r = rig();
        // 在 default 组写入一条
        let w = r.gw.tool_memory_write("orch-1", "test-session", &serde_json::json!({ "kind": "fact", "title": "机密暗号", "body": "仅 default 组可见的暗号 xyzzy" }));
        assert!(w.ok, "{}", w.error.unwrap_or_default());
        assert!(r
            .gw
            .registry
            .create_group(Some("other".into()), "他组", "")
            .is_ok());
        r.gw.registry.set_active_group("other").unwrap();
        let agent =
            r.gw.registry
                .agents_in_group("t")
                .into_iter()
                .find(|agent| agent.identifier == "orch-1")
                .unwrap();
        r.gw.registry.upsert_agent("other", agent, None).unwrap();
        let other = r.gw.store.create_session("其他组会话", "other").unwrap();
        let out = r.gw.tool_memory_read(
            "orch-1",
            &other.id,
            &serde_json::json!({ "query": "机密暗号 xyzzy" }),
        );
        assert!(
            out.output.contains("无命中"),
            "越组检索不得返回他组条目：{}",
            out.output
        );
        // 即使激活组已切换，旧会话仍读取自己的来源。
        let frozen = r.gw.tool_memory_read(
            "orch-1",
            "test-session",
            &serde_json::json!({"query":"机密暗号 xyzzy"}),
        );
        assert!(frozen.ok && frozen.output.contains("机密暗号"));
        // 新组写入只能使用其自己的会话，不能借侧栏改旧会话归属。
        let w2 = r.gw.tool_memory_write(
            "orch-1",
            &other.id,
            &serde_json::json!({ "kind": "fact", "title": "他组约定", "body": "other 组的约定" }),
        );
        assert!(w2.ok);
        r.gw.registry.set_active_group("exmachina").unwrap();
        let back = r.gw.tool_memory_read(
            "orch-1",
            "test-session",
            &serde_json::json!({ "query": "他组约定" }),
        );
        assert!(
            back.ok && !back.output.contains("他组约定"),
            "other 组条目不得泄漏进 default 视图：{}",
            back.output
        );
        let _ = std::fs::remove_dir_all(&r.dir);
    }

    /// 从写入结果文本提取条目 id（输出格式：…（id: <id>，类型 …)
    fn id_of(r: &ToolResult) -> String {
        r.output
            .rsplit("id: ")
            .next()
            .unwrap_or("")
            .split('，')
            .next()
            .unwrap_or("")
            .trim()
            .to_string()
    }

    #[test]
    fn 记忆关联_建立与列示_越组拒绝() {
        let r = rig();
        let mk =
            |t: &str, b: &str| serde_json::json!({ "kind": "decision", "title": t, "body": b });
        let a =
            r.gw.tool_memory_write("orch-1", "test-session", &mk("决策A", "采用方案 A"));
        let b =
            r.gw.tool_memory_write("orch-1", "test-session", &mk("决策B", "由 A 派生方案 B"));
        assert!(
            a.ok && b.ok,
            "{} {}",
            a.error.unwrap_or_default(),
            b.error.unwrap_or_default()
        );
        let id_a = id_of(&a);
        let id_b = id_of(&b);
        assert!(
            !id_a.is_empty() && !id_b.is_empty(),
            "id 解析：{} / {}",
            a.output,
            b.output
        );

        let link = r.gw.tool_memory_link("orch-1", "test-session", &serde_json::json!({ "op": "link", "from": id_a, "to": id_b, "relation": "derives-from" }));
        assert!(link.ok, "{}", link.error.unwrap_or_default());

        // 列示可见关联链
        let list = r.gw.tool_memory_link(
            "orch-1",
            "test-session",
            &serde_json::json!({ "op": "list", "query": "决策", "limit": 10 }),
        );
        assert!(list.ok);
        assert!(
            list.output.contains("derives-from"),
            "列示应含关联链：{}",
            list.output
        );

        // 越组关联拒绝
        assert!(r
            .gw
            .registry
            .create_group(Some("elsewhere".into()), "他组", "")
            .is_ok());
        r.gw.registry.set_active_group("elsewhere").unwrap();
        let agent =
            r.gw.registry
                .agents_in_group("t")
                .into_iter()
                .find(|agent| agent.identifier == "orch-1")
                .unwrap();
        r.gw.registry
            .upsert_agent("elsewhere", agent, None)
            .unwrap();
        let elsewhere =
            r.gw.store
                .create_session("其他组会话", "elsewhere")
                .unwrap();
        let c =
            r.gw.tool_memory_write("orch-1", &elsewhere.id, &mk("他组条目", "other 组的决策"));
        r.gw.registry.set_active_group("exmachina").unwrap();
        assert!(c.ok);
        let id_c = id_of(&c);
        let denied = r.gw.tool_memory_link(
            "orch-1",
            "test-session",
            &serde_json::json!({ "op": "link", "from": id_a, "to": id_c, "relation": "related" }),
        );
        assert!(!denied.ok, "越组关联应被拒绝");
        assert!(denied.error.unwrap_or_default().contains("当前执行范围"));

        let _ = std::fs::remove_dir_all(&r.dir);
    }

    #[test]
    fn 记忆写入_参数校验() {
        let r = rig();
        let bad_kind = r.gw.tool_memory_write(
            "orch-1",
            "test-session",
            &serde_json::json!({ "kind": "nope", "title": "t", "body": "b" }),
        );
        assert!(!bad_kind.ok, "非法类型应拒绝");
        let no_body = r.gw.tool_memory_write(
            "orch-1",
            "test-session",
            &serde_json::json!({ "kind": "fact", "title": "t" }),
        );
        assert!(!no_body.ok, "缺 body 应拒绝");
        let _ = std::fs::remove_dir_all(&r.dir);
    }

    // ---------------- 文件记忆模式（memory.enabled=false）行为一致性 ----------------

    /// 装配成文件记忆模式（深层记忆关闭）：memory.md 与 orchestrator 规划注入同路径
    fn file_mode(md_content: Option<&str>) -> TestRig {
        let mut r = rig();
        let md_path = r.dir.join("memory.md");
        match md_content {
            Some(c) => std::fs::write(&md_path, c).unwrap(),
            None => {
                let _ = std::fs::remove_file(&md_path);
            }
        }
        r.gw.memory_deep = false;
        r.gw.memory_md_path = Some(md_path);
        r
    }

    #[test]
    fn 文件记忆模式_读取回落memory_md() {
        let r = file_mode(Some("# 记忆\n- 用中文汇报"));
        let out = r.gw.tool_memory_read(
            "orch-1",
            "test-session",
            &serde_json::json!({ "query": "任意" }),
        );
        assert!(out.ok, "{}", out.error.unwrap_or_default());
        assert!(
            out.output.contains("用中文汇报"),
            "应返回 memory.md 内容：{}",
            out.output
        );
        assert!(
            out.output.contains("深层记忆已关闭"),
            "应标注文件记忆模式：{}",
            out.output
        );

        // 无文件：友好提示而非报错（文件模式下空记忆是正常态）
        let r2 = file_mode(None);
        let out2 = r2.gw.tool_memory_read(
            "orch-1",
            "test-session",
            &serde_json::json!({ "query": "任意" }),
        );
        assert!(out2.ok, "{}", out2.error.unwrap_or_default());
        assert!(out2.output.contains("尚无记忆内容"), "{}", out2.output);

        // 超长 memory.md：与规划注入同一 8000 字符上限并声明截断
        let r3 = file_mode(Some("长".repeat(20_000).as_str()));
        let out3 = r3
            .gw
            .tool_memory_read("orch-1", "test-session", &serde_json::json!({}));
        assert!(out3.ok);
        assert!(out3.output.contains("已截断"), "超长 md 应声明截断");

        let _ = std::fs::remove_dir_all(&r.dir);
        let _ = std::fs::remove_dir_all(&r2.dir);
        let _ = std::fs::remove_dir_all(&r3.dir);
    }

    #[test]
    fn 文件记忆模式_写入关联拒绝并引导() {
        let r = file_mode(Some("已有内容"));
        let args = serde_json::json!({ "kind": "fact", "title": "t", "body": "b" });
        let w = r.gw.tool_memory_write("orch-1", "test-session", &args);
        assert!(!w.ok, "文件记忆模式下写库应拒绝（规划面不召回 = 写入黑洞）");
        assert!(
            w.error.unwrap_or_default().contains("文件记忆模式"),
            "错误应引导用户："
        );

        let l = r.gw.tool_memory_link(
            "orch-1",
            "test-session",
            &serde_json::json!({ "op": "list" }),
        );
        assert!(!l.ok, "文件记忆模式下关联应拒绝");
        // 拒绝是真拒绝：数据库确实没被写入
        assert_eq!(
            r.gw.memory.as_ref().unwrap().list(None, 10).unwrap().len(),
            0
        );

        let _ = std::fs::remove_dir_all(&r.dir);
    }

    #[test]
    fn 文件记忆模式_schema不下发写与关联() {
        let primary = def("orch-1", Tier::Orchestrator, &[ToolName::Read]);
        let allow = ToolGateway::runtime_allowlist(&primary, Some(&group_meta("orch-1", true)));
        // 深层开启：三工具照常下发（兼容口径不变）
        let deep =
            ToolGateway::tool_specs_gated(&allow, false, false, false, false, false, false, true);
        assert!(deep.iter().any(|s| s.name == "memory_write"));
        assert!(deep.iter().any(|s| s.name == "memory_link"));
        // 文件模式：write/link 不承诺（必然失败的工具不下发），read 保留（读 md 有意义）
        let file =
            ToolGateway::tool_specs_gated(&allow, false, false, false, false, false, false, false);
        assert!(
            file.iter().any(|s| s.name == "memory_read"),
            "memory_read 保留"
        );
        assert!(
            !file.iter().any(|s| s.name == "memory_write"),
            "文件模式不下发 memory_write"
        );
        assert!(
            !file.iter().any(|s| s.name == "memory_link"),
            "文件模式不下发 memory_link"
        );
    }

    #[test]
    fn 列示空查询_分层不越权() {
        let r = rig();
        // unit-1 的私有记忆 + 一条群体记忆；unit-1 编成里显式授权三工具由 def() 提供
        let mut draft = crate::memory::MemoryDraft::new(
            crate::memory::MemoryKind::Lesson,
            "unit私有",
            "只属于 unit-1",
        );
        draft.agent_id = Some("unit-1".into());
        draft.group_id = Some("t".into());
        draft.scope = "global".into();
        r.gw.memory.as_ref().unwrap().remember(&draft).unwrap();
        let mut shared = crate::memory::MemoryDraft::new(
            crate::memory::MemoryKind::Fact,
            "群体事实",
            "无归属共享",
        )
        .group("t");
        shared.scope = "global".into();
        r.gw.memory.as_ref().unwrap().remember(&shared).unwrap();

        // 个体空查询列示：见群体，不见他人（主智能体 orch-1）尚未写私有 → 只验不泄漏
        let out = r.gw.tool_memory_link(
            "unit-1",
            "test-session",
            &serde_json::json!({ "op": "list", "query": "" }),
        );
        assert!(out.ok, "{}", out.error.unwrap_or_default());
        assert!(
            out.output.contains("群体事实"),
            "个体列示应含群体条目：{}",
            out.output
        );

        // 主智能体再写一条私有；unit-1 的空查询列示不得看到
        let mut o = crate::memory::MemoryDraft::new(
            crate::memory::MemoryKind::Fact,
            "orch私有",
            "只属于 orch-1",
        );
        o.agent_id = Some("orch-1".into());
        o.group_id = Some("t".into());
        o.scope = "global".into();
        r.gw.memory.as_ref().unwrap().remember(&o).unwrap();
        let out2 = r.gw.tool_memory_link(
            "unit-1",
            "test-session",
            &serde_json::json!({ "op": "list", "query": "" }),
        );
        assert!(
            !out2.output.contains("orch私有"),
            "个体空查询列示不得泄漏主智能体私有记忆：{}",
            out2.output
        );
        // 主智能体按自身成员身份列示，仅见自己的私有记忆和群体共享记忆。
        let out3 = r.gw.tool_memory_link(
            "orch-1",
            "test-session",
            &serde_json::json!({ "op": "list", "query": "" }),
        );
        assert!(
            out3.ok
                && out3.output.contains("orch私有")
                && out3.output.contains("群体事实")
                && !out3.output.contains("unit私有"),
            "主智能体私有与共享列示：{}",
            out3.output
        );

        let _ = std::fs::remove_dir_all(&r.dir);
    }

    #[test]
    fn 读取_offset越界与max_chars上限() {
        let r = rig();
        let p = r.dir.join("sample.txt");
        std::fs::write(&p, "l1\nl2\nl3\n").unwrap();

        let ok = r.gw.tool_read(&serde_json::json!({ "path": "sample.txt" }));
        assert!(ok.ok, "{}", ok.error.unwrap_or_default());
        assert!(ok.output.contains("共 3 行"));

        // 越界 offset：给可行动的提示而非「已显示第 无 行」
        let beyond =
            r.gw.tool_read(&serde_json::json!({ "path": "sample.txt", "offset": 99 }));
        assert!(beyond.ok, "{}", beyond.error.unwrap_or_default());
        assert!(beyond.output.contains("超出文件末尾"), "{}", beyond.output);
        assert!(
            beyond.output.contains("offset≤3"),
            "应提示合法上界：{}",
            beyond.output
        );

        // maxChars 传超大值：被钳到硬上限，不绕过单次读取预算（小文件内容不受影响）
        let clamped = r
            .gw
            .tool_read(&serde_json::json!({ "path": "sample.txt", "maxChars": 1_000_000_000u64 }));
        assert!(clamped.ok, "{}", clamped.error.unwrap_or_default());
        assert!(
            clamped.output.contains("l3"),
            "小文件不受钳制影响：{}",
            clamped.output
        );

        let _ = std::fs::remove_dir_all(&r.dir);
    }
}

// ---------------------------------------------------------------- 终端超时诊断测试

#[cfg(test)]
mod timeout_output_tests {
    use super::*;

    /// 超时强杀后必须带回终止前的部分输出（回归：超时只报「已终止」、输出全丢，
    /// 长构建/测试卡死时无法诊断卡在哪一步）
    #[tokio::test]
    async fn 终端超时_部分输出随错误带回() {
        let root = std::env::temp_dir();
        // 先产出一段标记输出，再挂死等强杀
        let cmd = if cfg!(windows) {
            "echo out-start & ping -n 30 127.0.0.1".to_string()
        } else {
            "printf out-start; sleep 30".to_string()
        };
        let started = std::time::Instant::now();
        let r = execute_shell_command_timed(&root, &cmd, 1).await;
        let elapsed = started.elapsed();
        assert!(!r.ok, "挂死命令应失败");
        let err = r.error.unwrap_or_default();
        assert!(err.contains("超时"), "应为超时错误: {err}");
        assert!(
            err.contains("out-start"),
            "超时错误应包含终止前的部分输出，实际: {err}"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "应在时限附近快速返回，实际 {elapsed:?}"
        );
    }

    /// 正常路径不受影响：快速完成的命令照常返回成功输出
    #[tokio::test]
    async fn 终端超时_正常完成不受影响() {
        let root = std::env::temp_dir();
        let cmd = "echo quick-ok";
        let r = execute_shell_command_timed(&root, cmd, 15).await;
        assert!(r.ok, "快速命令应成功");
        assert!(r.output.contains("quick-ok"), "输出应完整: {}", r.output);
    }

    /// 失败命令必须可诊断：退出码与输出摘要进 error——
    /// 回灌层（runtime::tool_feedback）与事件/审计摘要只取 error 字段，
    /// 之前失败命令 error 留空，模型与用户看到的失败原因是一句空话。
    /// output 保留原文（审批代执行等老调用方按 output 取输出，向后兼容）。
    #[tokio::test]
    async fn 终端失败_退出码与输出进入错误字段() {
        let root = std::env::temp_dir();
        let cmd = if cfg!(windows) {
            // 执行器已按 cmd /C <命令> 拼装，这里再包一层 cmd /C "..." 会被内层当程序名
            "echo out-tail & echo boom 1>&2 & exit /b 3".to_string()
        } else {
            "printf out-tail; echo boom >&2; exit 3".to_string()
        };
        let r = execute_shell_command_timed(&root, &cmd, 15).await;
        assert!(!r.ok, "非零退出应判定失败");
        let err = r.error.unwrap_or_else(|| "（error 为空）".into());
        assert!(err.contains("退出码 3"), "错误应含退出码: {err}");
        assert!(err.contains("boom"), "错误应含 stderr 摘要: {err}");
        assert!(err.contains("out-tail"), "错误应含 stdout 尾部摘要: {err}");
        assert!(
            r.output.contains("out-tail"),
            "output 保留原文（向后兼容）: {}",
            r.output
        );
    }

    /// 超长输出截断必须带标记：模型不得把半截输出当完整结论
    /// （典型误判：测试/构建日志尾部被切，把半路输出读成「成功」）
    #[tokio::test]
    async fn 终端输出_超长截断带标记() {
        let root = std::env::temp_dir();
        let cmd = if cfg!(windows) {
            // for /L 从 0 起到 1499：与 unix 分支对齐（断言头部含 -0、尾部 -1499 被截）
            "for /L %i in (0,1,1499) do @echo aaaaaaaaaaaaaaaaaaaa-%i".to_string()
        } else {
            "i=0; while [ $i -lt 1500 ]; do echo aaaaaaaaaaaaaaaaaaaa-$i; i=$((i+1)); done"
                .to_string()
        };
        let r = execute_shell_command_timed(&root, &cmd, 30).await;
        assert!(r.ok, "{}", r.error.unwrap_or_default());
        assert!(r.output.contains("输出已截断"), "超长输出必须带截断标记");
        assert!(
            r.output.contains("aaaaaaaaaaaaaaaaaaaa-0"),
            "截断应保留头部"
        );
        let tail = &r.output[r.output.len().saturating_sub(400)..];
        assert!(
            !tail.contains("-1499"),
            "尾部内容应被截掉，实际尾部: {tail}"
        );
    }
}

// ---------------------------------------------------------------- 终端白名单与审批路径

#[cfg(test)]
mod terminal_gate_tests {
    use super::*;

    /// 测试执行器闭包形态（spawn 白名单断言用；长类型起别名避免 clippy type_complexity）
    type SpawnExec = Arc<
        dyn Fn(
                &str,
                &str,
                &str,
                SpawnToolSelection,
            ) -> futures_util::future::BoxFuture<'static, anyhow::Result<String>>
            + Send
            + Sync,
    >;

    /// filesystem delete/rename（spec: filesystem-ops）回归
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fs删除_跨设备fallback用copy_tree() {
        // rename EXDEV 场景无法在本机模拟挂载边界——直接验证 copy_tree 语义
        //（fallback 路径的核心：目录树完整复制 + 目标已存在清空重建）
        let dir = std::env::temp_dir().join(format!("exm-fscopy-{}", crate::types::new_id()));
        std::fs::create_dir_all(dir.join("src/nested")).unwrap();
        std::fs::write(dir.join("src/a.txt"), "A").unwrap();
        std::fs::write(dir.join("src/nested/b.txt"), "B").unwrap();
        let dst = dir.join("trash-copy");
        std::fs::write(&dst, "旧残留").unwrap(); // 已存在文件（非目录）
        ToolGateway::copy_tree(&dir.join("src"), &dst).unwrap();
        assert!(dst.is_dir(), "已存在文件应被清空重建为目录");
        assert_eq!(std::fs::read_to_string(dst.join("a.txt")).unwrap(), "A");
        assert_eq!(
            std::fs::read_to_string(dst.join("nested/b.txt")).unwrap(),
            "B"
        );
        // 单文件路径
        let f = dir.join("one.log");
        std::fs::write(&f, "x").unwrap();
        ToolGateway::copy_tree(&f, &dir.join("t/one.log")).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("t/one.log")).unwrap(), "x");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fs删除_移入回收站可恢复() {
        let dir = std::env::temp_dir().join(format!("exm-fsdel-{}", crate::types::new_id()));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let store = Arc::new(Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(LocalRegistry::new(dir.join("agents")).unwrap());
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        let gw = ToolGateway::new(&dir, store, registry, events, SecurityConfig::default());
        std::fs::write(dir.join("tmp.log"), "hello").unwrap();
        // 删除 → 回收站
        let r = gw
            .execute(
                "a",
                "s-fs-1",
                &[ToolName::Filesystem],
                ToolName::Filesystem,
                &serde_json::json!({ "op": "delete", "path": "tmp.log" }),
            )
            .await;
        assert!(r.ok, "删除应成功：{:?}", r.error);
        assert!(
            r.output.contains("回收站"),
            "应说明回收站路径：{}",
            r.output
        );
        assert!(!dir.join("tmp.log").exists(), "原位应消失");
        // 回收站里可找到（按日期目录搜索）
        let trash_root = dir.join(".exmachina").join("trash");
        let found = std::fs::read_dir(&trash_root).unwrap().any(|day| {
            let day = day.unwrap().path();
            day.join("tmp.log").exists()
        });
        assert!(found, "回收站应含被删文件");
        // 不存在目标 → 报错
        let r = gw
            .execute(
                "a",
                "s-fs-1",
                &[ToolName::Filesystem],
                ToolName::Filesystem,
                &serde_json::json!({ "op": "delete", "path": "tmp.log" }),
            )
            .await;
        assert!(!r.ok, "重复删除应报目标不存在");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fs删除_目录递归与同名序号() {
        let dir = std::env::temp_dir().join(format!("exm-fsdir-{}", crate::types::new_id()));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let store = Arc::new(Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(LocalRegistry::new(dir.join("agents")).unwrap());
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        let gw = ToolGateway::new(&dir, store, registry, events, SecurityConfig::default());
        // 目录树
        std::fs::create_dir_all(dir.join("build").join("nested")).unwrap();
        std::fs::write(dir.join("build").join("a.txt"), "1").unwrap();
        std::fs::write(dir.join("build").join("nested").join("b.txt"), "2").unwrap();
        let r = gw
            .execute(
                "a",
                "s-fs-2",
                &[ToolName::Filesystem],
                ToolName::Filesystem,
                &serde_json::json!({ "op": "delete", "path": "build" }),
            )
            .await;
        assert!(r.ok, "目录删除应成功：{:?}", r.error);
        assert!(!dir.join("build").exists(), "目录树应整体移入");
        // 同名序号：同日两次删除同名文件，第二次带 .2
        std::fs::write(dir.join("x.log"), "v1").unwrap();
        let r1 = gw
            .execute(
                "a",
                "s-fs-2",
                &[ToolName::Filesystem],
                ToolName::Filesystem,
                &serde_json::json!({ "op": "delete", "path": "x.log" }),
            )
            .await;
        assert!(r1.ok, "第一次删除应成功");
        std::fs::write(dir.join("x.log"), "v2").unwrap();
        let r2 = gw
            .execute(
                "a",
                "s-fs-2",
                &[ToolName::Filesystem],
                ToolName::Filesystem,
                &serde_json::json!({ "op": "delete", "path": "x.log" }),
            )
            .await;
        assert!(r2.ok);
        assert!(
            r2.output.contains(".2"),
            "第二次删除应带序号：{}",
            r2.output
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fs删除_保护区拒绝() {
        let dir = std::env::temp_dir().join(format!("exm-fspro-{}", crate::types::new_id()));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let store = Arc::new(Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(LocalRegistry::new(dir.join("agents")).unwrap());
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        let gw = ToolGateway::new(&dir, store, registry, events, SecurityConfig::default());
        // .exmachina 系统区
        std::fs::create_dir_all(dir.join(".exmachina").join("checkpoints")).unwrap();
        let r = gw
            .execute(
                "a",
                "s-fs-3",
                &[ToolName::Filesystem],
                ToolName::Filesystem,
                &serde_json::json!({ "op": "delete", "path": ".exmachina" }),
            )
            .await;
        assert!(!r.ok, "系统区删除应拒绝");
        assert!(r.error.unwrap_or_default().contains("系统区"));
        // 工作区根（resolve_safe(".") 应解析到根）
        let r = gw
            .execute(
                "a",
                "s-fs-3",
                &[ToolName::Filesystem],
                ToolName::Filesystem,
                &serde_json::json!({ "op": "delete", "path": "." }),
            )
            .await;
        assert!(!r.ok, "根删除应拒绝");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fs重命名_成功不覆盖与跨目录() {
        let dir = std::env::temp_dir().join(format!("exm-fsren-{}", crate::types::new_id()));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let store = Arc::new(Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(LocalRegistry::new(dir.join("agents")).unwrap());
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        let gw = ToolGateway::new(&dir, store, registry, events, SecurityConfig::default());
        std::fs::write(dir.join("old.txt"), "content-1").unwrap();
        // 成功重命名
        let r = gw
            .execute(
                "a",
                "s-fs-4",
                &[ToolName::Filesystem],
                ToolName::Filesystem,
                &serde_json::json!({ "op": "rename", "path": "old.txt", "newPath": "new.txt" }),
            )
            .await;
        assert!(r.ok, "重命名应成功：{:?}", r.error);
        assert!(dir.join("new.txt").exists());
        assert!(!dir.join("old.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("new.txt")).unwrap(),
            "content-1"
        );
        // 不覆盖：目标已存在拒绝
        std::fs::write(dir.join("other.txt"), "x").unwrap();
        let r = gw
            .execute(
                "a",
                "s-fs-4",
                &[ToolName::Filesystem],
                ToolName::Filesystem,
                &serde_json::json!({ "op": "rename", "path": "other.txt", "newPath": "new.txt" }),
            )
            .await;
        assert!(!r.ok, "覆盖应拒绝");
        assert!(r.error.unwrap_or_default().contains("已存在"));
        assert_eq!(
            std::fs::read_to_string(dir.join("new.txt")).unwrap(),
            "content-1",
            "原内容不应被破坏"
        );
        // 跨目录移动（父目录自动创建）
        let r = gw
            .execute(
                "a",
                "s-fs-4",
                &[ToolName::Filesystem],
                ToolName::Filesystem,
                &serde_json::json!({ "op": "rename", "path": "new.txt", "newPath": "sub/dir/moved.txt" }),
            )
            .await;
        assert!(r.ok, "跨目录移动应成功：{:?}", r.error);
        assert!(dir.join("sub").join("dir").join("moved.txt").exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fs删除重命名_plan模式拦截() {
        let dir = std::env::temp_dir().join(format!("exm-fsplan-{}", crate::types::new_id()));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let store = Arc::new(Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(LocalRegistry::new(dir.join("agents")).unwrap());
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        let gw = ToolGateway::new(&dir, store, registry, events, SecurityConfig::default());
        std::fs::write(dir.join("plan-target.txt"), "p").unwrap();
        crate::plan::set_plan_mode("s-fs-5", true);
        let r = gw
            .execute(
                "a",
                "s-fs-5",
                &[ToolName::Filesystem],
                ToolName::Filesystem,
                &serde_json::json!({ "op": "delete", "path": "plan-target.txt" }),
            )
            .await;
        assert!(r.ok);
        assert!(dir.join("plan-target.txt").exists(), "plan 模式不应真删");
        assert_eq!(crate::plan::list_items("s-fs-5").len(), 1, "应转为计划条目");
        let r = gw
            .execute(
                "a",
                "s-fs-5",
                &[ToolName::Filesystem],
                ToolName::Filesystem,
                &serde_json::json!({ "op": "rename", "path": "plan-target.txt", "newPath": "z.txt" }),
            )
            .await;
        assert!(r.ok);
        assert_eq!(
            crate::plan::list_items("s-fs-5").len(),
            2,
            "rename 也应拦截"
        );
    }

    #[test]
    fn 白名单_日常开发命令放行() {
        // 本轮修复核心场景：mkdir/cat/go/pytest/tsc 等此前全部被硬拒
        for cmd in [
            "cat README.md",
            "mkdir -p src/new",
            "cp a.rs b.rs",
            "mv old.rs new.rs",
            "touch main.go",
            "diff -u a.rs b.rs",
            "grep -rn TODO src",
            "find . -name x",
            "go build ./...",
            "go test ./...",
            "pytest -x",
            "jest",
            "vitest run",
            "tsc --noEmit",
            "rg pattern",
            "which cargo",
            "uname -a",
            "cargo check",
            "cargo test",
            "git status",
            "git diff",
            "ls -la",
            "npm run build",
            "node script.js",
            "python3 -m venv .venv",
            "make",
            "cmake .",
            "dotnet build",
            "mvn package",
        ] {
            assert!(terminal_allowed(cmd), "日常开发命令应放行: {cmd}");
        }
    }

    #[test]
    fn 白名单_危险与未知命令不放行() {
        for cmd in [
            "rm -rf /",
            "sudo rm x",
            "vim",
            "unknown-cmd",
            // docker 只放只读/exec/run 子命令；rmi/build 等高危仍拒
            "docker rmi nginx",
            "docker system prune",
            // ip 只放 addr/route/link；netns 配置类仍拒
            "ip netns add foo",
        ] {
            assert!(!terminal_allowed(cmd), "不应放行: {cmd}");
        }
        // curl/wget/chmod 已入白名单（harness 第二轮）：联网/权限语义由后置闸门分层把关
        for cmd in ["curl http://x", "wget x", "chmod 777 a"] {
            assert!(terminal_allowed(cmd), "应放行（后置闸门把关）: {cmd}");
        }
    }

    #[test]
    fn 白名单_子命令约束依旧生效() {
        // npm 只放行特定子命令
        assert!(terminal_allowed("npm install"));
        assert!(!terminal_allowed("npm exec something-weird"));
        // git push 不在子命令清单
        assert!(!terminal_allowed("git push origin main"));
        // cargo 全部子命令受约束
        assert!(terminal_allowed("cargo build"));
        assert!(!terminal_allowed("cargoSomething"));
    }

    #[test]
    fn 链式命令_逐段白名单() {
        // 每段都过白名单：放行（agent 干活的基本形态：拉数据 | 解析）
        for cmd in [
            "curl -s \"https://x.com/a?b=1&c=2\" | python3 -c \"import sys,json;print(json.load(sys.stdin))\"",
            "ls -la | grep src | head -5",
            "cat a.txt && echo done",
            "echo a; echo b || echo c",
            "git status && git diff",
            "cargo build --lib && cargo test --lib",
        ] {
            assert!(chain_allowed(cmd), "全段白名单应放行: {cmd}");
        }
        // 任一段非白名单：拒绝（危险命令藏在任何一段都不放行——攻击面与单命令一致）
        for cmd in [
            "curl -s x | python3 -c y | sudo rm -rf /",
            "ls && vim",
            "echo a; unknown-cmd",
            "cat a || docker rmi nginx",
            "git status && git push origin main",
        ] {
            assert!(!chain_allowed(cmd), "含非白名单段应拒绝: {cmd}");
        }
        // 逃逸/写入语义：链式放行不适用于这些符号（contains_shell_chain 拦截层）
        for frag in ["`id`", "$(id)", "> out.txt", "< in.txt", "cmd &"] {
            assert!(
                contains_shell_chain(&format!("echo {frag}")),
                "逃逸符应被拦截层识别: {frag}"
            );
        }
        // 引号内的符号不是连接符（URL 带 & 不误判）
        assert!(!contains_shell_chain("curl -s \"https://x.com/a?b=1&c=2\""));
        // 引号内的管道不参与分段
        assert!(chain_allowed("echo \"a | b\" | cat"));
        // `2>&1`：stderr 合并只读惯用法放行（部署实测：子个体查错被拒后乱绕行白耗步数）
        assert!(!contains_shell_chain(
            "git status --porcelain 2>&1 | head -20"
        ));
        assert!(chain_allowed("python3 -c \"print(1)\" 2>&1 | tail -2"));
        // 但写重定向仍拒：`2>&1` 摘除后裸 `>` 仍在
        assert!(contains_shell_chain("echo x > out.txt 2>&1"));
        assert!(contains_shell_chain("cmd > file"));
    }

    #[test]
    fn 链式分段_引号感知() {
        let segs = split_chain_segments("curl -s url | python3 -c \"print(1 | 2)\" && echo ok");
        assert_eq!(segs.len(), 3, "引号内管道不分段: {segs:?}");
        assert!(segs[0].trim_start().starts_with("curl"));
        assert!(segs[1].trim_start().starts_with("python3"));
        assert_eq!(segs[2].trim(), "echo ok");
        // 空段（收尾管道）：不产出、不 panic
        let empty = split_chain_segments("echo a |");
        assert_eq!(empty, vec!["echo a ".to_string()]);
    }

    fn gw_with_approval(mode: &str, wait_secs: u64) -> ToolGateway {
        let dir = std::env::temp_dir().join(format!("exm-gate-{}", crate::types::new_id()));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let store = Arc::new(Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(LocalRegistry::new(dir.join("agents")).unwrap());
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        let sec = SecurityConfig {
            exec_approval: mode.into(),
            approval_wait_secs: wait_secs,
            ..Default::default()
        };
        ToolGateway::new(&dir, store, registry, events, sec)
    }

    fn spawn_parent(gateway: &ToolGateway, title: &str) -> String {
        gateway
            .store_for_test()
            .create_session(title, "exmachina")
            .unwrap()
            .id
    }

    #[tokio::test]
    async fn spawn进行中收束_持久化为未完成且工具返回失败态() {
        let gateway = gw_with_approval("off", 0);
        let parent = spawn_parent(&gateway, "spawn incomplete completion");
        gateway.set_spawn_outcome_executor(Arc::new(|_, _, _, _| {
            Box::pin(async move {
                Ok(crate::runtime::SpawnExecutionOutput {
                    text: "预算耗尽后形成的摘要".into(),
                    completion_reason: crate::types::CompletionReason::InProgress,
                })
            })
        }));
        let result = gateway
            .execute(
                "agent",
                &parent,
                &[ToolName::Spawn, ToolName::Read],
                ToolName::Spawn,
                &serde_json::json!({ "task": "执行并保留未完成状态", "tools": ["read"] }),
            )
            .await;
        assert!(!result.ok, "InProgress 不得作为 spawn 成功返回");
        let records = gateway
            .store_for_test()
            .list_spawn_executions(&parent)
            .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].status, "in_progress");
        assert!(records[0].result.is_none());
        assert!(records[0]
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("未标记为完成"));
        assert_eq!(
            records[0].completion_reason,
            Some(crate::types::CompletionReason::InProgress)
        );
    }

    #[tokio::test]
    async fn spawn所有终态_完成受阻裁决取消超时失败保持可区分() {
        use crate::types::CompletionReason as Reason;

        let gateway = gw_with_approval("off", 0);
        let parent = spawn_parent(&gateway, "spawn completion reason matrix");
        let cases = [
            (Reason::Completed, "done", true),
            (Reason::InProgress, "in_progress", false),
            (Reason::Blocked, "blocked", false),
            (Reason::AwaitingDecision, "awaiting_decision", false),
            (Reason::Cancelled, "cancelled", false),
            (Reason::TimedOut, "timeout", false),
            (Reason::Failed, "failed", false),
        ];

        for (reason, status, should_succeed) in cases {
            gateway.set_spawn_outcome_executor(Arc::new(move |_, _, _, _| {
                Box::pin(async move {
                    Ok(crate::runtime::SpawnExecutionOutput {
                        text: format!("outcome {}", reason.key()),
                        completion_reason: reason,
                    })
                })
            }));
            let result = gateway
                .execute(
                    "agent",
                    &parent,
                    &[ToolName::Spawn, ToolName::Read],
                    ToolName::Spawn,
                    &serde_json::json!({ "task": "保留精确终态", "tools": ["read"] }),
                )
                .await;
            assert_eq!(result.ok, should_succeed, "reason={}", reason.key());
            let returned = result.error.as_deref().unwrap_or(&result.output);
            assert!(
                returned.contains(reason.key()),
                "spawn response should expose reason={} in {returned:?}",
                reason.key()
            );
            let record = gateway
                .store_for_test()
                .list_spawn_executions(&parent)
                .unwrap()
                .into_iter()
                .find(|record| record.status == status)
                .unwrap_or_else(|| panic!("缺少 spawn status={status}"));
            assert_eq!(record.completion_reason, Some(reason));
            assert_eq!(record.result.is_some(), should_succeed);
        }
    }

    /// spawn 白名单剔除：子级请求 spawn/agent_manage 被过滤；全剔除报错
    #[tokio::test]
    async fn spawn工具_白名单强制剔除spawn与agent_manage() {
        let gw = gw_with_approval("off", 0);
        let parent = spawn_parent(&gw, "spawn allowlist");
        // 未装配执行器时先到"未装配"错误（白名单校验在其之前）——装个空执行器测过滤
        let exec: SpawnExec = Arc::new(|_a, _s, _t, tools| {
            Box::pin(async move {
                assert!(
                    !tools.builtins.contains(&ToolName::Spawn)
                        && !tools.builtins.contains(&ToolName::AgentManage)
                        && !tools.builtins.contains(&ToolName::Terminal)
                        && !tools.builtins.contains(&ToolName::Edit),
                    "子级白名单不应含 spawn/agent_manage"
                );
                Ok("结论".into())
            })
        });
        gw.set_spawn_executor(exec);
        let r = gw
            .execute(
                "a1",
                &parent,
                &[ToolName::Spawn, ToolName::Read, ToolName::Grep],
                ToolName::Spawn,
                &serde_json::json!({
                    "task": "检索测试",
                    "tools": ["read", "spawn", "agent_manage", "grep"]
                }),
            )
            .await;
        assert!(r.ok, "spawn 应执行成功：{:?}", r.error);
        // 全剔除 → 报错
        let r2 = gw
            .execute(
                "a1",
                &parent,
                &[ToolName::Spawn, ToolName::Read],
                ToolName::Spawn,
                &serde_json::json!({ "task": "x", "tools": ["spawn", "agent_manage"] }),
            )
            .await;
        assert!(!r2.ok, "全剔除的白名单应报错");
        // 子任务不得扩权（capability-parity 5.5）：请求超出父授权面的工具被裁剪
        let r3 = gw
            .execute(
                "a1",
                &parent,
                &[ToolName::Spawn, ToolName::Read],
                ToolName::Spawn,
                &serde_json::json!({ "task": "x", "tools": ["read", "terminal", "edit"] }),
            )
            .await;
        assert!(r3.ok, "收窄后仍应执行（read 保留）：{:?}", r3.error);
        let browser_outside_parent = gw
            .execute(
                "a1",
                &parent,
                &[ToolName::Spawn, ToolName::Read],
                ToolName::Spawn,
                &serde_json::json!({"task":"browser is not parent-authorized", "tools":["browser"]}),
            )
            .await;
        assert!(!browser_outside_parent.ok);
        assert!(browser_outside_parent
            .error
            .unwrap_or_default()
            .contains("白名单为空"));
    }

    #[tokio::test]
    async fn spawn工具_父级可见扩展按精确名称授权且其他扩展不可调用() {
        let gw = Arc::new(gw_with_approval("off", 0));
        let parent = spawn_parent(&gw, "spawn extension selection");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_for_exec = calls.clone();
        let spec = crate::config::CustomTool {
            name: "fixture__approved".into(),
            description: "spawn extension fixture".into(),
            kind: "builtin".into(),
            method: "POST".into(),
            target: String::new(),
            headers: Default::default(),
            parameters: serde_json::json!({"type":"object"}),
            agents: Vec::new(),
            response_max_chars: None,
            response_select: None,
        };
        gw.register_dynamic_tool(
            spec,
            dynamic_exec(move |_, _, _| {
                let calls = calls_for_exec.clone();
                async move {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok("approved-extension-result".into())
                }
            }),
        );
        let child_gateway = gw.clone();
        gw.set_spawn_executor(Arc::new(move |agent, child, _task, selection| {
            let gateway = child_gateway.clone();
            let agent = agent.to_string();
            let child = child.to_string();
            Box::pin(async move {
                assert_eq!(selection.extensions, vec!["fixture__approved".to_string()]);
                assert!(gateway.delegated_tool_allowed(&child, "fixture__approved"));
                assert!(!gateway.delegated_tool_allowed(&child, "fixture__other"));
                let approved = gateway
                    .execute_named(
                        &agent,
                        &child,
                        &selection.builtins,
                        "fixture__approved",
                        &serde_json::json!({}),
                    )
                    .await;
                assert!(approved.ok, "{:?}", approved.error);
                let denied = gateway
                    .execute_named(
                        &agent,
                        &child,
                        &selection.builtins,
                        "fixture__other",
                        &serde_json::json!({}),
                    )
                    .await;
                assert!(!denied.ok);
                assert!(denied.error.unwrap_or_default().contains("未获授权"));
                Ok(approved.output)
            })
        }));

        let result = gw
            .execute(
                "agent",
                &parent,
                &[ToolName::Spawn, ToolName::Read],
                ToolName::Spawn,
                &serde_json::json!({
                    "task": "call only the explicitly selected extension",
                    "tools": ["fixture__approved"]
                }),
            )
            .await;
        assert!(result.ok, "{:?}", result.error);
        assert!(result.output.contains("approved-extension-result"));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        let unexposed = gw
            .execute(
                "agent",
                &parent,
                &[ToolName::Spawn, ToolName::Read],
                ToolName::Spawn,
                &serde_json::json!({"task":"cannot request an extension hidden from parent", "tools":["mcp:private:mutate"]}),
            )
            .await;
        assert!(!unexposed.ok);
        assert!(unexposed
            .error
            .unwrap_or_default()
            .contains("未对父个体开放"));
    }

    #[tokio::test]
    async fn spawn工具_缺省请求仍然只得到父级允许的只读工具() {
        let gw = gw_with_approval("off", 0);
        let parent = spawn_parent(&gw, "spawn default read-only selection");
        gw.set_spawn_executor(Arc::new(|_, _, _, selection| {
            Box::pin(async move {
                assert!(selection.builtins.contains(&ToolName::Read));
                assert!(selection.builtins.contains(&ToolName::Grep));
                assert!(selection.builtins.contains(&ToolName::Glob));
                assert!(selection.builtins.contains(&ToolName::WebFetch));
                assert!(selection.extensions.is_empty());
                assert!(!selection.builtins.contains(&ToolName::Browser));
                assert!(!selection.builtins.contains(&ToolName::Terminal));
                Ok("readonly-default".into())
            })
        }));
        let result = gw
            .execute(
                "agent",
                &parent,
                &[
                    ToolName::Spawn,
                    ToolName::Read,
                    ToolName::Grep,
                    ToolName::Glob,
                    ToolName::WebFetch,
                ],
                ToolName::Spawn,
                &serde_json::json!({"task":"use the existing read-only default"}),
            )
            .await;
        assert!(result.ok, "{:?}", result.error);
        assert!(result.output.contains("readonly-default"));

        let empty_parent = gw
            .tool_spawn(
                &[],
                "agent",
                &parent,
                &serde_json::json!({"task":"empty parent surface is not full authorization", "tools":["terminal"]}),
            )
            .await;
        assert!(!empty_parent.ok);
        assert!(empty_parent
            .error
            .unwrap_or_default()
            .contains("白名单为空"));
    }

    #[tokio::test]
    async fn spawn_authorized_browser_runs_in_child_session_and_keeps_other_tools_denied() {
        let Some(executable) = crate::browser::find_browser("") else {
            eprintln!("skipping browser delegation acceptance: browser executable unavailable");
            return;
        };
        let gateway = Arc::new(gw_with_approval("off", 0).with_browser(
            crate::config::BrowserConfig {
                executable: executable.to_string_lossy().into_owned(),
                sandbox: "unsafe-no-sandbox".into(),
                ..Default::default()
            },
        ));
        assert!(gateway.browser_ready());
        let parent = spawn_parent(&gateway, "authorized browser delegation");
        let child_gateway = gateway.clone();
        gateway.set_spawn_executor(Arc::new(move |agent, child, _task, selection| {
            let gateway = child_gateway.clone();
            let agent = agent.to_string();
            let child = child.to_string();
            Box::pin(async move {
                assert_eq!(selection.builtins, vec![ToolName::Browser]);
                let opened = gateway
                    .execute(
                        &agent,
                        &child,
                        &selection.builtins,
                        ToolName::Browser,
                        &serde_json::json!({"op":"tab_open", "url":"about:blank"}),
                    )
                    .await;
                if !opened.ok {
                    anyhow::bail!("delegated browser call failed: {:?}", opened.error);
                }
                assert!(opened.output.contains("about:blank"));

                let denied = gateway
                    .execute(
                        &agent,
                        &child,
                        &[ToolName::Terminal],
                        ToolName::Terminal,
                        &serde_json::json!({"command":"true"}),
                    )
                    .await;
                assert!(!denied.ok, "non-delegated terminal must remain denied");
                Ok(opened.output)
            })
        }));

        let result = gateway
            .execute(
                "machina",
                &parent,
                &[ToolName::Spawn, ToolName::Browser],
                ToolName::Spawn,
                &serde_json::json!({
                    "task":"Open an isolated blank browser tab and report its URL.",
                    "tools":["browser"]
                }),
            )
            .await;
        assert!(
            result.ok,
            "authorized browser delegation failed: {:?}",
            result.error
        );
        assert!(result.output.contains("about:blank"));
        let records = gateway
            .store_for_test()
            .list_spawn_executions(&parent)
            .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].status, "done");
        let profiles = gateway.effective_root().join(".exmachina/browser");
        assert_eq!(std::fs::read_dir(profiles).unwrap().count(), 0);
        let _ = gateway.close_browser_session(&records[0].child_session_id);
    }

    #[tokio::test]
    async fn 子执行网关_绕过schema也拒绝未授权内建_mcp插件和递归派发() {
        let gw = gw_with_approval("off", 0);
        let parent = spawn_parent(&gw, "delegated tool boundary");
        let child = gw
            .store_for_test()
            .create_child_session(&parent, "delegated guard")
            .unwrap()
            .id;
        let selection = SpawnToolSelection {
            builtins: vec![ToolName::Read],
            extensions: Vec::new(),
        };
        let _guard = gw.install_delegated_tool_policy(&child, &selection);

        let builtin = gw
            .execute_named(
                "agent",
                &child,
                &[ToolName::Edit],
                "edit",
                &serde_json::json!({"path":"blocked.txt","old_string":"a","new_string":"b"}),
            )
            .await;
        let mcp = gw
            .execute_mcp(
                "agent",
                &child,
                "mcp:private:mutate",
                &serde_json::json!({}),
            )
            .await;
        let plugin = gw
            .execute_named(
                "agent",
                &child,
                &[],
                "private__mutate",
                &serde_json::json!({}),
            )
            .await;
        let recursive = gw
            .execute_named(
                "agent",
                &child,
                &[ToolName::Spawn],
                "spawn",
                &serde_json::json!({"task":"recursive"}),
            )
            .await;
        for result in [builtin, mcp, plugin, recursive] {
            assert!(!result.ok);
            assert!(result.error.unwrap_or_default().contains("未获授权"));
        }
        let recursive_direct = gw
            .tool_spawn(
                &[ToolName::Spawn, ToolName::Read],
                "agent",
                &child,
                &serde_json::json!({"task":"recursive"}),
            )
            .await;
        assert!(!recursive_direct.ok);
        assert!(recursive_direct
            .error
            .unwrap_or_default()
            .contains("禁止再次派生"));
    }

    #[test]
    fn 子执行工具_schema_只保留精确授权的内建和扩展名称() {
        let gw = gw_with_approval("off", 0);
        let selection = SpawnToolSelection {
            builtins: vec![ToolName::Browser],
            extensions: vec!["mcp:public:lookup".into(), "fixture__approved".into()],
        };
        let _guard = gw.install_delegated_tool_policy("child-schema", &selection);
        let spec = |name: &str| crate::provider::ToolSpec {
            name: name.into(),
            description: String::new(),
            parameters: serde_json::json!({"type":"object"}),
        };
        let mut specs = vec![
            spec("browser"),
            spec("edit"),
            spec("mcp:public:lookup"),
            spec("mcp:public:mutate"),
            spec("fixture__approved"),
            spec("fixture__hidden"),
            spec("spawn"),
        ];
        gw.filter_delegated_tool_specs("child-schema", &mut specs);
        assert_eq!(
            specs.into_iter().map(|spec| spec.name).collect::<Vec<_>>(),
            vec![
                "browser".to_string(),
                "mcp:public:lookup".to_string(),
                "fixture__approved".to_string(),
            ]
        );
    }

    /// 超时：执行器睡眠超过 timeoutSecs → 超时终止说明
    #[tokio::test]
    async fn spawn工具_子任务超时终止() {
        let gw = gw_with_approval("off", 0);
        let parent = spawn_parent(&gw, "spawn timeout");
        let exec: SpawnExec = Arc::new(|_, _, _, _| {
            Box::pin(async {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                Ok("不该到这".into())
            })
        });
        gw.set_spawn_executor(exec);
        let r = gw
            .execute(
                "a1",
                &parent,
                &[ToolName::Spawn, ToolName::Read],
                ToolName::Spawn,
                &serde_json::json!({ "task": "慢任务", "timeoutSecs": 10 }),
            )
            .await;
        assert!(!r.ok);
        assert!(r.error.unwrap_or_default().contains("超时"), "应报超时说明");
        let records = gw.store_for_test().list_spawn_executions(&parent).unwrap();
        assert_eq!(records.len(), 1, "超时子任务必须保留一条归属记录");
        assert_eq!(records[0].parent_session_id, parent);
        assert_eq!(records[0].status, "timeout");
        assert_eq!(
            records[0].completion_reason,
            Some(crate::types::CompletionReason::TimedOut)
        );
        assert!(records[0].result.is_none());
        assert!(
            gw.store_for_test()
                .get_session(&records[0].child_session_id)
                .unwrap()
                .is_some(),
            "超时子任务的证据会话仍应可回读"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawn后台任务_父轮次结束不取消_显式cancel收敛子执行() {
        let gw = Arc::new(gw_with_approval("off", 0));
        let parent = spawn_parent(&gw, "background spawn cancellation");
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let entered_tx = Arc::new(parking_lot::Mutex::new(Some(entered_tx)));
        gw.set_spawn_executor(Arc::new(move |_, _, _, _| {
            let entered_tx = entered_tx.clone();
            Box::pin(async move {
                if let Some(tx) = entered_tx.lock().take() {
                    let _ = tx.send(());
                }
                std::future::pending::<anyhow::Result<String>>().await
            })
        }));
        let started = gw
            .tool_spawn(
                &[ToolName::Spawn, ToolName::Read],
                "agent",
                &parent,
                &serde_json::json!({
                    "task": "等待显式停止",
                    "tools": ["read"],
                    "background": true,
                    "timeoutSecs": 5
                }),
            )
            .await;
        assert!(started.ok, "后台启动失败：{:?}", started.error);
        let spawn_id = started
            .output
            .split("spawnId=")
            .nth(1)
            .and_then(|tail| tail.split_whitespace().next())
            .expect("后台回执必须包含 spawnId")
            .to_string();
        let record = gw
            .store_for_test()
            .get_spawn_execution(&spawn_id)
            .unwrap()
            .expect("后台记录必须持久化");
        tokio::time::timeout(std::time::Duration::from_secs(2), entered_rx)
            .await
            .expect("子任务应进入等待")
            .expect("进入通知应成功");

        // Finishing the parent's chat round is not an explicit stop.
        crate::round_trace::begin(&parent);
        crate::round_trace::end(&parent);
        assert_eq!(
            gw.store_for_test()
                .get_spawn_execution(&spawn_id)
                .unwrap()
                .unwrap()
                .status,
            "running"
        );

        let cancel = gw.spawn_bg_cancel(&parent, &spawn_id);
        assert!(cancel.ok, "显式取消应被接受：{:?}", cancel.error);
        let final_record = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let record = gw
                    .store_for_test()
                    .get_spawn_execution(&spawn_id)
                    .unwrap()
                    .unwrap();
                if record.status != "running" {
                    break record;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("显式取消必须有界收束");
        assert_eq!(final_record.status, "cancelled");
        assert_eq!(final_record.parent_session_id, parent);
        assert_eq!(
            final_record.completion_reason,
            Some(crate::types::CompletionReason::Cancelled)
        );
        assert!(final_record
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("不得自动重放"));
        assert!(!crate::round_trace::is_running(&record.child_session_id));
        let status = gw.spawn_bg_status(&parent, &spawn_id);
        assert!(status.ok);
        assert!(status.output.contains("已取消"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawn全流程截止时间_覆盖子任务审批等待并取消迟到动作() {
        let gateway = Arc::new(gw_with_approval("always", 30));
        let parent = spawn_parent(&gateway, "spawn approval timeout");
        let cancelled_approvals = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cancelled_approvals_for_hook = cancelled_approvals.clone();
        gateway.set_pending_approval_canceller(Arc::new(move |_| {
            cancelled_approvals_for_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            1
        }));
        let child_gateway = gateway.clone();
        gateway.set_spawn_executor(Arc::new(move |agent, child, _, _| {
            let gateway = child_gateway.clone();
            let agent = agent.to_string();
            let child = child.to_string();
            Box::pin(async move {
                let result = gateway
                    .execute_named(
                        &agent,
                        &child,
                        &[ToolName::Terminal],
                        ToolName::Terminal.key(),
                        &serde_json::json!({
                            "command": "rm -f spawn-approval-timeout-sentinel",
                            "background": false
                        }),
                    )
                    .await;
                anyhow::ensure!(!result.ok, "破坏性命令应停在审批等待，不得直接执行");
                Ok("unexpected approval completion".into())
            })
        }));

        let started_at = std::time::Instant::now();
        let result = gateway
            .tool_spawn(
                &[ToolName::Spawn, ToolName::Terminal],
                "agent",
                &parent,
                &serde_json::json!({
                    "task": "等待审批但必须被子任务总时限终止",
                    "tools": ["terminal"],
                    "timeoutSecs": 5
                }),
            )
            .await;
        let elapsed = started_at.elapsed();
        assert!(!result.ok);
        assert!(result.error.unwrap_or_default().contains("超时"));
        assert!(
            elapsed < std::time::Duration::from_secs(8),
            "审批等待不能越过子任务总时限：{elapsed:?}"
        );
        assert_eq!(
            cancelled_approvals.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "子任务超时必须触发待审批动作失效"
        );
        let records = gateway
            .store_for_test()
            .list_spawn_executions(&parent)
            .unwrap();
        assert_eq!(records.len(), 1, "审批等待超时必须保留归属记录");
        assert_eq!(records[0].parent_session_id, parent);
        assert_eq!(records[0].status, "timeout");
        assert_eq!(
            records[0].completion_reason,
            Some(crate::types::CompletionReason::TimedOut)
        );
        assert!(records[0]
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("超时"));
    }

    /// 并发上限：占满信号量后再派生 → 明确拒绝
    #[tokio::test]
    async fn spawn工具_并发上限拒绝() {
        // 信号量是进程级 OnceLock：并发测试与其他测试互相干扰，用独立子进程语义不可行；
        // 此处改为验证「上限拒绝路径」——直接耗尽后触发。先并发占满（4 张许可）：
        let gw = Arc::new(gw_with_approval("off", 0));
        let parent = spawn_parent(&gw, "spawn concurrency");
        let exec: SpawnExec = Arc::new(|_, _, _, _| {
            Box::pin(async {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                Ok("done".into())
            })
        });
        gw.set_spawn_executor(exec);
        let mut handles = Vec::new();
        for _ in 0..4 {
            let gw2 = gw.clone();
            let parent = parent.clone();
            handles.push(tokio::spawn(async move {
                gw2.execute(
                    "a1",
                    &parent,
                    &[ToolName::Spawn, ToolName::Read],
                    ToolName::Spawn,
                    &serde_json::json!({ "task": "占位", "timeoutSecs": 60 }),
                )
                .await
            }));
        }
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let r = gw
            .execute(
                "a1",
                &parent,
                &[ToolName::Spawn, ToolName::Read],
                ToolName::Spawn,
                &serde_json::json!({ "task": "第五个" }),
            )
            .await;
        // 注：信号量为进程级共享，若其他测试恰好占用则可能直接拒绝——同样满足断言
        assert!(!r.ok, "并发占满时应拒绝");
        assert!(
            r.error.unwrap_or_default().contains("并发"),
            "应报并发上限说明"
        );
        for h in handles {
            let _ = h.await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawn工具_并行执行各自持久化轨迹并可重开查询() {
        let gw = Arc::new(gw_with_approval("off", 0));
        let parent = spawn_parent(&gw, "parallel spawn evidence");
        crate::round_trace::begin(&parent);
        let parent_execution = crate::round_trace::execution_id(&parent).unwrap();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        gw.set_spawn_executor(Arc::new(move |_, child, task, _| {
            let child = child.to_string();
            let task = task.to_string();
            let barrier = barrier.clone();
            Box::pin(async move {
                barrier.wait().await;
                crate::round_trace::push_thinking(&child, &format!("thought-{task}"));
                crate::round_trace::push_tool(
                    &child,
                    crate::round_trace::ToolCallRecord {
                        call_id: format!("call-{task}"),
                        agent_id: "spawn-test".into(),
                        tool: "read".into(),
                        args: serde_json::json!({"task": task}),
                        ok: true,
                        duration_ms: 1,
                        summary: format!("evidence-{task}"),
                    },
                );
                Ok(format!("result-{task}"))
            })
        }));

        let parent_for_calls = parent.clone();
        let call = move |gateway: Arc<ToolGateway>, task: &'static str| {
            let parent = parent_for_calls.clone();
            async move {
                gateway
                    .execute(
                        "agent",
                        &parent,
                        &[ToolName::Spawn, ToolName::Read],
                        ToolName::Spawn,
                        &serde_json::json!({"task": task, "tools": ["read"]}),
                    )
                    .await
            }
        };
        let (first, second) = tokio::join!(call(gw.clone(), "alpha"), call(gw.clone(), "beta"));
        assert!(first.ok, "{:?}", first.error);
        assert!(second.ok, "{:?}", second.error);
        assert!(first.output.contains("result-alpha"));
        assert!(second.output.contains("result-beta"));

        let records = gw.store_for_test().list_spawn_executions(&parent).unwrap();
        assert_eq!(records.len(), 2);
        assert_ne!(records[0].child_session_id, records[1].child_session_id);
        assert!(records.iter().all(|record| record.status == "done"));
        assert!(records.iter().all(|record| {
            record.parent_execution_id.as_deref() == Some(parent_execution.as_str())
        }));
        for record in &records {
            let messages = gw
                .store_for_test()
                .list_messages(&record.child_session_id, 0)
                .unwrap();
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].tool_calls.len(), 1);
            assert!(messages[0].tool_calls[0].summary.contains(
                if record.result.as_deref() == Some("result-alpha") {
                    "evidence-alpha"
                } else {
                    "evidence-beta"
                }
            ));
            assert!(!crate::round_trace::is_running(&record.child_session_id));
        }
        assert!(crate::round_trace::is_running(&parent));

        let data_root = gw.store_for_test().root();
        let reopened = Store::open(&data_root).unwrap();
        for record in &records {
            let loaded = reopened
                .get_spawn_execution(&record.spawn_id)
                .unwrap()
                .unwrap();
            assert_eq!(loaded.child_session_id, record.child_session_id);
            assert_eq!(loaded.result, record.result);
            assert_eq!(loaded.status, "done");
            let child = reopened
                .get_session(&loaded.child_session_id)
                .unwrap()
                .unwrap();
            assert_eq!(child.parent_session.as_deref(), Some(parent.as_str()));
            assert_eq!(
                child.workspace.as_deref(),
                Some(
                    gw.effective_root()
                        .canonicalize()
                        .unwrap()
                        .to_str()
                        .unwrap()
                )
            );
        }

        let root = std::path::Path::new(&data_root)
            .parent()
            .unwrap()
            .to_path_buf();
        let reopened = Arc::new(reopened);
        let registry = Arc::new(LocalRegistry::new(root.join("agents-reopened")).unwrap());
        let (events, _receiver) = tokio::sync::broadcast::channel(32);
        let reopened_gateway = ToolGateway::new(
            &root,
            reopened.clone(),
            registry,
            events,
            SecurityConfig::default(),
        );
        for record in &records {
            let status = reopened_gateway.spawn_bg_status(&parent, &record.spawn_id);
            assert!(status.ok);
            assert!(status.output.contains(record.result.as_deref().unwrap()));
            assert!(status.output.contains(&record.child_session_id));
        }
        assert!(
            !reopened_gateway
                .spawn_bg_status("other-session", &records[0].spawn_id)
                .ok
        );
        let listing = reopened_gateway.spawn_bg_list(&parent);
        assert!(listing.ok);
        assert!(listing.output.contains(&records[0].spawn_id));
        assert!(listing.output.contains(&records[1].child_session_id));

        let mut abandoned = records[0].clone();
        abandoned.spawn_id = format!("sp-abandoned-{}", crate::types::new_id());
        abandoned.child_session_id = reopened
            .create_child_session(&parent, "spawn:abandoned")
            .unwrap()
            .id;
        abandoned.background = true;
        abandoned.status = "running".into();
        abandoned.finished_at = None;
        abandoned.result = None;
        abandoned.error = None;
        reopened.put_spawn_execution(&abandoned).unwrap();
        let interrupted = reopened_gateway.spawn_bg_status(&parent, &abandoned.spawn_id);
        assert!(interrupted.ok && interrupted.output.contains("中断"));
        assert_eq!(
            reopened
                .get_spawn_execution(&abandoned.spawn_id)
                .unwrap()
                .unwrap()
                .status,
            "interrupted"
        );
        crate::round_trace::end(&parent);
        assert!(!crate::round_trace::is_running(&parent));
    }

    /// 计划模式：写操作拦截转计划条目，读操作放行
    #[tokio::test]
    async fn 计划模式_拦截写操作转计划条目() {
        let gw = gw_with_approval("off", 0);
        crate::plan::set_plan_mode("plan-s1", true);
        // 写操作（edit）被拦截
        let r = gw
            .execute(
                "a1",
                "plan-s1",
                &[ToolName::Edit],
                ToolName::Edit,
                &serde_json::json!({ "path": "a.rs", "old_string": "x", "new_string": "y" }),
            )
            .await;
        // 拦截返回 ok 文本（引导模型继续规划），非执行错误
        assert!(r.ok, "拦截应以引导文本返回：{:?}", r.error);
        assert!(r.output.contains("计划模式"), "应含计划模式说明");
        let items = crate::plan::list_items("plan-s1");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].tool, "edit");
        assert_eq!(items[0].target, "a.rs");
        // 读操作放行
        let r2 = gw
            .execute(
                "a1",
                "plan-s1",
                &[ToolName::Grep],
                ToolName::Grep,
                &serde_json::json!({ "pattern": "fn " }),
            )
            .await;
        assert!(r2.ok, "读操作应放行：{:?}", r2.error);
        // 清理
        crate::plan::approve("plan-s1");
    }

    /// 计划模式：批准后清单条目按序回放执行
    #[tokio::test]
    async fn 计划模式_批准后回放执行() {
        let dir = std::env::temp_dir().join(format!("exm-plan-{}", crate::types::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(LocalRegistry::new(dir.join("agents")).unwrap());
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        let gw = Arc::new(ToolGateway::new(
            &dir,
            store,
            registry,
            events,
            SecurityConfig::default(),
        ));
        // 计划模式拦截 filesystem write
        crate::plan::set_plan_mode("plan-s2", true);
        let r = gw
            .execute(
                "a1",
                "plan-s2",
                &[ToolName::Filesystem],
                ToolName::Filesystem,
                &serde_json::json!({ "op": "write", "path": "note.txt", "content": "planned" }),
            )
            .await;
        assert!(r.ok);
        assert_eq!(crate::plan::list_items("plan-s2").len(), 1);
        // 批准：切 execute 并回放
        let items = crate::plan::approve("plan-s2");
        assert_eq!(items.len(), 1);
        assert!(!crate::plan::is_plan_mode("plan-s2"));
        // 回放（此时非 plan 模式，真正执行）
        let item = &items[0];
        let t = ToolName::parse(&item.tool).unwrap();
        let applied = gw
            .execute("plan-replay", "plan-s2", &[t], t, &item.args)
            .await;
        assert!(applied.ok, "回放应执行成功：{:?}", applied.error);
        assert!(dir.join("note.txt").exists(), "文件应已写入");
    }

    /// git 测试仓：临时目录初始化仓库并提交一个文件
    fn git_test_repo(gw: &ToolGateway) -> PathBuf {
        let root = gw.effective_root();
        std::fs::create_dir_all(&root).unwrap();
        std::process::Command::new("git")
            .arg("init")
            .current_dir(&root)
            .output()
            .expect("git init");
        std::process::Command::new("git")
            .args(["config", "user.email", "test@exm.local"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.name", "exm-test"])
            .current_dir(&root)
            .output()
            .unwrap();
        std::fs::write(root.join("a.txt"), "hello\n").unwrap();
        std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(&root)
            .output()
            .unwrap();
        std::process::Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(&root)
            .output()
            .unwrap();
        root
    }

    /// 只读动作（status）直接执行，无需审批
    #[tokio::test]
    async fn git工具_status只读直行() {
        let gw = gw_with_approval("off", 0);
        git_test_repo(&gw);
        let r = gw
            .execute(
                "a1",
                "s1",
                &[ToolName::Git],
                ToolName::Git,
                &serde_json::json!({ "action": "status" }),
            )
            .await;
        assert!(r.ok, "status 只读应放行：{:?}", r.error);
        assert!(
            r.output.contains("##"),
            "status 输出应含分支行：{}",
            r.output
        );
    }

    /// 严格模式（risky + 立即超时）：写动作产生审批单而非执行
    #[tokio::test]
    async fn git工具_严格模式commit产生审批单() {
        let gw = gw_with_approval("always", 0);
        git_test_repo(&gw);
        std::fs::write(gw.effective_root().join("b.txt"), "new\n").unwrap();
        let r = gw
            .execute(
                "a1",
                "s1",
                &[ToolName::Git],
                ToolName::Git,
                &serde_json::json!({ "action": "commit", "message": "add b" }),
            )
            .await;
        // wait=0 → 受阻回流，但审批单已落库
        assert!(!r.ok, "审批模式下 commit 不应直接执行");
        let approvals = gw
            .store_for_test()
            .list_approvals(Some("pending"), 10)
            .unwrap_or_default();
        assert!(
            approvals.iter().any(|a| a.command.contains("git commit")),
            "应产生 git commit 审批单：{approvals:?}"
        );
    }

    /// push 动作不在动作面：明确报错说明
    #[tokio::test]
    async fn git工具_push返回不支持说明() {
        let gw = gw_with_approval("risky", 0);
        git_test_repo(&gw);
        let r = gw
            .execute(
                "a1",
                "s1",
                &[ToolName::Git],
                ToolName::Git,
                &serde_json::json!({ "action": "push" }),
            )
            .await;
        assert!(!r.ok);
        assert!(
            r.error.unwrap_or_default().contains("不在 git 工具动作面"),
            "push 应返回动作面说明"
        );
    }

    /// 非仓库工作区：git 工具明确报错
    #[tokio::test]
    async fn git工具_非仓库报错() {
        let gw = gw_with_approval("off", 0);
        // 不初始化仓库
        let r = gw
            .execute(
                "a1",
                "s1",
                &[ToolName::Git],
                ToolName::Git,
                &serde_json::json!({ "action": "status" }),
            )
            .await;
        assert!(!r.ok);
        assert!(r.error.unwrap_or_default().contains("不是 git 仓库"));
    }

    /// 参数白名单：非法参数（注入尝试）拒绝
    #[tokio::test]
    async fn git工具_非法参数拒绝() {
        let gw = gw_with_approval("off", 0);
        git_test_repo(&gw);
        for bad in [
            serde_json::json!({ "action": "show", "object": "--exec=evil" }),
            serde_json::json!({ "action": "commit", "message": "x' && rm -rf /" }),
            serde_json::json!({ "action": "checkout-b", "branch": "b1 && echo pwned" }),
        ] {
            let r = gw
                .execute("a1", "s1", &[ToolName::Git], ToolName::Git, &bad)
                .await;
            assert!(!r.ok, "非法参数应拒绝：{bad}");
        }
    }

    /// off 档：白名单外命令直接拒绝（历史行为保持）
    #[tokio::test]
    async fn 审批路径_off档_白名单外命令直接拒绝() {
        let gw = gw_with_approval("off", 0);
        let r = gw
            .execute(
                "a1",
                "s1",
                &[ToolName::Terminal],
                ToolName::Terminal,
                &serde_json::json!({
                    "command": "unknown-cmd --flag"
                }),
            )
            .await;
        assert!(!r.ok, "off 档白名单外应拒绝");
        assert!(r.error.unwrap_or_default().contains("不在白名单"));
    }

    /// risky 档：白名单外**无害**命令直通（审批经济学：无害命令全部放行，
    /// 审批只拦真危险的东西）——修复前一律转审批，「跑个 mkdir 都要人工介入」
    #[tokio::test]
    async fn 审批路径_risky档_白名单外无害命令直通() {
        let gw = gw_with_approval("risky", 0);
        let r = gw
            .execute(
                "a1",
                "s2",
                &[ToolName::Terminal],
                ToolName::Terminal,
                &serde_json::json!({
                    "command": "echo harmless-probe-ok"
                }),
            )
            .await;
        assert!(r.ok, "白名单外无害命令应直通: {:?}", r.error);
        assert!(r.output.contains("harmless-probe-ok"));
        // 不落审批单
        let pending = gw
            .store
            .list_approvals(Some("pending"), 10)
            .unwrap_or_default();
        assert!(
            !pending.iter().any(|p| p.command.contains("echo")),
            "无害命令不应产生审批单"
        );
    }

    /// always 档：全拦语义降级为「高危必拦」——无害命令同样直通
    #[tokio::test]
    async fn 审批路径_always档_无害命令直通() {
        let gw = gw_with_approval("always", 0);
        let r = gw
            .execute(
                "a1",
                "s-always",
                &[ToolName::Terminal],
                ToolName::Terminal,
                &serde_json::json!({
                    "command": "echo always-harmless-ok"
                }),
            )
            .await;
        assert!(r.ok, "always 档无害命令应直通: {:?}", r.error);
    }

    /// 高危特征命令（risky/always）：照旧进审批——放行无害≠放行危险
    #[tokio::test]
    async fn 审批路径_always档_高危命令仍审批() {
        let gw = gw_with_approval("always", 0);
        let r = gw
            .execute(
                "a1",
                "s-danger",
                &[ToolName::Terminal],
                ToolName::Terminal,
                &serde_json::json!({
                    "command": "git reset --hard HEAD~3"
                }),
            )
            .await;
        assert!(!r.ok, "高危命令未批准前不应放行");
        let err = r.error.unwrap_or_default();
        assert!(err.contains("审批"), "高危命令应转审批: {err}");
    }

    /// risky 档：白名单内安全命令不受影响，照常执行
    #[tokio::test]
    async fn 审批路径_risky档_白名单内命令照常执行() {
        let gw = gw_with_approval("risky", 0);
        let cmd = "echo hello";
        let r = gw
            .execute(
                "a1",
                "s3",
                &[ToolName::Terminal],
                ToolName::Terminal,
                &serde_json::json!({
                    "command": cmd
                }),
            )
            .await;
        assert!(
            r.ok,
            "白名单内命令应直接执行: {}",
            r.error.unwrap_or_default()
        );
        assert!(r.output.contains("hello"));
    }

    /// risky 档：白名单内但高危（git reset --hard）仍走审批
    #[tokio::test]
    async fn 审批路径_risky档_白名单内高危命令仍审批() {
        let gw = gw_with_approval("risky", 0);
        let r = gw
            .execute(
                "a1",
                "s4",
                &[ToolName::Terminal],
                ToolName::Terminal,
                &serde_json::json!({
                    "command": "git reset --hard HEAD"
                }),
            )
            .await;
        assert!(!r.ok);
        assert!(
            r.error.unwrap_or_default().contains("审批"),
            "白名单内高危命令应走审批闸门"
        );
    }

    // ---------------- 实验性开关（experiments） ----------------

    /// 动态压缩门控：开关关闭时 context_compact 不在 schema 面；
    /// 滑动窗口模式与动态压缩互斥——开启时即使 dynamicCompaction=true 也不下发
    #[test]
    fn 实验开关_动态压缩关闭时schema剔除context_compact() {
        let allow = [ToolName::Terminal, ToolName::ContextCompact];
        let specs =
            ToolGateway::tool_specs_gated(&allow, false, false, false, false, false, false, true);
        let specs = ToolGateway::tool_specs_experiments(specs, false, false, false, false);
        assert!(
            specs.iter().all(|s| s.name != "context_compact"),
            "开关关闭时 context_compact 不应下发"
        );
        // 开启时保留
        let specs =
            ToolGateway::tool_specs_gated(&allow, false, false, false, false, false, false, true);
        let specs = ToolGateway::tool_specs_experiments(specs, true, false, false, false);
        assert!(specs.iter().any(|s| s.name == "context_compact"));
        // 滑动窗口互斥：dynamic=true + sliding=true 仍不下发
        let specs =
            ToolGateway::tool_specs_gated(&allow, false, false, false, false, false, false, true);
        let specs = ToolGateway::tool_specs_experiments(specs, true, true, false, false);
        assert!(
            specs.iter().all(|s| s.name != "context_compact"),
            "滑动窗口开启时 context_compact 不应下发（互斥）"
        );
    }

    #[tokio::test]
    async fn 动态压缩_只有工具授权而无实验路由时拒绝() {
        let gw = gw_with_approval("off", 0);
        let sid = gw.store.create_session("压缩测试", "g1").unwrap().id;
        let result = gw
            .execute(
                "a1",
                &sid,
                &[ToolName::ContextCompact],
                ToolName::ContextCompact,
                &serde_json::json!({"keepRecent": 2}),
            )
            .await;
        assert!(!result.ok);
        assert!(result.error.unwrap().contains("动态压缩"));
        assert!(gw
            .store
            .get_session(&sid)
            .unwrap()
            .unwrap()
            .rolling_summary
            .is_none());
    }

    // ---------------- 插件声明式工具（T1：命名空间接入 custom 执行链）

    fn mk_custom(name: &str, target: &str) -> crate::config::CustomTool {
        crate::config::CustomTool {
            name: name.into(),
            description: format!("插件工具 {name}"),
            kind: "http".into(),
            method: "GET".into(),
            target: target.into(),
            headers: Default::default(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "q": { "type": "string" } },
                "required": ["q"]
            }),
            agents: vec![],
            response_max_chars: None,
            response_select: None,
        }
    }

    /// 下发面：插件工具以命名空间名出现在 schema 下发里
    #[test]
    fn 插件工具_schema下发含命名空间前缀() {
        let gw = gw_with_approval("off", 0);
        gw.append_plugin_tools(vec![mk_custom("demo__ping", "https://example.com")]);
        let specs = gw.custom_specs_for("a1");
        let name = specs.iter().map(|s| s.name.clone()).collect::<Vec<_>>();
        assert!(
            name.contains(&"demo__ping".to_string()),
            "下发应含 demo__ping"
        );
    }

    /// 冲突面：插件工具与 config CustomTool 同名 → 先注册者胜（custom 优先，插件被拒）
    #[test]
    fn 插件工具_与config同名冲突先注册者胜() {
        let dir = std::env::temp_dir().join(format!("exm-gate-{}", crate::types::new_id()));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let store = Arc::new(Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(LocalRegistry::new(dir.join("agents")).unwrap());
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        let gw = ToolGateway::new(&dir, store, registry, events, SecurityConfig::default())
            .with_custom_tools(vec![mk_custom("dupe", "https://config-first.example")]);
        gw.append_plugin_tools(vec![mk_custom("dupe", "https://plugin.example")]);
        // custom 优先：下发的是 config 版 target
        assert_eq!(gw.custom_specs_for("a1").len(), 1);
        assert!(gw.has_custom_tool("dupe"));
        assert!(gw.plugin_tools().is_empty(), "同名插件工具应被拒绝注册");
    }

    /// 执行面：命名空间名走 custom 执行链（HTTP 往返可见行为）。
    /// 用不可达地址验证错误路径也走通（不 panic、错误信息含工具名口径）。
    #[tokio::test]
    async fn 插件工具_执行走custom链路() {
        let gw = gw_with_approval("off", 0);
        gw.append_plugin_tools(vec![mk_custom("demo__ping", "https://127.0.0.1:1/nope")]);
        let sid = gw.store.create_session("s", "a1").unwrap().id;
        let r = gw
            .execute_named(
                "a1",
                &sid,
                &[],
                "demo__ping",
                &serde_json::json!({ "q": "hi" }),
            )
            .await;
        // 不可达地址 → 返回错误但 ok=false 而非 panic；错误面含工具名
        assert!(!r.ok, "不可达地址应为失败结果: {:?}", r.output);
        let text = format!("{}{}", r.output, r.error.unwrap_or_default());
        assert!(
            text.contains("demo__ping") || text.len() < 500,
            "错误面应含工具名或简洁"
        );
        // 不应泄露内部路径
        assert!(!text.contains("/home/"), "不应泄露内部路径");
    }

    // ---------------- 进程插件运行时工具（T2：握手发现面接入工具网关）

    /// 假进程工具 provider（模拟 supervisor 转发：specs 带命名空间、执行回显）
    struct FakeProcessTools;

    impl crate::plugin::ToolProvider for FakeProcessTools {
        fn tool_specs(&self) -> Vec<crate::config::CustomTool> {
            vec![crate::config::CustomTool {
                name: "fakep__hello".into(),
                description: "进程握手发现".into(),
                kind: "process".into(),
                method: "POST".into(),
                target: String::new(),
                headers: Default::default(),
                parameters: serde_json::json!({ "type": "object" }),
                agents: vec![],
                response_max_chars: None,
                response_select: None,
            }]
        }
        fn call_tool(&self, name: &str, args: &serde_json::Value) -> anyhow::Result<String> {
            if name == "fakep__hello" {
                Ok(format!(
                    "hello:{}",
                    args.get("name").and_then(|v| v.as_str()).unwrap_or("?")
                ))
            } else {
                anyhow::bail!("未知工具 {name}")
            }
        }
    }

    /// T2 工具面：注册 → specs 下发可见 → 执行转发 provider → 摘除后不可见
    #[tokio::test]
    async fn 进程插件工具_注册下发执行与摘除() {
        let gw = gw_with_approval("off", 0);
        // 注册前不可见
        assert!(!gw
            .custom_specs_for("a1")
            .iter()
            .any(|s| s.name == "fakep__hello"));
        gw.register_plugin_runtime_tools("fakep", Arc::new(FakeProcessTools));
        // specs 可见（进程形态工具进入下发面）
        let specs = gw.custom_specs_for("a1");
        assert!(
            specs.iter().any(|s| s.name == "fakep__hello"),
            "注册后应下发"
        );
        // 执行转发
        let sid = gw.store.create_session("s", "a1").unwrap().id;
        let r = gw
            .execute_named(
                "a1",
                &sid,
                &[],
                "fakep__hello",
                &serde_json::json!({ "name": "巡检" }),
            )
            .await;
        assert!(r.ok, "执行应成功: {:?}", r.error);
        assert!(
            r.output.contains("hello:巡检"),
            "输出应含 provider 回显: {}",
            r.output
        );
        // 未知工具仍走原错误路径
        let r2 = gw
            .execute_named("a1", &sid, &[], "fakep__nope", &serde_json::json!({}))
            .await;
        assert!(!r2.ok);
        // 摘除后不可见
        gw.unregister_plugin_runtime_tools("fakep");
        assert!(!gw
            .custom_specs_for("a1")
            .iter()
            .any(|s| s.name == "fakep__hello"));
        let r3 = gw
            .execute_named("a1", &sid, &[], "fakep__hello", &serde_json::json!({}))
            .await;
        assert!(!r3.ok, "摘除后执行应失败");
    }

    struct RestrictedProcessTools;

    impl crate::plugin::ToolProvider for RestrictedProcessTools {
        fn tool_specs(&self) -> Vec<crate::config::CustomTool> {
            vec![crate::config::CustomTool {
                name: "restricted__hello".into(),
                description: "仅授权个体可见".into(),
                kind: "process".into(),
                agents: vec!["allowed".into()],
                parameters: serde_json::json!({ "type": "object" }),
                ..Default::default()
            }]
        }

        fn call_tool(&self, name: &str, _args: &serde_json::Value) -> anyhow::Result<String> {
            anyhow::ensure!(name == "restricted__hello", "未知工具");
            Ok("restricted-ok".into())
        }
    }

    /// T2 的 schema 可见性、执行时 agents 校验和计划模式必须使用同一
    /// 有效工具面；不能凭旧模型工具名绕过其中任一闸门。
    #[tokio::test]
    async fn 扩展工具_残留调用不绕过授权与计划模式() {
        let gw = gw_with_approval("off", 0);
        gw.register_plugin_runtime_tools("restricted", Arc::new(RestrictedProcessTools));
        assert!(gw
            .custom_specs_for("allowed")
            .iter()
            .any(|s| s.name == "restricted__hello"));
        assert!(!gw
            .custom_specs_for("other")
            .iter()
            .any(|s| s.name == "restricted__hello"));

        let allowed_sid = gw.store.create_session("allowed", "allowed").unwrap().id;
        let denied = gw
            .execute_named(
                "other",
                &allowed_sid,
                &[],
                "restricted__hello",
                &serde_json::json!({}),
            )
            .await;
        assert!(!denied.ok, "残留工具调用不得绕过 agents 授权");
        let ok = gw
            .execute_named(
                "allowed",
                &allowed_sid,
                &[],
                "restricted__hello",
                &serde_json::json!({}),
            )
            .await;
        assert!(ok.ok, "授权个体仍应能调用：{:?}", ok.error);

        let plan_sid = gw.store.create_session("plan", "allowed").unwrap().id;
        crate::plan::set_plan_mode(&plan_sid, true);
        let blocked = gw
            .execute_named(
                "allowed",
                &plan_sid,
                &[],
                "restricted__hello",
                &serde_json::json!({}),
            )
            .await;
        assert!(!blocked.ok, "未知效果的进程插件工具不得绕过计划模式");
        assert!(blocked.error.unwrap_or_default().contains("计划模式"));
        crate::plan::set_plan_mode(&plan_sid, false);
    }

    /// MCP 不经 execute_named，仍必须执行通道作用域、计划模式和统一预算
    /// 前置检查；预算耗尽时不得触发服务器调用。
    #[tokio::test]
    async fn mcp工具_共享取消计划与预算前置检查() {
        let mut gw = gw_with_approval("off", 0);
        gw.security.tool_call_budget = crate::config::ToolCallBudget {
            per_turn: 1,
            per_session: 0,
            per_window: 0,
            window_secs: 0,
        };

        let plan_sid = gw.store.create_session("mcp-plan", "a1").unwrap().id;
        crate::plan::set_plan_mode(&plan_sid, true);
        let planned = gw
            .execute_mcp("a1", &plan_sid, "mcp:missing:write", &serde_json::json!({}))
            .await;
        assert!(!planned.ok);
        assert!(planned.error.unwrap_or_default().contains("计划模式"));
        crate::plan::set_plan_mode(&plan_sid, false);

        let budget_sid = gw.store.create_session("mcp-budget", "a1").unwrap().id;
        let first = gw
            .execute_named(
                "a1",
                &budget_sid,
                &[ToolName::Read],
                "read",
                &serde_json::json!({ "path": "." }),
            )
            .await;
        assert!(first.ok, "预算夹具的首个调用应放行：{:?}", first.error);
        let second = gw
            .execute_mcp(
                "a1",
                &budget_sid,
                "mcp:missing:write",
                &serde_json::json!({}),
            )
            .await;
        assert!(!second.ok);
        assert!(second.error.unwrap_or_default().contains("预算"));
    }

    /// 响应治理（插件生态扩展 1.1）：两级裁剪纯函数面。
    fn shaped(max: Option<usize>, select: Option<&str>, _body: &str) -> crate::config::CustomTool {
        let mut t = mk_custom("demo__shaped", "https://example.com");
        t.response_max_chars = max;
        t.response_select = select.map(str::to_string);
        t
    }

    #[test]
    fn 响应治理_select摘取与截断() {
        let body = r#"{"data":{"items":[{"title":"a"},{"title":"b"}],"total":2}}"#;
        // select 摘取数组 → 序列化字符串
        let r = shape_response(&shaped(None, Some("$.data.items"), body), body);
        assert!(r.ok, "{:?}", r.error);
        assert!(
            r.output.contains("\"title\":\"a\""),
            "应含摘取内容: {}",
            r.output
        );
        // select + maxChars 两级
        let long = format!("{{\"msg\":\"{}\"}}", "x".repeat(5000));
        let r = shape_response(&shaped(Some(100), Some("$.msg"), &long), &long);
        assert!(r.ok);
        assert!(
            r.output.chars().count() <= 100 + "…（截断）".chars().count(),
            "应受 maxChars 限制"
        );
    }

    #[test]
    fn 响应治理_路径缺失明确报错() {
        let body = r#"{"data":1}"#;
        let r = shape_response(&shaped(None, Some("$.missing.path"), body), body);
        assert!(!r.ok, "路径不存在应失败");
        assert!(
            r.error.unwrap_or_default().contains("$.missing.path"),
            "错误应含路径"
        );
    }

    #[test]
    fn 响应治理_非json忽略select() {
        let body = "纯文本响应".repeat(20);
        let r = shape_response(&shaped(Some(50), Some("$.a"), &body), &body);
        assert!(r.ok, "非 JSON 应忽略 select 仅截断");
        assert!(r.output.contains("…（截断）"));
    }

    #[test]
    fn 响应治理_缺省口径不变() {
        // 未声明任何字段：8000 截断（与迁移前行为一致）
        let long = "y".repeat(9000);
        let r = shape_response(&shaped(None, None, &long), &long);
        assert!(r.ok);
        assert!(
            r.output.starts_with('y')
                && r.output.chars().count() <= 8000 + "…（截断）".chars().count()
        );
    }

    #[test]
    fn json_path_基本语法() {
        let v: serde_json::Value =
            serde_json::from_str(r#"{"a":{"b":[{"c":1},{"c":2}],"d":"x"}}"#).unwrap();
        assert_eq!(
            json_path(&v, "$.a.b[1].c").and_then(|x| x.as_i64()),
            Some(2)
        );
        assert_eq!(json_path(&v, "a.d").and_then(|x| x.as_str()), Some("x")); // 前导 $. 可省
        assert_eq!(json_path(&v, "$.a").map(|x| x.is_object()), Some(true));
        assert!(json_path(&v, "$.a.b[9]").is_none(), "数组越界");
        assert!(json_path(&v, "$.x").is_none(), "字段不存在");
        assert!(json_path(&v, "$.").is_none(), "尾随点非法");
    }

    /// 凭据变量（plugin-ecosystem 1.3）：注入往返 / 缺键拒绝 / config 工具无归属拒绝
    #[tokio::test]
    async fn 凭据变量_注入与缺键() {
        let gw = gw_with_approval("off", 0);
        let sid = gw.store.create_session("s", "a1").unwrap().id;
        // 注入凭据解析面
        gw.set_plugin_credentials_resolver(Box::new(|pid, key| {
            (pid == "demo" && key == "api_token").then(|| "sk-real-value".to_string())
        }));
        // 缺键：调用被拒、错误含键名与指引、不发请求
        let mut t = mk_custom("demo__secure", "https://example.com/api");
        t.headers.insert(
            "Authorization".into(),
            "Bearer ${credentials.api_token}".into(),
        );
        gw.append_plugin_tools(vec![t]);
        // 先不配置凭据（resolver 只认 demo.api_token——配置上后应通过；
        // 此处 resolver 已配置，验证注入路径：把 resolver 换成缺键版本再验拒绝）
        gw.set_plugin_credentials_resolver(Box::new(|_, _| None));
        let r = gw
            .execute_named("a1", &sid, &[], "demo__secure", &serde_json::json!({}))
            .await;
        assert!(!r.ok, "缺键应拒绝");
        let err = r.error.unwrap_or_default();
        assert!(
            err.contains("api_token") && err.contains("凭据未配置"),
            "错误应含键名与指引：{err}"
        );
    }

    #[test]
    fn strip_html_多字节字符不越界() {
        // 部署实测回归：旧字节级实现在多字节字符中间切片 panic（15177 边界）
        let html = "<html><body><p>你好世界，这是中文正文𝄞音符与 emoji 😀 混排</p>\
<script>var s = \"中文脚本内容不影响正文\";</script>\
<p>İstanbul 与 straße 的大小写归一也不崩</p></body></html>";
        let text = strip_html(html);
        assert!(text.contains("你好世界"), "正文保留：{text}");
        assert!(text.contains("😀"), "emoji 完整：{text}");
        assert!(!text.contains("中文脚本内容"), "script 块剥除：{text}");
        assert!(text.contains("İstanbul"), "特殊大小写字符完整：{text}");
        // 孤立多字节 + 未闭合标签：不 panic 即过
        assert!(!strip_html("标题<").is_empty());
        assert_eq!(strip_html("<script>永不闭合"), "");
    }

    #[test]
    fn 凭据变量_解析纯函数() {
        let gw = gw_with_approval("off", 0);
        // 无 resolver：全部视为缺键
        let (out, missing) = gw.resolve_credential_vars("p", "Bearer ${credentials.k1}");
        assert_eq!(out, "Bearer ${credentials.k1}");
        assert_eq!(missing, vec!["k1"]);
        // resolver 命中：明文注入
        gw.set_plugin_credentials_resolver(Box::new(|pid, key| {
            (pid == "p" && key == "k1").then(|| "V".to_string())
        }));
        let (out, missing) =
            gw.resolve_credential_vars("p", "Bearer ${credentials.k1} tail ${credentials.k2}");
        assert_eq!(out, "Bearer V tail ${credentials.k2}");
        assert_eq!(missing, vec!["k2"]);
        // 非法键名原样保留（不视为变量）
        let (out, missing) = gw.resolve_credential_vars("p", "${credentials.ba d}");
        assert_eq!(out, "${credentials.ba d}");
        assert!(missing.is_empty());
    }

    #[tokio::test]
    async fn 凭据变量_无插件归属拒绝() {
        let gw = gw_with_approval("off", 0);
        let sid = gw.store.create_session("s", "a1").unwrap().id;
        let t = mk_custom("plain_tool", "https://example.com/${credentials.k}");
        gw.append_plugin_tools(vec![t]);
        let r = gw
            .execute_named("a1", &sid, &[], "plain_tool", &serde_json::json!({}))
            .await;
        assert!(!r.ok, "config 工具无插件归属，引用变量应拒绝");
        assert!(r.error.unwrap_or_default().contains("无插件归属"));
    }
}

// ---------------------------------------------------------------- 会话级工具注入（video-watch-agent 组 2 单测）

#[cfg(test)]
mod session_tool_tests {
    use super::*;

    fn ct(name: &str) -> crate::config::CustomTool {
        crate::config::CustomTool {
            name: name.into(),
            description: "测试会话工具".into(),
            kind: "builtin".into(),
            method: String::new(),
            target: String::new(),
            headers: Default::default(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "q": { "type": "string" } }
            }),
            agents: vec![],
            response_max_chars: None,
            response_select: None,
        }
    }

    #[test]
    fn 会话注入_可见性收窄() {
        let dir = std::env::temp_dir().join(format!("exm-sess-tools-{}", crate::types::new_id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let store = Arc::new(crate::store::Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(crate::registry::LocalRegistry::new(dir.join("agents")).unwrap());
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        let gw = ToolGateway::new(
            &dir,
            store,
            registry,
            events,
            crate::config::SecurityConfig::default(),
        );

        // 注入前：普通会话看不到
        assert!(gw.session_tool_specs("s-video").is_empty());

        // 注入 video__summary 到 s-video 会话
        let exec = dynamic_exec(|_a, _s, args| async move {
            Ok(format!(
                "看到了：{}",
                args.get("q").and_then(|v| v.as_str()).unwrap_or("?")
            ))
        });
        gw.inject_session_tools("s-video", vec![(ct("video__summary"), exec)]);

        // 本会话可见、别的会话不可见
        let specs = gw.session_tool_specs("s-video");
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].name, "video__summary");
        assert!(gw.session_tool_specs("s-other").is_empty());

        // 执行面同样收窄：非注入会话调不到，也不能回落执行另一会话的工具。
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            // 命名空间工具名走 execute_named 动态/会话表查找
            let r = gw
                .execute_named(
                    "a1",
                    "s-video",
                    &[],
                    "video__summary",
                    &serde_json::json!({ "q": "测试" }),
                )
                .await;
            assert!(
                r.ok && r.output == "看到了：测试",
                "应命中会话工具：{} {:?}",
                r.output,
                r.error
            );

            let r2 = gw
                .execute_named(
                    "a1",
                    "s-other",
                    &[],
                    "video__summary",
                    &serde_json::json!({ "q": "测试" }),
                )
                .await;
            assert!(!r2.ok, "普通会话不可见应失败");
            let t2 = r2.error.clone().unwrap_or_default();
            assert!(
                t2.contains("视频通道") && t2.contains("不可用"),
                "普通会话应报告视频工具不可用：{t2}"
            );
            let unknown = gw
                .execute_named(
                    "a1",
                    "s-other",
                    &[],
                    "video__not_a_tool",
                    &serde_json::json!({}),
                )
                .await;
            assert!(!unknown.ok && unknown.error.unwrap_or_default().contains("未知工具"));
        });

        // 清理后再不可见
        gw.clear_session_tools("s-video");
        assert!(gw.session_tool_specs("s-video").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// 工具调用预算（agent-budget-audit）：三值熔断 / 档位联动 / 轮次恢复 / 会话清理。
#[cfg(test)]
mod tool_budget_tests {
    use super::*;
    use crate::config::ToolCallBudget;

    fn gw_with(budget: ToolCallBudget) -> ToolGateway {
        let dir = std::env::temp_dir().join(format!("exm-budget-{}", crate::types::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(crate::store::Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(crate::registry::LocalRegistry::new(dir.join("agents")).unwrap());
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        let sec = SecurityConfig {
            tool_call_budget: budget,
            terminal_timeout_secs: 5,
            ..Default::default()
        };
        ToolGateway::new(&dir, store, registry, events, sec)
    }

    #[test]
    fn 全零预算_不设限() {
        let gw = gw_with(ToolCallBudget {
            per_turn: 0,
            per_session: 0,
            per_window: 0,
            window_secs: 0,
        });
        assert!(gw.security.tool_call_budget.disabled());
        for _ in 0..100 {
            assert!(gw.consume_tool_budget("s").is_ok(), "全零 = 关闭");
        }
    }

    #[test]
    fn 单轮预算_熔断与恢复() {
        let gw = gw_with(ToolCallBudget {
            per_turn: 3,
            ..Default::default()
        });
        for i in 0..3 {
            assert!(gw.consume_tool_budget("s").is_ok(), "第 {} 次应放行", i + 1);
        }
        let err = gw.consume_tool_budget("s").unwrap_err();
        assert!(err.contains("单轮"), "超限说明应指明单轮: {err}");
        // 轮次重置后恢复
        gw.reset_turn_tool_budget("s");
        assert!(gw.consume_tool_budget("s").is_ok(), "新轮次预算恢复");
    }

    #[test]
    fn 会话累计_独立于轮次() {
        let gw = gw_with(ToolCallBudget {
            per_turn: 2,
            per_session: 3,
            ..Default::default()
        });
        // 轮一 2 次
        assert!(gw.consume_tool_budget("s").is_ok());
        assert!(gw.consume_tool_budget("s").is_ok());
        gw.reset_turn_tool_budget("s");
        // 轮二 1 次 → 累计 3 满
        assert!(gw.consume_tool_budget("s").is_ok());
        let err = gw.consume_tool_budget("s").unwrap_err();
        assert!(err.contains("累计"), "会话累计超限说明: {err}");
        // 单轮重置不能绕过累计上限
        gw.reset_turn_tool_budget("s");
        assert!(gw.consume_tool_budget("s").is_err(), "累计上限跨轮生效");
    }

    #[test]
    fn 时间窗_滑动过期() {
        let gw = gw_with(ToolCallBudget {
            per_turn: 10,
            per_window: 2,
            window_secs: 1,
            ..Default::default()
        });
        assert!(gw.consume_tool_budget("s").is_ok());
        assert!(gw.consume_tool_budget("s").is_ok());
        assert!(gw.consume_tool_budget("s").is_err(), "窗内超限");
        // 快进时间戳:直接改计数器绕过 1 秒等待
        {
            let mut map = gw.tool_call_counters.lock();
            map.get_mut("s").unwrap().window_stamps.clear();
        }
        assert!(gw.consume_tool_budget("s").is_ok(), "窗口滑出后恢复");
    }

    #[test]
    fn 会话删除_计数清理() {
        let gw = gw_with(ToolCallBudget {
            per_turn: 1,
            ..Default::default()
        });
        assert!(gw.consume_tool_budget("s").is_ok());
        assert!(gw.consume_tool_budget("s").is_err());
        gw.clear_tool_budget("s");
        assert!(gw.consume_tool_budget("s").is_ok(), "清理后重置");
    }

    #[test]
    fn 档位表_chat严于computer() {
        let full = ToolCallBudget {
            per_turn: 48,
            per_session: 100,
            per_window: 40,
            window_secs: 60,
        };
        let chat = crate::tools::scope_budget(&full, crate::types::ToolScope::Chat);
        let tools = crate::tools::scope_budget(&full, crate::types::ToolScope::Tools);
        let computer = crate::tools::scope_budget(&full, crate::types::ToolScope::Computer);
        assert_eq!(chat.per_turn, 12, "chat = 全量 1/4");
        assert_eq!(tools.per_turn, 24, "tools = 全量 1/2");
        assert_eq!(computer.per_turn, 48);
        assert!(chat.per_turn < tools.per_turn && tools.per_turn < computer.per_turn);
        // 窗口秒数不随档位缩
        assert_eq!(chat.window_secs, 60);
    }

    #[test]
    fn 小额正数档位预算_缩放后仍至少允许一次() {
        let full = ToolCallBudget {
            per_turn: 1,
            per_session: 1,
            per_window: 1,
            window_secs: 60,
        };
        let chat = crate::tools::scope_budget(&full, crate::types::ToolScope::Chat);
        let tools = crate::tools::scope_budget(&full, crate::types::ToolScope::Tools);
        assert_eq!(chat.per_turn, 1);
        assert_eq!(chat.per_session, 1);
        assert_eq!(chat.per_window, 1);
        assert_eq!(tools.per_turn, 1);
        assert_eq!(tools.per_session, 1);
        assert_eq!(tools.per_window, 1);
    }

    #[tokio::test]
    async fn 子会话与父会话共享根预算并为预算拒绝配对结果事件() {
        let gw = gw_with(ToolCallBudget {
            per_turn: 3,
            per_session: 0,
            per_window: 0,
            window_secs: 0,
        });
        let parent = gw.store.create_session("budget-root", "agent").unwrap().id;
        let child_one = gw
            .store
            .create_child_session(&parent, "budget-child-one")
            .unwrap()
            .id;
        let child_two = gw
            .store
            .create_child_session(&parent, "budget-child-two")
            .unwrap()
            .id;
        let _budget_one = gw.bind_child_budget(&parent, &child_one);
        let _budget_two = gw.bind_child_budget(&parent, &child_two);

        // Parent + two different child evidence sessions consume one shared
        // root turn. The third call is MCP to prove extensions use the same
        // counter rather than a separate execution path.
        let _ = gw
            .execute_named(
                "agent",
                &parent,
                &[ToolName::Read],
                ToolName::Read.key(),
                &serde_json::json!({"path":"."}),
            )
            .await;
        let _ = gw
            .execute_named(
                "agent",
                &child_one,
                &[ToolName::Read],
                ToolName::Read.key(),
                &serde_json::json!({"path":"."}),
            )
            .await;
        let mcp = gw
            .execute_mcp(
                "agent",
                &child_two,
                "mcp:missing:budget-probe",
                &serde_json::json!({}),
            )
            .await;
        assert!(!mcp.ok, "缺失 MCP 本身失败，但应已计入根预算");
        assert_eq!(gw.tool_budget_snapshot(&child_two)["turnUsed"], 3);

        // A child chat loop must not reset the root turn budget.
        gw.reset_turn_tool_budget(&child_one);
        assert_eq!(gw.tool_budget_snapshot(&parent)["turnUsed"], 3);
        let denied = gw
            .execute_named(
                "agent",
                &child_two,
                &[ToolName::Read],
                ToolName::Read.key(),
                &serde_json::json!({"path":"."}),
            )
            .await;
        assert!(!denied.ok);
        assert!(denied.error.unwrap_or_default().contains("预算受限"));

        // Only the root caller starts the next user turn.
        gw.reset_turn_tool_budget(&parent);
        assert_eq!(gw.tool_budget_snapshot(&child_two)["turnUsed"], 0);
        let next_turn = gw
            .execute_named(
                "agent",
                &child_two,
                &[ToolName::Read],
                ToolName::Read.key(),
                &serde_json::json!({"path":"."}),
            )
            .await;
        assert!(gw.tool_budget_snapshot(&parent)["turnUsed"] == 1);
        assert!(!next_turn
            .error
            .clone()
            .unwrap_or_default()
            .contains("预算受限"));

        let events = gw.store.list_events(&child_two).unwrap();
        let kinds: Vec<&str> = events
            .iter()
            .filter_map(|event| event["payload"]["type"].as_str())
            .collect();
        assert!(kinds.contains(&"tool.call"), "预算拒绝必须保留 tool.call");
        assert!(kinds.contains(&"tool.budget"), "预算拒绝必须保留预算事件");
        assert!(
            kinds.contains(&"tool.result"),
            "预算拒绝必须配对 tool.result"
        );
    }

    #[tokio::test]
    async fn 实际spawn的两个子任务共享父级根预算而非各自重置() {
        let gateway = gw_with(ToolCallBudget {
            per_turn: 4,
            per_session: 0,
            per_window: 0,
            window_secs: 0,
        });
        let parent = gateway
            .store
            .create_session("actual spawn budget root", "agent")
            .unwrap()
            .id;
        let gateway = Arc::new(gateway);
        let weak = Arc::downgrade(&gateway);
        gateway.set_spawn_executor(Arc::new(move |agent, child, _task, selection| {
            let weak = weak.clone();
            let agent = agent.to_string();
            let child = child.to_string();
            Box::pin(async move {
                let gateway = weak
                    .upgrade()
                    .ok_or_else(|| anyhow::anyhow!("预算验收网关已释放"))?;
                let result = gateway
                    .execute_named(
                        &agent,
                        &child,
                        &selection.builtins,
                        ToolName::Read.key(),
                        &serde_json::json!({"path":"."}),
                    )
                    .await;
                anyhow::ensure!(
                    !result
                        .error
                        .clone()
                        .unwrap_or_default()
                        .contains("预算受限"),
                    "第一个子工具调用不应提前耗尽根预算: {:?}",
                    result.error
                );
                Ok("child consumed one root-budget call".into())
            })
        }));

        for task in ["first child", "second child"] {
            let result = gateway
                .execute(
                    "agent",
                    &parent,
                    &[ToolName::Spawn, ToolName::Read],
                    ToolName::Spawn,
                    &serde_json::json!({
                        "task": task,
                        "tools": ["read"]
                    }),
                )
                .await;
            assert!(
                result.ok,
                "实际子任务不应被根预算提前拒绝: {:?}",
                result.error
            );
        }
        assert_eq!(gateway.tool_budget_snapshot(&parent)["turnUsed"], 4);

        let denied = gateway
            .execute_named(
                "agent",
                &parent,
                &[ToolName::Read],
                ToolName::Read.key(),
                &serde_json::json!({"path":"."}),
            )
            .await;
        assert!(!denied.ok);
        assert!(denied.error.unwrap_or_default().contains("预算受限"));
    }

    #[tokio::test]
    async fn 执行面_超限受限结果回灌() {
        let gw = gw_with(ToolCallBudget {
            per_turn: 1,
            ..Default::default()
        });
        let dir = gw.workspace_root.clone();
        // 第 1 次：放行（工具本身可能因参数缺失失败,但不是预算受限）
        let r1 = gw
            .execute_named(
                "a1",
                "s-b",
                &[],
                "fs_read",
                &serde_json::json!({ "path": "x" }),
            )
            .await;
        assert!(
            !r1.error.clone().unwrap_or_default().contains("预算受限"),
            "首次调用不受预算限制: {:?}",
            r1.error
        );
        // 第 2 次：预算受限（不执行工具本体）
        let r2 = gw
            .execute_named(
                "a1",
                "s-b",
                &[],
                "fs_read",
                &serde_json::json!({ "path": "x" }),
            )
            .await;
        assert!(!r2.ok);
        assert!(r2.error.unwrap_or_default().contains("【预算受限】"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 快照_余量可见() {
        let gw = gw_with(ToolCallBudget {
            per_turn: 5,
            ..Default::default()
        });
        gw.consume_tool_budget("s").unwrap();
        gw.consume_tool_budget("s").unwrap();
        let snap = gw.tool_budget_snapshot("s");
        assert_eq!(snap["enabled"], true);
        assert_eq!(snap["perTurn"], 5);
        assert_eq!(snap["turnUsed"], 2);
    }
}

/// 命令分档闸门（agent-budget-audit 3.3）：Denied 档 off 模式也走审批。
#[cfg(test)]
mod tier_gate_tests {
    use super::*;

    fn gw_with_approval(mode: &str) -> ToolGateway {
        let dir = std::env::temp_dir().join(format!("exm-tier-{}", crate::types::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(crate::store::Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(crate::registry::LocalRegistry::new(dir.join("agents")).unwrap());
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        let sec = SecurityConfig {
            exec_approval: mode.into(),
            approval_wait_secs: 0, // 不等待：直接受阻回流
            terminal_timeout_secs: 5,
            ..Default::default()
        };
        ToolGateway::new(&dir, store, registry, events, sec)
    }

    #[tokio::test]
    async fn 破坏性命令_off档也落审批() {
        let gw = gw_with_approval("off");
        // rm：白名单外 + Denied → off 档不再硬拒，落 [红线] 审批单
        let r = gw
            .execute_named(
                "a1",
                "s-tier",
                &[ToolName::Terminal],
                "terminal",
                &serde_json::json!({ "command": "rm -rf /tmp/cache-x" }),
            )
            .await;
        // approval_wait_secs=0 → 受阻回流（不是执行成功，也不是白名单硬拒文案）
        assert!(
            !r.error.clone().unwrap_or_default().contains("不在白名单"),
            "Denied 命令不走白名单硬拒: {:?}",
            r.error
        );
        // 审批单已落库且带红线标记
        let pending = gw.store.list_approvals(Some("pending"), 10).unwrap();
        assert!(
            pending
                .iter()
                .any(|a| a.command.contains("[红线]") && a.command.contains("rm -rf")),
            "应落 [红线] 审批单: {:?}",
            pending
                .iter()
                .map(|a| a.command.clone())
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn 白名单受控命令_off档照旧直通() {
        let gw = gw_with_approval("off");
        // cat 是 Safe 档 + 白名单内 → off 直通执行（历史行为不变）
        let r = gw
            .execute_named(
                "a1",
                "s-tier2",
                &[ToolName::Terminal],
                "terminal",
                &serde_json::json!({ "command": "echo hello-tier" }),
            )
            .await;
        assert!(r.ok, "echo 应直通: {:?}", r.error);
        assert!(r.output.contains("hello-tier"));
    }
}

/// 主动搜索纪律注入门控（proactive-search）：ready × proactive 矩阵
#[cfg(test)]
mod search_discipline_tests {
    use super::*;

    fn search_cfg(provider: &str, key: &str, proactive: bool) -> crate::config::SearchConfig {
        crate::config::SearchConfig {
            backends: Vec::new(),
            provider: provider.into(),
            endpoint: String::new(),
            api_key: key.into(),
            max_results: 5,
            content_fetch_n: 3,
            proactive,
        }
    }

    fn gw_with(search: crate::config::SearchConfig) -> ToolGateway {
        let dir = std::env::temp_dir().join(format!("exm-sd-{}", crate::types::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(crate::store::Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(crate::registry::LocalRegistry::new(dir.join("agents")).unwrap());
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        ToolGateway::new(&dir, store, registry, events, Default::default()).with_search(search)
    }

    #[test]
    fn 注入门控矩阵() {
        // ready + proactive → 注入
        let gw = gw_with(search_cfg("tavily", "k-1", true));
        assert!(gw.search_ready(), "后端就绪");
        assert!(gw.search_discipline_ready(), "就绪且开启 → 注入");
        // ready + 关闭 → 不注入（用户显式只要被动搜索）
        let gw2 = gw_with(search_cfg("tavily", "k-1", false));
        assert!(gw2.search_ready());
        assert!(!gw2.search_discipline_ready(), "显式关闭 → 不注入");
        // 未配置后端：注入与否取决于浏览器可探测性（browser-search 通路）
        let gw3 = gw_with(search_cfg("", "", true));
        assert!(!gw3.search_ready());
        assert_eq!(
            gw3.search_discipline_ready(),
            gw3.browser_ready(),
            "未配置后端时浏览器可用即注入（浏览器搜索通路）"
        );
        // proactive 默认 true（serde 兼容旧配置）
        let legacy: crate::config::SearchConfig = serde_json::from_str(
            r#"{"provider":"tavily","endpoint":"","apiKey":"k","maxResults":5}"#,
        )
        .unwrap();
        assert!(legacy.proactive, "旧配置缺字段默认开");
        // 浏览器搜索引擎缺省 bing（serde 兼容旧配置）
        let legacy_browser: crate::config::BrowserConfig = serde_json::from_str(
            r#"{"executable":"","headless":true,"timeoutSecs":30,"maxChars":8000}"#,
        )
        .unwrap();
        assert_eq!(
            legacy_browser.search_engine, "bing",
            "旧 browser 配置缺字段默认 bing"
        );
    }
}

/// 浏览器搜索（browser-search）：真实拉起浏览器导航搜索页。
/// 该测试显式配置 Chromium 与联网策略；缺少浏览器是验收失败，不以
/// `browser_ready() == false` 的提前返回冒充执行成功。
#[cfg(test)]
mod browser_search_tests {
    use super::*;

    #[tokio::test]
    async fn 浏览器搜索_返回结果或降级正文() {
        let dir = std::env::temp_dir().join(format!("exm-bs-{}", crate::types::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(crate::store::Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(crate::registry::LocalRegistry::new(dir.join("agents")).unwrap());
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        let executable = crate::browser::find_browser("").expect("浏览器搜索验收需要 Chromium");
        let gw = ToolGateway::new(&dir, store, registry, events, Default::default())
            .with_browser(crate::config::BrowserConfig {
                executable: executable.display().to_string(),
                headless: true,
                timeout_secs: 10,
                sandbox: "unsafe-no-sandbox".into(),
                ..Default::default()
            })
            .with_sandbox(crate::config::SandboxConfig {
                allow_network: true,
                ..Default::default()
            });
        assert!(gw.browser_ready(), "显式 Chromium 配置后浏览器必须可用");
        let r = gw
            .execute_named(
                "a1",
                "s-browser-search",
                &[ToolName::Browser],
                "browser",
                &serde_json::json!({ "op": "search", "query": "rust programming language" }),
            )
            .await;
        // 网络可达：要么结构化结果、要么降级整页正文；两者都算搜索通路工作
        if r.ok {
            let text = r.output;
            assert!(
                text.contains("结果") || text.contains("回退整页正文"),
                "应含结果列表或降级标注: {text}"
            );
            // 结构化结果形态：编号列表 + URL（降级路径另有标注）
            assert!(
                text.contains("https://"),
                "结构化结果应含 URL: {}",
                text.chars().take(200).collect::<String>()
            );
        } else {
            // 无外网环境：导航失败可接受，但错误信息应可理解
            let err = r.error.unwrap_or_default();
            assert!(!err.is_empty(), "失败也要有原因");
            println!("    [browser-search] 网络不可达: {err}");
        }
        let _ = gw
            .execute_named(
                "a1",
                "s-browser-search",
                &[ToolName::Browser],
                "browser",
                &serde_json::json!({ "op": "close" }),
            )
            .await;
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// schedule 工具（assistant-parity T1）：notify_channels/session_title 透传 + 时区回显
mod schedule_tool_tests {
    use super::*;
    use crate::cron::CronStore;
    use crate::store::Store;
    use crate::types::{AgentDefinition, Tier};
    use std::sync::Arc;

    struct SchedRig {
        gw: ToolGateway,
        cron: Arc<CronStore>,
        dir: std::path::PathBuf,
    }

    fn rig(tz: &str) -> SchedRig {
        let dir = std::env::temp_dir().join(format!("exm-sched-{}", crate::types::new_id()));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let store = Arc::new(Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(LocalRegistry::new(dir.join("agents")).unwrap());
        registry
            .create_group(Some("t".into()), "测试组", "")
            .unwrap();
        let _ = registry.upsert_agent(
            "t",
            AgentDefinition {
                name: "orch-1".into(),
                identifier: "orch-1".into(),
                domain: "测试".into(),
                tier: Tier::Orchestrator,
                description: "测试主智能体".into(),
                capabilities: vec![],
                tools: vec![],
                when_to_call: String::new(),
                link: None,
                link_mode: Default::default(),
                max_steps: None,
                dependencies: vec![],
                composable_with: vec![],
                input_schema: Default::default(),
                output_schema: Default::default(),
                prompt_file: String::new(),
                model_hint: None,
                model_routing: None,
            },
            None,
        );
        registry.set_primary("t", "orch-1").unwrap();
        registry.set_active_group("t").unwrap();
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        let cron = Arc::new(CronStore::open(dir.join("data")).unwrap());
        let gw = ToolGateway::new(&dir, store, registry, events, SecurityConfig::default())
            .with_cron(cron.clone())
            .with_cron_timezone(tz.to_string());
        SchedRig { gw, cron, dir }
    }

    async fn exec(gw: &ToolGateway, args: serde_json::Value) -> String {
        let r = gw
            .execute(
                "t",
                "s-sched",
                &[ToolName::Schedule],
                ToolName::Schedule,
                &args,
            )
            .await;
        if r.ok {
            r.output
        } else {
            r.error.unwrap_or_default()
        }
    }

    /// 通道订阅透传：模型建的任务带 notify_channels（此前硬编码空清单断链）
    #[tokio::test]
    async fn 建任务_通道订阅透传() {
        let rig = rig("");
        let out = exec(
            &rig.gw,
            serde_json::json!({
                "op": "create",
                "name": "每日天气",
                "prompt": "查天气并汇报",
                "cron": "0 8 * * *",
                "notify_channels": ["qq:12345", "tg:77"],
            }),
        )
        .await;
        assert!(out.contains("已排程"), "{out}");
        assert!(out.contains("推送通道=qq:12345,tg:77"), "{out}");
        // 落库校验
        let job = rig.cron.list().unwrap().into_iter().next().unwrap();
        assert_eq!(
            job.notify_channels,
            vec!["qq:12345".to_string(), "tg:77".to_string()]
        );
        let _ = std::fs::remove_dir_all(&rig.dir);
    }

    /// 时区回显：配置 Asia/Shanghai 时「每天 8 点」的下次执行渲染为本地 08:00 +08
    #[tokio::test]
    async fn 建任务_时区回显下次执行() {
        let rig = rig("Asia/Shanghai");
        let out = exec(
            &rig.gw,
            serde_json::json!({
                "op": "create",
                "name": "早报",
                "prompt": "早报",
                "cron": "0 8 * * *",
            }),
        )
        .await;
        assert!(out.contains("已排程"), "{out}");
        assert!(out.contains("下次执行="), "回显缺下次执行：{out}");
        assert!(
            out.contains("08:00"),
            "上海 8 点任务应渲染本地 08:00：{out}"
        );
        assert!(!out.contains("T08:00"), "不应是 UTC RFC3339 形态：{out}");
        let _ = std::fs::remove_dir_all(&rig.dir);
    }

    /// 不带新参数的调用 = 旧行为（无推送注记、默认组激活）
    #[tokio::test]
    async fn 建任务_缺省参数保持旧行为() {
        let rig = rig("");
        let out = exec(
            &rig.gw,
            serde_json::json!({
                "op": "create",
                "name": "巡检",
                "prompt": "巡检",
                "cron": "0 9 * * *",
            }),
        )
        .await;
        assert!(out.contains("已排程"), "{out}");
        assert!(!out.contains("推送通道="), "缺省无推送注记：{out}");
        // UTC 语义（空时区）：下次执行回显 RFC3339 Z 结尾
        assert!(out.contains("下次执行="), "{out}");
        let job = rig.cron.list().unwrap().into_iter().next().unwrap();
        assert!(job.notify_channels.is_empty());
        assert!(job.session_title.is_none(), "缺省无会话标题");
        let _ = std::fs::remove_dir_all(&rig.dir);
    }
}

/// speech_reply 工具（assistant-parity T2）：TTS 合成 → 落盘 → outbox voice 登记
mod speech_tool_tests {
    use super::*;
    use crate::store::Store;
    use crate::types::{AgentDefinition, Tier};
    use std::sync::Arc;

    struct SpeechRig {
        gw: ToolGateway,
        dir: std::path::PathBuf,
        session: String,
    }

    fn rig(synth: Option<&[u8]>) -> SpeechRig {
        let dir = std::env::temp_dir().join(format!("exm-speech-{}", crate::types::new_id()));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let store = Arc::new(Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(LocalRegistry::new(dir.join("agents")).unwrap());
        registry
            .create_group(Some("t".into()), "测试组", "")
            .unwrap();
        let _ = registry.upsert_agent(
            "t",
            AgentDefinition {
                name: "orch-1".into(),
                identifier: "orch-1".into(),
                domain: "测试".into(),
                tier: Tier::Orchestrator,
                description: "测试主智能体".into(),
                capabilities: vec![],
                tools: vec![],
                when_to_call: String::new(),
                link: None,
                link_mode: Default::default(),
                max_steps: None,
                dependencies: vec![],
                composable_with: vec![],
                input_schema: Default::default(),
                output_schema: Default::default(),
                prompt_file: String::new(),
                model_hint: None,
                model_routing: None,
            },
            None,
        );
        registry.set_primary("t", "orch-1").unwrap();
        registry.set_active_group("t").unwrap();
        let session = store
            .create_session_in(
                "Synthetic media source",
                "t",
                Some(dir.canonicalize().unwrap().display().to_string()),
            )
            .unwrap()
            .id;
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        let gw = ToolGateway::new(
            &dir,
            store.clone(),
            registry,
            events,
            SecurityConfig::default(),
        );
        if let Some(bytes) = synth {
            let b = bytes.to_vec();
            gw.set_speech_synth(Arc::new(move |_text| {
                let b = b.clone();
                Box::pin(async move { Ok(b) })
            }));
        }
        SpeechRig { gw, dir, session }
    }

    async fn exec(rig: &SpeechRig, args: serde_json::Value) -> ToolResult {
        rig.gw
            .execute(
                "t",
                &rig.session,
                &[ToolName::Speech],
                ToolName::Speech,
                &args,
            )
            .await
    }

    /// 合成成功：mp3 落盘 + outbox 登记 kind=voice（此前全仓库无 voice 生产者）
    #[tokio::test]
    async fn 语音合成_落盘并登记发件箱() {
        let mp3: &[u8] = include_bytes!("../../tests/fixtures/silence.mp3");
        let rig = rig(Some(mp3));
        let r = exec(
            &rig,
            serde_json::json!({ "text": "你好，这是语音回复测试" }),
        )
        .await;
        assert!(r.ok, "合成应成功：{}", r.error.unwrap_or_default());
        assert!(r.output.contains("语音已合成"), "{}", r.output);
        // 落盘校验
        let outbox = rig.dir.join(".exmachina/outbox");
        let files: Vec<_> = std::fs::read_dir(&outbox)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert_eq!(files.len(), 1, "应恰好一个音频文件");
        let written = std::fs::read(files[0].path()).unwrap();
        assert_eq!(written, mp3, "音频字节一致");
        // outbox 登记：voice 类型 + 带预览 caption
        let store = Store::open(rig.dir.join("data")).unwrap();
        let drained = store.outbox_drain(&rig.session).unwrap();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0]["kind"], "voice");
        let caption = drained[0]["caption"].as_str().unwrap();
        assert!(caption.contains("语音回复"), "{caption}");
        let _ = std::fs::remove_dir_all(&rig.dir);
    }

    /// 未装配（无 TTS 能力）：明确错误而非静默失败
    #[tokio::test]
    async fn 未装配_明确报错() {
        let rig = rig(None);
        let r = exec(&rig, serde_json::json!({ "text": "念一下" })).await;
        assert!(!r.ok);
        let e = r.error.unwrap_or_default();
        assert!(e.contains("未装配"), "{e}");
        let _ = std::fs::remove_dir_all(&rig.dir);
    }

    /// 长文本护栏：>600 字符拒绝并引导精炼
    #[tokio::test]
    async fn 长文本_护栏拒绝() {
        let mp3: &[u8] = &[1, 2, 3];
        let rig = rig(Some(mp3));
        let long = "很".repeat(601);
        let r = exec(&rig, serde_json::json!({ "text": long })).await;
        assert!(!r.ok);
        let e = r.error.unwrap_or_default();
        assert!(e.contains("过长"), "{e}");
        let _ = std::fs::remove_dir_all(&rig.dir);
    }

    /// schema 门控：speech_ready=false 不下发（能力未装配不承诺）
    #[test]
    fn schema门控_未装配不下发() {
        let dir = std::env::temp_dir().join(format!("exm-speech-sch-{}", crate::types::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (events, _rx) = tokio::sync::broadcast::channel(8);
        let store = Arc::new(Store::open(&dir).unwrap());
        let registry = Arc::new(LocalRegistry::new(&dir).unwrap());
        let gw = ToolGateway::new(&dir, store, registry, events, SecurityConfig::default());
        assert!(!gw.speech_ready(), "未注入合成器不算就绪");
        let off = ToolGateway::tool_specs(
            &[ToolName::Speech],
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(off.is_empty(), "未装配不下发 speech_reply");
        gw.set_speech_synth(Arc::new(|_t| Box::pin(async { Ok(vec![1u8]) })));
        assert!(gw.speech_ready());
        let on =
            ToolGateway::tool_specs(&[ToolName::Speech], false, false, false, true, false, false);
        assert_eq!(on.len(), 1);
        assert_eq!(on[0].name, "speech_reply");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// fs 圈禁校验（agent-exec-confinement 1.3）：execUser 开启时 filesystem-ops
/// 的路径必须落在 execHome 内。数字 uid + 显式 execHome 构造，不依赖真实用户。
/// 覆盖：界内放行 / 界外拒绝（含穿越） / 约束关闭放行 / 符号链接绕出拒绝。
mod exec_confinement_fs_tests {
    use super::*;
    use crate::store::Store;
    use std::sync::Arc;

    /// 约束开启：数字 uid 911 + execHome = workspace 目录（界内 = workspace 内相对路径）
    fn rig_constrained() -> (ToolGateway, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("exm-confine-{}", crate::types::new_id()));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let store = Arc::new(Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(LocalRegistry::new(dir.join("agents")).unwrap());
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        let security = SecurityConfig {
            exec_user: "911".into(),
            exec_home: dir.display().to_string(),
            ..SecurityConfig::default()
        };
        let gw = ToolGateway::new(&dir, store, registry, events, security);
        (gw, dir)
    }

    /// 约束关闭：execUser 空 = 旧行为
    fn rig_free() -> (ToolGateway, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("exm-free-{}", crate::types::new_id()));
        std::fs::create_dir_all(dir.join("data")).unwrap();
        let store = Arc::new(Store::open(dir.join("data")).unwrap());
        let registry = Arc::new(LocalRegistry::new(dir.join("agents")).unwrap());
        let (events, _rx) = tokio::sync::broadcast::channel(64);
        let gw = ToolGateway::new(&dir, store, registry, events, SecurityConfig::default());
        (gw, dir)
    }

    #[test]
    fn fs圈禁_界内路径放行() {
        let (gw, dir) = rig_constrained();
        // workspace 内相对路径（即 execHome 内）正常解析
        let p = gw.editor_path("notes/a.md").expect("界内应放行");
        assert!(p.ends_with("notes/a.md"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fs圈禁_界外路径拒绝() {
        // execHome 指向 workspace，请求的绝对路径在界外 → 拒绝
        let (gw, dir) = rig_constrained();
        let err = gw
            .resolve_safe("/etc/passwd")
            .expect_err("界外绝对路径应拒绝");
        assert!(err.to_string().contains("越界"), "实际: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fs圈禁_穿越拒绝() {
        let (gw, dir) = rig_constrained();
        let err = gw
            .editor_path("../../../etc/passwd")
            .expect_err("穿越应拒绝");
        assert!(err.to_string().contains("越界"), "实际: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fs圈禁_约束关闭放行() {
        let (gw, dir) = rig_free();
        let p = gw.editor_path("free/a.md").expect("约束关闭应放行");
        assert!(p.ends_with("free/a.md"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn fs圈禁_符号链接绕出拒绝() {
        let (gw, dir) = rig_constrained();
        // 界内建符号链接指向界外目录 → 解析时拒绝（不读取或写入符号链接）
        let outside = std::env::temp_dir().join(format!("exm-out-{}", crate::types::new_id()));
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("escape")).unwrap();
        let err = gw.editor_path("escape/x").expect_err("符号链接应拒绝");
        assert!(err.to_string().contains("符号链接"), "实际: {err}");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
