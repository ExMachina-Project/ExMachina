//! 冒烟测试
//! 覆盖：编成数据契约装载 / DAG 调度并发 / 端到端一次完整任务 / 自由建组（Mock 通道）
//! 编成（个体、链路）是数据：本文件不指向任何具体编制，只校验契约完整性。
//! 串行锁（serial_guard）按设计跨 await 持有——锁住的是整段测试而非某一步。
#![allow(clippy::await_holding_lock)]

use exm_core::config::ExmConfig;
use exm_core::memory::{MemoryDraft, MemoryKind};
use exm_core::types::*;
use exm_core::Core;
use parking_lot::{Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;

/// 测试串行锁：Core 型测试共享仓库工作区（entities/active_group 等运行时文件），并行互踩
static SERIAL: Mutex<()> = Mutex::new(());

fn serial_guard() -> MutexGuard<'static, ()> {
    SERIAL.lock()
}

/// 既有测试用的配置构造（不持有目录守卫——保持原行为）。
///
/// 注意：不要写成 `test_config_guarded().0`——那会让守卫在表达式结束时立即
/// drop，刚建好的编成副本当场被删，所有调用方装载到 0 个个体。
fn test_config() -> ExmConfig {
    let root = std::env::current_dir().unwrap().join("..").join("..");
    // 编成隔离副本：复制 entities/（跳过运行时残留 groups/active_*），测试互不污染仓库工作区
    // 编成根临时目录:entities/ + skills/ 兄弟布局(skills_dir = 编成根父目录下的 skills/)
    let base = std::env::temp_dir().join(format!("exm-fleet-{}", uuid::Uuid::new_v4()));
    let workspace = base.join("project");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut cfg = ExmConfig::load(&workspace);
    let agents_copy = base.join("entities");
    copy_agents_tree(&root.join("entities"), &agents_copy);
    if root.join("skills").is_dir() {
        copy_agents_tree(&root.join("skills"), &base.join("skills"));
    }
    cfg.agents_dir = agents_copy;
    cfg.data_dir = std::env::temp_dir().join(format!("exm-test-{}", uuid::Uuid::new_v4()));
    finish_test_config(cfg)
}

/// 测试临时目录守卫：`Drop` 时整棵移除（断言 panic 也会执行）。
///
/// 夹具往 `std::env::temp_dir()` 建随机目录；各测试自觉清理容易漏，一轮全量
/// 测试就留下数百个目录，`/tmp` 是 tmpfs 时累积会填满并把存储当内存吃。
struct TestDirs(Vec<std::path::PathBuf>);

