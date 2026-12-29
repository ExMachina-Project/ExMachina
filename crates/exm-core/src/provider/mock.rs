//! provider 域分文件（自 provider.rs 按职责拆出，纯搬移零行为变更）。

use super::*;
/// 未配置端点/密钥的模型档案：调用即返回可执行的配置指引。
///
/// 产品行为：**不做任何静默降级**——没有模型就没有回答，并明确指出去哪里配置。
pub struct UnconfiguredProvider {
    /// 展示给用户的档案标识（如「全局通道」或档案 id）
    pub label: String,
}

impl UnconfiguredProvider {
    pub fn new(label: impl Into<String>) -> Self {
        UnconfiguredProvider {
            label: label.into(),
        }
    }

    fn hint(&self) -> String {
        format!(
            "模型通道未配置（{}）：请在「提供商」页填写端点与 API Key，\
             或执行 `exm model add <id> --base-url <url> --api-key <key> --orch-model <m> --unit-model <m>` 后 `exm model use <id>`。",
            self.label
        )
    }
}

#[async_trait]
impl LlmProvider for UnconfiguredProvider {
    fn name(&self) -> &'static str {
        "unconfigured"
    }

    async fn chat(&self, _req: ChatRequest) -> anyhow::Result<ChatResponse> {
        anyhow::bail!("{}", self.hint())
    }

    async fn stream(
        &self,
        _req: ChatRequest,
        _tx: UnboundedSender<StreamDelta>,
    ) -> anyhow::Result<ChatResponse> {
        anyhow::bail!("{}", self.hint())
    }

    async fn embed(&self, _model: &str, _texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        anyhow::bail!("{}", self.hint())
    }

    async fn transcribe(
        &self,
        _model: &str,
        _audio: &[u8],
        _filename: &str,
    ) -> anyhow::Result<String> {
        anyhow::bail!("{}", self.hint())
    }

    async fn speak(&self, _model: &str, _text: &str) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("{}", self.hint())
    }
}

// ---------------------------------------------------------------- 测试替身（确定性）

/// 测试替身：计划/子个体/收束等请求各自产出合法契约产物，供单测与端到端验收使用。
///
/// 仅在测试代码或显式设置 `EXM_LLM_MOCK=1`（联调流程时）启用；产品运行时不参与推理。
pub struct MockLlmProvider;

/// Eval→act 通过路径开关（仅测试）：置位后下一次 Auto Agent Eval 产出
/// act:true（一次性，用毕复位）——auto_agent_tick 的 user 文本固定，无法用
/// 输入标记驱动；通过路径由测试显式拨动此开关断言全链路。
pub static MOCK_EVAL_ACT_ONCE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// goal 自动继续注入开关（capability-parity 4.2 测试面，仅测试启用）：
/// - `MOCK_GOAL_ROUND_ERROR`：置位后下一次推进轮请求直接失败（驱动 error 收束）；
/// - `MOCK_GOAL_ROUND_HANG`：置位后下一次推进轮请求挂起 8s（驱动 time limit 收束）；
///
/// 用毕复位（一次性）。
pub static MOCK_GOAL_ROUND_ERROR: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
pub static MOCK_GOAL_ROUND_HANG: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Queue-batch cancellation test barrier: a matching mock task pauses once so a
/// test can stop the second queued item while its model request is in flight.
pub static MOCK_QUEUE_ROUND_HANG_ONCE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
pub static MOCK_QUEUE_ROUND_PAUSED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

struct MockQueuePauseReset;

