//! Records provider requests, responses, usage, and timing.
use std::{
    sync::{
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
        Arc,
    },
    time::Instant,
};

use tokio::sync::Mutex;

use crate::{
    model::{NewLlmCall, Usage},
    store::{BufferedLlmChunk, Store},
    Result,
};

use super::{is_valid_response_event, FinishReason, ModelEvent};

pub(crate) fn recorded_headers(
    config: &crate::config::ProviderConfig,
    defaults: &[(&str, &str)],
) -> serde_json::Value {
    let mut output = serde_json::Map::new();
    for (name, value) in defaults {
        output.insert((*name).into(), (*value).into());
    }
    for (name, value) in &config.custom_headers {
        if crate::model::is_sensitive_header(name.as_str()) {
            continue;
        }
        if let Ok(value) = value.to_str() {
            output.insert(name.as_str().into(), value.into());
        }
    }
    serde_json::Value::Object(output)
}

#[derive(Clone)]
pub struct CallRecorder {
    inner: Arc<Inner>,
}

pub(crate) struct CancelOnDrop {
    recorder: CallRecorder,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.recorder.is_finished() {
            return;
        }
        let recorder = self.recorder.clone();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                call_id = recorder.call_id(),
                "unfinished LLM call dropped outside Tokio runtime"
            );
            return;
        };
        runtime.spawn(async move {
            if let Err(error) = recorder.cancelled().await {
                tracing::warn!(call_id = recorder.call_id(), %error, "failed to mark dropped LLM call cancelled");
            }
        });
    }
}

struct Inner {
    store: Store,
    base_call: NewLlmCall,
    detailed: bool,
    attempt: Mutex<AttemptState>,
    next_generation: AtomicU64,
    finished: AtomicBool,
    thinking_chars: AtomicU64,
    effort_fallback_retries: AtomicI64,
    thinking_degraded: std::sync::Mutex<Vec<String>>,
    max_tokens_fallback: AtomicBool,
}

struct AttemptState {
    call_id: String,
    started: Instant,
    next_chunk: AtomicI64,
    chunks: ChunkBuffer,
    first_text_recorded: AtomicBool,
    first_valid_response_recorded: AtomicBool,
    /// 最近一次实际发送的请求头：换挡重发要沿用同一份头（鉴权、自定义头都不变）。
    headers: Option<serde_json::Value>,
}

impl AttemptState {
    fn new(call_id: String) -> Self {
        Self {
            call_id,
            started: Instant::now(),
            next_chunk: AtomicI64::new(0),
            chunks: ChunkBuffer::default(),
            first_text_recorded: AtomicBool::new(false),
            first_valid_response_recorded: AtomicBool::new(false),
            headers: None,
        }
    }
}

#[derive(Default)]
struct ChunkBuffer {
    chunks: Vec<BufferedLlmChunk>,
    bytes: usize,
    first_chunk_at: Option<Instant>,
    generation: u64,
}

const MAX_BUFFERED_CHUNKS: usize = 32;
const MAX_BUFFERED_BYTES: usize = 256 * 1024;
const MAX_BUFFER_AGE: std::time::Duration = std::time::Duration::from_millis(50);

impl CallRecorder {
    pub async fn start(store: Store, mut call: NewLlmCall) -> Result<Self> {
        call.detailed = store.detailed_logging().await?;
        store.start_llm_call(&call).await?;
        Ok(Self {
            inner: Arc::new(Inner {
                store,
                base_call: call.clone(),
                detailed: call.detailed,
                attempt: Mutex::new(AttemptState::new(call.call_id.clone())),
                next_generation: AtomicU64::new(0),
                finished: AtomicBool::new(false),
                thinking_chars: AtomicU64::new(0),
                effort_fallback_retries: AtomicI64::new(0),
                thinking_degraded: std::sync::Mutex::new(Vec::new()),
                max_tokens_fallback: AtomicBool::new(false),
            }),
        })
    }

    pub fn detailed(&self) -> bool {
        self.inner.detailed
    }

    pub fn is_finished(&self) -> bool {
        self.inner.finished.load(Ordering::Acquire)
    }

