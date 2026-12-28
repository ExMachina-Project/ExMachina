//! 单次辅助调用的宿主约束。任务局部，不改变普通聊天的重试/Key轮换行为。
use super::*;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

pub(super) struct SingleAttempt {
    pub deadline: tokio::time::Instant,
    pub max_response_bytes: usize,
    sent: AtomicBool,
}
tokio::task_local! { static SINGLE_ATTEMPT: Arc<SingleAttempt>; }

pub(super) fn current_single_attempt() -> Option<Arc<SingleAttempt>> {
    SINGLE_ATTEMPT.try_with(Arc::clone).ok()
}

/// 仅限本机provider实现遵守的单次传输；不得用作独立的材料外发/费用授权。
#[cfg(test)]
pub(crate) async fn chat_single_attempt(
    provider: &dyn LlmProvider,
    request: ChatRequest,
    deadline: tokio::time::Instant,
    max_response_bytes: usize,
) -> anyhow::Result<ChatResponse> {
    chat_single_attempt_checked(provider, request, deadline, max_response_bytes, || Ok(())).await
}

/// 传输领取前每次恢复provider future都重读宿主约束，不跨await持业务锁。
/// 已发送请求不因普通steering被宣称撤回；更正仍在下一安全检查点应用。
/// Ready回执交给调用方先记录真实用量，再按原截止/权限决定是否交付正文。
/// 此检查不提供独立材料外发或费用授权，也不重试已领取的传输。
pub(crate) async fn chat_single_attempt_checked(
    provider: &dyn LlmProvider,
    request: ChatRequest,
    deadline: tokio::time::Instant,
    max_response_bytes: usize,
    mut check: impl FnMut() -> anyhow::Result<()>,
) -> anyhow::Result<ChatResponse> {
    use std::future::Future;
    anyhow::ensure!(
        deadline > tokio::time::Instant::now() && (1..=1024 * 1024).contains(&max_response_bytes),
        "单次模型调用预算无效"
    );
    anyhow::ensure!(
        current_single_attempt().is_none(),
        "不能嵌套领取单次模型传输预算"
    );
    let policy = Arc::new(SingleAttempt {
        deadline,
        max_response_bytes,
        sent: AtomicBool::new(false),
    });
    SINGLE_ATTEMPT
        .scope(policy.clone(), async {
            let call = provider.chat(request);
            tokio::pin!(call);
            let checked = std::future::poll_fn(|context| {
                if !policy.sent.load(Ordering::Acquire) {
                    if let Err(error) = check() {
                        return std::task::Poll::Ready(Err(error));
                    }
                }
                if tokio::time::Instant::now() >= deadline {
                    return std::task::Poll::Ready(Err(anyhow::anyhow!(
                        "原模型请求截止已到；发送或用量可能未知，不重试"
                    )));
                }
                call.as_mut().poll(context)
            });
            tokio::time::timeout_at(deadline, checked)
                .await
                .map_err(|_| anyhow::anyhow!("单次模型调用总截止已到，发送/用量可能未知，不重试"))?
        })
        .await
}

impl SingleAttempt {
    pub async fn send(
        &self,
        request: reqwest::RequestBuilder,
    ) -> anyhow::Result<reqwest::Response> {
        anyhow::ensure!(
            tokio::time::Instant::now() < self.deadline,
            "模型发送前已超时"
        );
        let mut request = request
            .build()
            .map_err(|_| anyhow::anyhow!("单次模型请求构造失败"))?;
        let remaining = self
            .deadline
            .saturating_duration_since(tokio::time::Instant::now());
        anyhow::ensure!(!remaining.is_zero(), "模型发送前已超时");
        *request.timeout_mut() = Some(remaining);
        // 不继承可重放连接/重定向行为，不在失败时回退到另一个client。
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .retry(reqwest::retry::never())
            .pool_max_idle_per_host(0)
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .build()
            .map_err(|_| anyhow::anyhow!("单次模型传输客户端不可用"))?;
        anyhow::ensure!(
            tokio::time::Instant::now() < self.deadline,
            "模型传输准备超过原截止，未领取发送"
        );
        anyhow::ensure!(
            self.sent
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok(),
            "本次模型请求已领取发送，禁止重试、Key轮换或重新发送"
        );
        tokio::time::timeout_at(self.deadline, client.execute(request))
            .await
            .map_err(|_| anyhow::anyhow!("单次模型发送超时，结果可能未知"))?
            .map_err(|error| {
                OpenAiCompatibleProvider::transport_error("单次模型发送失败（不会重试）", error)
            })
    }
}