impl Drop for MockQueuePauseReset {
    fn drop(&mut self) {
        MOCK_QUEUE_ROUND_PAUSED.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// 请求内容探测器（capability-parity 6.3 测试面，仅测试启用）：测试在
/// [`mock_probe_scope`] 里跑轮次，Mock 在每次 chat/stream 里累计「含各标记的请求
/// 消息数」，`fut` 结束后 scope 把计数表交还给测试。
///
/// **必须认领请求，而不能只按标记/句柄区分**：同进程内多个测试并行、各自跑 Core，
/// 共用这一个全局替身；不同测试的请求里会出现同一段固定文本（如 Mock 压缩器的
/// 固定摘要输出）。只按句柄区分「读取」是不够的——任何一个测试的请求都会给所有
/// 登记了该标记的探针计数，「禁用后不出现」的断言就会被邻居的请求顶成「出现」
/// （实测：单独运行通过、三测并行 6/6 失败）。
///
/// 认领靠 `scope`：该测试独有、且出现在它每个请求里的片段（放进智能体名称/提示词，
/// 会进入系统提示）。只有同时含作用域片段的请求才计数。这里**不能**用 task-local
/// 沿 await 链传递：`call_llm` 里的 provider 调用是 `tokio::spawn` 出去的，task-local
/// 不跨 spawn。
///
/// 轮次 future 必须装箱：`core.chat` 的状态机约 40KB，async 块默认按值捕获、整个
/// 复制进自己的状态机（实测套一层 40KB → 122KB），多层包装后测试 future 超过
/// 测试线程 2MB 栈，一进 poll 就溢出。装箱后各层只移动一个指针。
///
/// 「只增不减」避免「最后一次请求」式快照被一轮里的多次调用冲掉；整域取走即注销，
/// 不长期增长。
///
/// 未登记的标记不在返回的表里——所以每个用它的测试都必须先有一条「启用时全部在场」
/// 的基线断言，否则标记/作用域写错会让「禁用后不出现」空洞地通过。
type ProbeTable = std::collections::HashMap<String, u32>;

struct MockProbe {
    /// 认领条件：请求的任一条消息含此片段
    scope: String,
    markers: ProbeTable,
    /// 各标记在**单条消息里**的最大出现次数（整域最大值，按键）。默认计数只回答
    /// 「含标记的消息数」，数不出同一条消息里的重复——而「同一段被注入两遍」正是
    /// 重复发生的一类缺陷（上下文段按字符预算装填，重复等于预算翻倍）。
    /// `mock_probe_scope_repeat` 把它交还给调用方；只应对「每份内容里只应出现一次」
    /// 的标记断言 `== 1`（按标记分别记录：同一域里其它标记天然重复不影响判断）。
    /// 从未出现的标记不在表里。
    max_repeat: ProbeTable,
}

static MOCK_PROBES: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<usize, MockProbe>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

static MOCK_PROBE_NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// 取走并注销探测域 `domain`：(标记 → 含该标记的请求消息数, 标记 → 单条消息里的最大出现次数)。
fn probe_take(domain: usize) -> (ProbeTable, ProbeTable) {
    MOCK_PROBES
        .lock()
        .remove(&domain)
        .map(|p| (p.markers, p.max_repeat))
        .unwrap_or_default()
}

/// `fut` panic 展开时注销当前探测域（正常返回时由 [`mock_probe_scope`] 注销并交出
/// 结果），不把本测试的域遗留在全局表里。
struct DomainOnUnwind(usize);

impl Drop for DomainOnUnwind {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let _ = probe_take(self.0);
        }
    }
}

/// 在一个新的探测域里执行 `fut`，登记 `markers`（初始命中数 0）；`fut` 结束后返回
/// (各标记的命中数, `fut` 的输出)。只有**含 `scope` 片段**的模型请求才会被计数——
/// 调用方保证 `scope` 是本测试独有、且出现在它每个请求里的片段（见类型注释）。
/// `fut` 内不要并发跑多个轮次（计数是整域合计的）。
pub async fn mock_probe_scope<F: std::future::Future>(
    scope: &str,
    markers: &[&str],
    fut: F,
) -> (ProbeTable, F::Output) {
    let (table, _max_repeat, out) = mock_probe_scope_repeat(scope, markers, fut).await;
    (table, out)
}