    pub(crate) fn cancel_on_drop(&self) -> CancelOnDrop {
        CancelOnDrop {
            recorder: self.clone(),
        }
    }

    pub(crate) fn add_thinking_chars(&self, chars: usize) {
        self.inner
            .thinking_chars
            .fetch_add(chars as u64, Ordering::Relaxed);
    }

    pub(crate) fn record_effort_fallback(&self) {
        self.inner
            .effort_fallback_retries
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_thinking_degraded(&self, reason: &str) {
        if reason.trim().is_empty() {
            return;
        }
        let mut reasons = self
            .inner
            .thinking_degraded
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if !reasons.iter().any(|existing| existing == reason) {
            reasons.push(reason.to_owned());
        }
    }

    pub(crate) fn record_max_tokens_fallback(&self) {
        self.inner
            .max_tokens_fallback
            .store(true, Ordering::Release);
    }

    pub async fn request(
        &self,
        headers: serde_json::Value,
        body: &serde_json::Value,
    ) -> Result<()> {
        let mut attempt = self.inner.attempt.lock().await;
        // 无论 detailed 开关如何都缓存头：换挡重发时调用方只给新正文，头必须沿用
        // 第一次真正发送的那一份（鉴权头、自定义头、内容类型都在里面）。
        attempt.headers = Some(headers.clone());
        self.inner
            .store
            .record_llm_request(&attempt.call_id, &headers, body, self.inner.detailed)
            .await?;
        Ok(())
    }

    /// 换挡重发前更新"实际请求"：正文换成真正发出的那一份，并同步生效强度。
    ///
    /// 头沿用第一次真正发送的那一份；`record_llm_request` 是 UPSERT，detailed 模式下
    /// 第二次记录会覆盖第一次而不是撞主键。非 detailed 模式只更新字节数。
    pub(crate) async fn adjusted_request(
        &self,
        body: &serde_json::Value,
        effort: Option<&str>,
    ) -> Result<()> {
        let (call_id, headers) = {
            let attempt = self.inner.attempt.lock().await;
            (
                attempt.call_id.clone(),
                attempt
                    .headers
                    .clone()
                    .unwrap_or_else(|| serde_json::json!({})),
            )
        };
        self.inner
            .store
            .record_llm_request(&call_id, &headers, body, self.inner.detailed)
            .await?;
        self.inner
            .store
            .record_llm_effective_effort(&call_id, effort)
            .await
    }

    pub async fn response_headers(&self, status: u16) -> Result<()> {
        let attempt = self.inner.attempt.lock().await;
        self.inner
            .store
            .record_llm_response_headers(&attempt.call_id, elapsed_ms(attempt.started), status)
            .await
    }

    pub async fn response_chunk(&self, data: &[u8]) -> Result<()> {
        let mut attempt = self.inner.attempt.lock().await;
        if self.is_finished() {
            return Ok(());
        }
        let seq = attempt.next_chunk.fetch_add(1, Ordering::Relaxed);
        let schedule_flush = if attempt.chunks.chunks.is_empty() {
            attempt.chunks.generation = self
                .inner
                .next_generation
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_add(1);
            attempt.chunks.first_chunk_at = Some(Instant::now());
            Some(attempt.chunks.generation)
        } else {
            None
        };
        attempt.chunks.bytes += data.len();
        let elapsed = elapsed_ms(attempt.started);
        attempt.chunks.chunks.push(if self.inner.detailed {
            BufferedLlmChunk::new(seq, elapsed, data)
        } else {
            BufferedLlmChunk::metrics(seq, elapsed, data.len())
        });
        let expired = attempt
            .chunks
            .first_chunk_at
            .is_some_and(|started| started.elapsed() >= MAX_BUFFER_AGE);
        if attempt.chunks.chunks.len() >= MAX_BUFFERED_CHUNKS
            || attempt.chunks.bytes >= MAX_BUFFERED_BYTES
            || expired
        {
            self.flush_locked(&mut attempt).await?;
        }
        drop(attempt);
        if let Some(generation) = schedule_flush {
            let recorder = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(MAX_BUFFER_AGE).await;
                if let Err(error) = recorder.flush_generation(generation).await {
                    tracing::warn!(call_id = recorder.call_id(), %error, "failed to flush LLM response chunks");
                }
            });
        }
        Ok(())
    }

    pub async fn event(&self, event: &ModelEvent) -> Result<()> {
        let attempt = self.inner.attempt.lock().await;
        if is_valid_response_event(event)
            && attempt
                .first_valid_response_recorded
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            if let Err(error) = self
                .inner
                .store
                .record_llm_first_valid_response(&attempt.call_id, elapsed_ms(attempt.started))
                .await
            {
                attempt
                    .first_valid_response_recorded
                    .store(false, Ordering::Release);
                return Err(error);
            }
        }
        drop(attempt);

        match event {
            ModelEvent::TextDelta(delta) if !delta.trim().is_empty() => {
                let attempt = self.inner.attempt.lock().await;
                if attempt
                    .first_text_recorded
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    if let Err(error) = self
                        .inner
                        .store
                        .record_llm_first_text(&attempt.call_id, elapsed_ms(attempt.started))
                        .await
                    {
                        attempt.first_text_recorded.store(false, Ordering::Release);
                        return Err(error);
                    }
                }
            }
            ModelEvent::ThinkingDelta(delta) => self.add_thinking_chars(delta.chars().count()),
            ModelEvent::Usage(usage) => self.usage(*usage).await?,
            ModelEvent::Done(reason) => self.completed(*reason).await?,
            _ => {}
        }
        Ok(())
    }

    pub async fn usage(&self, usage: Usage) -> Result<()> {
        let attempt = self.inner.attempt.lock().await;
        self.inner
            .store
            .record_llm_usage(&attempt.call_id, usage)
            .await
    }

    pub async fn completed(&self, reason: FinishReason) -> Result<()> {
        self.finish("completed", Some(finish_reason(reason)), None, None)
            .await
    }

    pub async fn failed(&self, error: &crate::Error) -> Result<()> {
        // 观测里的失败分类必须是稳定码，诊断文本脱敏且限长：这一段会长期留在
        // `llm_calls.error_message`，也是桌面端"复制诊断"的来源之一。
        let call_id = self.call_id();
        tracing::warn!(
            call_id = %call_id,
            error_code = error.code(),
            status = ?error.upstream_status(),
            app_version = crate::diagnostics::app_version().unwrap_or("unknown"),
            detail = %error.diagnostic_message(),
            "LLM call failed"
        );
        self.finish(
            "error",
            None,
            Some(error.code()),
            Some(&error.diagnostic_message()),
        )
        .await
    }

    pub async fn cancelled(&self) -> Result<()> {
        self.finish("cancelled", None, None, None).await
    }

    async fn finish(
        &self,
        status: &str,
        reason: Option<&str>,
        error_kind: Option<&str>,
        error_message: Option<&str>,
    ) -> Result<()> {
        if self.is_finished() {
            return Ok(());
        }
        let mut attempt = self.inner.attempt.lock().await;
        if self.is_finished() {
            return Ok(());
        }
        self.flush_locked(&mut attempt).await?;
        let thinking_chars = self
            .inner
            .thinking_chars
            .load(Ordering::Relaxed)
            .min(i64::MAX as u64) as i64;
        let effort_fallback_retries = self.inner.effort_fallback_retries.load(Ordering::Relaxed);
        let thinking_degraded = {
            let reasons = self
                .inner
                .thinking_degraded
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            (!reasons.is_empty()).then(|| reasons.join(","))
        };
        let max_tokens_fallback = self.inner.max_tokens_fallback.load(Ordering::Acquire);
        self.inner
            .store
            .record_llm_fidelity(
                &attempt.call_id,
                thinking_chars,
                effort_fallback_retries,
                thinking_degraded.as_deref(),
                max_tokens_fallback,
            )
            .await?;
        self.inner
            .store
            .finish_llm_call(
                &attempt.call_id,
                status,
                reason,
                elapsed_ms(attempt.started),
                error_kind,
                error_message,
            )
            .await?;
        self.inner.finished.store(true, Ordering::Release);
        Ok(())
    }

    async fn flush_generation(&self, generation: u64) -> Result<()> {
        let mut attempt = self.inner.attempt.lock().await;
        if attempt.chunks.generation != generation {
            return Ok(());
        }
        self.flush_locked(&mut attempt).await
    }

    async fn flush_locked(&self, attempt: &mut AttemptState) -> Result<()> {
        let buffer = &mut attempt.chunks;
        if buffer.chunks.is_empty() {
            return Ok(());
        }
        let chunks = std::mem::take(&mut buffer.chunks);
        buffer.bytes = 0;
        buffer.first_chunk_at = None;
        if let Err(error) = self
            .inner
            .store
            .record_llm_chunks(&attempt.call_id, &chunks, self.inner.detailed)
            .await
        {
            buffer.bytes = chunks.iter().map(|chunk| chunk.byte_count).sum();
            buffer.first_chunk_at = Some(Instant::now());
            buffer.chunks = chunks;
            return Err(error);
        }
        Ok(())
    }

    pub(crate) fn call_id(&self) -> String {
        self.inner
            .attempt
            .try_lock()
            .map(|attempt| attempt.call_id.clone())
            .unwrap_or_else(|_| self.inner.base_call.call_id.clone())
    }
}

