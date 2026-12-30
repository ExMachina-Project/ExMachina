//! MCP（Model Context Protocol）客户端 —— 第三方工具生态接入（docs/架构与设计.md 扩展点）。
//!
//! 传输：stdio（本地子进程，JSON-RPC 逐行）| http（Streamable HTTP，POST JSON-RPC）。
//! 生命周期：懒连接（首次调用时 initialize），工具清单缓存快照供规划注入；
//! 服务器配置在 .exmachina/config.json 的 mcpServers 段，apply_config 热重建。

use crate::provider::ToolSpec;
use base64::Engine as _;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

#[cfg(test)]
#[path = "mcp_lifecycle_tests.rs"]
mod lifecycle_tests;

#[path = "mcp_process.rs"]
mod process;
use process::McpProcessPolicy;
#[path = "mcp_registry.rs"]
mod registry;
pub use registry::McpRegistry;

/// MCP 服务器配置（config.json → mcpServers[]）
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpServerConfig {
    pub id: String,
    /// stdio | http
    pub transport: String,
    /// stdio：要拉起的命令
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// http：端点 URL（如 https://host/mcp）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// 允许使用该服务器工具的个体（空 = 全体）
    #[serde(default)]
    pub allowed_agents: Vec<String>,
    /// 启用
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 单次调用超时秒数（审计 错误处理 P1-2）：端点僵死时调用方挂死且持有注册表锁，
    /// 拖死全部 MCP 调用。缺省 60s；超时判定失败并冷却该连接。
    #[serde(default = "default_call_timeout_secs")]
    pub call_timeout_secs: u64,
}

fn default_true() -> bool {
    true
}

fn default_call_timeout_secs() -> u64 {
    60
}

pub(crate) fn image_session_key(session_id: &str) -> String {
    use sha2::Digest as _;
    let hash = format!("{:x}", sha2::Sha256::digest(session_id.as_bytes()));
    // 保留完整摘要身份，但分段避免路径被长十六进制凭据脱敏器误当成密钥。
    format!(
        "{}-{}-{}-{}",
        &hash[..16],
        &hash[16..32],
        &hash[32..48],
        &hash[48..]
    )
}

pub(crate) const MAX_MCP_RESPONSE_BYTES: usize = 12 * 1024 * 1024;
pub(crate) const MAX_MCP_IMAGES_PER_CALL: usize = 8;
pub(crate) const MAX_MCP_IMAGE_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const MAX_MCP_TOTAL_IMAGE_BYTES: usize = 8 * 1024 * 1024;

/// MCP 工具返回的已验证图像字节；落盘归属由 ToolGateway 按调用会话确定。
#[derive(Debug, Clone)]
pub struct McpToolImage {
    pub mime_type: String,
    pub extension: String,
    pub bytes: Vec<u8>,
}

/// 工具调用结果：保留文本、图像与 MCP isError 状态。
pub struct McpToolResult {
    pub ok: bool,
    pub text: String,
    pub images: Vec<McpToolImage>,
}

pub(crate) fn mcp_image_format(mime_type: &str, bytes: &[u8]) -> Option<&'static str> {
    match mime_type {
        "image/png" if bytes.starts_with(b"\x89PNG\r\n\x1a\n") => Some("png"),
        "image/jpeg" if bytes.starts_with(&[0xff, 0xd8, 0xff]) => Some("jpg"),
        "image/gif" if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") => Some("gif"),
        "image/webp"
            if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" =>
        {
            Some("webp")
        }
        "image/bmp" if bytes.starts_with(b"BM") => Some("bmp"),
        _ => None,
    }
}