/// 同 [`mock_probe_scope`]，另外返回「各标记在单条消息里的最大出现次数」。
///
/// 用途是守住「每份内容在一个请求里只注入一次」：对按设计每份内容里只出现一次的
/// 片段（如上下文文件里的唯一标记）断言最大出现次数 `== 1`。默认计数只回答「含标记
/// 的消息数」，同一条消息里出现两遍也只记 1——数不出重复注入。按标记分别记录，
/// 所以同一域里天然重复的其它标记不影响判断；从未出现的标记不在重复度表里。
pub async fn mock_probe_scope_repeat<F: std::future::Future>(
    scope: &str,
    markers: &[&str],
    fut: F,
) -> (ProbeTable, ProbeTable, F::Output) {
    let domain = MOCK_PROBE_NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) as usize;
    {
        let mut probes = MOCK_PROBES.lock();
        assert!(
            probes.values().all(|p| p.scope != scope),
            "探测作用域重复登记：{scope}——作用域必须是测试内唯一的"
        );
        probes.insert(
            domain,
            MockProbe {
                scope: scope.to_string(),
                markers: markers
                    .iter()
                    .map(|m| (m.to_string(), 0))
                    .collect::<ProbeTable>(),
                max_repeat: ProbeTable::default(),
            },
        );
    }
    // 轮次 future 很大（`core.chat` 约 40KB 的状态机），而每个 async 块默认按值
    // 捕获它、把它整个复制进自己的状态机——三层包装下来测试 future 就超过测试
    // 线程的 2MB 栈（实测栈溢出）。装箱后各层只移动一个指针。
    let mut fut = Box::pin(fut);
    let out = async {
        let _guard = DomainOnUnwind(domain);
        fut.as_mut().await
    }
    .await;
    let (table, max_repeat) = probe_take(domain);
    (table, max_repeat, out)
}

fn probe_scan(req: &ChatRequest) {
    // 压缩器请求不是「注入」：它的输入天然带旧摘要（增量压缩的「已有摘要：」段），
    // 计入会让「摘要是否注入」的观测失真——只观测面向推理的请求。
    if req
        .messages
        .first()
        .is_some_and(|m| m.content.contains(crate::compaction::COMPACTER_SYSTEM))
    {
        return;
    }
    let mut probes = MOCK_PROBES.lock();
    for p in probes.values_mut() {
        // 认领：不是本探测域的请求（别的测试的 Core）不计数
        if !req
            .messages
            .iter()
            .any(|m| m.content.contains(p.scope.as_str()))
        {
            continue;
        }
        for m in &req.messages {
            for (marker, hits) in p.markers.iter_mut() {
                if m.content.contains(marker.as_str()) {
                    *hits += 1;
                    // 重复度：单条消息里的非重叠出现次数，各标记分别取整域最大值
                    let n = m.content.split(marker.as_str()).count() as u32 - 1;
                    let max = p.max_repeat.entry(marker.clone()).or_insert(0);
                    if n > *max {
                        *max = n;
                    }
                }
            }
        }
    }
}