fn elapsed_ms(started: Instant) -> i64 {
    started.elapsed().as_millis().min(i64::MAX as u128) as i64
}

fn finish_reason(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::Stop => "stop",
        FinishReason::Length => "length",
        FinishReason::ToolUse => "tool_use",
    }
}

#[cfg(test)]
mod tests {
    use crate::model::{
        ModelConfigInput, ModelType, NewLlmCall, ProviderType, OPENAI_CHAT_ENDPOINT,
    };

    use super::*;

    #[tokio::test]
    async fn dropping_an_unfinished_call_guard_marks_the_call_cancelled() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        let model = store
            .create_model(&ModelConfigInput {
                sort_order: 0,
                display_name: "Test Model".into(),
                group_name: None,
                model_type: ModelType::OpenAi,
                model_family: Default::default(),
                base_url: "https://example.com/v1/chat/completions".into(),
                use_full_url: true,
                api_key: "test-key".into(),
                tooltip_data: "Test Model".into(),
                model_id: "test-model".into(),
                reasoning_effort: None,
                openai_endpoint: OPENAI_CHAT_ENDPOINT.into(),
                openai_extra_params_enabled: false,
                openai_extra_params: serde_json::json!({}),
                custom_headers_enabled: false,
                custom_headers: serde_json::json!({}),
                anthropic_extra_params_enabled: false,
                anthropic_extra_params: serde_json::json!({}),
                context_window_tokens: None,
                max_completion_tokens: None,
                anthropic_max_tokens: None,
                anthropic_thinking_effort: None,
                thinking_budget_tokens: None,
            })
            .await
            .unwrap();
        let recorder = CallRecorder::start(
            store.clone(),
            NewLlmCall {
                purpose: crate::model::CallPurpose::Chat,
                client_source: crate::model::CallClient::Internal,
                call_id: "cancel-on-drop".into(),
                run_id: "run".into(),
                conversation_id: "conversation".into(),
                provider_call_index: 0,
                model_hash: model.model_hash,
                provider_type: ProviderType::OpenAiChat,
                provider_url: "https://example.com".into(),
                request_type: ProviderType::OpenAiChat,
                request_url: "https://example.com/v1/chat/completions".into(),
                model_id: "test-model".into(),
                display_name: "Test Model".into(),
                reasoning_effort: None,
                fast: false,
                message_count: 1,
                tool_count: 0,
                detailed: false,
            },
        )
        .await
        .unwrap();