pub(super) async fn read_chat_bytes(response: reqwest::Response) -> anyhow::Result<Vec<u8>> {
    let Some(policy) = current_single_attempt() else {
        return Ok(response.bytes().await?.to_vec());
    };
    anyhow::ensure!(
        response
            .content_length()
            .is_none_or(|length| length <= policy.max_response_bytes as u64),
        "单次模型响应声明超过硬上限"
    );
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = tokio::time::timeout_at(policy.deadline, stream.next())
        .await
        .map_err(|_| anyhow::anyhow!("单次模型响应读取超时"))?
    {
        let chunk = chunk.map_err(|error| {
            OpenAiCompatibleProvider::transport_error("单次模型响应读取失败", error)
        })?;
        anyhow::ensure!(
            bytes.len().saturating_add(chunk.len()) <= policy.max_response_bytes,
            "单次模型响应超过硬上限"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub(super) async fn read_chat_json(
    response: reqwest::Response,
) -> anyhow::Result<serde_json::Value> {
    if current_single_attempt().is_none() {
        return response
            .json()
            .await
            .map_err(|_| anyhow::anyhow!("模型响应不是有效 JSON"));
    }
    serde_json::from_slice(&read_chat_bytes(response).await?)
        .map_err(|_| anyhow::anyhow!("模型响应不是有效 JSON"))
}

#[cfg(test)]
mod checked_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    // 仅模拟本地发送领取边界，不向网络/真实provider发请求。
    struct PausedProvider {
        entered: tokio::sync::Notify,
        resume: tokio::sync::Notify,
        claimed_before_wait: bool,
        sends: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl LlmProvider for PausedProvider {
        fn name(&self) -> &'static str {
            "isolated-checked-provider"
        }
        async fn chat(&self, _: ChatRequest) -> anyhow::Result<ChatResponse> {
            if self.claimed_before_wait {
                current_single_attempt()
                    .unwrap()
                    .sent
                    .store(true, Ordering::Release);
                self.sends.fetch_add(1, Ordering::SeqCst);
            }
            self.entered.notify_one();
            self.resume.notified().await;
            if !self.claimed_before_wait {
                current_single_attempt()
                    .unwrap()
                    .sent
                    .store(true, Ordering::Release);
                self.sends.fetch_add(1, Ordering::SeqCst);
            }
            Ok(ChatResponse {
                content: "receipt".into(),
                prompt_tokens: 3,
                completion_tokens: 2,
                ..Default::default()
            })
        }
        async fn stream(
            &self,
            _: ChatRequest,
            _: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
        ) -> anyhow::Result<ChatResponse> {
            anyhow::bail!("此夹具不得创建隐藏流或回退")
        }
    }

    #[tokio::test]
    async fn 发送领取前等待后复核_拒绝旧材料但已发送请求保留真实回执() {
        for claimed in [false, true] {
            let provider = PausedProvider {
                entered: Default::default(),
                resume: Default::default(),
                claimed_before_wait: claimed,
                sends: AtomicUsize::new(0),
            };
            let current = AtomicBool::new(true);
            let call = chat_single_attempt_checked(
                &provider,
                ChatRequest::new("fixture", vec![ChatMessage::user("source")]),
                tokio::time::Instant::now() + std::time::Duration::from_secs(3),
                4096,
                || {
                    anyhow::ensure!(current.load(Ordering::Acquire), "旧来源版本已失效");
                    Ok(())
                },
            );
            tokio::pin!(call);
            tokio::select! {
                _ = provider.entered.notified() => {},
                result = &mut call => panic!("夹具尚未释放却已返回: {result:?}"),
            }
            current.store(false, Ordering::Release);
            provider.resume.notify_one();
            let result = call.await;
            assert_eq!(provider.sends.load(Ordering::SeqCst), usize::from(claimed));
            if claimed {
                let receipt = result.unwrap();
                assert_eq!((receipt.prompt_tokens, receipt.completion_tokens), (3, 2));
            } else {
                assert!(result.unwrap_err().to_string().contains("旧来源版本"));
            }
        }
    }
}