/// 推进轮注入（4.2 测试面）：当前任务输入以「goal 自动继续轮」纪律头开头时
/// 按开关注入失败/挂起（一次性，用毕复位）。chat/stream 共用。按「用户任务
/// 输入段」识别当前轮（历史注入的规划请求里，历史文本不带该精确序列）。
async fn goal_round_inject(req: &ChatRequest) -> anyhow::Result<()> {
    let is_queue_pause = req
        .messages
        .iter()
        .any(|message| message.content.contains("mock-queue-batch-pause"));
    let is_goal_round = req.messages.iter().any(|m| {
        m.content
            .contains("用户任务输入：## 工作法（goal 自动继续轮）")
            || m.content.starts_with("## 工作法（goal 自动继续轮）")
    });
    if !is_goal_round && !is_queue_pause {
        return Ok(());
    }
    if is_queue_pause && MOCK_QUEUE_ROUND_HANG_ONCE.swap(false, std::sync::atomic::Ordering::SeqCst)
    {
        MOCK_QUEUE_ROUND_PAUSED.store(true, std::sync::atomic::Ordering::SeqCst);
        let _reset = MockQueuePauseReset;
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
    if MOCK_GOAL_ROUND_ERROR.swap(false, std::sync::atomic::Ordering::SeqCst) {
        anyhow::bail!("mock 注入：goal 推进轮失败（网络异常）");
    }
    if MOCK_GOAL_ROUND_HANG.swap(false, std::sync::atomic::Ordering::SeqCst) {
        tokio::time::sleep(std::time::Duration::from_secs(8)).await;
    }
    Ok(())
}

/// 确定性伪嵌入（Mock 通道）：64 维，token 哈希累加后归一——同义文本向量稳定相近
fn mock_embedding(text: &str) -> Vec<f32> {
    let mut v = vec![0f32; 64];
    let chars: Vec<char> = text.chars().collect();
    for i in 0..chars.len() {
        let gram: String = if i + 1 < chars.len() {
            chars[i..i + 2].iter().collect()
        } else {
            chars[i].to_string()
        };
        let h: u32 = gram.bytes().fold(2166136261u32, |a, b| {
            a.wrapping_mul(16777619).wrapping_add(b as u32)
        });
        v[(h as usize) % 64] += 1.0;
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
    v.iter().map(|x| x / norm).collect()
}

#[async_trait]
impl LlmProvider for MockLlmProvider {
    fn name(&self) -> &'static str {
        "mock"
    }

    async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
        // goal 自动继续注入（4.2 测试面）：error 直接失败 / hang 挂起 8s
        // （respond 是同步纯函数，注入在 async 方法里做；推进轮的纪律头拼在
        // user 文本里，按内容标记识别）
        goal_round_inject(&req).await?;
        probe_scan(&req);
        Ok(ChatResponse {
            content: respond(&req),
            reasoning: String::new(),
            prompt_tokens: 100,
            completion_tokens: 200,
            tool_calls: Vec::new(),
        })
    }

    async fn embed(&self, _model: &str, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| mock_embedding(t)).collect())
    }

    // 宿主 Mock 保留既有中文能力缺口契约，不依赖共享 provider trait 的默认文案。
    async fn transcribe(
        &self,
        _model: &str,
        _audio: &[u8],
        _filename: &str,
    ) -> anyhow::Result<String> {
        anyhow::bail!("该通道不支持语音转写")
    }

    async fn speak(&self, _model: &str, _text: &str) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("该通道不支持语音合成")
    }

    async fn stream(
        &self,
        req: ChatRequest,
        tx: UnboundedSender<StreamDelta>,
    ) -> anyhow::Result<ChatResponse> {
        goal_round_inject(&req).await?;
        probe_scan(&req);
        let content = respond(&req);
        // 思维链分轨：先流一段确定性思考（与真实推理模型同形状：思考 → 正文），
        // 让过程轨迹（有序步骤）在 Mock 联调/验收环境同样有数据可走。
        let _ = tx.send(StreamDelta::Thinking(
            "（模拟思维链）先读契约与上下文，再产出确定性结果。".to_string(),
        ));
        // 按字符边界切块（每块 ≈48 字节）：此前按字节切，边界落在多字节字符中间时
        // from_utf8_lossy 会把残字替换成 U+FFFD——中文模拟输出满屏「���」。
        for piece in char_chunks(&content, 48) {
            let _ = tx.send(StreamDelta::Text(piece));
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        Ok(ChatResponse {
            content,
            reasoning: String::new(),
            prompt_tokens: 100,
            completion_tokens: 200,
            tool_calls: Vec::new(),
        })
    }

    /// 图像生成替身：确定性 1×1 纯色 PNG（红）。
    /// 生图链路（工具槽位回接 → 魔数嗅探 → outbox 登记）在 Mock 环境可全链验收。
    async fn image_generate(
        &self,
        _model: &str,
        _prompt: &str,
        _size: &str,
    ) -> anyhow::Result<Vec<u8>> {
        use base64::Engine;
        const TINY_PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/q842iQAAAABJRU5ErkJggg==";
        Ok(base64::engine::general_purpose::STANDARD
            .decode(TINY_PNG_B64)
            .expect("内置测试 PNG 字节常量必须合法"))
    }
}