pub(crate) fn parse_tool_result(result: serde_json::Value) -> McpToolResult {
    let is_error = result
        .get("isError")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    // 合成工具沿用 MCP 的资源/提示词结构，统一规整后不能把其中图像降成 Base64 文本。
    let synthetic_blocks: Vec<_> =
        if let Some(resources) = result.get("contents").and_then(|v| v.as_array()) {
            resources
                .iter()
                .map(|resource| serde_json::json!({"type":"resource", "resource":resource}))
                .collect()
        } else if let Some(messages) = result.get("messages").and_then(|v| v.as_array()) {
            messages
                .iter()
                .filter_map(|message| message.get("content").cloned())
                .collect()
        } else {
            Vec::new()
        };
    let blocks = result
        .get("content")
        .and_then(serde_json::Value::as_array)
        .or_else(|| (!synthetic_blocks.is_empty()).then_some(&synthetic_blocks));
    // 收齐文本后再验证附件，错误块后面的说明也必须保留。
    // 此处不截断文本：调用参数相关的脱敏须先在网关完成，再限制反馈长度。
    let mut text_parts = Vec::new();
    if let Some(blocks) = blocks {
        for block in blocks {
            match block.get("type").and_then(serde_json::Value::as_str) {
                Some("text") => {
                    if let Some(text) = block.get("text").and_then(serde_json::Value::as_str) {
                        text_parts.push(text.to_string());
                    }
                }
                Some("image") => {}
                Some("resource") => {
                    if let Some(text) = block
                        .pointer("/resource/text")
                        .and_then(serde_json::Value::as_str)
                    {
                        text_parts.push(text.to_string());
                    } else if !block
                        .pointer("/resource/mimeType")
                        .and_then(|v| v.as_str())
                        .is_some_and(|mime| mime.starts_with("image/"))
                    {
                        text_parts.push("[MCP 资源为非文本内容，未作为图像解析]".into());
                    }
                }
                Some(kind) => text_parts.push(format!("[MCP 内容类型未解析：{kind}]")),
                None => text_parts.push("[MCP 内容块缺少 type]".into()),
            }
        }
    }

    let mut text = text_parts.join("\n");
    if is_error {
        if text.is_empty() {
            text = "MCP 服务器返回 isError=true".into();
        } else {
            text.push_str("\n[MCP 服务器返回 isError=true]");
        }
        // 失败结果保留说明，不把附件登记为已成功观察的材料。
        return McpToolResult {
            ok: false,
            text,
            images: Vec::new(),
        };
    }

    let mut images = Vec::new();
    let mut image_bytes = 0usize;
    if let Some(blocks) = blocks {
        for block in blocks {
            let kind = block.get("type").and_then(serde_json::Value::as_str);
            let resource = block.get("resource");
            let image = if kind == Some("image") {
                Some((block.get("mimeType"), block.get("data")))
            } else if kind == Some("resource")
                && resource
                    .and_then(|r| r.get("mimeType"))
                    .and_then(|v| v.as_str())
                    .is_some_and(|mime| mime.starts_with("image/"))
            {
                Some((
                    resource.and_then(|r| r.get("mimeType")),
                    resource.and_then(|r| r.get("blob")),
                ))
            } else {
                None
            };
            if let Some((mime_type, encoded)) = image {
                if images.len() >= MAX_MCP_IMAGES_PER_CALL {
                    return invalid_mcp_image(text, "MCP 单次调用图像数量或合计大小超过上限");
                }
                let mime_type = mime_type.and_then(serde_json::Value::as_str).unwrap_or("");
                let encoded = encoded.and_then(serde_json::Value::as_str).unwrap_or("");
                if encoded.len() > MAX_MCP_IMAGE_BYTES.div_ceil(3) * 4 {
                    return invalid_mcp_image(text, "MCP 图像超过 8 MiB 上限");
                }
                let bytes = match base64::engine::general_purpose::STANDARD.decode(encoded) {
                    Ok(bytes) if !bytes.is_empty() && bytes.len() <= MAX_MCP_IMAGE_BYTES => bytes,
                    Ok(_) => return invalid_mcp_image(text, "MCP 图像为空或超过 8 MiB 上限"),
                    Err(_) => return invalid_mcp_image(text, "MCP 图像不是有效的标准 Base64"),
                };
                let Some(extension) = mcp_image_format(mime_type, &bytes) else {
                    return invalid_mcp_image(text, "MCP 图像 MIME 类型不支持或与文件签名不匹配");
                };
                if image_bytes.saturating_add(bytes.len()) > MAX_MCP_TOTAL_IMAGE_BYTES {
                    return invalid_mcp_image(text, "MCP 单次调用图像数量或合计大小超过上限");
                }
                image_bytes += bytes.len();
                images.push(McpToolImage {
                    mime_type: mime_type.to_string(),
                    extension: extension.to_string(),
                    bytes,
                });
            }
        }
    }

    if !images.is_empty() {
        let labels = images
            .iter()
            .map(|image| image.mime_type.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        text_parts.push(format!(
            "[MCP 图像材料：{} 张，格式 {labels}]",
            images.len()
        ));
        text = text_parts.join("\n");
    } else if text.is_empty() {
        text = result
            .get("structuredContent")
            .or(Some(&result))
            .and_then(|value| serde_json::to_string(value).ok())
            .unwrap_or_else(|| "MCP 工具未返回可读内容".into());
    }

    McpToolResult {
        ok: true,
        text,
        images,
    }
}

fn invalid_mcp_image(text: String, reason: &str) -> McpToolResult {
    McpToolResult {
        ok: false,
        text: format!("MCP 图像结果被拒绝：{reason}\n{text}"),
        images: Vec::new(),
    }
}

// ---------------------------------------------------------------- JSON-RPC 帧与客户端

#[derive(Serialize)]
struct RpcRequest<'a> {
    jsonrpc: &'a str,
    id: u64,
    method: &'a str,
    params: serde_json::Value,
}

