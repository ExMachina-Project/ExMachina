//! 研究来源仅由内建联网工具的真实结果登记，不解析模型文字来建立可信来源。

use super::{ToolName, ToolRedactor};
use parking_lot::Mutex;
use serde::Serialize;
use std::sync::Arc;

const MAX_SOURCES_PER_QUESTION: usize = 32;
const MAX_SOURCES_PER_CALL: usize = 20;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Source {
    pub url: String,
    pub title: String,
    pub excerpt: String,
    /// search_hit 只确认检索后端返回了该结果，不冒充已读取网页或核实论断。
    pub kind: &'static str,
    pub evidence_session_id: String,
    pub call_id: String,
    pub accessed_at: String,
}

#[derive(Clone, Default)]
pub(super) struct Evidence {
    pub sources: Vec<Source>,
    pub calls: usize,
    pub failed_calls: usize,
    pub truncated: bool,
}

/// 每个研究子问题的独立只写收集器；仅包围同步 spawn，不能串入其他研究/会话。
#[derive(Clone, Default)]
pub(super) struct Collector(Arc<Mutex<Evidence>>);

tokio::task_local! {
    static RESEARCH_EVIDENCE: Collector;
    static WEB_CALL: WebCall;
}

impl Collector {
    pub fn scope_boxed<'a, T: Send + 'a>(
        &self,
        future: std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>> {
        Box::pin(RESEARCH_EVIDENCE.scope(self.clone(), future))
    }

    pub fn snapshot(&self) -> Evidence {
        self.0.lock().clone()
    }
}

#[derive(Clone)]
pub(super) struct WebCall {
    owner: Option<Collector>,
    session: String,
    call_id: String,
    tool: ToolName,
    sources: Arc<Mutex<Vec<Source>>>,
}

impl WebCall {
    pub fn new(session: &str, call_id: &str, tool: ToolName) -> Self {
        Self {
            owner: RESEARCH_EVIDENCE.try_with(Clone::clone).ok(),
            session: session.into(),
            call_id: call_id.into(),
            tool,
            sources: Arc::default(),
        }
    }