/// 按**字符**边界把文本切成约 `max_bytes` 一块的流式增量。
///
/// 为什么不能 `as_bytes().chunks(n)`：UTF-8 多字节字符被边界切开时，
/// `String::from_utf8_lossy` 会把残字替换成 U+FFFD（终端里就是「���」），
/// 中文内容每 ~48 字节必现一次。逐字符累积到字节预算再收口即可。
pub(crate) fn char_chunks(text: &str, max_bytes: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut bytes = 0usize;
    for ch in text.chars() {
        let ch_len = ch.len_utf8();
        // 单字符超预算（极长组合字符等）时单独成块，避免死循环
        if !cur.is_empty() && bytes + ch_len > max_bytes {
            out.push(std::mem::take(&mut cur));
            bytes = 0;
        }
        cur.push(ch);
        bytes += ch_len;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn respond(req: &ChatRequest) -> String {
    let system = req
        .messages
        .iter()
        .find(|m| m.role == "system")
        .map(|m| m.content.clone())
        .unwrap_or_default();
    let user = req
        .messages
        .last()
        .map(|m| m.content.clone())
        .unwrap_or_default();

    if system.contains("记忆压缩") {
        let kept: String = user.chars().take(120).collect();
        format!("- 【已压缩】{kept}\n- 细节已归档，按需查阅")
    } else if system.contains("元认知反思器") {
        // 元认知反思（meta-agent 3.1 e2e/单测）：确定性策略输出——user 文本带
        // 标记时按标记产出（replan/redirect/compact），缺省 continue（不注入）
        let strategy = ["replan", "redirect", "compact"]
            .iter()
            .find(|s| user.contains(&format!("策略:{s}")))
            .copied()
            .unwrap_or("continue");
        format!(r#"{{"strategy": "{strategy}", "note": "确定性反思输出"}}"#)
    } else if system.contains("Auto Agent Eval") {
        // Auto Agent 自评（9.2 e2e）：确定性两态——开关拨动（一次性）或 user 文本
        // 带标记时产出「值得做」，否则保守拒绝（与 parse_auto_eval 契约对齐，
        // 驱动 Eval→act 链路与退避断言）
        let act = MOCK_EVAL_ACT_ONCE.swap(false, std::sync::atomic::Ordering::SeqCst)
            || user.contains("值得做");
        if act {
            r#"{"act": true, "task": "检查记忆库健康度", "why": "e2e 驱动的确定性自评"}"#
                .to_string()
        } else {
            r#"{"act": false}"#.to_string()
        }
    } else if system.contains("goal 裁决体") {
        // goal judge（capability-parity 4.2 测试面）：user 文本带「判定:<v>」标记
        // 时按标记产出确定性裁决；缺省 continue（推进下一轮）
        let verdict = ["done", "blocked", "needs_user", "continue"]
            .iter()
            .find(|v| user.contains(&format!("判定:{v}")))
            .copied()
            .unwrap_or("continue");
        format!(r#"{{"verdict": "{verdict}", "evidence": "mock judge 确定性裁决（{verdict}）"}}"#)
    } else if user.contains("用户任务输入：## 工作法（goal 自动继续轮）")
        || user.starts_with("## 工作法（goal 自动继续轮）")
    {
        // goal 自动继续推进轮（4.2）：确定性收束回复（带「判定:」标记透传给
        // judge 轮——最新进展进 judge 的 user 文本，形成闭环驱动）。
        // 特判按「用户任务输入段以纪律头开头」识别：规划请求把历史拼进 user
        // （「## 最近对话」前缀），历史里的旧报告文本不能劫持规划分支
        //（否则计划解析失败）。error/hang 注入见 goal_round_inject。
        let mark = ["done", "blocked", "needs_user", "continue"]
            .iter()
            .find(|v| user.contains(&format!("判定:{v}")))
            .copied()
            .unwrap_or("continue");
        format!("【报告】本轮推进完成（可验证增量已交付）。判定:{mark}")
    } else if system.contains("自主记忆摘要") {
        // 记忆归纳（9.1）：确定性摘要输出（不依赖模型质量，驱动去重/落库断言）
        format!(
            "E2E 会话主题归纳。{}",
            user.chars().take(60).collect::<String>()
        )
    } else if system.contains("会话压缩") {
        "目标与进展：用户持续在推进当前任务；关键结论与未决事项已由最近对话承载。".to_string()
    } else if system.contains("经验改进要点合成") {
        adaptation_text(&system)
    } else if user.contains("exm-tool-loop-ok") {
        // 智能体直接循环第二步:工具回灌已收到,收敛为最终文本
        "▸ 工具回灌已收到：输出包含 exm-tool-loop-ok，任务完成。".to_string()
    } else if user.contains("mock-queue-approval") {
        // 队列批次审批边界夹具：命令本身不会执行，审批闸门应返回
        // awaiting_decision，并阻止批次继续消费下一项。
        r#"{"tool": "terminal", "args": {"command": "rm -f mock-queue-approval"}}"#.to_string()
    } else if user.contains("触发工具循环") {
        // 智能体直接循环第一步:文本协议工具调用(确定性)
        r#"{"tool": "terminal", "args": {"command": "echo exm-tool-loop-ok"}}"#.to_string()
    } else if user.contains("触发派生子智能体") {
        // 智能体直接循环第一步：派生一个子智能体（确定性，走 Core 装配的派生执行器 →
        // runtime.chat_execute）。子级收到任务书后不带这句触发语，于是落到普通回复并收敛。
        r#"{"tool": "spawn", "args": {"task": "请阅读任务说明后用一句话复述目标。exm-tool-loop-ok"}}"#.to_string()
    } else if user.starts_with("【收束请求】") {
        converge_text(&user)
    } else if user.contains("你是研究规划师") {
        // 深度研究 e2e（deep-research 4.3）：计划阶段 → 确定性子问题数组
        r#"["研究主题的市场规模","研究主题的竞争格局"]"#.to_string()
    } else if user.contains("你是研究综合分析师") {
        // 深度研究 e2e：聚合阶段 → 四节报告（含表内引用 + 一个伪造编号供拦截断言）
        "## 结论摘要\n市场快速增长。\n\n## 分主题详述\n市场规模达百亿[1]。竞争高度集中[9]。\n\n## 来源清单\n[1] https://example.com/market\n\n## 研究方法\n并行检索后聚合。".to_string()
    } else if system.contains("OrchestratorPlan") {
        // 指挥体规划请求（内置组与自定义组共用该契约标记）
        plan_json(&system, &user)
    } else {
        sync_json(&system, &user)
    }
}

/// 模拟通道的经验要点合成：确定性产出
fn adaptation_text(system: &str) -> String {
    let agent = system
        .split("个体：")
        .nth(1)
        .and_then(|s| s.split("（").next())
        .unwrap_or("个体")
        .trim()
        .to_string();
    format!(
        "- {agent} 在失败与受阻任务上先给出最小复现路径，再扩大处理范围
- 受阻回流必须携带解除条件，避免重复尝试同一方案
- 结论与证据等级对齐：无直接证据的判断显式标注为推断
- 输出前自查 SyncReport 契约字段完整性，缺项视为未完成"
    )
}

fn goal_of(user: &str) -> String {
    let current = user
        .rsplit_once("用户任务输入：")
        .map_or(user, |(_, current)| current);
    current
        .split("【要求】")
        .next()
        .unwrap_or(current)
        .trim()
        .chars()
        .take(200)
        .collect::<String>()
}

#[cfg(test)]
#[test]
fn mock_goal_uses_current_input_without_echoing_historical_sources() {
    assert_eq!(
        goal_of("## 会话摘要\n历史摘要\n## 最近对话\n历史任务\n用户任务输入：当前任务【要求】规则"),
        "当前任务"
    );
    assert_eq!(goal_of("直接输入"), "直接输入");
}

/// 从规划提示的「可调度子个体」清单解析 identifier（组感知：自定义组也能出合法计划）。
/// 仅接受 "- ident（" 形式（全角左括号紧跟），避免误吞可靠性统计/记忆等其它块。
fn parse_dispatchable(system: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_block = false;
    for line in system.lines() {
        if line.starts_with("## ") {
            in_block = line.contains("可调度子个体");
            continue;
        }
        if !in_block {
            continue;
        }
        let Some(rest) = line.strip_prefix("- ") else {
            continue;
        };
        let ident: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect();
        if !ident.is_empty() && rest[ident.len()..].starts_with('（') {
            out.push(ident);
        }
    }
    out.dedup();
    out
}

fn plan_json(system: &str, user: &str) -> String {
    let goal = goal_of(user);
    let agents = parse_dispatchable(system);

    // 组内无子个体：主智能体 L0 直答（用户可先建组再让主智能体创建个体）
    if agents.is_empty() {
        let l0 = serde_json::json!({
            "routeLevel": "L0",
            "goal": goal,
            "boundary": {
                "inScope": ["当前会话目标"],
                "forbidden": ["不可逆变更", "越权调度"]
            },
            "acceptance": ["直接回答完整覆盖目标"],
            "nodes": [],
            "finalAnswer": [
                { "tag": "报告", "text": format!("（模拟通道·L0 直答）{goal}") },
                { "tag": "观测", "text": "当前组仅有主智能体；可要求主智能体创建子个体后再分发任务。" }
            ]
        });
        return format!(
            "```json\n{}\n```",
            serde_json::to_string_pretty(&l0).unwrap_or_default()
        );
    }

    let a = |i: usize| agents.get(i).cloned().unwrap_or_else(|| agents[0].clone());
    let nodes = if agents.len() == 1 {
        serde_json::json!([
            {
                "id": "T1", "title": "任务执行", "agentIdentifier": a(0),
                "objective": format!("完成以下任务的全部职责范围内工作：{goal}"),
                "acceptance": ["结论带证据等级", "残余未知显式保留"],
                "dependsOn": [], "priority": "P1"
            },
            {
                "id": "T2", "title": "复核收束", "agentIdentifier": a(0),
                "objective": format!("复核 T1 产出，整理结论、风险与下一步：{goal}"),
                "acceptance": ["结论带证据等级", "风险与残余未知完整"],
                "dependsOn": ["T1"], "priority": "P1"
            }
        ])
    } else {
        serde_json::json!([
            {
                "id": "T1", "title": "背景补齐", "agentIdentifier": a(0),
                "objective": format!("补齐以下任务的背景、依赖、约束与边界：{goal}"),
                "acceptance": ["背景事实带证据等级", "缺口显式列出"],
                "dependsOn": [], "priority": "P1"
            },
            {
                "id": "T2", "title": "入口侦察", "agentIdentifier": a(1 % agents.len()),
                "objective": format!("定位与任务相关的文件、入口、依赖与现有模式：{goal}"),
                "acceptance": ["相关位置清单", "现有模式说明"],
                "dependsOn": [], "priority": "P1"
            },
            {
                "id": "T3", "title": "方案比对", "agentIdentifier": a(0),
                "objective": format!("基于 T1/T2 回流，对比候选路径的差异、取舍与适配边界：{goal}"),
                "acceptance": ["候选对比表", "推荐项与理由"],
                "dependsOn": ["T1", "T2"], "priority": "P1"
            },
            {
                "id": "T4", "title": "汇报收束", "agentIdentifier": a(agents.len().min(3) - 1),
                "objective": format!("汇总全部上游回流，输出结构化结论、风险与下一步：{goal}"),
                "acceptance": ["结论带证据等级", "风险与残余未知完整"],
                "dependsOn": ["T3"], "priority": "P1"
            }
        ])
    };

    let plan = serde_json::json!({
        "routeLevel": if agents.len() == 1 { "L1" } else { "L2" },
        "boundary": {
            "inScope": ["当前会话目标", "用户提供的材料"],
            "forbidden": ["不可逆变更", "越权调度", "无证据结论"]
        },
        "goal": goal,
        "acceptance": ["产出带证据等级的结论", "残余未知显式保留"],
        "nodes": nodes
    });
    format!(
        "```json\n{}\n```",
        serde_json::to_string_pretty(&plan).unwrap_or_default()
    )
}

fn sync_json(system: &str, user: &str) -> String {
    // identifier 只取 ASCII 字母/数字/连字符（提示词里紧跟中文说明，不能整段吞掉）
    let identifier = system
        .split("identifier: ")
        .nth(1)
        .map(|s| {
            s.chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect::<String>()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown-agent".to_string());

    let (node_id, objective) = if let Some(v) = crate::parse::extract_json(user) {
        (
            v.get("taskNodeId")
                .and_then(|x| x.as_str())
                .unwrap_or("T?")
                .to_string(),
            v.get("objective")
                .and_then(|x| x.as_str())
                .unwrap_or("未解析到目标")
                .chars()
                .take(120)
                .collect::<String>(),
        )
    } else {
        ("T?".to_string(), "未解析到目标".to_string())
    };

    let report = serde_json::json!({
        "sourceAgent": identifier,
        "taskNodeId": node_id,
        "status": "done",
        "statements": [
            { "tag": "报告", "text": format!("节点 {node_id} 执行完成（模拟通道）。目标：{objective}") },
            { "tag": "肯定", "text": "已按 DispatchOrder 的边界与验收口径完成本节点职责范围内的分析。", "evidenceLevel": "B" },
            { "tag": "观测", "text": "当前为模拟执行通道；接入真实 LLM 端点后此处为实际推理产出。" }
        ],
        "summary": format!("节点 {node_id}（{identifier}）已完成：{objective}。结论为模拟产出，证据等级 B，未发现阻断项。"),
        "evidence": [{
            "level": "B", "kind": "reasoning",
            "ref": format!("mock://{identifier}/{node_id}"),
            "note": "模拟通道占位证据；真实通道下为代码/日志/测试等直接证据。"
        }],
        "risks": [{
            "text": "模拟通道结论不可直接支撑高风险决策",
            "severity": "low",
            "revertPath": "配置真实 LLM 端点后重跑该节点"
        }],
        "blockers": [],
        "nextSuggestion": {},
        "confidence": 0.82
    });
    format!(
        "```json\n{}\n```",
        serde_json::to_string_pretty(&report).unwrap_or_default()
    )
}

fn converge_text(user: &str) -> String {
    let goal = goal_of(user);
    [
        "## 任务边界".to_string(),
        "- 目标：以用户输入为准；排除项：不可逆变更与越权动作。".into(),
        "".into(),
        "## 已启用链路".into(),
        "- 链路与个体序列见编排图；并行安排按 DAG 拓扑执行（模拟通道）。".into(),
        "".into(),
        "## 关键结论".into(),
        "- 【报告】全部节点已回流并通过 SyncReport 契约校验。（证据B，置信度 0.82）".into(),
        "- 【观测】当前为模拟执行通道，结论结构完整、内容为占位。".into(),
        "".into(),
        "## 冲突裁决（如有）".into(),
        "- 本轮未出现 need_arbitration 回流，无需裁决。".into(),
        "".into(),
        "## 残余未知".into(),
        "- 接入真实 LLM 端点后需以 A/B 级证据复核本轮结论。".into(),
        "".into(),
        "## 最终交付".into(),
        "- 流程闭环已验证：对话 → 分解 → 并行调度 → 回流 → 收束。".into(),
        format!("- 输入摘要：{goal}"),
    ]
    .join("\n")
}