#[derive(Debug, thiserror::Error)]
#[error("MCP 错误：{0}")]
struct RpcError(String);

#[derive(Deserialize)]
#[allow(dead_code)]
struct RpcResponse {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    result: Option<serde_json::Value>,
}

#[derive(Serialize, Deserialize, Clone)]
struct McpToolInfo {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    #[serde(rename = "inputSchema")]
    input_schema: serde_json::Value,
}

/// HTTP 传输：无状态请求/响应（服务器端会话头透传保存）
struct HttpClient {
    url: String,
    client: reqwest::Client,
    session_id: Mutex<Option<String>>,
}

impl HttpClient {
    fn new(url: &str) -> Self {
        HttpClient {
            url: url.to_string(),
            // 连接级超时（审计 错误处理 P1-2）：建连 15s + 请求总 60s——
            // 与 call_raw 的应用层超时双保险（后者覆盖 read 响应体的挂死）
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(60))
                .connect_timeout(std::time::Duration::from_secs(15))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
            session_id: Mutex::new(None),
        }
    }

    async fn call_raw(
        &self,
        id: u64,
        method: &str,
        params: serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        let body = serde_json::to_value(RpcRequest {
            jsonrpc: "2.0",
            id,
            method,
            params,
        })?;
        let mut rb = self
            .client
            .post(&self.url)
            .header("accept", "application/json, text/event-stream")
            .json(&body);
        if let Some(sid) = self.session_id.lock().clone() {
            rb = rb.header("mcp-session-id", sid);
        }
        let mut resp = rb
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("MCP HTTP 请求失败: {e}"))?;
        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            *self.session_id.lock() = Some(sid.to_string());
        }
        let status = resp.status().as_u16();
        let ctype = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        if resp
            .content_length()
            .is_some_and(|length| length > MAX_MCP_RESPONSE_BYTES as u64)
        {
            anyhow::bail!("MCP HTTP 响应超过 12 MiB 上限");
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|error| anyhow::anyhow!("读取 MCP HTTP 响应失败: {error}"))?
        {
            if body.len().saturating_add(chunk.len()) > MAX_MCP_RESPONSE_BYTES {
                anyhow::bail!("MCP HTTP 响应超过 12 MiB 上限");
            }
            body.extend_from_slice(&chunk);
        }
        let text = String::from_utf8(body)
            .map_err(|error| anyhow::anyhow!("MCP HTTP 响应不是有效 UTF-8: {error}"))?;
        if !(200..300).contains(&status) {
            anyhow::bail!(
                "MCP HTTP {status}: {}",
                text.chars().take(200).collect::<String>()
            );
        }
        // 响应可能是 JSON，或 SSE（data: 单帧）
        let payload = if ctype.contains("event-stream") {
            text.lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .map(str::trim)
                .next_back()
                .unwrap_or("")
                .to_string()
        } else {
            text
        };
        let v: serde_json::Value = serde_json::from_str(payload.trim())?;
        if let Some(err) = v.get("error") {
            return Err(RpcError(
                err.get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("未知")
                    .into(),
            )
            .into());
        }
        Ok(v.get("result").cloned().unwrap_or(serde_json::Value::Null))
    }
}