    pub fn scope_boxed<'a, T: Send + 'a>(
        &self,
        future: std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>> {
        Box::pin(WEB_CALL.scope(self.clone(), future))
    }

    /// 直到网关完成钩子、动作回执和脱敏才提交；失败调用的候选不可成为来源。
    pub fn finish(self, ok: bool, redactor: &ToolRedactor) {
        let Some(owner) = self.owner else { return };
        let mut evidence = owner.0.lock();
        evidence.calls += 1;
        if !ok {
            evidence.failed_calls += 1;
            return;
        }
        for mut source in self.sources.lock().drain(..) {
            // URL 含敏感参数时不能把脱敏后的伪 URL 登记为真实来源。
            if redactor.text(&source.url) != source.url {
                continue;
            }
            source.title = redactor.text(&source.title);
            source.excerpt = redactor.text(&source.excerpt);
            if evidence.sources.len() >= MAX_SOURCES_PER_QUESTION {
                evidence.truncated = true;
                break;
            }
            evidence.sources.push(source);
        }
    }
}

/// 只由 web.rs 在解析 HTTP 成功响应之后调用；不扫描标题、摘要或正文中的链接。
pub(super) fn record_source(tool: ToolName, url: &str, title: &str, excerpt: &str) {
    let _ = WEB_CALL.try_with(|call| {
        if call.owner.is_none() || call.tool != tool {
            return;
        }
        let Some(url) = canonical_url(url) else {
            return;
        };
        if super::redact::redact_str(&url) != url {
            return;
        }
        let kind = match tool {
            ToolName::WebSearch => "search_hit",
            ToolName::WebFetch => "fetched_page",
            _ => return,
        };
        let mut sources = call.sources.lock();
        if sources.len() < MAX_SOURCES_PER_CALL {
            sources.push(Source {
                url,
                title: super::redact::redact_str(title).chars().take(200).collect(),
                excerpt: super::redact::redact_str(excerpt)
                    .chars()
                    .take(1000)
                    .collect(),
                kind,
                evidence_session_id: call.session.clone(),
                call_id: call.call_id.clone(),
                accessed_at: crate::types::now_iso(),
            });
        }
    });
}

pub(super) fn canonical_url(value: &str) -> Option<String> {
    if value.len() > 4096 || value.chars().any(char::is_control) {
        return None;
    }
    let mut url = reqwest::Url::parse(value.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    if url.query_pairs().any(|(key, _)| {
        let key = key.to_ascii_lowercase();
        key.contains("token")
            || key.contains("secret")
            || key.contains("password")
            || key.contains("api_key")
            || key == "key"
    }) {
        return None;
    }
    url.set_fragment(None);
    // Url 只规范化 scheme/host；路径、查询和尾斜杠仍具有实际语义。
    Some(url.to_string())
}

/// 模型文字中的 URL 最多只能引用已有来源，不得向来源编号表增加任何项目。
pub(super) fn filter_model_urls(text: &str, sources: &[Source]) -> String {
    static URLS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let regex = URLS.get_or_init(|| regex::Regex::new(r#"(?i)https?://[^\s<>\"'`]+"#).unwrap());
    regex
        .replace_all(text, |captures: &regex::Captures<'_>| {
            let raw =
                captures[0].trim_end_matches([']', ')', '}', ',', '.', ';', '，', '。', '；']);
            canonical_url(raw)
                .and_then(|url| sources.iter().find(|source| source.url == url))
                .map(|source| source.url.clone())
                .unwrap_or_else(|| "（未核实链接已移除）".into())
                + &captures[0][raw.len()..]
        })
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_urls_keep_path_query_case_and_slash_but_reject_credentials() {
        assert_eq!(
            canonical_url("https://Example.COM/Doc?q=Value#section").as_deref(),
            Some("https://example.com/Doc?q=Value")
        );
        assert_ne!(
            canonical_url("https://example.com/Doc"),
            canonical_url("https://example.com/doc")
        );
        assert_ne!(
            canonical_url("https://example.com/page"),
            canonical_url("https://example.com/page/")
        );
        assert_ne!(
            canonical_url("https://example.com/?q=Value"),
            canonical_url("https://example.com/?q=value")
        );
        for invalid in [
            "file:///etc/passwd",
            "https://user:secret@example.com",
            "https://example.com/\nother",
        ] {
            assert!(canonical_url(invalid).is_none());
        }
    }

    #[tokio::test]
    async fn only_successful_scoped_calls_can_commit_sources_and_secrets_are_not_evidence() {
        let collector = Collector::default();
        collector
            .scope_boxed(Box::pin(async {
                let failed = WebCall::new("child", "failed-call", ToolName::WebFetch);
                failed
                    .scope_boxed(Box::pin(async {
                        record_source(
                            ToolName::WebFetch,
                            "https://example.test/failure",
                            "",
                            "not committed",
                        );
                    }))
                    .await;
                failed.finish(false, &ToolRedactor::from_args(&serde_json::json!({})));
                let call = WebCall::new("child", "real-call", ToolName::WebSearch);
                call.scope_boxed(Box::pin(async {
                    record_source(
                        ToolName::WebFetch,
                        "https://example.test/wrong-tool",
                        "",
                        "ignored",
                    );
                    record_source(
                        ToolName::WebSearch,
                        "https://example.test/real",
                        "actual backend",
                        "real excerpt",
                    );
                    record_source(
                        ToolName::WebSearch,
                        "https://example.test/private?api_key=secret-canary",
                        "",
                        "secret",
                    );
                }))
                .await;
                call.finish(true, &ToolRedactor::from_args(&serde_json::json!({})));
            }))
            .await;
        let evidence = collector.snapshot();
        assert_eq!(evidence.calls, 2);
        assert_eq!(evidence.failed_calls, 1);
        assert_eq!(evidence.sources.len(), 1);
        assert_eq!(evidence.sources[0].url, "https://example.test/real");
        assert_eq!(evidence.sources[0].call_id, "real-call");
        assert_eq!(evidence.sources[0].evidence_session_id, "child");
    }
}