        drop(recorder.cancel_on_drop());

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            let status: String =
                sqlx::query_scalar("SELECT status FROM llm_calls WHERE call_id = ?")
                    .bind("cancel-on-drop")
                    .fetch_one(store.pool())
                    .await
                    .unwrap();
            if status == "cancelled" {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "unfinished recorder stayed running after its stream was dropped"
            );
            tokio::task::yield_now().await;
        }
    }

    async fn recorder_with_store(
        call_id: &str,
        detailed: bool,
    ) -> (tempfile::TempDir, Store, CallRecorder) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&format!(
            "sqlite://{}",
            directory.path().join("test.db").display()
        ))
        .await
        .unwrap();
        store.set_detailed_logging(detailed).await.unwrap();
        let model = store
            .create_model(&ModelConfigInput {
                sort_order: 0,
                display_name: "Test Model".into(),
                group_name: None,
                model_type: ModelType::OpenAi,
                model_family: Default::default(),
                base_url: "https://example.com/v1/chat/completions".into(),
                use_full_url: true,
                api_key: "test-key".into(),
                tooltip_data: "Test Model".into(),
                model_id: "test-model".into(),
                reasoning_effort: None,
                openai_endpoint: OPENAI_CHAT_ENDPOINT.into(),
                openai_extra_params_enabled: false,
                openai_extra_params: serde_json::json!({}),
                custom_headers_enabled: false,
                custom_headers: serde_json::json!({}),
                anthropic_extra_params_enabled: false,
                anthropic_extra_params: serde_json::json!({}),
                context_window_tokens: None,
                max_completion_tokens: None,
                anthropic_max_tokens: None,
                anthropic_thinking_effort: None,
                thinking_budget_tokens: None,
            })
            .await
            .unwrap();
        let recorder = CallRecorder::start(
            store.clone(),
            NewLlmCall {
                purpose: crate::model::CallPurpose::Chat,
                client_source: crate::model::CallClient::Internal,
                call_id: call_id.into(),
                run_id: "run".into(),
                conversation_id: "conversation".into(),
                provider_call_index: 0,
                model_hash: model.model_hash,
                provider_type: ProviderType::OpenAiChat,
                provider_url: "https://example.com".into(),
                request_type: ProviderType::OpenAiChat,
                request_url: "https://example.com/v1/chat/completions".into(),
                model_id: "test-model".into(),
                display_name: "Test Model".into(),
                reasoning_effort: Some("xhigh".into()),
                fast: false,
                message_count: 1,
                tool_count: 0,
                detailed,
            },
        )
        .await
        .unwrap();
        (directory, store, recorder)
    }

    /// 换挡重发：实际请求正文与生效强度都要更新，但请求头沿用第一次。
    #[tokio::test]
    async fn an_adjusted_request_replaces_the_body_but_keeps_the_headers() {
        let (_directory, store, recorder) = recorder_with_store("adjusted", true).await;
        let headers =
            serde_json::json!({"authorization": "[redacted]", "content-type": "application/json"});

        recorder
            .request(
                headers.clone(),
                &serde_json::json!({"messages": [], "reasoning_effort": "xhigh"}),
            )
            .await
            .unwrap();
        recorder
            .adjusted_request(
                &serde_json::json!({"messages": [], "reasoning_effort": "high"}),
                Some("high"),
            )
            .await
            .unwrap();

        let call = store.llm_call("adjusted").await.unwrap().unwrap();
        assert_eq!(call.reasoning_effort.as_deref(), Some("high"));
        let request = store.llm_call_request("adjusted").await.unwrap().unwrap();
        assert_eq!(request.body["reasoning_effort"], "high");
        assert_eq!(request.headers, headers);
    }

    /// 失败记录保存稳定码与脱敏诊断：桌面端复制诊断与 `llm_calls` 都读这两个字段。
    #[tokio::test]
    async fn a_failed_call_records_the_stable_code_and_a_redacted_diagnostic() {
        let (_directory, store, recorder) = recorder_with_store("failed", false).await;

        recorder.response_headers(400).await.unwrap();
        recorder
            .failed(&crate::Error::UpstreamRejected {
                label: "OpenAI Chat".into(),
                status: 400,
                body: "bad key sk-live-secret-999 at https://user:pass@example.com/v1?key=abc"
                    .into(),
                retry_after_secs: None,
            })
            .await
            .unwrap();

        let call = store.llm_call("failed").await.unwrap().unwrap();
        assert_eq!(call.status, "error");
        assert_eq!(call.error_kind.as_deref(), Some("BYOK-UPSTREAM_HTTP"));
        assert_eq!(call.http_status, Some(400));
        let message = call.error_message.unwrap();
        assert!(message.contains("BYOK-UPSTREAM_HTTP"), "{message}");
        assert!(!message.contains("sk-live-secret-999"), "{message}");
        assert!(!message.contains("pass"), "{message}");
    }
}