/// stdio 传输：常驻子进程，stdin/stdout 逐行 JSON-RPC（BufReader 常驻避免丢缓冲）
struct StdioClient {
    process: crate::tools::managed_process::ManagedProcess,
    stdin: Pin<Box<tokio::process::ChildStdin>>,
    reader: tokio::sync::Mutex<BufReader<tokio::process::ChildStdout>>,
}

use std::pin::Pin;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

impl StdioClient {
    async fn spawn(cfg: &McpServerConfig, policy: &McpProcessPolicy) -> anyhow::Result<Self> {
        let mut process = policy.spawn(cfg)?;
        let mut stdin = process
            .take_stdin()
            .ok_or_else(|| anyhow::anyhow!("无 stdin"))?;
        let stdout = process
            .take_stdout()
            .ok_or_else(|| anyhow::anyhow!("无 stdout"))?;
        use tokio::io::AsyncWriteExt;
        stdin.flush().await.ok(); // 探活
        Ok(StdioClient {
            process,
            stdin: Box::pin(stdin),
            reader: tokio::sync::Mutex::new(BufReader::new(stdout)),
        })
    }

    async fn call_raw(
        &mut self,
        id: u64,
        method: &str,
        params: serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        let body = serde_json::to_string(&RpcRequest {
            jsonrpc: "2.0",
            id,
            method,
            params,
        })?;
        {
            let mut w = self.stdin.as_mut();
            w.write_all(body.as_bytes()).await?;
            w.write_all(b"\n").await?;
            w.flush().await?;
        }
        // 逐行读：跳过通知（无 id），匹配响应 id；BufReader 常驻保缓冲
        let mut reader = self.reader.lock().await;
        loop {
            let mut line = String::new();
            // 在 JSON/Base64 完整缓冲前截断，不让本地扩展的单帧无限占用内存。
            let n = (&mut *reader)
                .take((MAX_MCP_RESPONSE_BYTES + 1) as u64)
                .read_line(&mut line)
                .await?;
            if n > MAX_MCP_RESPONSE_BYTES {
                anyhow::bail!("MCP stdio 响应超过 12 MiB 上限");
            }
            if n == 0 {
                anyhow::bail!("MCP 进程已退出: stdout 关闭");
            }
            if line.trim().is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                continue;
            };
            if v.get("id").and_then(|x| x.as_u64()) != Some(id) {
                continue; // 通知或别人的响应
            }
            if let Some(err) = v.get("error") {
                return Err(RpcError(
                    err.get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("未知")
                        .into(),
                )
                .into());
            }
            return Ok(v.get("result").cloned().unwrap_or(serde_json::Value::Null));
        }
    }
}

// ---------------------------------------------------------------- 注册表

// 两个变体都持大块句柄（reqwest 连接池 / 子进程与管道）——装盒避免枚举按最大变体占内存
enum Transport {
    Http(Box<HttpClient>),
    Stdio(Box<StdioClient>),
}

/// 单服务器连接：懒初始化 + 工具/资源/提示词清单
struct McpConnection {
    cfg: McpServerConfig,
    transport: Option<Transport>,
    next_id: u64,
    tools: Vec<McpToolInfo>,
    /// resources/list：(uri, 名称)
    resources: Vec<(String, String)>,
    /// prompts/list：(名称, 描述)
    prompts: Vec<(String, String)>,
    policy: McpProcessPolicy,
}

impl McpConnection {
    fn new(cfg: McpServerConfig, policy: McpProcessPolicy) -> Self {
        McpConnection {
            cfg,
            transport: None,
            next_id: 1,
            tools: Vec::new(),
            resources: Vec::new(),
            prompts: Vec::new(),
            policy,
        }
    }

