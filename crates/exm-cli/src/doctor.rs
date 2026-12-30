//! `exm doctor` —— 体检：配置 / 编成 / 记忆 / 通道 / WebUI

use crate::render::*;
use exm_core::config::{ExmConfig, CONFIG_VERSION};
use exm_core::config_schema::config_schema;
use owo_colors::OwoColorize;
use std::path::Path;

struct Doctor {
    pass: usize,
    warn: usize,
    fail: usize,
}

impl Doctor {
    fn new() -> Self {
        Doctor {
            pass: 0,
            warn: 0,
            fail: 0,
        }
    }
    fn check(&mut self, name: &str, result: Result<String, String>) {
        match result {
            Ok(msg) => {
                self.pass += 1;
                println!("{} {} {}", ok("✓"), name, dim(msg));
            }
            Err(msg) => {
                self.fail += 1;
                println!("{} {} {}", err("✗"), name, msg);
            }
        }
    }
    fn soft(&mut self, name: &str, result: Result<String, String>) {
        match result {
            Ok(msg) => {
                self.pass += 1;
                println!("{} {} {}", ok("✓"), name, dim(msg));
            }
            Err(msg) => {
                self.warn += 1;
                println!("{} {} {}", warn("!"), name, msg);
            }
        }
    }
}

/// 开/关展示口径
fn on_off(on: bool) -> &'static str {
    if on {
        "开"
    } else {
        "关"
    }
}