impl Drop for TestDirs {
    fn drop(&mut self) {
        for dir in &self.0 {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// [`test_config`] / [`test_config_guarded`] 的公共尾部：Mock 通道、密封性、并发上限。
fn finish_test_config(mut cfg: ExmConfig) -> ExmConfig {
    cfg.use_mock = true;
    // 密封性：屏蔽开发机的真实端点/密钥，强制 Mock 通道（README：测试不依赖真实模型与网络）
    cfg.llm.api_key.clear();
    cfg.llm.api_keys.clear();
    cfg.llm.base_url.clear();
    cfg.llm_profiles.clear();
    cfg.active_profile.clear();
    // 审批闸门：旧语义即时拦截（0 = 不等待），等待-回灌闭环由专属用例覆盖
    cfg.security.approval_wait_secs = 0;
    cfg.max_concurrency = 4;
    cfg
}

/// 同 [`test_config`]，但把它建的两个临时目录（编成副本 + 数据目录）交给守卫：
/// 持有返回的 `TestDirs` 到测试结束，离开作用域即清理。新增测试一律用它。
fn test_config_guarded() -> (ExmConfig, TestDirs) {
    let root = std::env::current_dir().unwrap().join("..").join("..");
    let base = std::env::temp_dir().join(format!("exm-fleet-{}", uuid::Uuid::new_v4()));
    let workspace = base.join("project");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut cfg = ExmConfig::load(&workspace);
    let agents_copy = base.join("entities");
    copy_agents_tree(&root.join("entities"), &agents_copy);
    if root.join("skills").is_dir() {
        copy_agents_tree(&root.join("skills"), &base.join("skills"));
    }
    cfg.agents_dir = agents_copy;
    let data_dir = std::env::temp_dir().join(format!("exm-test-{}", uuid::Uuid::new_v4()));
    cfg.data_dir = data_dir.clone();
    (finish_test_config(cfg), TestDirs(vec![base, data_dir]))
}

/// 复制编成树到临时目录（跳过运行时状态文件；groups/ 现含默认组，一并复制）
fn copy_agents_tree(src: &std::path::Path, dst: &std::path::Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap().filter_map(|e| e.ok()) {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == "active_group" || name == "active_single" {
            continue;
        }
        let target = dst.join(&name);
        if entry.path().is_dir() {
            copy_agents_tree(&entry.path(), &target);
        } else {
            let _ = std::fs::copy(entry.path(), &target);
        }
    }
}

#[test]
fn 装载编成_数据契约完整() {
    let _serial = serial_guard();
    let cfg = test_config();
    let core = Core::with_config(cfg.clone()).expect("创建 Core 失败");
    let agents = core.agents();
    assert!(agents.len() >= 10, "编成装载异常：个体数 {}", agents.len());
    let orchestrators = agents
        .iter()
        .filter(|a| matches!(a.tier, Tier::Orchestrator))
        .count();
    assert_eq!(orchestrators, 1, "指挥体应恰好 1 个");

    // 个体契约：职责描述非空、能力标签非空、提示词文件存在
    for a in &agents {
        assert!(
            !a.description.trim().is_empty(),
            "{} 缺少职责描述",
            a.identifier
        );
        assert!(!a.capabilities.is_empty(), "{} 缺少能力标签", a.identifier);
        assert!(
            core.registry().prompt_exists(&a.prompt_file),
            "{} 缺少提示词文件 {}",
            a.identifier,
            a.prompt_file
        );
    }

    // 链路契约：每条 playbook 步骤指向存在的个体，且终点个体存在
    let playbooks = core.playbooks().expect("playbook 装载失败");
    assert!(!playbooks.is_empty(), "至少应装载 1 条链路模板");
    for p in &playbooks {
        assert!(!p.steps.is_empty(), "playbook {} 无步骤", p.id);
        for s in &p.steps {
            assert!(
                core.agent(&s.agent_identifier).is_some(),
                "playbook {} 步骤 {} 指向不存在的个体 {}",
                p.id,
                s.key,
                s.agent_identifier
            );
        }
        assert!(
            core.agent(&p.terminal).is_some(),
            "playbook {} 终点个体 {} 不存在",
            p.id,
            p.terminal
        );
    }

    // 裁决选路：按数据声明可解析出裁决个体（无命中时回退主智能体，永不为空）
    core.registry().arbiter().expect("裁决个体应可解析");

    // 契约校验：SyncReport 缺字段必须被拒
    assert!(exm_core::parse::parse_sync_report("没有 JSON").is_err());
}

#[test]
fn 协议契约_frontmatter完整且可注入() {
    let _serial = serial_guard();
    let cfg = test_config();
    let core = Core::with_config(cfg).expect("创建 Core 失败");
    let protocols = core.registry().load_protocols().expect("协议装载失败");
    assert!(protocols.len() >= 12, "协议装载异常：{}", protocols.len());
    let mut ids = std::collections::HashSet::new();
    for p in &protocols {
        assert!(
            !p.id.trim().is_empty() && !p.name.trim().is_empty(),
            "协议缺少 id/name"
        );
        assert!(ids.insert(p.id.clone()), "协议 id 重复：{}", p.id);
        assert!(!p.body.trim().is_empty(), "协议 {} 正文为空", p.id);
        assert!(
            !p.triggers.is_empty(),
            "协议 {} 未声明触发词（无法参与注入）",
            p.id
        );
    }
}

#[test]
fn 自由建组_自定义集群热切换() {
    let _serial = serial_guard();
    let cfg = test_config();
    let core = Core::with_config(cfg).expect("创建 Core 失败");

    let g = core
        .create_group(
            Some("smoke-style".into()),
            "风格实验组",
            "验证自由建组与热切换",
        )
        .expect("建组失败");
    assert_eq!(g.id, "smoke-style");
    assert!(!g.builtin);

    core.switch_group("smoke-style").expect("切组失败");
    assert!(core.agents().is_empty(), "新组初始应无个体");

    // 定义一个与默认组完全不同风格的主智能体（数据驱动，非代码内置）
    let def: AgentDefinition = serde_json::from_value(serde_json::json!({
        "name": "主笔体",
        "identifier": "chief-writer",
        "domain": "内容域",
        "tier": "unit",
        "description": "内容集群主智能体：统筹选题、写作与校对个体并直接交付",
        "capabilities": ["选题统筹", "内容调度"],
        "tools": ["read", "terminal"],
        "whenToCall": "内容生产类任务"
    }))
    .expect("定义构造失败");
    core.upsert_agent(def, None).expect("创建个体失败");
    core.set_primary("chief-writer").expect("设立主智能体失败");

    // 组感知：指挥体身份随激活组主智能体解析
    assert_eq!(core.orchestrator_id(), "chief-writer");
    assert!(core.agent("chief-writer").is_some());
    assert_eq!(
        core.active_group_meta().unwrap().primary.as_deref(),
        Some("chief-writer")
    );

    // 技能全局共用：切到自定义组后仍装载同一份技能（不做组隔离）
    let skills_in_group = core.skills().expect("技能装载失败");
    assert!(!skills_in_group.is_empty(), "自定义组应能看到全局技能包");

    // 组级记忆：写入归属激活组；组内可见，切回默认组后不可见
    core.memory_remember(MemoryDraft::new(
        MemoryKind::Fact,
        "风格组私有结论",
        "仅 smoke-style 组可见",
    ))
    .expect("组内写入记忆失败");
    let in_group = core.memory_recall("风格组私有结论", Some(5)).unwrap();
    assert!(
        in_group.iter().any(|h| h.entry.title == "风格组私有结论"),
        "组内应检索到本组条目"
    );

    // 切回默认组后身份与记忆范围随之切换
    core.switch_group("exmachina").expect("切回失败");
    assert_ne!(core.orchestrator_id(), "chief-writer");
    let after_back = core.memory_recall("风格组私有结论", Some(5)).unwrap();
    assert!(
        after_back.iter().all(|h| h.entry.title != "风格组私有结论"),
        "切回默认组后不应检索到他组条目"
    );

    core.delete_group("smoke-style").expect("删除组失败");
    assert!(core.list_groups().iter().all(|m| m.id != "smoke-style"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 执行审批_高危命令拦截与批准放行() {
    let _serial = serial_guard();
    let cfg = test_config();
    let core = Core::with_config(cfg).expect("创建 Core 失败");
    let (events, mut rx) = tokio::sync::broadcast::channel(64);
    let sec_off = exm_core::config::SecurityConfig::default();
    let sec_always = exm_core::config::SecurityConfig {
        exec_approval: "always".into(),
        exec_allowlist: vec![],
        auth_key: String::new(),
        ..Default::default()
    };
    // always 模式（无豁免白名单）：所有终端命令都需审批
    let gw = exm_core::tools::ToolGateway::new(
        core.config().workspace_root.clone(),
        core.store.clone(),
        core.registry().clone(),
        events.clone(),
        sec_always,
    );

    // 命令拦截 → 审批单挂起 + 事件通知（样例用高危命令：2026-11 审批经济学
    // 语义升级后无害命令直通，always 档降级为「高危必拦」）
    let blocked = gw
        .execute(
            "coding-agent",
            "ses",
            &[ToolName::Terminal],
            ToolName::Terminal,
            &serde_json::json!({ "command": "git reset --hard blocked-test" }),
        )
        .await;
    assert!(!blocked.ok, "未放行命令应被拦截");
    assert!(
        blocked.error.unwrap_or_default().contains("待人工审批"),
        "拦截信息应含审批提示"
    );
    // 事件流：先 tool.call 再 approval.required（工具执行可视化事件与审批事件并存）
    let mut evt = rx.try_recv().expect("应发出审批事件");
    while evt.kind != "approval.required" {
        evt = rx.try_recv().expect("应发出审批事件");
    }
    assert_eq!(evt.kind, "approval.required");
    assert_eq!(
        evt.session_id, "ses",
        "审批事件应携带会话归属（聊天内联裁决的前提）"
    );

    let pending = core.approval_list(Some("pending"), 10).unwrap();
    assert_eq!(pending.len(), 1, "应产生一张待审批单");
    // git reset 在 DENY 档（破坏性清单）→ 落 [红线] 前缀审批单（分档矩阵语义）
    assert_eq!(
        pending[0].command,
        "[terminal] [红线] git reset --hard blocked-test"
    );

    // 批准 → 系统代执行并记录结果
    let decided = core.approval_decide(&pending[0].id, true).await.unwrap();
    assert!(
        matches!(decided.status.as_str(), "executed" | "failed"),
        "批准后应代执行（平台无该命令时记 failed），实际 {}",
        decided.status
    );
    assert!(decided.result.is_some());

    // 白名单前缀放行：命中豁免前缀的命令跳过闸门，不产生新审批单
    let gw_exempt = exm_core::tools::ToolGateway::new(
        core.config().workspace_root.clone(),
        core.store.clone(),
        core.registry().clone(),
        events.clone(),
        exm_core::config::SecurityConfig {
            exec_approval: "always".into(),
            exec_allowlist: vec!["echo".into()],
            auth_key: String::new(),
            ..Default::default()
        },
    );
    let allowed = gw_exempt
        .execute(
            "coding-agent",
            "ses",
            &[ToolName::Terminal],
            ToolName::Terminal,
            &serde_json::json!({ "command": "echo ok" }),
        )
        .await;
    assert!(allowed.ok, "命中豁免白名单的命令应直接放行");
    assert_eq!(
        core.approval_list(Some("pending"), 10).unwrap().len(),
        0,
        "放行不应产生审批单"
    );

    // off 模式（默认）：不拦截
    let gw_off = exm_core::tools::ToolGateway::new(
        core.config().workspace_root.clone(),
        core.store.clone(),
        core.registry().clone(),
        events.clone(),
        sec_off,
    );
    let free = gw_off
        .execute(
            "coding-agent",
            "ses",
            &[ToolName::Terminal],
            ToolName::Terminal,
            &serde_json::json!({ "command": "echo free" }),
        )
        .await;
    assert!(free.ok, "off 模式不应拦截");

    // risky 模式：echo 非高危 → 直接放行不拦截（闸门语义按风险分级）
    let sec_risky = exm_core::config::SecurityConfig {
        exec_approval: "risky".into(),
        exec_allowlist: vec![],
        auth_key: String::new(),
        ..Default::default()
    };
    let gw_risky = exm_core::tools::ToolGateway::new(
        core.config().workspace_root.clone(),
        core.store.clone(),
        core.registry().clone(),
        events.clone(),
        sec_risky,
    );
    let safe = gw_risky
        .execute(
            "coding-agent",
            "ses",
            &[ToolName::Terminal],
            ToolName::Terminal,
            &serde_json::json!({ "command": "echo safe" }),
        )
        .await;
    assert!(safe.ok, "risky 模式下非高危命令应放行");

    // 已处理审批单不可重复决定
    assert!(core.approval_decide(&pending[0].id, false).await.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 审批决定并发互斥_命令只执行一次() {
    use std::sync::Arc;
    let _serial = serial_guard();
    let mut cfg = test_config();
    cfg.security.exec_approval = "always".into();
    cfg.security.approval_wait_secs = 0;
    let core = Arc::new(Core::with_config(cfg).expect("创建 Core 失败"));
    // 慢命令（执行 ~1.2s）：制造「决定返回前命令仍在跑」的窗口
    let sid = core.create_session("并发审批").unwrap().id;
    let cmd = "sleep 1.2 && echo approval-dup-probe".to_string();
    let ap = exm_core::types::ApprovalRequest {
        id: exm_core::types::new_id()[..8].to_string(),
        session_id: sid.clone(),
        node_id: None,
        agent_id: "e2e".into(),
        command: cmd,
        status: "pending".into(),
        result: None,
        created_at: exm_core::types::now_iso(),
        decided_at: None,
        origin_user: None,
        origin_role: None,
        meta_json: None,
    };
    core.store.add_approval(&ap).unwrap();
    // 两个并发批准（双击场景）：都应成功返回，但只有先到者真的执行了命令
    let c1 = core.clone();
    let c2 = core.clone();
    let id_a = ap.id.clone();
    let id_b = ap.id.clone();
    let (r1, r2) = tokio::join!(
        async move { c1.approval_decide(&id_a, true).await },
        async move { c2.approval_decide(&id_b, true).await },
    );
    let out1 = r1.expect("第一个决定应成功");
    // 第二个：等先到者收束后返回最终单据（先到者代执行语义），不是报错
    let out2 = r2.expect("第二个决定也应返回");
    assert_eq!(out1.status, "executed");
    assert_eq!(
        out2.status, "executed",
        "并发第二击拿到先到者结果: {out2:?}"
    );
    // 互斥生效：第二击拿到的是同一份执行结果（结果文本与决定时间戳一致），
    // 而非两次独立执行
    assert_eq!(
        out1.result, out2.result,
        "并发第二击与先到者返回同一份执行结果"
    );
    assert_eq!(
        out1.decided_at, out2.decided_at,
        "决定时间戳一致（同一次执行）"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 执行审批_等待批准_结果回灌与拒绝短路() {
    use std::sync::Arc;
    let _serial = serial_guard();
    let mut cfg = test_config();
    // 等待窗口开启：拦截后原地等人工决定，批准即代执行并回灌，拒绝即短路
    // （exec_approval 须显式 risky：ambient 配置/默认值为 off，闸门不会触发——依赖环境是脆弱口径）
    cfg.security.exec_approval = "risky".into();
    cfg.security.approval_wait_secs = 8;
    let core = Arc::new(Core::with_config(cfg).expect("创建 Core 失败"));
    let events = core.events.clone();
    let ws_root = core.config().workspace_root.clone();
    let ws_root2 = ws_root.clone();
    let gw = exm_core::tools::ToolGateway::new(
        ws_root2,
        core.store.clone(),
        core.registry().clone(),
        events,
        core.config().security.clone(),
    );

    // ---- 场景一：等待期间批准 → 代执行输出直接回灌 ----
    // 命令向量：echo 在白名单内，子串 "del " 命中 destructive 闸门（risky 语义下高危命令审批）
    let del_cmd = "echo del approval-wait-probe.txt";
    let exec = tokio::spawn({
        let core = core.clone();
        let del_cmd = del_cmd.to_string();
        async move {
            let gw = exm_core::tools::ToolGateway::new(
                core.config().workspace_root.clone(),
                core.store.clone(),
                core.registry().clone(),
                core.events.clone(),
                core.config().security.clone(),
            );
            gw.execute(
                "coding-agent",
                "ses-wait",
                &[ToolName::Terminal],
                ToolName::Terminal,
                &serde_json::json!({ "command": del_cmd }),
            )
            .await
        }
    });
    // 等审批单出现 → 批准（模拟用户在聊天里点「批准」）
    let mut approved: Option<exm_core::types::ApprovalRequest> = None;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let list = core.approval_list(Some("pending"), 10).unwrap();
        if let Some(p) = list.first() {
            approved = Some(core.approval_decide(&p.id, true).await.unwrap());
            break;
        }
    }
    let decided = approved.expect("等待窗口内应出现审批单");
    assert_eq!(decided.status, "executed", "echo 命令应代执行成功");
    let r = exec.await.unwrap();
    assert!(r.ok, "批准后工具结果应转为成功: {:?}", r.error);
    assert!(
        r.output.contains("已被用户批准") && r.output.contains("del"),
        "回灌应含批准说明与原命令: {}",
        r.output
    );

    // ---- 场景二：等待期间拒绝 → 工具结果短路为拒绝说明 ----
    let exec2 = tokio::spawn({
        let core = core.clone();
        async move {
            let gw = exm_core::tools::ToolGateway::new(
                core.config().workspace_root.clone(),
                core.store.clone(),
                core.registry().clone(),
                core.events.clone(),
                core.config().security.clone(),
            );
            gw.execute(
                "coding-agent",
                "ses-wait",
                &[ToolName::Terminal],
                ToolName::Terminal,
                &serde_json::json!({ "command": "echo del approval-deny-probe.txt" }),
            )
            .await
        }
    });
    let mut denied = false;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let list = core.approval_list(Some("pending"), 10).unwrap();
        if let Some(p) = list.first() {
            let d = core.approval_decide(&p.id, false).await.unwrap();
            assert_eq!(d.status, "denied");
            denied = true;
            break;
        }
    }
    assert!(denied, "第二张审批单应出现并被拒绝");
    let r2 = exec2.await.unwrap();
    assert!(!r2.ok, "拒绝后工具应失败");
    assert!(
        r2.error.unwrap_or_default().contains("拒绝"),
        "拒绝原因应回灌模型"
    );

    // ---- 场景三：无人处理 → 超时受阻回流（旧行为） ----
    let t0 = std::time::Instant::now();
    let r3 = gw
        .execute(
            "coding-agent",
            "ses-wait",
            &[ToolName::Terminal],
            ToolName::Terminal,
            &serde_json::json!({ "command": "echo del approval-timeout-probe.txt" }),
        )
        .await;
    assert!(!r3.ok, "超时应受阻");
    assert!(
        r3.error.unwrap_or_default().contains("超时"),
        "超时说明应回灌"
    );
    assert!(
        t0.elapsed() >= Duration::from_secs(7) && t0.elapsed() < Duration::from_secs(20),
        "应等待约 approvalWaitSecs 后返回，实际 {:?}",
        t0.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_agent_target_switch_and_l0_direct() {
    let cfg = test_config();
    let core = Core::with_config(cfg).expect("创建 Core 失败");
    assert!(!core.registry().single_mode(), "默认为组模式");
    let group_agents = core.registry().list().len();

    // 创建单体（不属于任何组）并切换为目标
    let def: AgentDefinition = serde_json::from_value(serde_json::json!({
        "name": "独行者", "identifier": "lone-writer", "domain": "单体",
        "tier": "orchestrator", "description": "独立写作助理", "capabilities": ["独立写作"],
        "tools": ["read", "terminal"]
    }))
    .expect("定义构造失败");
    core.registry()
        .upsert_single(def, None)
        .expect("创建单体失败");
    core.registry()
        .set_active_single(Some("lone-writer"))
        .expect("切换目标失败");

    assert!(core.registry().single_mode());
    assert_eq!(
        core.orchestrator_id(),
        "lone-writer",
        "指挥体身份 = 当前单体"
    );
    assert!(core.registry().units().is_empty(), "单体模式无派发个体");
    let active_list = core.registry().list_active();
    assert!(
        active_list.iter().any(|a| a.identifier == "lone-writer"),
        "当前范围应含目标单体"
    );
    assert!(
        active_list.iter().all(|a| a.identifier != "orchestrator"),
        "单体模式不应混入组编成"
    );
    let scope = core.registry().active_scope();
    assert_eq!(scope, "single:lone-writer");

    // 单体模式对话：模拟通道按单体契约走 L0 直答（无派发节点）
    let session = core.create_session("单体冒烟").expect("建会话失败");
    assert!(session.group_id.starts_with("single:"), "会话归属单体范围");
    core.chat(&session.id, "用一句话介绍你自己")
        .await
        .expect("单体对话失败");
    // L0 直答不产生任务图；消息归属单体（本机）
    assert!(
        core.store.latest_graph(&session.id).unwrap().is_none(),
        "L0 不应有派发任务图"
    );
    let messages = core.store.list_messages(&session.id, 50).unwrap();
    assert!(
        messages
            .iter()
            .any(|m| m.role == MessageRole::Orchestrator
                && m.agent_id.as_deref() == Some("lone-writer")),
        "收束消息应归属智能体"
    );

    // 切回组模式：编成恢复，单体删除
    core.registry().set_active_single(None).expect("切回失败");
    assert!(!core.registry().single_mode());
    assert_eq!(core.registry().list().len(), group_agents);
    assert!(core.registry().remove_single("lone-writer").unwrap());
    assert!(core.registry().single("lone-writer").is_none());

    // 默认智能体（生成器预置）：存在、显示名 Machina；角色设定在 SOUL、行为协议在 PROMPT
    let machina = core.registry().single("machina").expect("默认智能体应预置");
    assert_eq!(machina.name, "Machina");
    let prompt = core
        .registry()
        .load_single_prompt(&machina.prompt_file)
        .unwrap();
    assert!(!prompt.contains("你是"), "PROMPT 不定义角色设定（归 SOUL）");
    let soul = core.registry().single_persona("machina").unwrap();
    assert!(
        soul.contains("理性"),
        "SOUL 应含性格准则（默认与用户定制均满足）"
    );
    // 指挥体不叫 Machina（组指挥体 ≠ 默认智能体）
    let orch = core.agent("orchestrator").expect("指挥体应存在");
    assert_ne!(orch.name, "Machina");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 单体直接循环_工具回灌与过程留痕() {
    let _serial = serial_guard();
    let cfg = test_config();
    let core = Core::with_config(cfg).expect("创建 Core 失败");

    // 单体:带 terminal 工具(直接循环的工具面来源)
    let def: AgentDefinition = serde_json::from_value(serde_json::json!({
        "name": "工具执行体", "identifier": "tool-runner", "domain": "单体",
        "tier": "orchestrator", "description": "工具循环演练", "capabilities": ["工具执行"],
        "tools": ["read", "terminal"]
    }))
    .expect("定义构造失败");
    core.registry()
        .upsert_single(def, None)
        .expect("创建单体失败");
    core.registry()
        .set_active_single(Some("tool-runner"))
        .expect("切换目标失败");
    assert!(core.registry().single_mode());

    // 触发直接工具循环:Mock 第一步产出文本协议工具调用,回灌后第二步收敛
    let session = core.create_session("单体工具循环").expect("建会话失败");
    core.chat(&session.id, "触发工具循环")
        .await
        .expect("直接循环失败");

    // 无任务图(不进规划/派发)
    assert!(
        core.store.latest_graph(&session.id).unwrap().is_none(),
        "直接循环不应有派发任务图"
    );

    // 最终消息归属单体;工具调用轨迹留痕;收敛文本在场
    let messages = core.store.list_messages(&session.id, 50).unwrap();
    let final_msg = messages
        .iter()
        .rev()
        .find(|m| {
            m.role == MessageRole::Orchestrator && m.agent_id.as_deref() == Some("tool-runner")
        })
        .expect("应有单体最终回复");
    assert!(!final_msg.tool_calls.is_empty(), "工具调用轨迹应留痕");
    assert!(
        final_msg
            .steps
            .iter()
            .any(|s| matches!(s, exm_core::round_trace::TraceStep::Tool { .. })),
        "有序步骤应含工具调用（按调用顺序展示的数据源）"
    );
    assert!(
        final_msg
            .tool_calls
            .iter()
            .any(|c| c.tool == "terminal" && c.ok),
        "应记录 terminal 工具调用且执行成功"
    );
    assert!(
        final_msg
            .statements
            .iter()
            .any(|s| s.text.contains("任务完成")),
        "应有工具回灌后收敛的最终文本"
    );

    core.registry().set_active_single(None).expect("切回失败");
    assert!(core.registry().remove_single("tool-runner").unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 经验优化_合成_版本与重置() {
    let _serial = serial_guard();
    let cfg = test_config();
    let core = Core::with_config(cfg).expect("创建 Core 失败");
    // 模拟通道确定性合成：手动触发不要求历史教训
    let a1 = core
        .orchestrator()
        .optimize_agent("scout-agent")
        .await
        .expect("经验要点合成失败");
    assert_eq!(a1.revision, 1);
    assert!(a1.content.starts_with("- "), "要点应为列表形式");
    assert!(a1.lessons_seen == 0, "无教训时计入 0 条");
    // 二次合成：修订号递增，旧版本入历史
    let a2 = core
        .orchestrator()
        .optimize_agent("scout-agent")
        .await
        .unwrap();
    assert_eq!(a2.revision, 2);
    assert_eq!(a2.previous.len(), 1, "旧版本应入历史");
    assert_eq!(a2.previous[0].revision, 1);
    assert!(core
        .registry()
        .load_adaptation("scout-agent")
        .unwrap()
        .is_some());
    // 不存在的个体报错（不会创建任何东西）
    assert!(core
        .orchestrator()
        .optimize_agent("no-such-agent")
        .await
        .is_err());
    // 重置
    assert!(core.registry().reset_adaptation("scout-agent").unwrap());
    assert!(core
        .registry()
        .load_adaptation("scout-agent")
        .unwrap()
        .is_none());
    assert!(!core.registry().reset_adaptation("scout-agent").unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn 端到端_对话到收束全链路() {
    let _serial = serial_guard();
    let cfg = test_config();
    let core = Core::with_config(cfg).expect("创建 Core 失败");
    let session = core.create_session("冒烟").expect("建会话失败");
    let mut rx = core.subscribe();

    let collector = tokio::spawn(async move {
        let mut seen = Vec::new();
        loop {
            match rx.recv().await {
                Ok(evt) => {
                    seen.push(evt.kind.clone());
                    if evt.kind == "run.finished" || evt.kind == "run.error" {
                        break;
                    }
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
        seen
    });

    core.chat(&session.id, "评估 EXMACHINA 项目的架构风险")
        .await
        .expect("任务执行失败");

    let kinds = tokio::time::timeout(Duration::from_secs(10), collector)
        .await
        .expect("事件收集超时")
        .expect("收集任务 panic");

    // 事件流契约
    for expect in [
        "orchestrator.token",
        "graph.updated",
        "dispatch.sent",
        "sync.received",
        "run.finished",
    ] {
        assert!(
            kinds.iter().any(|k| k == expect),
            "缺少事件 {expect}，实际: {kinds:?}"
        );
    }

    // 图与回流
    let graph = core
        .store
        .latest_graph(&session.id)
        .unwrap()
        .expect("任务图缺失");
    assert!(
        graph.nodes.len() >= 4,
        "节点数应 >= 4，实际 {}",
        graph.nodes.len()
    );
    assert!(
        graph.nodes.iter().all(|n| n.status.is_terminal()),
        "存在未终态节点: {:?}",
        graph
            .nodes
            .iter()
            .map(|n| (n.id.clone(), n.status))
            .collect::<Vec<_>>()
    );
    let done = graph
        .nodes
        .iter()
        .filter(|n| n.status == TaskStatus::Done)
        .count();
    assert!(done >= 3, "完成节点应 >= 3，实际 {done}");
    let parallel_roots = graph
        .nodes
        .iter()
        .filter(|n| n.depends_on.is_empty())
        .count();
    assert!(parallel_roots >= 2, "应存在并行根节点");

    // 证据账与三账
    let evidence = core.store.list_evidence(&session.id).unwrap();
    assert!(!evidence.is_empty(), "证据账不应为空");
    let ledger = core.store.ledger_of(&session.id).unwrap();
    assert!(!ledger.task.goal.is_empty(), "任务账应有目标");
    assert!(!ledger.evidence.confirmed.is_empty(), "证据账应有确认项");

    // 收束消息：user / orchestrator 齐备；子个体输出落子会话（个体消息 + 有序步骤）
    let messages = core.store.list_messages(&session.id, 200).unwrap();
    for role in [MessageRole::User, MessageRole::Orchestrator] {
        assert!(
            messages.iter().any(|m| m.role == role),
            "缺少 {role:?} 消息"
        );
    }
    assert!(
        !messages.iter().any(|m| m.role == MessageRole::Unit),
        "个体消息不应留在主会话（应落子会话）"
    );
    let child = core
        .store
        .list_sessions()
        .unwrap()
        .into_iter()
        .find(|s| s.parent_session.as_deref() == Some(session.id.as_str()))
        .expect("派发应创建子会话");
    assert!(
        child.title.starts_with("sub:"),
        "子会话标题应带 sub: 前缀: {}",
        child.title
    );
    let child_messages = core.store.list_messages(&child.id, 50).unwrap();
    assert!(
        child_messages.iter().any(|m| m.role == MessageRole::Unit),
        "子会话应含个体收束消息"
    );
    assert!(
        child_messages.iter().any(|m| !m.steps.is_empty()),
        "子会话消息应带有序过程步骤（思考/工具交错）"
    );
}

/// 独立临时注册表（自带 default 组），不触碰仓库 agents/ 数据
fn temp_registry(tag: &str) -> exm_core::registry::LocalRegistry {
    let dir = std::env::temp_dir().join(format!("exm-reg-test-{}-{tag}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let meta = GroupMeta {
        group_type: Default::default(),
        id: "exmachina".into(),
        name: "测试组".into(),
        description: String::new(),
        primary: None,
        workspace: None,
        model: None,
        model_routing: None,
        capabilities: None,
        self_optimize: None,
        builtin: true,
        created_at: now_iso(),
    };
    std::fs::write(
        dir.join("group.json"),
        serde_json::to_string_pretty(&meta).unwrap(),
    )
    .unwrap();
    exm_core::registry::LocalRegistry::new(&dir).expect("临时注册表创建失败")
}

fn sample_def(identifier: &str) -> AgentDefinition {
    serde_json::from_value(serde_json::json!({
        "name": identifier,
        "identifier": identifier,
        "domain": "公共",
        "tier": "unit",
        "description": "测试个体",
        "capabilities": ["测试"]
    }))
    .expect("定义构造失败")
}

#[test]
fn 默认模型_组与个体解析与持久化() {
    // ---- ModelPool 解析语义 ----
    let mut pool = exm_core::provider::ModelPool::new();
    pool.insert(
        "p-a",
        std::sync::Arc::new(exm_core::provider::MockLlmProvider),
        "model-a",
    );
    pool.insert(
        "p-b",
        std::sync::Arc::new(exm_core::provider::MockLlmProvider),
        "model-b",
    );
    // 档案ID：取该档案的默认模型
    let (prov, model) = pool.resolve("p-a").expect("应命中 p-a");
    assert_eq!(model, "model-a");
    assert!(std::sync::Arc::strong_count(&prov) >= 1);
    // 档案ID/模型名：显式模型覆盖档案默认
    let (_, model) = pool.resolve("p-b/自定义模型").expect("应命中 p-b");
    assert_eq!(model, "自定义模型");
    // 未知档案：回退全局（此处表现为 None）
    assert!(pool.resolve("p-不存在").is_none());

    // ---- 组默认模型：持久化 + 清除 ----
    let reg = temp_registry("group-model");
    let g = reg
        .create_group(Some("model-grp".into()), "模型组", "")
        .expect("建组失败");
    assert!(g.model.is_none());
    reg.set_group_model("model-grp", "p-b/unit-b")
        .expect("设置组模型失败");
    assert_eq!(
        reg.group_meta("model-grp").unwrap().model.as_deref(),
        Some("p-b/unit-b")
    );
    reg.set_group_model("model-grp", "")
        .expect("清除组模型失败");
    assert!(reg.group_meta("model-grp").unwrap().model.is_none());

    // ---- 个体默认模型：单体与组内个体均可设置并持久化 ----
    let def = sample_def("solo-one");
    reg.upsert_single(def, None).expect("创建单体失败");
    reg.set_agent_model("solo-one", "p-a")
        .expect("设置单体模型失败");
    assert_eq!(
        reg.single("solo-one").unwrap().model_hint.as_deref(),
        Some("p-a")
    );

    reg.set_active_group("model-grp").expect("切组失败");
    let member = sample_def("member-one");
    reg.upsert_agent("model-grp", member, None)
        .expect("创建组内个体失败");
    reg.set_agent_model("member-one", "p-b/orch-b")
        .expect("设置个体模型失败");
    assert_eq!(
        reg.agents_in_group("model-grp")
            .iter()
            .find(|a| a.identifier == "member-one")
            .unwrap()
            .model_hint
            .as_deref(),
        Some("p-b/orch-b")
    );
    // 清除 = 跟随组/全局
    reg.set_agent_model("member-one", "")
        .expect("清除个体模型失败");
    assert!(reg
        .agents_in_group("model-grp")
        .iter()
        .find(|a| a.identifier == "member-one")
        .unwrap()
        .model_hint
        .is_none());
    // 不存在的个体必须报错
    assert!(reg.set_agent_model("ghost", "p-a").is_err());

    // ---- 组改名（group-rename）：显示名可改，id/编成不动；内置组同样放行 ----
    let reg = temp_registry("group-rename");
    // temp_registry 的内置组显示名是「测试组」——改名成功即内置组放行的直接证明
    let m = reg
        .rename_group("exmachina", "新组名")
        .expect("内置组改名失败");
    assert_eq!(m.name, "新组名");
    assert_eq!(
        reg.group_meta("exmachina").unwrap().name,
        "新组名",
        "内存态应同步"
    );
    // 落盘校验：重新读 group.json
    let raw =
        std::fs::read_to_string(reg.group_dir("exmachina").unwrap().join("group.json")).unwrap();
    assert!(raw.contains("新组名"), "group.json 应落盘新组名");
    // 空名拒绝
    assert!(reg.rename_group("exmachina", "  ").is_err());
    // 不存在的组 404 语义（Err）
    assert!(reg.rename_group("ghost-grp", "x").is_err());

    // ---- 自我优化开关（group-self-optimize）：内置组编成保护随开关放宽 ----
    let reg = temp_registry("group-self-opt");
    // 默认关：内置组编成被锁
    assert!(!reg.group_meta("exmachina").unwrap().self_optimize_enabled());
    let d1 = sample_def("opt-unit");
    assert!(
        reg.upsert_agent("exmachina", d1, None).is_err(),
        "默认关时内置组应拒绝新增个体"
    );
    // 开启：闸门放宽，增删改放行；关回：重新锁定
    reg.set_group_self_optimize("exmachina", true)
        .expect("开启自我优化失败");
    assert!(reg.group_meta("exmachina").unwrap().self_optimize_enabled());
    let d2 = sample_def("opt-unit");
    reg.upsert_agent("exmachina", d2, None)
        .expect("开关开启后应放行新增个体");
    reg.upsert_agent(
        "exmachina",
        sample_def("opt-unit"),
        Some("更新后的职责".into()),
    )
    .expect("开关开启后应放行修改个体");
    reg.remove_agent("exmachina", "opt-unit")
        .expect("开关开启后应放行删除个体");
    // 落盘校验：开启态已写 group.json
    let raw =
        std::fs::read_to_string(reg.group_dir("exmachina").unwrap().join("group.json")).unwrap();
    assert!(raw.contains("selfOptimize"), "group.json 应落盘开关");
    reg.set_group_self_optimize("exmachina", false)
        .expect("关闭自我优化失败");
    assert!(!reg.group_meta("exmachina").unwrap().self_optimize_enabled());
    assert!(
        reg.upsert_agent("exmachina", sample_def("opt-unit"), None)
            .is_err(),
        "关闭后应重新锁定编成"
    );

    // ---- 组改 id（change_group_id）：目录迁移 + 内存键迁移；激活/占用/非法 id 拒绝 ----
    let reg = temp_registry("group-change-id");
    reg.create_group(Some("old-grp".into()), "迁移组", "")
        .expect("建组失败");
    let member = sample_def("mig-unit");
    reg.upsert_agent("old-grp", member, None)
        .expect("建个体失败");
    reg.change_group_id("old-grp", "new-grp")
        .expect("改 id 失败");
    assert!(reg.group_meta("old-grp").is_none(), "旧 id 应消失");
    let m = reg.group_meta("new-grp").expect("新 id 应存在");
    assert_eq!(m.id, "new-grp");
    assert_eq!(m.name, "迁移组", "显示名不变");
    assert_eq!(reg.agents_in_group("new-grp").len(), 1, "编成应随目录迁移");
    // 编成目录确实改名（prompts/agents 全部随迁）
    assert!(reg.group_dir("new-grp").is_some());
    assert!(reg.group_dir("old-grp").is_none());
    // 同 id 幂等
    reg.change_group_id("new-grp", "new-grp")
        .expect("同 id 应幂等");
    // 目标 id 已占用
    reg.create_group(Some("busy".into()), "占用组", "")
        .expect("建占用组失败");
    assert!(reg.change_group_id("new-grp", "busy").is_err());
    // 非法 id
    assert!(reg.change_group_id("new-grp", "非法 id!").is_err());
    // 旧 id 不存在
    assert!(reg.change_group_id("ghost", "any").is_err());
}

#[test]
fn 模型回退链_展开与冷却() {
    use exm_core::provider::{FailoverState, ModelPool};
    use std::sync::Arc;

    let mut pool = ModelPool::new();
    pool.insert(
        "p-a",
        Arc::new(exm_core::provider::MockLlmProvider),
        "model-a",
    );
    pool.insert(
        "p-b",
        Arc::new(exm_core::provider::MockLlmProvider),
        "model-b",
    );
    pool.insert(
        "p-c",
        Arc::new(exm_core::provider::MockLlmProvider),
        "model-c",
    );
    pool.set_active("p-a");
    pool.set_fallback("p-a", "p-b");
    pool.set_fallback("p-b", "p-c");
    // 成环：c → a 应被截断
    pool.set_fallback("p-c", "p-a");

    let chain = pool.chain("p-a");
    assert_eq!(
        chain,
        vec!["p-a".to_string(), "p-b".to_string(), "p-c".to_string()]
    );
    // 起点即全局档案时不追加重复兜底
    assert_eq!(pool.chain("p-a").len(), 3);
    // entry 取该档案的默认模型
    let (_, m) = pool.entry("p-b").expect("p-b 应存在");
    assert_eq!(m, "model-b");

    // 冷却：cool → cooling；clear → 解除
    let fo = FailoverState::default();
    assert!(!fo.cooling("p-b"));
    fo.cool("p-b", 60);
    assert!(fo.cooling("p-b"));
    fo.clear("p-b");
    assert!(!fo.cooling("p-b"));
    // 短冷却（0 秒）立即过期
    fo.cool("p-c", 0);
    assert!(!fo.cooling("p-c"));
}

#[tokio::test]
async fn 上下文压缩与collect_多轮会话语义() {
    let _serial = serial_guard();
    let cfg = test_config();
    let core = Core::with_config(cfg).expect("创建 Core 失败");

    // 组模式会话:压缩与 collect 语义由规划路径承载(单体走直接工具循环,压缩不适用)
    let s = core.create_session("压缩演练").expect("建会话失败");

    // 灌入 25 条消息（> TRIGGER=20）：12 条 user 旧消息 + 12 条 system 回复 + 1 条新 user
    use exm_core::types::{MessageRole, SpeechTag, Statement};
    for k in 0..12 {
        core.store
            .add_message(
                &s.id,
                MessageRole::User,
                None,
                vec![Statement::new(SpeechTag::要求, format!("旧问题{k}"))],
            )
            .unwrap();
        core.store
            .add_message(
                &s.id,
                MessageRole::System,
                None,
                vec![Statement::report(format!("旧答复{k}"))],
            )
            .unwrap();
    }

    // 触发一轮对话，摘要覆盖六组完整问答，保留剩余六组与当前输入。
    core.chat(&s.id, "用一句话介绍你自己")
        .await
        .expect("对话失败");
    let sess = core.store.get_session(&s.id).unwrap().expect("会话存在");
    assert!(sess.rolling_summary.is_some(), "应生成滚动摘要");
    assert_eq!(
        sess.summary_upto,
        Some(12),
        "摘要仅覆盖六组完整问答，保留窗口前的未配对问题不得被截断"
    );

    // collect：上一轮收束后再连发两条（未跑），第三条触发时应合并三条为一轮目标
    core.store
        .add_message(
            &s.id,
            MessageRole::User,
            None,
            vec![Statement::new(SpeechTag::要求, "补充一".to_string())],
        )
        .unwrap();
    core.store
        .add_message(
            &s.id,
            MessageRole::User,
            None,
            vec![Statement::new(SpeechTag::要求, "补充二".to_string())],
        )
        .unwrap();
    core.chat(&s.id, "现在处理").await.expect("collect 轮失败");
    let ledger = core.store.ledger_of(&s.id).unwrap();
    assert!(
        ledger.task.goal.contains("补充一") && ledger.task.goal.contains("补充二"),
        "collect 应合并排队输入，实际 goal: {:?}",
        ledger.task.goal
    );
}

/// MCP 客户端（http 传输）：测试内起一个最小 JSON-RPC 服务器，走完 configure→refresh→snapshot→call 全链
#[tokio::test]
async fn mcp_客户端_http全链() {
    use exm_core::mcp::{McpRegistry, McpServerConfig};
    use std::collections::HashMap;

    // 最小 MCP 服务器（axum，随机端口）：initialize / tools/list / tools/call
    let app = axum::Router::new().route(
        "/mcp",
        axum::routing::post(async |body: String| {
            let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
            let id = v.get("id").cloned().unwrap_or(serde_json::json!(0));
            let method = v.get("method").and_then(|m| m.as_str()).unwrap_or("");
            let result = match method {
                "initialize" => serde_json::json!({ "protocolVersion": "2025-03-26", "capabilities": { "tools": {} } }),
                "tools/list" => serde_json::json!({ "tools": [{
                    "name": "echo",
                    "description": "回声工具",
                    "inputSchema": { "type": "object", "properties": { "text": { "type": "string" } }, "required": ["text"] },
                }]}),
                "tools/call" => {
                    let text = v.pointer("/params/arguments/text").and_then(|t| t.as_str()).unwrap_or("");
                    serde_json::json!({ "content": [{ "type": "text", "text": format!("回声:{text}") }], "isError": false })
                }
                _ => serde_json::Value::Null,
            };
            axum::Json(serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut cfg = McpServerConfig {
        id: "t".into(),
        transport: "http".into(),
        command: None,
        args: vec![],
        env: HashMap::new(),
        url: Some(format!("http://{addr}/mcp")),
        allowed_agents: vec![],
        enabled: true,
        call_timeout_secs: 60,
    };
    let reg = McpRegistry::shared();
    reg.configure(&[cfg.clone()]);

    let results = reg.refresh_all().await;
    assert!(
        matches!(&results[..], [(id, Ok(n))] if id == "t" && *n == 1),
        "应列出 1 个工具: {results:?}"
    );

    // 快照：个体可见（allowedAgents 空 = 全体）
    let snap = reg.tool_snapshot_for("anyone");
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].name, "mcp:t:echo");

    // 调用：全名 → 回声
    let r = reg
        .call(
            "mcp:t:echo",
            "anyone",
            &serde_json::json!({ "text": "你好" }),
        )
        .await
        .expect("调用失败");
    assert!(r.ok);
    assert_eq!(r.text, "回声:你好");

    // 个体白名单：仅限 scout-agent
    cfg.allowed_agents = vec!["scout-agent".into()];
    reg.configure(&[cfg]);
    let denied = reg
        .call(
            "mcp:t:echo",
            "other-agent",
            &serde_json::json!({ "text": "x" }),
        )
        .await;
    assert!(matches!(denied, Some(r) if !r.ok), "白名单外的个体应被拒绝");
    assert!(reg.tool_snapshot_for("other-agent").is_empty());
    assert_eq!(reg.tool_snapshot_for("scout-agent").len(), 1);
}

/// MCP 调用超时（审计 错误处理 P1-2）：端点收下请求后不回包（模拟僵死）——
/// 调用在 callTimeoutSecs 内返回失败；另一台正常服务器不被拖死（per-server 锁）。
#[tokio::test]
async fn mcp_调用超时_僵死端点不拖死其他服务器() {
    use exm_core::mcp::{McpRegistry, McpServerConfig};
    use std::collections::HashMap;

    // 僵死服务器：initialize / tools/list 正常应答（让握手与清单通过），tools/call 挂起不回
    let stall_app = axum::Router::new().route(
        "/mcp",
        axum::routing::post(async |body: String| {
            let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
            let method = v.get("method").and_then(|m| m.as_str()).unwrap_or("");
            if method == "tools/call" {
                // 僵死：吞掉请求永不响应（挂到测试结束）
                futures_util::future::pending::<()>().await;
            }
            let id = v.get("id").cloned().unwrap_or(serde_json::json!(0));
            let result = match method {
                "initialize" => serde_json::json!({ "protocolVersion": "2025-03-26", "capabilities": { "tools": {} } }),
                "tools/list" => serde_json::json!({ "tools": [{
                    "name": "echo", "description": "回声",
                    "inputSchema": { "type": "object", "properties": { "text": { "type": "string" } } }
                }]}),
                _ => serde_json::Value::Null,
            };
            axum::Json(serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result }))
        }),
    );
    let l1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a1 = l1.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l1, stall_app).await.unwrap() });

    // 正常服务器：echo
    let ok_app = axum::Router::new().route(
        "/mcp",
        axum::routing::post(async |body: String| {
            let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
            let id = v.get("id").cloned().unwrap_or(serde_json::json!(0));
            let method = v.get("method").and_then(|m| m.as_str()).unwrap_or("");
            let result = match method {
                "initialize" => serde_json::json!({ "protocolVersion": "2025-03-26", "capabilities": { "tools": {} } }),
                "tools/list" => serde_json::json!({ "tools": [{
                    "name": "echo", "description": "回声",
                    "inputSchema": { "type": "object", "properties": { "text": { "type": "string" } } }
                }]}),
                "tools/call" => serde_json::json!({ "content": [{ "type": "text", "text": "回声:ok" }], "isError": false }),
                _ => serde_json::Value::Null,
            };
            axum::Json(serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result }))
        }),
    );
    let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a2 = l2.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l2, ok_app).await.unwrap() });

    let mk = |id: &str, addr: std::net::SocketAddr, timeout: u64| McpServerConfig {
        id: id.into(),
        transport: "http".into(),
        url: Some(format!("http://{addr}/mcp")),
        allowed_agents: vec![],
        enabled: true,
        call_timeout_secs: timeout,
        command: None,
        args: vec![],
        env: HashMap::new(),
    };
    let reg = McpRegistry::shared();
    // 僵死端点：1s 超时（测试加速）；正常端点：默认
    reg.configure(&[mk("stall", a1, 1), mk("ok", a2, 60)]);

    // 僵死端点的调用在 ~1s 内失败（而非永久挂死）
    let t0 = std::time::Instant::now();
    let r = reg
        .call("mcp:stall:echo", "a", &serde_json::json!({ "text": "x" }))
        .await
        .expect("应返回结果（失败也返回）");
    assert!(!r.ok, "僵死端点应失败：{}", r.text);
    assert!(r.text.contains("超时"), "失败原因应为超时：{}", r.text);
    assert!(
        t0.elapsed() < std::time::Duration::from_secs(5),
        "超时应及时返回"
    );

    // 正常服务器不被拖死：立即可用
    let r2 = reg
        .call("mcp:ok:echo", "a", &serde_json::json!({ "text": "x" }))
        .await
        .expect("正常服务器调用失败");
    assert!(r2.ok, "正常服务器应成功：{}", r2.text);
    assert_eq!(r2.text, "回声:ok");
}

/// 流绑定并发（竞态 P1-3）：同 chat_key 并发 20 条消息走 ensure_flow_session_atomic，
/// 断言只建 1 个会话且绑定不再互抹（修复前 check-then-act 各建会话→孤儿+后写覆盖）。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn 流绑定_并发同流消息只建一个会话() {
    let dir = std::env::temp_dir().join(format!("exm-flow-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("data")).unwrap();
    let core = exm_core::Core::create(&dir).unwrap();

    // 20 线程并发 ensure（模拟 20 条并发消息各查绑定→建会话→回写）
    let core = std::sync::Arc::new(core);
    let mut handles = Vec::new();
    for i in 0..20 {
        let c = core.clone();
        handles.push(tokio::task::spawn_blocking(move || {
            c.ensure_flow_session_atomic(
                "ch-race",
                "chat-race",
                "exmachina",
                "channel:ch-race:chat-race",
                Some("并发测试群"),
                true,
            )
            .map(|sid| (i, sid))
        }));
    }
    let mut sids = Vec::new();
    for h in handles {
        let (i, sid) = h.await.unwrap().expect("ensure 应成功");
        sids.push((i, sid));
    }
    // 全部拿到同一会话 id（而非各建各的）
    let first = &sids[0].1;
    assert!(
        sids.iter().all(|(_, s)| s == first),
        "并发 ensure 应收敛到同一会话：{sids:?}"
    );
    // 组内 channel:* 会话只有一个（无孤儿）
    let list = core.list_sessions_in_group("exmachina").unwrap();
    let ch_sessions: Vec<_> = list
        .iter()
        .filter(|s| s.title == "channel:ch-race:chat-race")
        .collect();
    assert_eq!(
        ch_sessions.len(),
        1,
        "应只有 1 个会话，实际 {}",
        ch_sessions.len()
    );
    // 绑定稳定（touch 并发不抹 active_session）
    let handles2: Vec<_> = (0..10)
        .map(|i| {
            let c = core.clone();
            tokio::task::spawn_blocking(move || {
                c.touch_flow_message("ch-race", "chat-race", &format!("消息{i}"))
                    .unwrap();
            })
        })
        .collect();
    for h in handles2 {
        h.await.unwrap();
    }
    let bound = core.flow_active_session("ch-race", "chat-race").unwrap();
    assert_eq!(&bound, first, "touch 并发后绑定不变");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// 混合记忆检索：词项无命中时语义兜底；词项命中时语义加成
#[tokio::test]
async fn 混合记忆_语义兜底与加成() {
    use exm_core::memory::{MemoryDraft, MemoryKind, MemoryStore};

    let dir = std::env::temp_dir().join(format!("exm-mem-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let mem = MemoryStore::open(&dir).unwrap();

    // 两条群体记忆：词项完全不含查询词（检验语义兜底）
    let a = mem
        .remember(&MemoryDraft::new(
            MemoryKind::Fact,
            "部署要点".to_string(),
            "生产环境部署前必须跑通全量验收与回滚演练".to_string(),
        ))
        .unwrap();
    let b = mem
        .remember(&MemoryDraft::new(
            MemoryKind::Fact,
            "发布纪律".to_string(),
            "每次发版都要留好回滚路径与灰度开关".to_string(),
        ))
        .unwrap();

    // 定性向量：a 与查询同向，b 近正交
    let qv = vec![1.0f32, 0.0, 0.0];
    mem.set_embedding(&a.id, vec![1.0, 0.0, 0.0]).unwrap();
    mem.set_embedding(&b.id, vec![0.0, 1.0, 0.0]).unwrap();

    // 查询词与两条记忆零词项重叠：纯词项会退化为 recent；带查询向量应语义命中 a
    let hits = mem
        .recall("上线之前需要注意什么仪式感的东西", 5, None, None, Some(&qv))
        .unwrap();
    assert!(!hits.is_empty(), "语义兜底应命中");
    assert_eq!(
        hits[0].entry.id,
        a.id,
        "最相似应为 a（同向向量）: {:?}",
        hits.iter()
            .map(|h| (&h.entry.title, h.score))
            .collect::<Vec<_>>()
    );
    assert!(
        hits[0].reasons.iter().any(|r| r.contains("语义相似")),
        "理由应含语义相似"
    );

    // 词项路径不受影响：查询含「部署」且带向量 → 语义加成仍排第一
    let hits2 = mem.recall("部署 要点", 5, None, None, Some(&qv)).unwrap();
    assert_eq!(hits2[0].entry.id, a.id);
    // 无向量（None）：纯词项也能命中（回归）
    let hits3 = mem.recall("部署 要点", 5, None, None, None).unwrap();
    assert!(!hits3.is_empty() && hits3[0].entry.id == a.id);
}

/// web_fetch 工具 + 图片附件暂存：本地 axum 服务器抓取正文；stash 存取语义
#[tokio::test]
async fn web_fetch工具与图片暂存() {
    use exm_core::types::ToolName;

    // 最小 HTTP 页面服务器（含应被剥离的脚本与样式）
    let app = axum::Router::new().route(
        "/page",
        axum::routing::get(|| async {
            "<html><head><style>body{color:red}</style><script>alert(1)</script></head><body><h1>标题</h1><p>正文内容 甲乙丙</p></body></html>"
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // 规格注册：白名单内含 web_fetch
    let specs = exm_core::tools::ToolGateway::tool_specs(
        &[ToolName::WebFetch],
        false,
        false,
        false,
        false,
        false,
        false,
    );
    assert!(
        specs.iter().any(|s| s.name == "web_fetch"),
        "web_fetch 应在规格中"
    );

    // 工具面（对标主流 agent）：edit / grep / glob 在白名单内即下发
    let full = exm_core::tools::ToolGateway::tool_specs(
        &[
            ToolName::Read,
            ToolName::Edit,
            ToolName::Grep,
            ToolName::Glob,
            ToolName::WebSearch,
        ],
        false,
        false,
        false,
        false,
        false,
        false,
    );
    for name in ["read", "edit", "grep", "glob"] {
        assert!(full.iter().any(|s| s.name == name), "{name} 应下发");
    }
    // 诚实性：搜索后端未配置时 web_search 不得出现在下发的 schema 里
    assert!(
        !full.iter().any(|s| s.name == "web_search"),
        "搜索未配置时不得下发 web_search（不承诺不存在的能力）"
    );
    let with_search = exm_core::tools::ToolGateway::tool_specs(
        &[ToolName::WebSearch],
        true,
        false,
        false,
        false,
        false,
        false,
    );
    assert!(
        with_search.iter().any(|s| s.name == "web_search"),
        "搜索就绪时应下发 web_search"
    );
    // 浏览器同理：探测不到浏览器可执行文件时不下发 browser
    let no_browser = exm_core::tools::ToolGateway::tool_specs(
        &[ToolName::Browser],
        false,
        false,
        false,
        false,
        false,
        false,
    );
    assert!(
        !no_browser.iter().any(|s| s.name == "browser"),
        "无浏览器时不得下发 browser"
    );
    let with_browser = exm_core::tools::ToolGateway::tool_specs(
        &[ToolName::Browser],
        false,
        true,
        false,
        false,
        false,
        false,
    );
    assert!(
        with_browser.iter().any(|s| s.name == "browser"),
        "浏览器就绪时应下发 browser"
    );
    // Computer Use 同理：总开关关闭时不下发 computer（整机输入权须显式交出）
    let no_computer = exm_core::tools::ToolGateway::tool_specs(
        &[ToolName::Computer],
        false,
        false,
        false,
        false,
        false,
        false,
    );
    assert!(
        !no_computer.iter().any(|s| s.name == "computer"),
        "未启用时不得下发 computer"
    );
    let with_computer = exm_core::tools::ToolGateway::tool_specs(
        &[ToolName::Computer],
        false,
        false,
        true,
        false,
        false,
        false,
    );
    assert!(
        with_computer.iter().any(|s| s.name == "computer"),
        "启用后应下发 computer"
    );

    let cfg = {
        let _serial = serial_guard();
        test_config()
    };
    let core = Core::with_config(cfg).expect("创建 Core 失败");
    let tools = exm_core::tools::ToolGateway::new(
        &core.config().workspace_root,
        core.store.clone(),
        core.registry.clone(),
        core.events.clone(),
        core.config().security.clone(),
    );
    let r = tools
        .execute(
            "machina",
            "ses",
            &[ToolName::WebFetch],
            ToolName::WebFetch,
            &serde_json::json!({ "url": format!("http://{addr}/page") }),
        )
        .await;
    assert!(r.ok, "web_fetch 应成功: {:?}", r.error);
    assert!(r.output.contains("正文内容"), "应含正文: {}", r.output);
    assert!(!r.output.contains("alert"), "脚本应被剥离");
    assert!(!r.output.contains("color:red"), "样式应被剥离");

    // 图片暂存：stage → take 取走即清
    exm_core::image_stash::stage("s-img", vec!["data:image/png;base64,AAAA".to_string()]);
    let taken = exm_core::image_stash::take("s-img");
    assert_eq!(taken.len(), 1);
    assert!(exm_core::image_stash::take("s-img").is_empty(), "取走即清");
}

/// memory.md 超限自主压缩：LLM 简略 + 原文归档（工作区文件 / 数据库）
#[tokio::test]
async fn 记忆压缩_超限归档两模式() {
    let _serial = serial_guard();
    let mut cfg = test_config();
    cfg.memory_md_max_chars = 100;
    cfg.memory_enabled = false; // 深层关：归档到工作区文件
    let core = Core::with_config(cfg.clone()).expect("创建 Core 失败");

    let long_md = "记忆条目内容测试。".repeat(60); // ~480 字
    std::fs::create_dir_all(core.config().memory_md_path.parent().unwrap()).unwrap();
    std::fs::write(&core.config().memory_md_path, &long_md).unwrap();

    let (before, after) = core.compact_memory_md().await.expect("压缩失败");
    assert_eq!(before, long_md.chars().count());
    assert!(after < before, "压缩后应变短：{before} -> {after}");
    let compacted = std::fs::read_to_string(&core.config().memory_md_path).unwrap();
    assert!(compacted.contains("已压缩"), "Mock 压缩输出应落盘");
    // 归档文件应包含原文
    let archive = std::fs::read_to_string(
        core.config()
            .memory_md_path
            .with_file_name("memory_archive.md"),
    )
    .unwrap_or_default();
    assert!(archive.contains("记忆条目内容测试"), "原文应归档");

    // 深层开：归档进数据库（digest 条目）
    let mut cfg2 = test_config();
    cfg2.memory_md_max_chars = 100;
    cfg2.memory_enabled = true;
    let core2 = Core::with_config(cfg2).expect("创建 Core 失败");
    let long2 = "深层归档验证。".repeat(60);
    std::fs::create_dir_all(core2.config().memory_md_path.parent().unwrap()).unwrap();
    std::fs::write(&core2.config().memory_md_path, &long2).unwrap();
    core2.compact_memory_md().await.expect("压缩失败");
    let hits = core2
        .memory
        .recall_all("memory.md 归档", 10, None, None)
        .unwrap_or_default();
    assert!(
        hits.iter()
            .any(|h| h.entry.title.contains("memory.md 归档")),
        "归档应进深层记忆"
    );
}

/// 分布式执行节点：工作者（独立 Core，Mock）接入 → 派发远程执行 → 回流收束
#[tokio::test]
async fn 分布式执行_工作者节点全链() {
    use exm_core::remote::{RemoteExecutor, WorkerFrame};
    use futures_util::{SinkExt, StreamExt};
    use std::sync::Arc;

    let _serial = serial_guard();

    // ---- 最小 hub：实现 RemoteExecutor（工作者出站通道 + 回流 oneshot）----
    struct MiniHub {
        out: tokio::sync::Mutex<
            Option<tokio::sync::mpsc::UnboundedSender<axum::extract::ws::Message>>,
        >,
        report_tx: tokio::sync::Mutex<
            Option<tokio::sync::oneshot::Sender<Result<exm_core::types::SyncReport, String>>>,
        >,
    }
    #[async_trait::async_trait]
    impl RemoteExecutor for MiniHub {
        fn accepts(&self, _def: &exm_core::types::AgentDefinition) -> bool {
            true
        }
        async fn execute(
            &self,
            _session_id: &str,
            def: &exm_core::types::AgentDefinition,
            order: &exm_core::types::DispatchOrder,
            _attach_images: bool,
            _on_delta: &(dyn Fn(exm_core::provider::StreamDelta) + Send + Sync),
        ) -> anyhow::Result<exm_core::types::SyncReport> {
            let out = self
                .out
                .lock()
                .await
                .clone()
                .ok_or_else(|| anyhow::anyhow!("无工作者"))?;
            let (tx, rx) = tokio::sync::oneshot::channel();
            *self.report_tx.lock().await = Some(tx);
            let frame = serde_json::to_string(&WorkerFrame::Dispatch {
                did: "d-test".into(),
                def: def.clone(),
                order: order.clone(),
                attach_images: false,
            })?;
            out.send(axum::extract::ws::Message::Text(frame)).ok();
            match rx.await {
                Ok(Ok(r)) => Ok(r),
                Ok(Err(e)) => anyhow::bail!("{e}"),
                Err(_) => anyhow::bail!("工作者断开"),
            }
        }
    }

    let hub = Arc::new(MiniHub {
        out: tokio::sync::Mutex::new(None),
        report_tx: tokio::sync::Mutex::new(None),
    });
    let hub2 = hub.clone();

    // ---- WS 端点（axum）：Hello 注册出站通道；Report/Error 回流 oneshot ----
    let app = axum::Router::new().route(
        "/worker",
        axum::routing::get(move |ws: axum::extract::ws::WebSocketUpgrade| {
            let hub = hub2.clone();
            async move {
                ws.on_upgrade(move |socket| async move {
                    let (sink, mut stream) = socket.split();
                    let (tx, mut rx) =
                        tokio::sync::mpsc::unbounded_channel::<axum::extract::ws::Message>();
                    let mut sink = sink;
                    tokio::spawn(async move {
                        while let Some(m) = rx.recv().await {
                            if sink.send(m).await.is_err() {
                                break;
                            }
                        }
                    });
                    while let Some(Ok(msg)) = stream.next().await {
                        let axum::extract::ws::Message::Text(t) = msg else {
                            continue;
                        };
                        let Ok(frame) = serde_json::from_str::<WorkerFrame>(&t) else {
                            continue;
                        };
                        match frame {
                            WorkerFrame::Hello { .. } => {
                                *hub.out.lock().await = Some(tx.clone());
                            }
                            WorkerFrame::Report { report, .. } => {
                                if let Some(s) = hub.report_tx.lock().await.take() {
                                    let _ = s.send(Ok(report));
                                }
                            }
                            WorkerFrame::Error { message, .. } => {
                                if let Some(s) = hub.report_tx.lock().await.take() {
                                    let _ = s.send(Err(message));
                                }
                            }
                            _ => {}
                        }
                    }
                })
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    // ---- 工作者：独立 Core（Mock）+ WorkerSession 接入 ----
    let worker_cfg = test_config();
    let worker_core = Arc::new(Core::with_config(worker_cfg).expect("工作者 Core 失败"));
    let ws_task = tokio::spawn({
        let url = format!("ws://{addr}/worker");
        let core = worker_core.clone();
        async move { exm_core::remote::WorkerSession::run(&url, "", "w-test", core).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;

    // ---- 中心侧 Core 注入 hub → 全远程链路 ----
    let cfg = test_config();
    let core = Core::with_config(cfg).expect("中心 Core 失败");
    core.set_remote(hub).expect("注入远程执行器失败");
    let s = core.create_session("分布式演练").unwrap();
    core.chat(&s.id, "评估当前项目的架构风险")
        .await
        .expect("分布式任务失败");

    let graph = core.store.latest_graph(&s.id).unwrap().expect("任务图缺失");
    assert!(
        graph.nodes.iter().all(|n| n.status.is_terminal()),
        "节点应全部终态"
    );
    let done = graph
        .nodes
        .iter()
        .filter(|n| n.status == exm_core::types::TaskStatus::Done)
        .count();
    assert!(done >= 3, "远程执行完成节点应 >= 3，实际 {done}");

    ws_task.abort();
}

/// 断点续跑：人工构造中断态图（节点全部 dispatched）→ resume_interrupted → 全终态收束
#[tokio::test]
async fn 断点续跑_中断会话自动收束() {
    let _serial = serial_guard();
    let cfg = test_config();
    let core = Core::with_config(cfg.clone()).expect("创建 Core 失败");
    let s = core.create_session("中断演练").unwrap();

    // 先跑一轮完整任务（Mock），拿到合法图
    core.chat_scoped(
        &s.id,
        "评估当前项目的架构风险",
        exm_core::types::ToolScope::Tools,
    )
    .await
    .expect("首轮失败");
    let g = core.store.latest_graph(&s.id).unwrap().expect("图缺失");
    assert_eq!(
        g.tool_scope,
        Some(exm_core::types::ToolScope::Tools),
        "图应持久化原始工具权限面"
    );
    let done = g
        .nodes
        .iter()
        .filter(|n| n.status == exm_core::types::TaskStatus::Done)
        .count();
    assert!(done >= 3);

    // 构造中断态：保留两个真实终态，其他节点置为 dispatched（模拟进程被杀）。
    // 恢复不得因为重新建模而重跑 Failed/Cancelled 节点。
    let protected = [g.nodes[0].id.clone(), g.nodes[1].id.clone()];
    let uncertain_node = g.nodes[2].clone();
    let side_effect_dir = std::env::temp_dir().join(format!(
        "exm-interrupted-side-effect-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&side_effect_dir).unwrap();
    let _side_effect_cleanup = TestDirs(vec![side_effect_dir.clone()]);
    let side_effect_path = side_effect_dir.join("submitted.txt");
    {
        use exm_core::types::{GraphStatus, TaskStatus};
        let mut g2 = g.clone();
        g2.status = GraphStatus::Executing;
        for (index, n) in g2.nodes.iter_mut().enumerate() {
            if index == 0 {
                n.status = TaskStatus::Failed;
            } else if index == 1 {
                n.status = TaskStatus::Cancelled;
            } else if n.status == TaskStatus::Done {
                n.status = TaskStatus::Dispatched;
            }
        }
        core.store.save_graph(&g2).unwrap();
    }
    // This tool crossed its persisted action boundary but has no receipt.
    // Reopen recovery must hold its exact graph node for verification rather
    // than dispatching it again.
    let action_store = exm_core::fsdb::FsDb::open(core.store.root()).unwrap();
    let action = exm_core::execution_actions::ToolActionRecord {
        id: format!("action-{}", exm_core::types::new_id()),
        session_id: s.id.clone(),
        evidence_session_id: s.id.clone(),
        execution_id: uncertain_node.execution_id.clone().unwrap_or_default(),
        node: Some(exm_core::execution_actions::NodeActionBinding {
            session_id: s.id.clone(),
            execution_id: uncertain_node.execution_id.clone().unwrap_or_default(),
            graph_id: g.id.clone(),
            node_id: uncertain_node.id.clone(),
        }),
        call_id: "fixture-write-call".into(),
        tool: "filesystem".into(),
        effect: exm_core::execution_actions::ActionEffect::MayWrite,
        state: exm_core::execution_actions::ActionState::Started,
        started_at: exm_core::types::now_iso(),
        finished_at: None,
        receipt_recorded_at: None,
        result_ok: None,
        requires_verification: false,
        verification_action: None,
    };
    action_store
        .put(
            "execution_actions",
            &s.id,
            &serde_json::json!({ "session_id": s.id, "records": [action] }),
        )
        .unwrap();
    // The action's started boundary is durable before the external effect.
    // Simulate a crash after the effect but before any receipt can be written.
    std::fs::write(&side_effect_path, "submission-count=1\n").unwrap();

    // 真正重开 Core/store 后再恢复，验证恢复逻辑不依赖旧进程内状态。
    drop(core);
    let reopened = Core::with_config(cfg).expect("重开 Core 失败");
    let resumed = reopened.resume_interrupted().await;
    assert_eq!(resumed, 1, "应恢复 1 个会话");
    let g3 = reopened
        .store
        .latest_graph(&s.id)
        .unwrap()
        .expect("续跑后图缺失");
    assert!(
        g3.nodes.iter().all(|n| n.status.is_terminal()),
        "续跑后应全部终态: {:?}",
        g3.nodes
            .iter()
            .map(|n| (&n.id, n.status))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        g3.nodes
            .iter()
            .find(|n| n.id == protected[0])
            .map(|n| n.status),
        Some(exm_core::types::TaskStatus::Failed),
        "恢复不得重跑原 Failed 节点"
    );
    assert_eq!(
        g3.nodes
            .iter()
            .find(|n| n.id == protected[1])
            .map(|n| n.status),
        Some(exm_core::types::TaskStatus::Cancelled),
        "恢复不得重跑原 Cancelled 节点"
    );
    assert_eq!(
        g3.nodes
            .iter()
            .find(|n| n.id == uncertain_node.id)
            .map(|n| n.status),
        Some(exm_core::types::TaskStatus::Blocked),
        "缺少动作回执的节点必须等待核验，不自动派发"
    );
    let recovered_actions = reopened.store.list_tool_actions(&s.id).unwrap();
    assert_eq!(recovered_actions.len(), 1);
    assert_eq!(
        recovered_actions[0].state,
        exm_core::execution_actions::ActionState::Interrupted
    );
    assert!(recovered_actions[0].requires_verification);
    assert!(recovered_actions[0]
        .verification_action
        .as_deref()
        .unwrap_or_default()
        .contains("不自动重放"));
    assert_eq!(
        std::fs::read_to_string(&side_effect_path).unwrap(),
        "submission-count=1\n",
        "reopen recovery must not repeat an already-observed external effect"
    );
    let done3 = g3
        .nodes
        .iter()
        .filter(|n| n.status == exm_core::types::TaskStatus::Done)
        .count();
    assert!(
        done3 < done,
        "恢复不得把原图所有节点重新伪造为完成：原完成 {done}，恢复后 {done3}"
    );
}

/// 终端超时强杀 + 会话 token 预算闸门
#[tokio::test]
async fn 终端超时与会话预算() {
    use exm_core::tools::execute_shell_command_timed;

    // 挂死命令（长跑）1 秒超时强杀
    let cmd = if cfg!(windows) {
        "ping -n 30 127.0.0.1"
    } else {
        "sleep 30"
    };
    let root = std::env::temp_dir();
    let started = std::time::Instant::now();
    let r = execute_shell_command_timed(&root, cmd, 1).await;
    assert!(!r.ok, "挂死命令应失败");
    assert!(r.error.unwrap_or_default().contains("超时"), "应为超时错误");
    assert!(started.elapsed().as_secs() < 10, "应快速返回而非等满 30s");

    // 预算闸门：预算 1 → 首轮过后即拒绝
    let _serial = serial_guard();
    let mut cfg = test_config();
    cfg.max_session_tokens = 1;
    let core = Core::with_config(cfg).expect("创建 Core 失败");
    let s = core.create_session("预算演练").unwrap();
    core.chat(&s.id, "用一句话介绍你自己")
        .await
        .expect("首轮应放行（预算从 0 起）");
    assert!(core.session_tokens_estimate(&s.id) > 0, "估算应非零");
    let second = core.chat(&s.id, "再来一轮").await;
    assert!(second.is_err(), "超预算应拒绝");
    assert!(
        second.unwrap_err().to_string().contains("预算"),
        "错误应含预算提示"
    );
}

/// 语音转写契约：Mock 通道明确不支持（真实路径走 openai/azure /audio/transcriptions）
#[tokio::test]
async fn 语音转写_通道契约() {
    use exm_core::provider::{LlmProvider, MockLlmProvider};
    let r = MockLlmProvider
        .transcribe("whisper-1", b"RIFF....", "a.webm")
        .await;
    assert!(r.is_err(), "Mock 不支持转写");
    assert!(
        r.unwrap_err().to_string().contains("不支持"),
        "错误应明示不支持"
    );
    // 合成契约同构：Mock 明确不支持
    let s = MockLlmProvider.speak("tts-1", "你好").await;
    assert!(s.is_err() && s.unwrap_err().to_string().contains("不支持"));
}

/// 工具面（对标主流 agent）：edit 精确编辑 / read 行号分页 / grep / glob / 检查点 / 排程，
/// 以及安全边界（路径越界、终端白名单细化与连接符拒绝）
#[tokio::test]
async fn 工具面_编辑检索排程与安全边界() {
    let _serial = serial_guard();
    let mut cfg = test_config();
    // 隔离工作区：工具会真实读写，不能污染仓库
    let tmp = std::env::temp_dir().join(format!("exm-tools-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).unwrap();
    cfg.workspace_root = tmp.clone();
    cfg.data_dir = tmp.join("data");
    cfg.config_path = tmp.join("config.json");
    cfg.memory_md_path = tmp.join("memory.md");
    cfg.webui_dist = tmp.join("webui-dist");
    let core = Core::with_config(cfg).expect("创建 Core 失败");
    let tools = exm_core::tools::ToolGateway::new(
        &core.config().workspace_root,
        core.store.clone(),
        core.registry.clone(),
        core.events.clone(),
        core.config().security.clone(),
    )
    .with_cron(core.cron.clone());

    // --- filesystem write + read（行号 + 分页）---
    let w = tools
        .execute(
            "machina",
            "ses",
                        &[ToolName::Filesystem],
            ToolName::Filesystem,
            &serde_json::json!({ "op": "write", "path": "docs/demo.txt", "content": "第一行\n第二行 标记\n第三行 标记\n" }),
        )
        .await;
    assert!(w.ok, "写入应成功: {:?}", w.error);

    let r = tools
        .execute(
            "machina",
            "ses",
            &[ToolName::Read],
            ToolName::Read,
            &serde_json::json!({ "path": "docs/demo.txt" }),
        )
        .await;
    assert!(r.ok, "读取应成功: {:?}", r.error);
    assert!(r.output.contains("    1→第一行"), "应带行号: {}", r.output);
    assert!(r.output.contains("共 3 行"), "应报总行数: {}", r.output);

    let page = tools
        .execute(
            "machina",
            "ses",
            &[ToolName::Read],
            ToolName::Read,
            &serde_json::json!({ "path": "docs/demo.txt", "offset": 2, "limit": 1 }),
        )
        .await;
    assert!(
        page.output.contains("    2→第二行 标记"),
        "分页应命中第 2 行: {}",
        page.output
    );
    assert!(
        page.output.contains("续读 offset=3"),
        "应提示续读: {}",
        page.output
    );

    // --- edit：唯一命中替换 / 多命中拒绝 / 未命中提示 ---
    let e1 = tools
        .execute(
            "machina",
            "ses",
                        &[ToolName::Edit],
            ToolName::Edit,
            &serde_json::json!({ "path": "docs/demo.txt", "old_string": "第一行", "new_string": "首行（已改）" }),
        )
        .await;
    assert!(e1.ok, "唯一命中应替换成功: {:?}", e1.error);
    let after = std::fs::read_to_string(tmp.join("docs/demo.txt")).unwrap();
    assert!(
        after.contains("首行（已改）") && !after.contains("第一行"),
        "替换结果不符: {after}"
    );

    let e2 = tools
        .execute(
            "machina",
            "ses",
                        &[ToolName::Edit],
            ToolName::Edit,
            &serde_json::json!({ "path": "docs/demo.txt", "old_string": "标记", "new_string": "M" }),
        )
        .await;
    assert!(
        !e2.ok && e2.error.clone().unwrap_or_default().contains("命中"),
        "多命中应拒绝: {:?}",
        e2.error
    );

    let e3 = tools
        .execute(
            "machina",
            "ses",
                        &[ToolName::Edit],
            ToolName::Edit,
            &serde_json::json!({ "path": "docs/demo.txt", "old_string": "不存在的文本", "new_string": "x" }),
        )
        .await;
    assert!(
        !e3.ok && e3.error.clone().unwrap_or_default().contains("未找到"),
        "未命中应明示: {:?}",
        e3.error
    );

    // --- grep / glob ---
    let g = tools
        .execute(
            "machina",
            "ses",
            &[ToolName::Grep],
            ToolName::Grep,
            &serde_json::json!({ "pattern": "首行", "path": "docs" }),
        )
        .await;
    assert!(
        g.ok && g.output.contains("docs/demo.txt:"),
        "grep 应返回 文件:行:内容: {}",
        g.output
    );

    let gl = tools
        .execute(
            "machina",
            "ses",
            &[ToolName::Glob],
            ToolName::Glob,
            &serde_json::json!({ "pattern": "**/*.txt" }),
        )
        .await;
    assert!(
        gl.ok && gl.output.contains("docs/demo.txt"),
        "glob 应列出文件: {}",
        gl.output
    );

    // --- 安全：路径越界（`..` 拼接不得逃逸）---
    let esc = tools
        .execute(
            "machina",
            "ses",
            &[ToolName::Filesystem],
            ToolName::Filesystem,
            &serde_json::json!({ "op": "write", "path": "../escaped.txt", "content": "x" }),
        )
        .await;
    assert!(
        !esc.ok && esc.error.clone().unwrap_or_default().contains("越界"),
        "越界应被拒: {:?}",
        esc.error
    );
    assert!(
        !tmp.parent().unwrap().join("escaped.txt").exists(),
        "越界文件不得被创建"
    );

    // --- 安全：终端白名单细化（子命令）与连接符拒绝 ---
    // 语义更新：未列入的子命令在审批档（risky/always）转人工审批单（批准即代执行），
    // off 档才直接按白名单拒绝——两条路径都「未放行」，副作用都不得产生
    let bad_sub = tools
        .execute(
            "machina",
            "ses",
            &[ToolName::Terminal],
            ToolName::Terminal,
            &serde_json::json!({ "command": "cargo install some-crate" }),
        )
        .await;
    {
        let err = bad_sub.error.clone().unwrap_or_default();
        let approval_mode = tools.is_approval_gated();
        let refused_for_reason = if approval_mode {
            err.contains("审批") || err.contains("白名单")
        } else {
            err.contains("白名单")
        };
        assert!(
            !bad_sub.ok && refused_for_reason,
            "未列入的子命令不得放行（审批档转审批单，off 档白名单拒绝）: {err:?} approval={approval_mode}"
        );
    }

    let chained = tools
        .execute(
            "machina",
            "ses",
            &[ToolName::Terminal],
            ToolName::Terminal,
            &serde_json::json!({ "command": "git status && rm -rf docs" }),
        )
        .await;
    assert!(!chained.ok, "连接符命令应被拒");
    assert!(tmp.join("docs").exists(), "被拒命令不得产生副作用");

    // --- 检查点：写前快照 → 回滚 ---
    let cps = core.list_checkpoints();
    assert!(
        cps.iter()
            .any(|(_, rel, _)| rel.replace('\\', "/") == "docs/demo.txt"),
        "应有该文件的写前快照: {cps:?}"
    );
    core.restore_checkpoint(None, "docs/demo.txt")
        .expect("回滚失败");
    let restored = std::fs::read_to_string(tmp.join("docs/demo.txt")).unwrap();
    assert!(
        restored.contains("第一行"),
        "回滚应恢复原始内容: {restored}"
    );

    // --- 排程工具：AI 自建定时任务（创建 / 列表 / 删除）---
    let s1 = tools
        .execute(
            "machina",
            "ses",
                        &[ToolName::Schedule],
            ToolName::Schedule,
            &serde_json::json!({ "op": "create", "name": "每日巡检", "prompt": "检查未决任务", "cron": "0 9 * * *" }),
        )
        .await;
    assert!(s1.ok, "创建排程应成功: {:?}", s1.error);
    let s2 = tools
        .execute(
            "machina",
            "ses",
            &[ToolName::Schedule],
            ToolName::Schedule,
            &serde_json::json!({ "op": "list" }),
        )
        .await;
    assert!(
        s2.ok && s2.output.contains("每日巡检"),
        "列表应含新任务: {}",
        s2.output
    );
    let job_id = core
        .cron
        .list()
        .unwrap()
        .first()
        .map(|j| j.id.clone())
        .unwrap_or_default();
    let s3 = tools
        .execute(
            "machina",
            "ses",
            &[ToolName::Schedule],
            ToolName::Schedule,
            &serde_json::json!({ "op": "remove", "id": job_id }),
        )
        .await;
    assert!(s3.ok, "删除排程应成功: {:?}", s3.error);
    assert!(core.cron.list().unwrap().is_empty(), "删除后应为空");

    // --- 结果落盘：超阈值输出写文件并回填路径（用大结果集触发：grep 命中数百行）---
    let many: String = (0..600)
        .map(|i| format!("命中行 {i} 用于验证超限结果的落盘引用机制\n"))
        .collect();
    let b = tools
        .execute(
            "machina",
            "ses",
            &[ToolName::Filesystem],
            ToolName::Filesystem,
            &serde_json::json!({ "op": "write", "path": "docs/many.txt", "content": many }),
        )
        .await;
    assert!(b.ok, "写入大文件应成功: {:?}", b.error);
    let gb = tools
        .execute(
            "machina",
            "ses",
            &[ToolName::Grep],
            ToolName::Grep,
            &serde_json::json!({ "pattern": "命中行", "path": "docs", "maxResults": 500 }),
        )
        .await;
    assert!(gb.ok, "大结果 grep 应成功: {:?}", gb.error);
    assert!(
        gb.output.contains("已截断") && gb.output.contains(".exmachina/tool-output/"),
        "超限结果应落盘并回填路径: {}",
        gb.output.chars().take(300).collect::<String>()
    );
}

/// 沙箱执行：环境净化（敏感变量不外泄）+ strict 联网闸门；浏览器工具端到端（无浏览器则跳过）
#[tokio::test]
async fn 沙箱_环境净化与联网闸门_浏览器() {
    let _serial = serial_guard();
    let mut cfg = test_config();
    let tmp = std::env::temp_dir().join(format!("exm-sandbox-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).unwrap();
    cfg.workspace_root = tmp.clone();
    cfg.data_dir = tmp.join("data");
    cfg.config_path = tmp.join("config.json");
    cfg.memory_md_path = tmp.join("memory.md");
    cfg.webui_dist = tmp.join("webui-dist");
    cfg.sandbox.mode = "workspace".into();
    cfg.security.exec_approval = "off".into();
    let core = Core::with_config(cfg.clone()).expect("创建 Core 失败");

    // 故意注入一个敏感变量：沙箱化子进程不得看到它
    std::env::set_var("EXM_TEST_SECRET", "leak-me-if-visible");
    let tools = exm_core::tools::ToolGateway::new(
        &core.config().workspace_root,
        core.store.clone(),
        core.registry.clone(),
        core.events.clone(),
        core.config().security.clone(),
    )
    .with_sandbox(core.config().sandbox.clone());

    #[cfg(target_os = "windows")]
    let probe = "echo %EXM_TEST_SECRET%";
    #[cfg(not(target_os = "windows"))]
    let probe = "echo $EXM_TEST_SECRET";
    let r = tools
        .execute(
            "machina",
            "ses",
            &[ToolName::Terminal],
            ToolName::Terminal,
            &serde_json::json!({ "command": probe }),
        )
        .await;
    assert!(r.ok, "白名单内命令应执行: {:?}", r.error);
    assert!(
        !r.output.contains("leak-me-if-visible"),
        "沙箱应净化敏感环境变量，实际输出: {}",
        r.output
    );

    // Windows 作业对象：句柄可建可挂（自检），且设了资源上限也不妨碍普通命令
    #[cfg(target_os = "windows")]
    {
        assert!(
            exm_core::tools::windows_job_available(),
            "应能创建作业对象并把子进程收进作业（沙箱加固自检）"
        );
        let mut lim_cfg = cfg.clone();
        lim_cfg.sandbox.memory_mb = 512;
        lim_cfg.sandbox.max_processes = 8;
        let core3 = Core::with_config(lim_cfg).expect("创建 Core 失败");
        let lim_tools = exm_core::tools::ToolGateway::new(
            &core3.config().workspace_root,
            core3.store.clone(),
            core3.registry.clone(),
            core3.events.clone(),
            core3.config().security.clone(),
        )
        .with_sandbox(core3.config().sandbox.clone());
        let r2 = lim_tools
            .execute(
                "machina",
                "ses",
                &[ToolName::Terminal],
                ToolName::Terminal,
                &serde_json::json!({ "command": "echo job-ok" }),
            )
            .await;
        assert!(
            r2.ok && r2.output.contains("job-ok"),
            "512MB 内存 + 8 进程上限不应妨碍普通命令: {:?}",
            r2.error
        );
    }
    #[cfg(not(target_os = "windows"))]
    eprintln!("[skip] 非 Windows 平台：作业对象用例跳过（Linux/macOS 由 ulimit + bwrap 负责）");

    // strict：联网类命令（git fetch）走审批闸门；本地命令不受影响
    let mut strict_cfg = cfg.clone();
    strict_cfg.sandbox.mode = "strict".into();
    strict_cfg.sandbox.allow_network = false;
    let core2 = Core::with_config(strict_cfg).expect("创建 Core 失败");
    let strict_tools = exm_core::tools::ToolGateway::new(
        &core2.config().workspace_root,
        core2.store.clone(),
        core2.registry.clone(),
        core2.events.clone(),
        core2.config().security.clone(),
    )
    .with_sandbox(core2.config().sandbox.clone());
    let net = strict_tools
        .execute(
            "machina",
            "ses",
            &[ToolName::Terminal],
            ToolName::Terminal,
            &serde_json::json!({ "command": "git fetch" }),
        )
        .await;
    assert!(!net.ok, "strict 下联网命令应被拦截");
    let net_msg = net.error.clone().unwrap_or_default();
    assert!(
        net_msg.contains("审批") || net_msg.contains("拦截"),
        "应给出审批提示: {net_msg}"
    );
    let local = strict_tools
        .execute(
            "machina",
            "ses",
            &[ToolName::Terminal],
            ToolName::Terminal,
            &serde_json::json!({ "command": "echo local-ok" }),
        )
        .await;
    assert!(
        local.ok && local.output.contains("local-ok"),
        "strict 下本地命令应放行: {:?}",
        local.error
    );

    // 浏览器工具：探测不到浏览器则跳过（按诚实性原则，此时该工具也不会下发给模型）
    if !tools.browser_ready() {
        eprintln!("[skip] 未探测到 Chrome/Chromium，跳过浏览器用例");
        return;
    }
    let app = axum::Router::new().route(
        "/page",
        axum::routing::get(|| async {
            "<html><head><title>浏览器用例</title></head><body>\
             <h1>动态正文</h1><div id=\"box\">初始</div>\
             <script>document.getElementById('box').textContent = '脚本已执行';</script>\
             </body></html>"
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let browser_session = core
        .create_session_for_target_in(
            "Synthetic browser source",
            &core.active_group(),
            Some(core.config().workspace_root.to_string_lossy().into_owned()),
        )
        .unwrap();
    let open = tools
        .execute(
            "machina",
            &browser_session.id,
            &[ToolName::Browser],
            ToolName::Browser,
            &serde_json::json!({ "op": "open", "url": format!("http://{addr}/page") }),
        )
        .await;
    assert!(open.ok, "browser open 应成功: {:?}", open.error);
    assert!(
        open.output.contains("动态正文"),
        "应取到渲染后正文: {}",
        open.output
    );
    assert!(
        open.output.contains("脚本已执行"),
        "JS 渲染结果应可见（证明是真实浏览器）: {}",
        open.output
    );

    let shot = tools
        .execute(
            "machina",
            &browser_session.id,
            &[ToolName::Browser],
            ToolName::Browser,
            &serde_json::json!({ "op": "screenshot", "name": "smoke-page" }),
        )
        .await;
    assert!(shot.ok, "截图应成功: {:?}", shot.error);
    assert_eq!(
        shot.images.len(),
        1,
        "browser screenshot must be an image artifact"
    );
    let screenshot_data_url = tools
        .read_image_data_url(&shot.images[0])
        .expect("real browser screenshot must convert to a validated data URL");
    assert!(
        screenshot_data_url.starts_with("data:image/png;base64,")
            && screenshot_data_url.len() > 100,
        "screenshot should return actual PNG bytes, not only an artifact path"
    );
    assert!(
        tmp.join(".exmachina")
            .join("screenshots")
            .join("smoke-page.png")
            .is_file(),
        "截图应落盘: {}",
        shot.output
    );
    let closed = tools
        .execute(
            "machina",
            "ses",
            &[ToolName::Browser],
            ToolName::Browser,
            &serde_json::json!({ "op": "close" }),
        )
        .await;
    assert!(closed.ok, "close 应成功");
}

#[tokio::test]
async fn 自定义工具_http与命令模板() {
    let _serial = serial_guard();
    let mut cfg = test_config();
    let tmp = std::env::temp_dir().join(format!("exm-custom-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).unwrap();
    cfg.workspace_root = tmp.clone();
    cfg.data_dir = tmp.join("data");
    cfg.config_path = tmp.join("config.json");
    cfg.memory_md_path = tmp.join("memory.md");
    cfg.webui_dist = tmp.join("webui-dist");
    cfg.security.exec_approval = "off".into();
    cfg.sandbox.mode = "workspace".into();

    // 本地 HTTP 服务：GET 回显 query、POST 回显 body 字段
    let app = axum::Router::new()
        .route(
            "/now",
            axum::routing::get(
                |axum::extract::RawQuery(q): axum::extract::RawQuery| async move {
                    format!("q={}", q.unwrap_or_default())
                },
            ),
        )
        .route(
            "/echo",
            axum::routing::post(|axum::Json(b): axum::Json<serde_json::Value>| async move {
                format!(
                    "name={}",
                    b.get("name").and_then(|v| v.as_str()).unwrap_or("")
                )
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    cfg.tools.custom = vec![
        // GET + query 插值（对全部个体可见）
        exm_core::config::CustomTool {
            name: "weather".into(),
            description: "查天气".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "city": { "type": "string" } },
                "required": ["city"]
            }),
            kind: "http".into(),
            target: format!("http://{addr}/now?city={{city}}"),
            method: "GET".into(),
            headers: Default::default(),
            response_max_chars: None,
            response_select: None,
            agents: vec![],
        },
        // POST + JSON body
        exm_core::config::CustomTool {
            name: "greet".into(),
            description: String::new(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "name": { "type": "string" } },
                "required": ["name"]
            }),
            kind: "http".into(),
            target: format!("http://{addr}/echo"),
            method: "POST".into(),
            headers: Default::default(),
            response_max_chars: None,
            response_select: None,
            agents: vec![],
        },
        // shell 模板（仅 machina 可见）
        exm_core::config::CustomTool {
            name: "shout".into(),
            description: "喊话".into(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": { "word": { "type": "string" } },
                "required": ["word"]
            }),
            kind: "shell".into(),
            target: "echo hi-{word}".into(),
            method: String::new(),
            headers: Default::default(),
            response_max_chars: None,
            response_select: None,
            agents: vec!["machina".into()],
        },
        // 对 machina 不可见
        exm_core::config::CustomTool {
            name: "other-tool".into(),
            description: String::new(),
            parameters: serde_json::json!({ "type": "object", "properties": {} }),
            kind: "http".into(),
            target: "http://127.0.0.1:1/x".into(),
            method: "GET".into(),
            headers: Default::default(),
            response_max_chars: None,
            response_select: None,
            agents: vec!["someone-else".into()],
        },
    ];
    let core = Core::with_config(cfg.clone()).expect("创建 Core 失败");
    let tools = exm_core::tools::ToolGateway::new(
        &core.config().workspace_root,
        core.store.clone(),
        core.registry.clone(),
        core.events.clone(),
        core.config().security.clone(),
    )
    .with_sandbox(core.config().sandbox.clone())
    .with_custom_tools(core.config().tools.custom.clone());

    // schema 下发按 agents 可见性过滤
    let specs = tools.custom_specs_for("machina");
    let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
    assert!(
        names.contains(&"weather") && names.contains(&"shout"),
        "可见自定义工具应下发: {names:?}"
    );
    assert!(
        !names.contains(&"other-tool"),
        "agents 未包含的个体不应看到该工具"
    );
    assert!(
        specs
            .iter()
            .all(|s| s.name != "weather" || s.parameters.get("required").is_some()),
        "参数 schema 应随工具下发"
    );

    // GET：query 插值 + URL 编码
    let r = tools
        .execute_named(
            "machina",
            "ses",
            &[],
            "weather",
            &serde_json::json!({ "city": "shanghai" }),
        )
        .await;
    assert!(r.ok, "http 工具应成功: {:?}", r.error);
    assert!(
        r.output.contains("city=shanghai"),
        "query 应带上实参: {}",
        r.output
    );

    // POST：实参作为 JSON body
    let r = tools
        .execute_named(
            "machina",
            "ses",
            &[],
            "greet",
            &serde_json::json!({ "name": "exm" }),
        )
        .await;
    assert!(
        r.ok && r.output.contains("name=exm"),
        "POST body 应带实参: {:?} {}",
        r.error,
        r.output
    );

    // shell：模板插值（Windows cmd 对简单实参可能剥/留引号，归一后断言）
    let r = tools
        .execute_named(
            "machina",
            "ses",
            &[],
            "shout",
            &serde_json::json!({ "word": "X" }),
        )
        .await;
    assert!(
        r.ok && r.output.replace(['"', '\\'], "").contains("hi-X"),
        "shell 模板应插值: {:?} {}",
        r.error,
        r.output
    );

    // 可见性：agents 未包含 → 拒绝
    let r = tools
        .execute_named("machina", "ses", &[], "other-tool", &serde_json::json!({}))
        .await;
    assert!(
        !r.ok
            && r.error
                .clone()
                .unwrap_or_default()
                .contains("未对本个体开放"),
        "不可见工具应拒绝: {:?}",
        r.error
    );

    // 注入面：shell 实参带元字符 → 拒绝
    let r = tools
        .execute_named(
            "machina",
            "ses",
            &[],
            "shout",
            &serde_json::json!({ "word": "a&whoami" }),
        )
        .await;
    assert!(
        !r.ok && r.error.clone().unwrap_or_default().contains("不允许的字符"),
        "危险实参应拒绝: {:?}",
        r.error
    );

    // 未知工具
    let r = tools
        .execute_named(
            "machina",
            "ses",
            &[],
            "no-such-tool",
            &serde_json::json!({}),
        )
        .await;
    assert!(
        !r.ok && r.error.clone().unwrap_or_default().contains("未知工具"),
        "未知工具应报错: {:?}",
        r.error
    );
}

/// 工具面声明（agent-tool-surface）：声明白名单裁剪（声明外调用明确拒绝）
/// 与未声明全量（空 tools = 全量默认，零回归）两向口径。
#[tokio::test]
async fn 工具面声明_白名单裁剪与未声明全量() {
    use exm_core::types::ToolName;

    let _serial = serial_guard();
    let mut cfg = test_config();
    let tmp = std::env::temp_dir().join(format!("exm-surface-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).unwrap();
    cfg.workspace_root = tmp.clone();
    cfg.data_dir = tmp.join("data");
    cfg.config_path = tmp.join("config.json");
    cfg.memory_md_path = tmp.join("memory.md");
    cfg.webui_dist = tmp.join("webui-dist");
    let core = Core::with_config(cfg).expect("创建 Core 失败");
    let tools = exm_core::tools::ToolGateway::new(
        &core.config().workspace_root,
        core.store.clone(),
        core.registry.clone(),
        core.events.clone(),
        core.config().security.clone(),
    );

    // --- 声明外不可达：allowlist 只给 read，terminal 调用必须明确拒绝 ---
    let denied = tools
        .execute(
            "machina",
            "ses",
            &[ToolName::Read],
            ToolName::Terminal,
            &serde_json::json!({ "command": "echo hi" }),
        )
        .await;
    assert!(!denied.ok, "白名单外调用应失败");
    let denied_err = denied.error.unwrap_or_default();
    assert!(
        denied_err.contains("白名单"),
        "拒绝信息应明确指出白名单口径: {denied_err:?}"
    );

    // schema 下发同样只含声明工具
    let specs = exm_core::tools::ToolGateway::tool_specs(
        &[ToolName::Read],
        false,
        false,
        false,
        false,
        false,
        false,
    );
    assert!(specs.iter().all(|s| s.name == "read"), "schema 只应含 read");
    assert_eq!(specs.len(), 1);

    // --- 未声明 = 全量：registry 加载时空 tools 补全集 ---
    let singles = core.registry().list_singles();
    // test_config 的注册表来自真实 entities 目录（machina 显式声明了 11 个）——
    // 全量默认在 upsert 路径验证：新建个体不带 tools，落库后应为全集
    let _ = singles; // （真实 entities 都带显式清单，此处不断言）
    let new_def = exm_core::types::AgentDefinition {
        name: "面测个体".into(),
        identifier: "surface-probe".into(),
        domain: "测试".into(),
        tier: exm_core::types::Tier::Unit,
        description: "工具面默认全量验证".into(),
        tools: vec![], // 未声明
        when_to_call: String::new(),
        prompt_file: "surface-probe.md".into(),
        capabilities: vec![],
        dependencies: vec![],
        composable_with: vec![],
        input_schema: Default::default(),
        output_schema: Default::default(),
        link: None,
        link_mode: Default::default(),
        max_steps: None,
        model_hint: None,
        model_routing: None,
    };
    core.registry()
        .upsert_single(new_def, None)
        .expect("新建个体失败");
    let stored = core
        .registry()
        .single("surface-probe")
        .expect("应能查到新建个体");
    assert_eq!(
        stored.tools.len(),
        ToolName::full_set().len(),
        "未声明 tools 的个体应落库为全量默认"
    );
    assert!(stored.tools.contains(&ToolName::Terminal));
    assert!(stored.tools.contains(&ToolName::Git));
}

#[tokio::test]
async fn 自主行动_eval通过开会被拒时保守回落() {
    // 9.2 Eval→act 链路：mock 替身对 Eval 提示词固定产出 act:false（user 文本
    // 「执行一次自评。」不含「值得做」标记）——断言拒绝路径：不开会、空转递增、
    // 事件落库；再断言周期判定（退避期内 tick 直接跳过，窗口外再评）。
    let _serial = serial_guard();
    let mut cfg = test_config();
    cfg.experiments.auto_agent = true;
    cfg.automation.auto_agent_interval_minutes = 10;
    cfg.automation.auto_agent_backoff_max = 3;
    let core = std::sync::Arc::new(exm_core::Core::with_config(cfg).expect("创建 Core 失败"));

    // tick 1（last=0 首评直评）：Eval act:false → 不触发行动
    let r1 = core.auto_agent_tick(10_000).await;
    assert!(r1.is_none(), "Eval 拒绝时不应触发行动");

    // tick 2（退避期内：10 分钟基础间隔 × 空转 1 → 10 分钟窗口内）：跳过
    let r2 = core.auto_agent_tick(10_001).await;
    assert!(r2.is_none(), "退避期内应跳过");

    // tick 3（窗口外）：再次自评（仍是 act:false，但周期判定应放行完成一次评估）
    let r3 = core.auto_agent_tick(10_060).await;
    assert!(r3.is_none(), "Eval 仍拒绝");

    // 事件落库核查：auto.eval 至少两条（tick1/tick3）。
    // Envelope.payload 内嵌 CoreEvent（kind/sessionId/payload）——按内嵌 kind 过滤
    let evts = core.store.list_events("").unwrap_or_default();
    let evals: Vec<_> = evts
        .iter()
        .filter(|e| e["payload"]["type"] == "auto.eval")
        .collect();
    assert!(
        evals.len() >= 2,
        "应有至少两条 auto.eval 事件（实际 {}）",
        evals.len()
    );
    assert!(evals
        .iter()
        .all(|e| e["payload"]["payload"]["ok"] == true && e["payload"]["payload"]["act"] == false));
}

#[tokio::test]
async fn 自主行动_eval通过_开会执行并落act事件() {
    // 9.2 Eval→act 通过路径：拨动 mock 一次性开关 → Eval 产出 act:true →
    // 开自主会话执行（落普通会话可审计）→ auto.eval(act:true) 与 auto.act(done) 落库
    let _serial = serial_guard();
    let mut cfg = test_config();
    cfg.experiments.auto_agent = true;
    cfg.automation.auto_agent_interval_minutes = 10;
    let core = std::sync::Arc::new(exm_core::Core::with_config(cfg).expect("创建 Core 失败"));

    exm_core::provider::MOCK_EVAL_ACT_ONCE.store(true, std::sync::atomic::Ordering::SeqCst);
    let acted = core.auto_agent_tick(20_000).await;
    let (task, _why) = acted.expect("Eval 通过应触发行动");
    assert!(!task.is_empty(), "任务目标非空");

    // 自主会话已创建（标题 auto-agent: 前缀）
    let sessions = core.list_sessions_admin().unwrap_or_default();
    assert!(
        sessions.iter().any(|s| s.title.starts_with("auto-agent:")),
        "应存在 auto-agent 会话（实际标题：{:?}）",
        sessions
            .iter()
            .map(|s| s.title.as_str())
            .take(3)
            .collect::<Vec<_>>()
    );

    // auto.eval(act:true) 落全局（session 空）；auto.act 落行动会话自己的事件流
    let global_evts = core.store.list_events("").unwrap_or_default();
    assert!(
        global_evts
            .iter()
            .any(|e| e["payload"]["type"] == "auto.eval" && e["payload"]["payload"]["act"] == true),
        "应落 auto.eval(act:true) 事件"
    );
    let auto_sid = sessions
        .iter()
        .find(|s| s.title.starts_with("auto-agent:"))
        .map(|s| s.id.clone())
        .expect("auto-agent 会话应存在");
    let sess_evts = core.store.list_events(&auto_sid).unwrap_or_default();
    assert!(
        sess_evts
            .iter()
            .any(|e| e["payload"]["type"] == "auto.act"
                && e["payload"]["payload"]["status"] == "done"),
        "行动会话应落 auto.act(done) 事件"
    );
}

#[tokio::test]
async fn 自主记忆摘要_达标归纳与去重() {
    // 9.1 autoMemoryDigest：达标会话归纳落记忆（kind=digest、来源指向会话）；
    // 未达标配额跳过；同会话二次归纳命中内容哈希去重（不新建条目）。
    let _serial = serial_guard();
    let mut cfg = test_config();
    cfg.automation.memory_digest_min_turns = 5;
    let core = std::sync::Arc::new(exm_core::Core::with_config(cfg).expect("创建 Core 失败"));

    use exm_core::types::{MessageRole, SpeechTag, Statement};
    // 会话 A：6 条消息（≥5 达标）
    let a = core.create_session("摘要达标").expect("建会话失败");
    for k in 0..3 {
        core.store
            .add_message(
                &a.id,
                MessageRole::User,
                None,
                vec![Statement::new(
                    SpeechTag::要求,
                    format!("问题{k}：部署配置怎么改"),
                )],
            )
            .unwrap();
        core.store
            .add_message(
                &a.id,
                MessageRole::System,
                None,
                vec![Statement::report(format!("答复{k}：见部署文档"))],
            )
            .unwrap();
    }
    // 会话 B：2 条（未达标）
    let b = core.create_session("太短不摘要").expect("建会话失败");
    core.store
        .add_message(
            &b.id,
            MessageRole::User,
            None,
            vec![Statement::new(SpeechTag::要求, "短")],
        )
        .unwrap();

    let none = core.memory_digest_session(&b.id).await;
    assert!(none.is_none(), "未达标会话应跳过");

    let first = core.memory_digest_session(&a.id).await;
    assert!(first.is_some(), "达标会话应产出摘要");
    // 二次归纳：mock 输出确定性相同 → 内容哈希命中 → 去重（不新建）
    let second = core.memory_digest_session(&a.id).await;
    assert!(second.is_some());

    // 记忆库断言：存在 kind=digest 且 sessionId 指向会话 A 的条目；且同内容只一条
    let entries = core
        .memory
        .list(Some(exm_core::memory::MemoryKind::Digest), 50)
        .unwrap_or_default();
    let a_digests: Vec<_> = entries
        .iter()
        .filter(|e| e.session_id.as_deref() == Some(a.id.as_str()))
        .collect();
    assert_eq!(
        a_digests.len(),
        1,
        "同内容二次归纳应去重为一条（实际 {}）",
        a_digests.len()
    );
    assert!(a_digests[0].body.contains("E2E 会话主题归纳"));
}

// ---------------- 记忆注入带版本（capability-parity 6.5） ----------------
// spec「注入前相关性和预算」：注入结果 MUST 标注来源和版本；
// spec「用户撤销学习」：删除状态在后续会话生效。
// 这两点此前只有实现、没有证据——这里经真实派发链路截获 DispatchOrder 来证明。

/// 截获派发单的假执行器：不跑模型，只把 order 的 inputs 存下来并回一份空报告。
struct CapturingExecutor {
    orders: std::sync::Mutex<Vec<DispatchOrder>>,
}

#[async_trait::async_trait]
impl exm_core::remote::RemoteExecutor for CapturingExecutor {
    fn accepts(&self, _def: &AgentDefinition) -> bool {
        true
    }
    async fn execute(
        &self,
        _session_id: &str,
        def: &AgentDefinition,
        order: &DispatchOrder,
        _attach_images: bool,
        _on_delta: &(dyn Fn(exm_core::provider::StreamDelta) + Send + Sync),
    ) -> anyhow::Result<SyncReport> {
        self.orders.lock().unwrap().push(order.clone());
        // 只填契约必填字段；其余走 serde default——缺字段会让这里直接失败，而非静默
        let report = serde_json::from_value(serde_json::json!({
            "sourceAgent": def.identifier,
            "taskNodeId": order.task_node_id,
            "status": "done",
            "statements": [],
            "summary": "captured",
            "nextSuggestion": {},
        }))?;
        Ok(report)
    }
}

/// 跑一次对话并返回所有派发单里 kind == "memory" 的 inputs。
async fn memory_inputs_of_run(core: &Core) -> Vec<DispatchInput> {
    let exec = std::sync::Arc::new(CapturingExecutor {
        orders: std::sync::Mutex::new(Vec::new()),
    });
    core.set_remote(exec.clone()).expect("注入截获执行器失败");
    let s = core
        .create_session_for_target_in(
            "记忆注入带版本",
            &core.active_group(),
            Some(core.config().workspace_root.to_string_lossy().into_owned()),
        )
        .unwrap();
    core.chat(&s.id, "评估当前项目的架构风险并给出建议")
        .await
        .expect("任务执行失败");
    let orders = exec.orders.lock().unwrap().clone();
    assert!(!orders.is_empty(), "应有派发发生");
    for order in &orders {
        let mut seen = std::collections::BTreeSet::new();
        for reference in order
            .inputs
            .iter()
            .filter(|input| input.kind == "memory")
            .flat_map(|input| input.ref_id.split(';'))
        {
            assert!(
                !reference.is_empty() && seen.insert(reference),
                "同一派发节点的记忆来源不得重复或为空，节点 {}，引用 {reference}",
                order.task_node_id
            );
        }
    }
    orders
        .into_iter()
        .flat_map(|o| o.inputs.into_iter())
        .filter(|i| i.kind == "memory")
        .collect()
}

#[tokio::test]
async fn 记忆注入_标注来源与版本_且撤销后不再注入() {
    let _serial = serial_guard();
    let (mut cfg, _dirs) = test_config_guarded();
    cfg.memory_enabled = true;
    let core = Core::with_config(cfg).expect("创建 Core 失败");
    let session = core
        .create_session_for_target_in(
            "播种",
            &core.active_group(),
            Some(core.config().workspace_root.to_string_lossy().into_owned()),
        )
        .unwrap();
    let project =
        exm_core::memory::graph::project_key(session.workspace.as_deref().unwrap()).unwrap();
    let namespace = core.memory_group_for_session(&session.id);

    // 首个被派发的节点是 S1「背景补齐」(context-agent)；检索词取自智能体名/标识 + 节点标题，
    // 所以记忆正文要含节点标题里的词才能稳定命中（词法倒排，不依赖 embedding）。
    let lesson = core
        .memory_remember(
            MemoryDraft::new(
                MemoryKind::Lesson,
                "背景补齐先列依赖",
                "背景补齐时先列出依赖与约束，再补外部资料。",
            )
            .importance(0.9)
            .group(&namespace)
            .project(&project),
        )
        .unwrap();
    let v1 = lesson.version_label();
    assert_eq!(v1, 1);

    // ---- 命中：注入标注来源与版本 ----
    // ref_id 是多次命中以「;」拼接的审计串（memory:<id>#v<N>），按段比对——
    // 库里可能有别的测试/运行沉淀的记忆同时命中，不能假设只有一条。
    fn refs_of(inputs: &[DispatchInput]) -> Vec<String> {
        inputs
            .iter()
            .flat_map(|i| i.ref_id.split(';').map(str::to_string))
            .collect()
    }
    let inputs = memory_inputs_of_run(&core).await;
    let want = format!("memory:{}#v{v1}", lesson.id);
    assert!(
        refs_of(&inputs).contains(&want),
        "记忆应被注入派发单且 ref_id 形如 memory:<id>#v<版本>，期望 {want}；实际：{:?}",
        refs_of(&inputs)
    );
    let hit = inputs
        .iter()
        .find(|i| i.ref_id.contains(&want))
        .unwrap_or_else(|| panic!("ref_id 含 {want} 的 input 应存在"));
    let sources: Vec<serde_json::Value> = hit
        .summary
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    assert!(
        sources.iter().any(|source| source["kind"] == "source"
            && source["id"] == lesson.id
            && source["version"] == v1),
        "注入文本标注来源与版本：{}",
        hit.summary
    );
    assert!(
        hit.summary.contains("背景补齐时先列出依赖与约束"),
        "注入文本带记忆正文：{}",
        hit.summary
    );

    // ---- 改一版：注入跟着指向新版本 ----
    let updated = core
        .memory_update(
            &lesson.id,
            None,
            Some("背景补齐时先列依赖，再核对约束边界。"),
            None,
            None,
        )
        .unwrap()
        .expect("条目应存在");
    let v2 = updated.version_label();
    assert_eq!(v2, 2, "更新产生新版本");
    let inputs = memory_inputs_of_run(&core).await;
    let refs = refs_of(&inputs);
    let mine = format!("memory:{}#", lesson.id);
    let injected: Vec<&str> = refs
        .iter()
        .filter(|r| r.starts_with(&mine))
        .map(String::as_str)
        .collect();
    let current = format!("memory:{}#v{v2}", lesson.id);
    assert!(
        !injected.is_empty() && injected.iter().all(|reference| *reference == current),
        "每个命中该条目的派发节点都必须只读当前 v{v2}，单节点去重由截获助手核对：{refs:?}"
    );

    // ---- 撤销学习：回滚到 v1 → 注入内容是旧版 ----
    let rolled = core.memory_rollback(&lesson.id, v1, "user-1").unwrap();
    let v3 = rolled.version_label();
    assert_eq!(v3, 3, "回滚产生新版本行");
    let inputs = memory_inputs_of_run(&core).await;
    let refs = refs_of(&inputs);
    assert!(
        refs.contains(&format!("memory:{}#v{v3}", lesson.id)),
        "回滚后注入指向新版本行 v{v3}：{refs:?}"
    );
    let hit = inputs
        .iter()
        .find(|i| i.ref_id.contains(&format!("memory:{}#v{v3}", lesson.id)))
        .unwrap_or_else(|| panic!("回滚后记忆仍应注入：{refs:?}"));
    assert!(
        hit.summary.contains("先列出依赖与约束，再补外部资料"),
        "回滚后注入的是旧版内容：{}",
        hit.summary
    );

    // ---- 删除状态在后续会话生效：遗忘后不再注入 ----
    core.memory_forget(&lesson.id).unwrap();
    // 对照组：同时写入一条不会被遗忘的记忆——遗忘后它仍应注入，证明召回路径是活的，
    // 「目标条目消失」是遗忘生效，而不是这一轮恰好没有召回。
    let control = core
        .memory_remember(
            MemoryDraft::new(
                MemoryKind::Fact,
                "背景补齐对照组",
                "背景补齐的对照记忆：不应受别的条目遗忘影响。",
            )
            .group(&namespace)
            .project(&project),
        )
        .unwrap();
    let inputs = memory_inputs_of_run(&core).await;
    let refs = refs_of(&inputs);
    assert!(
        refs.contains(&format!(
            "memory:{}#v{}",
            control.id,
            control.version_label()
        )),
        "对照组记忆应正常注入：{refs:?}"
    );
    assert!(
        !refs.iter().any(|r| r.starts_with(&mine)),
        "已遗忘的记忆不得再注入：{refs:?}"
    );
    drop(session);
}