    async fn ensure_init(&mut self) -> anyhow::Result<()> {
        if self.transport.is_some() {
            return Ok(());
        }
        let t = match self.cfg.transport.as_str() {
            "http" => match &self.cfg.url {
                Some(url) => Transport::Http(Box::new(HttpClient::new(url))),
                None => anyhow::bail!("http 服务器缺少 url: {}", self.cfg.id),
            },
            "stdio" => {
                Transport::Stdio(Box::new(StdioClient::spawn(&self.cfg, &self.policy).await?))
            }
            other => anyhow::bail!("MCP 传输类型不支持：{other}"),
        };
        self.transport = Some(t);
        // 重新连接只执行握手和清单发现，不重放已失败的工具动作。
        let params = serde_json::json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "exmachina", "version": env!("CARGO_PKG_VERSION") },
        });
        match self.call_raw("initialize", params).await {
            Ok(_) => Ok(()),
            Err(e) => {
                self.disconnect().await?;
                anyhow::bail!("MCP initialize 失败（{}）: {e}", self.cfg.id)
            }
        }
    }

    async fn call_raw(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> anyhow::Result<serde_json::Value> {
        let id = self.next_id;
        self.next_id += 1;
        let timeout_secs = if self.cfg.call_timeout_secs == 0 {
            60
        } else {
            self.cfg.call_timeout_secs
        };
        let result = {
            let fut: std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = anyhow::Result<serde_json::Value>> + Send + '_,
                >,
            > = match &mut self.transport {
                Some(Transport::Http(c)) => Box::pin(c.call_raw(id, method, params)),
                Some(Transport::Stdio(c)) => Box::pin(c.call_raw(id, method, params)),
                None => anyhow::bail!("MCP 未初始化"),
            };
            tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), fut)
                .await
                .unwrap_or_else(|_| {
                    Err(anyhow::anyhow!(
                        "MCP 调用超时（{} {method}，{timeout_secs}s 无响应）",
                        self.cfg.id
                    ))
                })
        };
        if result
            .as_ref()
            .err()
            .is_some_and(|error| error.downcast_ref::<RpcError>().is_none())
        {
            if let Err(cleanup) = self.disconnect().await {
                return Err(anyhow::anyhow!(
                    "{}；MCP 回收未确认：{cleanup}",
                    result.unwrap_err()
                ));
            }
        }
        result
    }

    async fn disconnect(&mut self) -> anyhow::Result<()> {
        if let Some(Transport::Stdio(mut client)) = self.transport.take() {
            client
                .process
                .shutdown()
                .await
                .map_err(anyhow::Error::msg)?;
        }
        Ok(())
    }

    /// 刷新清单（initialize 后 tools/list + resources/list + prompts/list，后两者尽力而为）
    pub async fn refresh_tools(&mut self) -> anyhow::Result<usize> {
        self.ensure_init().await?;
        let result = self.call_raw("tools/list", serde_json::json!({})).await?;
        let tools: Vec<McpToolInfo> = result
            .get("tools")
            .and_then(|t| serde_json::from_value(t.clone()).ok())
            .unwrap_or_default();
        let n = tools.len();
        self.tools = tools;
        // resources / prompts：正常 JSON-RPC 的不支持错误不破坏连接；旧清单不能残留。
        self.resources.clear();
        self.prompts.clear();
        if let Ok(r) = self.call_raw("resources/list", serde_json::json!({})).await {
            self.resources = r
                .get("resources")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| {
                            let uri = x.get("uri").and_then(|u| u.as_str())?.to_string();
                            let name = x
                                .get("name")
                                .and_then(|u| u.as_str())
                                .unwrap_or("")
                                .to_string();
                            Some((uri, name))
                        })
                        .collect()
                })
                .unwrap_or_default();
        }
        anyhow::ensure!(self.transport.is_some(), "MCP 资源发现期间连接失效");
        if let Ok(r) = self.call_raw("prompts/list", serde_json::json!({})).await {
            self.prompts = r
                .get("prompts")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| {
                            let name = x.get("name").and_then(|u| u.as_str())?.to_string();
                            let desc = x
                                .get("description")
                                .and_then(|u| u.as_str())
                                .unwrap_or("")
                                .to_string();
                            Some((name, desc))
                        })
                        .collect()
                })
                .unwrap_or_default();
        }
        anyhow::ensure!(self.transport.is_some(), "MCP 提示词发现期间连接失效");
        Ok(n)
    }

    pub fn tool_snapshot(&self) -> Vec<ToolSpec> {
        let mut specs: Vec<ToolSpec> = self
            .tools
            .iter()
            .map(|t| ToolSpec {
                name: format!("mcp:{}:{}", self.cfg.id, t.name),
                description: if t.description.is_empty() {
                    format!("MCP 工具 {}/{}", self.cfg.id, t.name)
                } else {
                    t.description.clone()
                },
                parameters: if t.input_schema.is_null() {
                    serde_json::json!({ "type": "object", "properties": {} })
                } else {
                    t.input_schema.clone()
                },
            })
            .collect();
        // 资源读取（MCP resources）：把服务器暴露的文档/数据纳入可调用工具面
        if !self.resources.is_empty() {
            let list = self
                .resources
                .iter()
                .take(30)
                .map(|(uri, name)| {
                    if name.is_empty() {
                        format!("- {uri}")
                    } else {
                        format!("- {uri}（{name}）")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            specs.push(ToolSpec {
                name: format!("mcp:{}:__resource__", self.cfg.id),
                description: format!(
                    "读取 MCP 服务器 {} 暴露的资源。可用资源：\n{list}",
                    self.cfg.id
                ),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": { "uri": { "type": "string", "description": "资源 URI" } },
                    "required": ["uri"]
                }),
            });
        }
        // 提示词模板（MCP prompts）：按名取回模板正文，供个体在特定任务上直接套用
        if !self.prompts.is_empty() {
            let list = self
                .prompts
                .iter()
                .take(30)
                .map(|(n, d)| {
                    if d.is_empty() {
                        format!("- {n}")
                    } else {
                        format!("- {n}：{d}")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            specs.push(ToolSpec {
                name: format!("mcp:{}:__prompt__", self.cfg.id),
                description: format!(
                    "取回 MCP 服务器 {} 的提示词模板正文。可用模板：\n{list}",
                    self.cfg.id
                ),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "模板名" },
                        "arguments": { "type": "object", "description": "模板参数（可选）" }
                    },
                    "required": ["name"]
                }),
            });
        }
        specs
    }

    fn find_tool(&self, name: &str) -> bool {
        self.tools.iter().any(|t| t.name == name)
    }

    /// 调用工具：name 为服务器内工具名（不带 mcp: 前缀）。
    /// `__resource__` / `__prompt__` 为合成工具：分别走 resources/read 与 prompts/get。
    pub async fn call_tool(&mut self, name: &str, arguments: &serde_json::Value) -> McpToolResult {
        if self.transport.is_none() {
            if let Err(error) = self.refresh_tools().await {
                return McpToolResult {
                    ok: false,
                    text: error.to_string(),
                    images: Vec::new(),
                };
            }
        }
        if name == "__resource__" {
            let uri = arguments.get("uri").and_then(|v| v.as_str()).unwrap_or("");
            if uri.trim().is_empty() {
                return McpToolResult {
                    ok: false,
                    text: "缺少 uri".into(),
                    images: Vec::new(),
                };
            }
            return match self
                .call_raw("resources/read", serde_json::json!({ "uri": uri }))
                .await
            {
                Ok(result) => parse_tool_result(result),
                Err(e) => McpToolResult {
                    ok: false,
                    text: format!("读取资源失败: {e}"),
                    images: Vec::new(),
                },
            };
        }
        if name == "__prompt__" {
            let pname = arguments.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if pname.trim().is_empty() {
                return McpToolResult {
                    ok: false,
                    text: "缺少 name".into(),
                    images: Vec::new(),
                };
            }
            let params = serde_json::json!({
                "name": pname,
                "arguments": arguments.get("arguments").cloned().unwrap_or_else(|| serde_json::json!({})),
            });
            return match self.call_raw("prompts/get", params).await {
                Ok(result) => parse_tool_result(result),
                Err(e) => McpToolResult {
                    ok: false,
                    text: format!("取回提示词失败: {e}"),
                    images: Vec::new(),
                },
            };
        }
        if !self.find_tool(name) {
            // 清单可能过期：刷新一次再试
            let _ = self.refresh_tools().await;
            if !self.find_tool(name) {
                return McpToolResult {
                    ok: false,
                    text: format!("MCP 工具不存在: {}/{}", self.cfg.id, name),
                    images: Vec::new(),
                };
            }
        }
        let params = serde_json::json!({ "name": name, "arguments": arguments });
        match self.call_raw("tools/call", params).await {
            Ok(result) => parse_tool_result(result),
            Err(e) => McpToolResult {
                ok: false,
                text: e.to_string(),
                images: Vec::new(),
            },
        }
    }
}