pub fn run_doctor(workspace_root: &Path) -> anyhow::Result<()> {
    println!("{}", "EXMACHINA 体检".on_blue().white());
    let mut d = Doctor::new();
    // Doctor is a read-only inspection. In particular, do not let config
    // migration or runtime construction create `.exmachina`/DB/plugin state.
    let cfg = ExmConfig::load_readonly(workspace_root);

    d.check(
        "运行配置",
        if cfg.config_path.exists() {
            Ok(format!(
                "{}（configVersion {}）",
                cfg.config_path.display(),
                cfg.config_version
            ))
        } else {
            Err("未找到 config.json —— 请先运行 `exm install`".into())
        },
    );

    d.soft(
        "配置结构版本",
        if cfg.config_version == CONFIG_VERSION {
            Ok(format!("v{}（最新）", cfg.config_version))
        } else {
            Err(format!(
                "v{} 低于期望 v{}（下次加载自动迁移）",
                cfg.config_version, CONFIG_VERSION
            ))
        },
    );

    d.check(
        "编成数据",
        match std::fs::read_dir(cfg.agents_dir.join("groups")) {
            Ok(entries) => {
                // 组目录制：groups/<gid>/agents/*.json（默认组 + 自定义组）
                let n = entries
                    .filter_map(|e| e.ok())
                    .filter(|e| e.path().join("group.json").is_file())
                    .map(|e| {
                        std::fs::read_dir(e.path().join("agents"))
                            .map(|list| {
                                list.filter_map(|x| x.ok())
                                    .filter(|x| {
                                        x.path().extension().map(|y| y == "json").unwrap_or(false)
                                    })
                                    .count()
                            })
                            .unwrap_or(0)
                    })
                    .sum::<usize>();
                if n >= 13 {
                    Ok(format!("{n} 份成员定义"))
                } else {
                    Err(format!("仅 {n} 份成员定义，期望 ≥42"))
                }
            }
            Err(_) => Err(format!(
                "缺少目录 {}",
                cfg.agents_dir.join("groups").display()
            )),
        },
    );

    let group_dir = cfg.agents_dir.join("groups");
    d.soft(
        "运行时装配",
        if group_dir.is_dir() {
            Ok("只读检查通过；未启动运行时或重建权限闭包".into())
        } else {
            Err(format!("缺少目录 {}", group_dir.display()))
        },
    );

    let memory_entries = count_json_files(&cfg.data_dir.join("memory/entries"));
    let memory_terms = count_json_files(&cfg.data_dir.join("memory/terms"));
    d.check(
        "深层记忆库",
        if cfg.data_dir.is_dir() {
            Ok(format!(
                "{} 条记忆 / {} 词项（只读统计，{}）",
                memory_entries,
                memory_terms,
                cfg.data_dir.display()
            ))
        } else {
            Err(format!("数据目录不存在：{}", cfg.data_dir.display()))
        },
    );

    d.soft(
        "基础记忆文件",
        if cfg.memory_md_path.exists() {
            Ok(format!("{}", cfg.memory_md_path.display()))
        } else {
            Err("尚未生成（`exm memory render` 或任一任务后自动生成）".into())
        },
    );

    d.soft(
        "记忆召回自检",
        Err("只读体检不执行召回；请在显式任务中验证检索链路".into()),
    );

    let profile_note = format!(
        "（模型档案 {} 个，生效 {}）",
        cfg.llm_profiles.len(),
        cfg.active_profile
    );
    let configured = !cfg.llm.api_key.trim().is_empty()
        || !cfg.llm.api_keys.is_empty()
        || cfg
            .llm_profiles
            .iter()
            .any(|p| !p.api_key.trim().is_empty() || !p.api_keys.is_empty());
    d.soft(
        "LLM 通道",
        if cfg.use_mock {
            Err(format!("测试替身通道（EXM_LLM_MOCK=1）{profile_note}"))
        } else if !configured {
            Err(format!(
                "未配置提供商 —— 请在「提供商」页填写端点与 API Key{profile_note}"
            ))
        } else {
            match crate::install::probe_llm(&cfg) {
                Ok(msg) => Ok(msg),
                Err(e) => Err(format!("端点不可达：{e}")),
            }
        },
    );

    d.soft(
        "系统 git",
        match std::process::Command::new("git").arg("--version").output() {
            Ok(out) if out.status.success() => {
                let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
                Ok(format!("{v}（git 工具可用）"))
            }
            _ => Err("系统 git 不可用 —— git 工具将不可用（安装 git 后恢复）".into()),
        },
    );

    d.soft(
        "WebUI 构建产物",
        if cfg.webui_dist.join("index.html").exists() {
            Ok(format!("{}", cfg.webui_dist.display()))
        } else {
            Err("未构建（网关仍提供 API；可选执行 npm run build:webui）".into())
        },
    );

    d.soft(
        "配置 Schema",
        Ok(format!(
            "{} 个分组（CLI 向导与 WebUI 设置页共用）",
            config_schema()["groups"]
                .as_array()
                .map(|a| a.len())
                .unwrap_or(0)
        )),
    );

    // ---- 新增配置段诊断（组 12.2：异常配置可检出） ----

    // 群聊唤醒门控：升级迁移默认关（保持旧行为）——提示口径，不判失败
    d.soft(
        "群聊唤醒门控",
        if cfg.identity.group_gate_default {
            Ok("新通道群内仅 @提及 / 回复触发（新装默认）".to_string())
        } else {
            Err(
                "已关闭（升级迁移保持旧行为：群内任意消息触发；如需门控请到设置页开启）"
                    .to_string(),
            )
        },
    );

    // 事件触发器：去抖窗口与 webhook 密钥口径
    d.check(
        "事件触发器",
        if cfg.triggers.file_watch.enabled && cfg.triggers.file_watch.debounce_ms < 50 {
            Err(format!(
                "去抖窗口过小（{}ms，下限 50）：易触发风暴",
                cfg.triggers.file_watch.debounce_ms
            ))
        } else if cfg.triggers.event_webhook.enabled
            && cfg.triggers.event_webhook.secret.trim().is_empty()
        {
            Err("事件 webhook 已启用但密钥为空：入口不可用，请配置签名密钥或关闭".to_string())
        } else {
            let fw = cfg.triggers.file_watch.enabled as usize;
            let ew = cfg.triggers.event_webhook.enabled as usize;
            Ok(format!(
                "文件监听 {} / 事件 webhook {}（排除 {}）",
                on_off(fw == 1),
                on_off(ew == 1),
                cfg.triggers.file_watch.exclude.join(", ")
            ))
        },
    );

    // 心跳：目标个体必须存在（per-agent 粒度）
    match cfg
        .automation
        .heartbeat_agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(agent) => {
            let known = configured_agent_exists(&cfg.agents_dir, agent);
            d.check(
                "心跳目标个体",
                if known {
                    Ok(format!("{agent}（只读检查到其成员定义）"))
                } else {
                    Err(format!(
                        "个体 {agent} 不在成员定义中：请修正 automation.heartbeatAgent"
                    ))
                },
            );
        }
        None => d.check("心跳目标个体", Ok("未配置（全局心跳，激活组执行）".into())),
    }

    // 用量治理：窗口与配额口径
    d.check(
        "用量限制",
        if !cfg.limits.enabled {
            Ok("未启用（外部入口不限流）".into())
        } else if cfg.limits.enabled
            && cfg.limits.max_requests == 0
            && cfg.limits.quota_tokens == 0
            && cfg.limits.quota_requests == 0
        {
            Err(
                "已启用但窗口请求数与周期配额均为 0（不限）：等于未生效，请调整阈值或关闭"
                    .to_string(),
            )
        } else if !matches!(
            cfg.limits.quota_period.as_str(),
            "daily" | "weekly" | "monthly"
        ) {
            Err(format!(
                "配额周期非法：{}（daily | weekly | monthly）",
                cfg.limits.quota_period
            ))
        } else if !matches!(
            cfg.limits.quota_running_policy.as_str(),
            "finish" | "interrupt"
        ) {
            Err(format!(
                "配额耗尽策略非法：{}（finish | interrupt）",
                cfg.limits.quota_running_policy
            ))
        } else {
            Ok(format!(
                "窗口 {}s / {} 次，周期 {}（token {}、请求 {}）",
                cfg.limits.window_secs,
                cfg.limits.max_requests,
                cfg.limits.quota_period,
                cfg.limits.quota_tokens,
                cfg.limits.quota_requests
            ))
        },
    );

    // MCP 服务端：暴露面提示（默认关闭；开启且 ACL 全空 = 全量暴露）
    d.soft(
        "MCP 服务端",
        if !cfg.mcp_serve.enabled {
            Ok("未启用（工具面不对外暴露）".into())
        } else if cfg.mcp_serve.allowed_groups.is_empty() && cfg.mcp_serve.allowed_tools.is_empty() {
            Err(format!(
                "已启用且未设 ACL：全部组、全部启用工具对外可见（路径 {}）——建议收窄 allowedGroups / allowedTools",
                cfg.mcp_serve.http_path
            ))
        } else {
            Ok(format!(
                "已启用（路径 {}，组限定 {} 个，工具限定 {} 个）",
                cfg.mcp_serve.http_path,
                cfg.mcp_serve.allowed_groups.len(),
                cfg.mcp_serve.allowed_tools.len()
            ))
        },
    );

    // 结果推送：总开关与摘要长度
    d.check(
        "定时任务结果推送",
        if cfg.notify.max_chars < 50 {
            Err(format!(
                "推送摘要长度过小（{} < 50）：摘要将被过度截断",
                cfg.notify.max_chars
            ))
        } else {
            Ok(format!(
                "总开关 {}，摘要上限 {} 字符（逐任务在 notifyChannels 订阅）",
                on_off(cfg.notify.enabled),
                cfg.notify.max_chars
            ))
        },
    );

    // 插件系统：装载计数 / 失败原因 / 形态分布（进程健康在网关运行时看管理页）
    {
        let plugins_dir = cfg.workspace_root.join("plugins");
        let pm = exm_core::plugin::PluginManager::new(&plugins_dir);
        // CLI 诊断无法拿到 gateway 的 builtin 注册（video 等），只扫目录面——口径注明
        let (ok, rejected) = pm.load_all(&cfg.plugins.state);
        let entries = pm.list();
        let enabled = entries.iter().filter(|e| e.enabled).count();
        let forms: Vec<String> = {
            let mut v: Vec<String> = entries
                .iter()
                .map(|e| {
                    format!(
                        "{}×{}",
                        e.form,
                        entries.iter().filter(|x| x.form == e.form).count()
                    )
                })
                .collect();
            v.sort();
            v.dedup();
            v
        };
        if rejected == 0 {
            d.check(
                "插件",
                Ok(format!(
                    "目录装载 {ok} 个（启用 {enabled}）；形态：{}；builtin（video 等）随网关运行时注册",
                    forms.join("、")
                )),
            );
        } else {
            let reasons: Vec<String> = entries
                .iter()
                .filter(|e| e.error.is_some())
                .map(|e| format!("{}：{}", e.manifest.id, e.error.clone().unwrap_or_default()))
                .collect();
            d.check(
                "插件",
                Err(format!(
                    "装载 {ok} 个、拒绝 {rejected} 个（{}）；详见 plugins/<id>/plugin.json",
                    reasons.join("；")
                )),
            );
        }
        // 启停覆盖悬空提示：state 里指向不存在插件的键
        let dangling: Vec<String> = cfg
            .plugins
            .state
            .keys()
            .filter(|k| !entries.iter().any(|e| &e.manifest.id == *k))
            .cloned()
            .collect();
        if !dangling.is_empty() {
            d.soft(
                "插件启停覆盖",
                Err(format!(
                    "config.plugins.state 引用不存在的插件：{}（卸载残留，可清理）",
                    dangling.join(", ")
                )),
            );
        }
    }

    // Shared read-only task capability source used by the HTTP snapshot and
    // selfcheck. Plugin manifests are inspected, never started or installed.
    {
        let mut snapshot =
            exm_core::capabilities::inspect_task_environment(&cfg, &cfg.workspace_root);
        let pm = exm_core::plugin::PluginManager::new(cfg.workspace_root.join("plugins"));
        pm.load_all(&cfg.plugins.state);
        exm_core::capabilities::append_plugin_capabilities(&mut snapshot, &pm);
        for capability in &snapshot.capabilities {
            let status = match capability.status {
                exm_core::capabilities::TaskCapabilityStatus::Ready => "就绪",
                exm_core::capabilities::TaskCapabilityStatus::Unverified => "未验证",
                exm_core::capabilities::TaskCapabilityStatus::MissingDependency => "缺少依赖",
                exm_core::capabilities::TaskCapabilityStatus::NotConfigured => "未配置",
                exm_core::capabilities::TaskCapabilityStatus::Disabled => "已禁用",
                exm_core::capabilities::TaskCapabilityStatus::Forbidden => "权限不足",
                exm_core::capabilities::TaskCapabilityStatus::Failed => "失败",
            };
            println!(
                "{} {} {} — {}",
                dim("·"),
                capability.name,
                status,
                capability.reason
            );
        }
    }

    println!();
    println!(
        "{} 通过 {}｜警告 {}｜失败 {}",
        "体检汇总".bold(),
        d.pass.to_string().green(),
        d.warn.to_string().yellow(),
        d.fail.to_string().bright_red()
    );
    if d.fail > 0 {
        anyhow::bail!("存在 {} 项失败，请先修复", d.fail);
    }
    Ok(())
}

fn count_json_files(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flat_map(|entries| entries.filter_map(Result::ok))
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .count()
}

fn configured_agent_exists(agents_dir: &Path, identifier: &str) -> bool {
    let Ok(groups) = std::fs::read_dir(agents_dir.join("groups")) else {
        return false;
    };
    groups.filter_map(Result::ok).any(|group| {
        let Ok(agents) = std::fs::read_dir(group.path().join("agents")) else {
            return false;
        };
        agents.filter_map(Result::ok).any(|entry| {
            entry.path().extension().is_some_and(|ext| ext == "json")
                && std::fs::read_to_string(entry.path())
                    .ok()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                    .and_then(|value| {
                        value
                            .get("identifier")
                            .and_then(|value| value.as_str())
                            .map(|value| value == identifier)
                    })
                    .unwrap_or(false)
        })
    })
}