#[cfg(test)]
mod image_result_tests {
    use super::*;

    fn tiny_png() -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(1, 1, image::Rgba([12, 34, 56, 255]));
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    fn image_block(mime_type: &str, bytes: &[u8]) -> serde_json::Value {
        serde_json::json!({
            "type": "image",
            "mimeType": mime_type,
            "data": base64::engine::general_purpose::STANDARD.encode(bytes),
        })
    }

    #[test]
    fn tool_result_preserves_text_and_validated_image_bytes() {
        let bytes = tiny_png();
        let result = parse_tool_result(serde_json::json!({
            "isError": false,
            "content": [
                {"type":"text", "text":"MCP_TEXT_ORACLE"},
                image_block("image/png", &bytes),
            ]
        }));
        assert!(result.ok);
        assert!(result.text.contains("MCP_TEXT_ORACLE"));
        assert!(result.text.contains("图像材料：1 张"));
        assert_eq!(result.images.len(), 1);
        assert_eq!(result.images[0].mime_type, "image/png");
        assert_eq!(result.images[0].extension, "png");
        assert_eq!(result.images[0].bytes, bytes);
    }

    #[test]
    fn is_error_never_returns_success_or_image_material() {
        let bytes = tiny_png();
        let result = parse_tool_result(serde_json::json!({
            "isError": true,
            "content": [
                {"type":"text", "text":"MCP_FAILURE_ORACLE"},
                image_block("image/png", &bytes),
            ]
        }));
        assert!(!result.ok);
        assert!(result.text.contains("MCP_FAILURE_ORACLE"));
        assert!(result.text.contains("isError=true"));
        assert!(result.images.is_empty());
    }

    #[test]
    fn resource_and_prompt_synthetic_tools_preserve_text_and_image_content() {
        let png = tiny_png();
        let resource = serde_json::json!({
            "uri":"fixture://image", "mimeType":"image/png",
            "blob":base64::engine::general_purpose::STANDARD.encode(&png)
        });
        for payload in [
            serde_json::json!({"contents":[{"text":"SYNTHETIC_TEXT_ORACLE"}, resource.clone()]}),
            serde_json::json!({"messages":[
                {"role":"user", "content":{"type":"text", "text":"SYNTHETIC_TEXT_ORACLE"}},
                {"role":"user", "content":image_block("image/png", &png)},
            ]}),
            serde_json::json!({"content":[
                {"type":"text", "text":"SYNTHETIC_TEXT_ORACLE"},
                {"type":"resource", "resource":resource},
            ]}),
        ] {
            let result = parse_tool_result(payload);
            assert!(result.ok, "{}", result.text);
            assert!(result.text.contains("SYNTHETIC_TEXT_ORACLE"));
            assert!(!result.text.contains("base64"));
            assert_eq!(result.images.len(), 1);
            assert_eq!(result.images[0].bytes, png);
        }
    }

    #[test]
    fn image_mime_signature_count_and_size_are_validated() {
        let bytes = tiny_png();
        let mismatch = parse_tool_result(serde_json::json!({
            "content": [image_block("image/jpeg", &bytes)]
        }));
        assert!(!mismatch.ok);
        assert!(mismatch.text.contains("MIME 类型不支持或与文件签名不匹配"));
        assert!(mismatch.images.is_empty());

        let too_many = parse_tool_result(serde_json::json!({
            "content": (0..=MAX_MCP_IMAGES_PER_CALL)
                .map(|_| image_block("image/png", &bytes))
                .collect::<Vec<_>>()
        }));
        assert!(!too_many.ok);
        assert!(too_many.text.contains("数量或合计大小超过上限"));
        assert!(too_many.images.is_empty());

        let mut oversized = vec![0u8; MAX_MCP_IMAGE_BYTES + 1];
        oversized[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        let too_large = parse_tool_result(serde_json::json!({
            "content": [image_block("image/png", &oversized)]
        }));
        assert!(!too_large.ok);
        assert!(too_large.text.contains("超过 8 MiB 上限"));
        assert!(too_large.images.is_empty());

        assert_eq!(mcp_image_format("image/svg+xml", b"<svg/>"), None);
    }

    #[test]
    fn invalid_image_keeps_trailing_text_and_rejects_bad_base64_or_aggregate_size() {
        let invalid = parse_tool_result(serde_json::json!({
            "content": [
                {"type":"image", "mimeType":"image/png", "data":"%%%"},
                {"type":"text", "text":"TRAILING_TEXT_ORACLE"},
            ]
        }));
        assert!(!invalid.ok);
        assert!(invalid.text.contains("Base64"));
        assert!(invalid.text.contains("TRAILING_TEXT_ORACLE"));
        assert!(invalid.images.is_empty());

        let mut large = tiny_png();
        large.resize(MAX_MCP_TOTAL_IMAGE_BYTES / 2 + 1, 0);
        let aggregate = parse_tool_result(serde_json::json!({
            "content": [image_block("image/png", &large), image_block("image/png", &large)]
        }));
        assert!(!aggregate.ok);
        assert!(aggregate.text.contains("合计大小超过上限"));
        assert!(aggregate.images.is_empty());
    }

    #[tokio::test]
    async fn http_response_limit_applies_to_content_length_and_chunked_body() {
        use futures_util::StreamExt as _;

        let app = axum::Router::new()
            .route(
                "/length",
                axum::routing::post(|| async { "x".repeat(MAX_MCP_RESPONSE_BYTES + 1) }),
            )
            .route(
                "/chunked",
                axum::routing::post(|| async {
                    let chunks = futures_util::stream::repeat_with(|| {
                        Ok::<_, std::io::Error>(vec![b'x'; 64 * 1024])
                    })
                    .take(MAX_MCP_RESPONSE_BYTES / (64 * 1024) + 1);
                    axum::body::Body::from_stream(chunks)
                }),
            );
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for route in ["length", "chunked"] {
            let result = HttpClient::new(&format!("http://{address}/{route}"))
                .call_raw(1, "tools/call", serde_json::json!({}))
                .await;
            assert!(
                result.unwrap_err().to_string().contains("12 MiB"),
                "{route}"
            );
        }
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_response_line_is_bounded_before_json_or_base64_decode() {
        let config = McpServerConfig {
            id: "bounded-line-fixture".into(),
            transport: "stdio".into(),
            command: Some("python3".into()),
            args: vec!["-u".into(), "-c".into(), format!(
                "import sys; sys.stdin.readline(); sys.stdout.write('x' * {} + '\\n'); sys.stdout.flush()",
                MAX_MCP_RESPONSE_BYTES + 1,
            )],
            env: HashMap::new(),
            url: None,
            allowed_agents: Vec::new(),
            enabled: true,
            call_timeout_secs: 5,
        };
        let root = std::env::temp_dir().join(format!("exm-mcp-bounded-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let policy = McpProcessPolicy {
            workspace: root.clone(),
            sandbox: crate::config::SandboxConfig {
                use_bwrap: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut client = StdioClient::spawn(&config, &policy).await.unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.call_raw(1, "tools/call", serde_json::json!({})),
        )
        .await;
        client.process.shutdown().await.unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert!(result.unwrap().unwrap_err().to_string().contains("12 MiB"));
    }
}
