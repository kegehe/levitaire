use crate::config::AiConfig;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// AI 响应结果
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(dead_code)] // 非流式调用接口目前仅由测试使用，保留供后续接线
pub struct AiResponse {
    /// AI 回复的文本内容
    pub content: String,
    /// AI 的思考过程（仅当模型支持 extended thinking 时有值）
    pub thinking: Option<String>,
    /// 使用的模型名称
    pub model: String,
    /// 是否因触达输出上限而被截断（而不是模型自然结束）
    #[serde(default)]
    pub truncated: bool,
}

/// 流式调用的最终结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiStreamOutput {
    /// 完整文本
    pub content: String,
    /// 是否因触达输出上限而被截断
    pub truncated: bool,
}

/// AI 客户端封装（内部使用 Mutex 实现线程安全的配置更新）
pub struct AiService {
    inner: Mutex<AiServiceInner>,
    /// 每个请求独立的取消令牌；取消时唤醒网络等待并丢弃请求 future，释放连接。
    stream_cancellations: Mutex<StreamCancellationState>,
    next_stream_id: AtomicU64,
}

struct StreamCancellationState {
    active: HashMap<StreamRequestKey, Arc<CancellationToken>>,
    cancelled_before_start: HashSet<StreamRequestKey>,
}

/// Frontend counters restart when a Hook is remounted or a window reloads.
#[derive(Clone, PartialEq, Eq, Hash)]
struct StreamRequestKey {
    window_label: String,
    request_scope: String,
    request_id: u64,
}

impl StreamRequestKey {
    fn new(window_label: &str, request_id: u64, request_scope: Option<&str>) -> Self {
        Self {
            window_label: window_label.to_string(),
            request_scope: request_scope.unwrap_or_default().to_string(),
            request_id,
        }
    }
}

/// AI 服务内部实现
struct AiServiceInner {
    config: AiConfig,
    /// 延迟初始化的 HTTP 客户端（首次调用时创建，避免启动时 TLS 初始化开销）
    /// 外层 Mutex<AiServiceInner> 已提供互斥保护，无需再嵌套 Mutex
    http_client: Option<reqwest::Client>,
}

struct StreamCancellationGuard<'a> {
    service: &'a AiService,
    request_key: StreamRequestKey,
    token: Arc<CancellationToken>,
}

impl Drop for StreamCancellationGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.service.stream_cancellations.lock() {
            if guard
                .active
                .get(&self.request_key)
                .is_some_and(|token| Arc::ptr_eq(token, &self.token))
            {
                guard.active.remove(&self.request_key);
            }
        }
    }
}

impl AiServiceInner {
    /// 获取或延迟创建 HTTP 客户端
    fn get_client(&mut self) -> Result<reqwest::Client, String> {
        if let Some(ref client) = self.http_client {
            return Ok(client.clone());
        }
        let client = reqwest::Client::builder()
            // Anthropic 使用自定义头 x-api-key；reqwest 跨主机重定向时只会剥离
            // Authorization/Cookie 等固定头，不会剥离 x-api-key，恶意或配错的
            // base_url 返回一次 302 就能把 Key 带到别的域名。这里只跟随同主机重定向
            // （http→https、路径补斜杠等正常场景），跨主机一律停止。
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                // 自定义策略不会继承默认的 10 次上限，这里自己兜底，避免同主机
                // 循环重定向时无限跟随。
                if attempt.previous().len() >= 10 {
                    return attempt.stop();
                }
                // 与上一跳比较（不能用第一跳）：http→https 升级后若再被重定向回
                // http，仍必须阻断，否则 Key 会以明文发出。
                let previous_hop = attempt.previous().last();
                let same_host = previous_hop
                    .is_some_and(|previous| previous.host_str() == attempt.url().host_str());
                // 同主机也不允许 https → http。
                let downgrade_to_plain_http = previous_hop.is_some_and(|previous| {
                    previous.scheme() == "https" && attempt.url().scheme() != "https"
                });
                if same_host && !downgrade_to_plain_http {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .map_err(|e| format!("无法创建 HTTP 客户端: {}", e))?;
        self.http_client = Some(client.clone());
        Ok(client)
    }
}

// ─── 请求构建（纯函数）────────────────────────────────────────

/// 自动模式下输出上限的下限：短文本也留足空间，避免译文被过早截断。
const AUTO_MAX_TOKENS_FLOOR: u32 = 4096;
/// 自动模式下的上限：超过常见模型的最大输出量只会换来服务端 400，
/// 真正需要更大输出时用户可以在设置里显式指定。
const AUTO_MAX_TOKENS_CEIL: u32 = 16384;

/// 粗略估算 token 数：ASCII 约 4 字符 / token，非 ASCII（中日韩等）约 1 字符 / token。
fn estimate_tokens(text: &str) -> u32 {
    let mut ascii = 0u64;
    let mut non_ascii = 0u64;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            non_ascii += 1;
        }
    }
    (ascii.div_ceil(4) + non_ascii).min(u32::MAX as u64) as u32
}

/// 计算实际发送的输出上限。`configured` 为 0 时按输入长度自动估算：
/// 输出通常与输入同量级，翻译还可能更长，因此留 1.5 倍余量。
fn effective_max_tokens(configured: u32, prompt: &str) -> u32 {
    if configured > 0 {
        return configured;
    }
    estimate_tokens(prompt)
        .saturating_mul(3)
        .saturating_div(2)
        .clamp(AUTO_MAX_TOKENS_FLOOR, AUTO_MAX_TOKENS_CEIL)
}

/// 根据 API 类型构建请求体
fn build_request_body(
    api_type: &str,
    model: &str,
    prompt: &str,
    system_prompt: Option<&str>,
    configured_max_tokens: u32,
) -> serde_json::Value {
    match api_type {
        "openai" => {
            let mut messages: Vec<serde_json::Value> = Vec::new();
            if let Some(sys) = system_prompt {
                if !sys.is_empty() {
                    messages.push(serde_json::json!({ "role": "system", "content": sys }));
                }
            }
            messages.push(serde_json::json!({ "role": "user", "content": prompt }));
            let mut body = serde_json::json!({ "model": model, "messages": messages });
            // 自动模式不写 max_tokens：OpenAI 兼容服务会按模型上限决定输出长度，
            // 写死数值反而可能在模型上限更低时直接报错。
            if configured_max_tokens > 0 {
                body["max_tokens"] = serde_json::json!(configured_max_tokens);
            }
            body
        }
        _ => {
            // Anthropic 要求 max_tokens 必填，自动模式下按输入长度估算。
            let mut body = serde_json::json!({
                "model": model,
                "max_tokens": effective_max_tokens(configured_max_tokens, prompt),
                "messages": [{ "role": "user", "content": prompt }]
            });
            if let Some(sys) = system_prompt {
                if !sys.is_empty() {
                    body["system"] = serde_json::Value::String(sys.to_string());
                }
            }
            body
        }
    }
}

/// 根据 API 类型构建请求头
fn build_headers(api_type: &str, api_key: &str) -> Vec<(String, String)> {
    match api_type {
        "openai" => vec![("Authorization".to_string(), format!("Bearer {}", api_key))],
        _ => vec![
            ("x-api-key".to_string(), api_key.to_string()),
            ("anthropic-version".to_string(), "2023-06-01".to_string()),
        ],
    }
}

/// 服务端拒绝输出上限时使用的保守回退值，所有常见模型都接受。
const AUTO_MAX_TOKENS_FALLBACK: u32 = 4096;

/// 从 Anthropic 的 `max_tokens: 12000 > 8192, ...` 错误里解析出模型上限。
///
/// 解析失败时返回 None，由调用方回退到保守值。
fn parse_rejected_max_tokens_limit(error_body: &str) -> Option<u32> {
    let lower = error_body.to_lowercase();
    let marker = "max_tokens";
    let start = lower.find(marker)? + marker.len();
    let rest = lower[start..].trim_start();
    // 只接受显式的 `max_tokens: <请求值> > <模型上限>` 形态，避免把其他错误里的
    // 数字（例如上下文长度 `195000 + 6000 > 200000`）误当成输出上限。
    let rest = rest.strip_prefix(':')?.trim_start();
    let after_gt = &rest[rest.find('>')? + 1..];
    let digits: String = after_gt
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse::<u32>().ok().filter(|limit| *limit > 0)
}

/// 错误是否为「输入超出模型上下文窗口」而非输出上限。
fn is_context_limit_error(lower_body: &str) -> bool {
    lower_body.contains("context limit")
        || lower_body.contains("context window")
        || lower_body.contains("context length")
        || lower_body.contains("too many tokens")
}

/// 服务端因输出上限拒绝请求时，返回用于重试一次的请求体；无法判断时返回 None。
///
/// 各模型的最大输出差别很大（Claude 3 为 4096、Claude 3.5 为 8192、新模型可达数万），
/// 在客户端维护模型上限表既易过期又覆盖不了第三方服务，因此让服务端先判定：
/// 自动模式下被拒绝时，尽量按错误里给出的模型上限重试一次，解析不出则用保守值。
fn retry_body_on_output_limit(
    status: reqwest::StatusCode,
    error_body: &str,
    body: &serde_json::Value,
    configured_max_tokens: u32,
) -> Option<serde_json::Value> {
    if status != reqwest::StatusCode::BAD_REQUEST
        && status != reqwest::StatusCode::UNPROCESSABLE_ENTITY
    {
        return None;
    }
    let lower = error_body.to_lowercase();
    let mut adjusted = body.clone();
    if lower.contains("max_completion_tokens") {
        // 推理模型只接受 max_completion_tokens。自动模式本就没有发送 max_tokens，
        // 出现该错误说明是用户显式配置的值，迁移到新参数即可。
        if configured_max_tokens == 0 {
            return None;
        }
        adjusted.as_object_mut()?.remove("max_tokens");
        adjusted["max_completion_tokens"] = serde_json::json!(configured_max_tokens);
        return Some(adjusted);
    }
    // 自动模式下服务端嫌 max_tokens 过大（或要求必须提供）时，用可接受的值重试。
    // 上下文窗口超限同样会出现 max_tokens 字样（如 "input length and max_tokens
    // exceed context limit"），那类错误调大/重试 max_tokens 无法解决，直接放行报错。
    if configured_max_tokens == 0 && lower.contains("max_tokens") && !is_context_limit_error(&lower)
    {
        let fallback = parse_rejected_max_tokens_limit(error_body)
            .unwrap_or(AUTO_MAX_TOKENS_FALLBACK)
            .min(AUTO_MAX_TOKENS_CEIL);
        adjusted["max_tokens"] = serde_json::json!(fallback);
        return Some(adjusted);
    }
    None
}

/// Anthropic 的哪些结束原因代表输出被截断，而不是模型自然结束。
///
/// - `max_tokens`：触达请求的输出上限；
/// - `model_context_window_exceeded`：触达模型上下文窗口，回答同样被在半途截断。
fn anthropic_stop_reason_truncated(reason: &str) -> bool {
    matches!(reason, "max_tokens" | "model_context_window_exceeded")
}

/// 根据 API 类型解析响应中的 content、thinking，以及是否因输出上限被截断
#[allow(dead_code)] // 非流式 AiService::call 的解析辅助
fn extract_content_and_thinking(
    parsed: &serde_json::Value,
    api_type: &str,
) -> (String, Option<String>, bool) {
    match api_type {
        "openai" => {
            let choice = parsed
                .get("choices")
                .and_then(|c| c.as_array())
                .and_then(|arr| arr.first());
            let content = choice
                .and_then(|choice| choice.get("message"))
                .and_then(|msg| msg.get("content"))
                .and_then(|c| c.as_str())
                .unwrap_or("")
                .to_string();
            // finish_reason == "length" 表示触达 max_tokens 被截断，
            // 而不是模型自然结束（"stop"）。
            let truncated = choice
                .and_then(|choice| choice.get("finish_reason"))
                .and_then(|reason| reason.as_str())
                == Some("length");
            (content, None, truncated)
        }
        _ => {
            let content_blocks = parsed.get("content").and_then(|c| c.as_array());
            let content = content_blocks
                .and_then(|arr| {
                    arr.iter()
                        .find(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
                        .and_then(|b| b.get("text"))
                        .and_then(|t| t.as_str())
                })
                .unwrap_or("")
                .to_string();
            let thinking = content_blocks
                .and_then(|arr| {
                    arr.iter()
                        .find(|b| b.get("type").and_then(|t| t.as_str()) == Some("thinking"))
                        .and_then(|b| b.get("thinking"))
                        .and_then(|t| t.as_str())
                })
                .map(|s| s.to_string());
            // Anthropic 用 stop_reason 表示输出被截断（而非自然结束）。
            let truncated = parsed
                .get("stop_reason")
                .and_then(|r| r.as_str())
                .is_some_and(anthropic_stop_reason_truncated);
            (content, thinking, truncated)
        }
    }
}

/// SSE 事件解析结果
#[derive(Debug, Default, PartialEq, Eq)]
struct SseChunk {
    /// 本次增量文本
    text: Option<String>,
    /// 本次事件是否报告了「输出被截断」
    truncated: bool,
    /// 本次事件是否代表流正常结束（finish_reason / stop_reason / message_stop）
    terminal: bool,
}

/// 解析 SSE 数据中的文本增量与结束原因
fn parse_sse_data(data: &str, api_type: &str) -> Result<SseChunk, String> {
    let parsed: serde_json::Value =
        serde_json::from_str(data).map_err(|e| format!("JSON 解析失败: {}", e))?;

    match api_type {
        "openai" => {
            // OpenAI 流式错误事件
            if let Some(error) = parsed.get("error") {
                let error_msg = error
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("未知流式错误");
                return Err(error_msg.to_string());
            }
            // OpenAI: choices[0].delta.content / choices[0].finish_reason
            let choice = parsed
                .get("choices")
                .and_then(|c| c.as_array())
                .and_then(|arr| arr.first());
            let delta_content = choice
                .and_then(|choice| choice.get("delta"))
                .and_then(|delta| delta.get("content"))
                .and_then(|c| c.as_str());
            let truncated = choice
                .and_then(|choice| choice.get("finish_reason"))
                .and_then(|reason| reason.as_str())
                == Some("length");
            // finish_reason 非空表示模型已正常结束（"stop"/"length" 等）。
            // 空字符串等价于 null（部分兼容服务用它表示「尚未结束」）。
            let terminal = choice
                .and_then(|choice| choice.get("finish_reason"))
                .and_then(|reason| reason.as_str())
                .is_some_and(|reason| !reason.is_empty());

            Ok(SseChunk {
                text: delta_content.map(|s| s.to_string()),
                truncated,
                terminal,
            })
        }
        _ => {
            // Anthropic: content_block_delta -> delta.text
            let event_type = parsed.get("type").and_then(|t| t.as_str()).unwrap_or("");
            match event_type {
                "content_block_delta" => {
                    let delta = parsed.get("delta").and_then(|d| d.get("text"));
                    Ok(SseChunk {
                        text: delta.and_then(|t| t.as_str()).map(|s| s.to_string()),
                        truncated: false,
                        terminal: false,
                    })
                }
                // message_delta 携带最终 stop_reason；被截断时 content 不完整。
                "message_delta" => {
                    let stop_reason = parsed
                        .get("delta")
                        .and_then(|d| d.get("stop_reason"))
                        .and_then(|r| r.as_str());
                    let truncated = stop_reason.is_some_and(anthropic_stop_reason_truncated);
                    Ok(SseChunk {
                        text: None,
                        truncated,
                        // 空字符串等价于 null（尚未结束）
                        terminal: stop_reason.is_some_and(|reason| !reason.is_empty()),
                    })
                }
                "error" => {
                    // Anthropic 流式错误事件
                    let error_msg = parsed
                        .get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(|m| m.as_str())
                        .unwrap_or("未知流式错误");
                    Err(error_msg.to_string())
                }
                "message_stop" => Ok(SseChunk {
                    terminal: true,
                    ..SseChunk::default()
                }),
                "message_start" | "content_block_start" | "content_block_stop" | "ping" => {
                    Ok(SseChunk::default())
                }
                _ => Ok(SseChunk::default()),
            }
        }
    }
}

fn process_sse_line<F>(
    line: &str,
    api_type: &str,
    full_content: &mut String,
    truncated: &mut bool,
    terminal: &mut bool,
    on_chunk: &F,
) -> Result<(), String>
where
    F: Fn(&str),
{
    let line = line.trim_end_matches('\r');
    let Some(rest) = line.strip_prefix("data:") else {
        return Ok(());
    };
    let data = rest.trim();
    if data == "[DONE]" {
        *terminal = true;
        return Ok(());
    }
    if data.is_empty() {
        return Ok(());
    }

    let chunk = parse_sse_data(data, api_type)?;
    *truncated |= chunk.truncated;
    *terminal |= chunk.terminal;
    if let Some(delta_text) = chunk.text {
        full_content.push_str(&delta_text);
        on_chunk(&delta_text);
    }
    Ok(())
}

// ─── AiService 实现 ──────────────────────────────────────────

impl AiService {
    pub fn new(config: AiConfig) -> Self {
        crate::utils::logger::log(
            "ai",
            &format!(
                "AI 服务初始化, base_url: {}, model: {}",
                crate::commands::redact_url_for_log(&config.base_url),
                config.model
            ),
        );
        Self {
            inner: Mutex::new(AiServiceInner {
                config,
                http_client: None,
            }),
            stream_cancellations: Mutex::new(StreamCancellationState {
                active: HashMap::new(),
                cancelled_before_start: HashSet::new(),
            }),
            next_stream_id: AtomicU64::new(1),
        }
    }

    /// 为没有指定 ID 的流式调用分配 ID。
    pub fn next_stream_id(&self) -> u64 {
        self.next_stream_id.fetch_add(1, Ordering::SeqCst)
    }

    /// 只取消来源窗口的指定请求；空 ID 表示没有活动请求。
    pub fn request_cancel(
        &self,
        window_label: &str,
        request_id: Option<u64>,
        request_scope: Option<&str>,
    ) {
        let Some(request_id) = request_id else {
            return;
        };
        let request_key = StreamRequestKey::new(window_label, request_id, request_scope);
        if let Ok(mut guard) = self.stream_cancellations.lock() {
            if let Some(token) = guard.active.get(&request_key) {
                token.cancel();
            } else {
                if guard.cancelled_before_start.len() >= 1024 {
                    if let Some(key) = guard.cancelled_before_start.iter().next().cloned() {
                        guard.cancelled_before_start.remove(&key);
                    }
                }
                guard.cancelled_before_start.insert(request_key);
            }
        }
        crate::utils::logger::log("ai", "cancel requested for streaming call");
    }

    fn register_stream(
        &self,
        window_label: &str,
        request_id: u64,
        request_scope: Option<&str>,
    ) -> Result<StreamCancellationGuard<'_>, String> {
        let request_key = StreamRequestKey::new(window_label, request_id, request_scope);
        let token = Arc::new(CancellationToken::new());
        let mut guard = self
            .stream_cancellations
            .lock()
            .map_err(|_| "AI 流式请求取消状态不可用".to_string())?;
        if guard.cancelled_before_start.remove(&request_key) {
            return Err("已取消".to_string());
        }
        if guard.active.contains_key(&request_key) {
            return Err(format!("AI 请求 id 已在使用中: {}", request_id));
        }
        guard.active.insert(request_key.clone(), Arc::clone(&token));
        Ok(StreamCancellationGuard {
            service: self,
            request_key,
            token,
        })
    }

    /// 更新 AI 配置。
    pub fn update_config(&self, config: AiConfig) -> Result<(), String> {
        crate::utils::logger::log("ai", "AI 服务配置已更新");
        let mut inner = self
            .inner
            .lock()
            .map_err(|e| format!("获取 AI 服务锁失败: {}", e))?;
        inner.config = config;
        // 重置 HTTP 客户端，确保新配置（如 base_url）生效
        inner.http_client = None;
        Ok(())
    }

    /// 调用 AI 接口，发送 prompt 并获取回复
    #[allow(dead_code)] // 非流式调用接口目前仅由测试覆盖，保留供后续接线
    pub async fn call(
        &self,
        prompt: &str,
        system_prompt: Option<&str>,
    ) -> Result<AiResponse, String> {
        crate::utils::logger::log(
            "ai",
            &format!("调用 AI, prompt 长度: {} 字节", prompt.len()),
        );

        // 在锁内克隆所需数据，避免跨 await 持有锁
        let (url, api_key, model, api_type, max_tokens, http_client) = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|e| format!("获取 AI 服务锁失败: {}", e))?;
            let api_type = inner.config.api_type.clone();
            // 将 0.0.0.0 替换为 127.0.0.1，因为 0.0.0.0 仅用于服务端绑定，不能作为客户端请求地址
            let base_url = inner
                .config
                .base_url
                .trim_end_matches('/')
                .replace("://0.0.0.0", "://127.0.0.1");
            let url = match api_type.as_str() {
                "openai" => format!("{}/v1/chat/completions", base_url),
                _ => format!("{}/v1/messages", base_url),
            };
            (
                url,
                inner.config.api_key.clone(),
                inner.config.model.clone(),
                api_type,
                inner.config.max_tokens,
                inner.get_client()?,
            )
        };

        // Do not persist the endpoint: providers may put credentials in query
        // parameters, and the prompt/response can contain user content.
        crate::utils::logger::log("ai", &format!("request api_type: {}", api_type));

        // 构建请求
        let mut request_body =
            build_request_body(&api_type, &model, prompt, system_prompt, max_tokens);
        let headers = build_headers(&api_type, &api_key);

        // 发送请求
        let mut response = self
            .send_json(&http_client, &url, &headers, &request_body)
            .await?;
        let mut status = response.status();
        let mut body_text = response.text().await.map_err(|e| {
            let e = e.without_url();
            crate::utils::logger::log("ai", &format!("读取响应体失败: {}", e));
            format!("读取响应失败: {}", e)
        })?;
        if !status.is_success() {
            if let Some(adjusted) =
                retry_body_on_output_limit(status, &body_text, &request_body, max_tokens)
            {
                crate::utils::logger::log("ai", "输出上限被服务端拒绝，使用保守值重试一次");
                request_body = adjusted;
                response = self
                    .send_json(&http_client, &url, &headers, &request_body)
                    .await?;
                status = response.status();
                body_text = response.text().await.map_err(|e| {
                    let e = e.without_url();
                    crate::utils::logger::log("ai", &format!("读取响应体失败: {}", e));
                    format!("读取响应失败: {}", e)
                })?;
            }
        }
        if !status.is_success() {
            crate::utils::logger::log(
                "ai",
                &format!(
                    "request failed with status {} ({} bytes)",
                    status,
                    body_text.len()
                ),
            );
            return Err(format!("AI 请求错误 ({}): {}", status, body_text));
        }
        crate::utils::logger::log("ai", &format!("响应状态码: {}", status));

        // 解析响应
        let parsed: serde_json::Value =
            serde_json::from_str(&body_text).map_err(|e| format!("解析 AI 响应失败: {}", e))?;

        let (content, thinking, truncated) = extract_content_and_thinking(&parsed, &api_type);

        if content.is_empty() {
            crate::utils::logger::log(
                "ai",
                &format!("response contained no content ({} bytes)", body_text.len()),
            );
        }

        if let Some(ref t) = thinking {
            crate::utils::logger::log("ai", &format!("AI 思考过程长度: {} 字节", t.len()));
        }
        if truncated {
            crate::utils::logger::log("ai", "响应触达输出上限，内容已截断");
        }

        let response_model = parsed
            .get("model")
            .and_then(|m| m.as_str())
            .unwrap_or(&model)
            .to_string();
        crate::utils::logger::log("ai", &format!("响应成功, 内容长度: {} 字节", content.len()));

        Ok(AiResponse {
            content,
            thinking,
            model: response_model,
            truncated,
        })
    }

    /// 发送 JSON POST 请求（不读取响应体），网络错误统一处理
    async fn send_json(
        &self,
        client: &reqwest::Client,
        url: &str,
        headers: &[(String, String)],
        body: &serde_json::Value,
    ) -> Result<reqwest::Response, String> {
        let mut req = client.post(url).header("Content-Type", "application/json");
        for (key, value) in headers {
            req = req.header(key.as_str(), value.as_str());
        }

        req.json(body).send().await.map_err(|e| {
            // reqwest 的 Display 会带上完整 URL（可能含 userinfo/查询串凭据），
            // 记录与返回前先剥离，避免凭据进入日志或界面。
            let e = e.without_url();
            crate::utils::logger::log("ai", &format!("HTTP 请求失败: {}", e));
            format!("AI 请求失败: {}", e)
        })
    }

    /// 流式调用 AI 接口，通过回调逐块推送文本
    pub async fn call_stream<F>(
        &self,
        window_label: &str,
        request_id: u64,
        request_scope: Option<&str>,
        prompt: &str,
        system_prompt: Option<&str>,
        on_chunk: F,
    ) -> Result<AiStreamOutput, String>
    where
        F: Fn(&str) + Send + 'static,
    {
        let stream_guard = self.register_stream(window_label, request_id, request_scope)?;
        // The cancellation branch must wake even if the provider sends nothing.
        // Dropping the losing future releases a pending HTTP request/body stream.
        tokio::select! {
            biased;
            _ = stream_guard.token.cancelled() => Err("已取消".to_string()),
            result = self.call_stream_request(prompt, system_prompt, on_chunk, &stream_guard.token) => result,
        }
    }

    async fn call_stream_request<F>(
        &self,
        prompt: &str,
        system_prompt: Option<&str>,
        on_chunk: F,
        cancel_token: &CancellationToken,
    ) -> Result<AiStreamOutput, String>
    where
        F: Fn(&str) + Send + 'static,
    {
        crate::utils::logger::log(
            "ai",
            &format!("流式调用 AI, prompt 长度: {} 字节", prompt.len()),
        );

        let (url, api_key, model, api_type, max_tokens, http_client) = {
            let mut inner = self
                .inner
                .lock()
                .map_err(|e| format!("获取 AI 服务锁失败: {}", e))?;
            let api_type = inner.config.api_type.clone();
            let base_url = inner
                .config
                .base_url
                .trim_end_matches('/')
                .replace("://0.0.0.0", "://127.0.0.1");
            let url = match api_type.as_str() {
                "openai" => format!("{}/v1/chat/completions", base_url),
                _ => format!("{}/v1/messages", base_url),
            };
            (
                url,
                inner.config.api_key.clone(),
                inner.config.model.clone(),
                api_type,
                inner.config.max_tokens,
                inner.get_client()?,
            )
        };

        crate::utils::logger::log("ai", &format!("stream request api_type: {}", api_type));

        // 构建流式请求体（添加 stream: true）
        let mut request_body =
            build_request_body(&api_type, &model, prompt, system_prompt, max_tokens);
        request_body["stream"] = serde_json::Value::Bool(true);

        let headers = build_headers(&api_type, &api_key);

        // 发送请求
        let mut response = self
            .send_json(&http_client, &url, &headers, &request_body)
            .await?;
        if !response.status().is_success() {
            let status = response.status();
            let body_text = response.text().await.unwrap_or_default();
            let Some(adjusted) =
                retry_body_on_output_limit(status, &body_text, &request_body, max_tokens)
            else {
                crate::utils::logger::log(
                    "ai",
                    &format!(
                        "stream request failed with status {} ({} bytes)",
                        status,
                        body_text.len()
                    ),
                );
                return Err(format!("AI 请求错误 ({}): {}", status, body_text));
            };
            crate::utils::logger::log("ai", "输出上限被服务端拒绝，使用保守值重试一次");
            request_body = adjusted;
            response = self
                .send_json(&http_client, &url, &headers, &request_body)
                .await?;
            if !response.status().is_success() {
                let status = response.status();
                let body_text = response.text().await.unwrap_or_default();
                crate::utils::logger::log(
                    "ai",
                    &format!(
                        "stream request failed with status {} ({} bytes)",
                        status,
                        body_text.len()
                    ),
                );
                return Err(format!("AI 请求错误 ({}): {}", status, body_text));
            }
        }
        let status = response.status();

        crate::utils::logger::log("ai", &format!("流式响应状态码: {}", status));

        // 逐块读取 SSE 流
        let mut stream = response.bytes_stream();
        // Buffer raw bytes until a full SSE line arrives. Decoding individual
        // network chunks corrupts UTF-8 when a multi-byte character is split.
        let mut buffer: Vec<u8> = Vec::new();
        let mut full_content = String::new();
        let mut truncated = false;
        let mut terminal = false;

        while let Some(chunk_result) = stream.next().await {
            // 用户已取消流式调用 → 立即终止并丢弃剩余数据，避免白耗网络/CPU 与 token。
            // drop response 会断开底层连接；前端取消后已移除监听器，安全性无影响。
            if cancel_token.is_cancelled() {
                crate::utils::logger::log("ai", "streaming call cancelled, aborting read");
                return Err("已取消".to_string());
            }
            let chunk = chunk_result.map_err(|e| format!("读取流数据失败: {}", e.without_url()))?;
            buffer.extend_from_slice(&chunk);

            // SSE 按行解析
            while let Some(newline_pos) = buffer.iter().position(|&byte| byte == b'\n') {
                let line_bytes: Vec<u8> = buffer.drain(..newline_pos).collect();
                buffer.drain(..1);
                let line = std::str::from_utf8(&line_bytes)
                    .map_err(|e| format!("流式响应不是有效 UTF-8: {}", e))?;
                if let Err(e) = process_sse_line(
                    line,
                    &api_type,
                    &mut full_content,
                    &mut truncated,
                    &mut terminal,
                    &on_chunk,
                ) {
                    crate::utils::logger::log("ai", &format!("流式 API 错误: {}", e));
                    return Err(e);
                }
            }
        }

        // Providers normally terminate SSE lines with a newline, but preserving
        // the final complete line makes the parser resilient to truncated framing.
        if !buffer.is_empty() {
            let line = std::str::from_utf8(&buffer)
                .map_err(|e| format!("流式响应不是有效 UTF-8: {}", e))?;
            if let Err(e) = process_sse_line(
                line,
                &api_type,
                &mut full_content,
                &mut truncated,
                &mut terminal,
                &on_chunk,
            ) {
                crate::utils::logger::log("ai", &format!("流式 API 错误: {}", e));
                return Err(e);
            }
        }

        // 没有收到任何结束标记就 EOF：代理超时、连接被截断，或服务端省略了
        // finish_reason / message_stop。此时结果不可信，不能当作完整结果返回。
        if !terminal {
            crate::utils::logger::log("ai", "流式响应在收到结束标记前中断");
            if full_content.is_empty() {
                return Err("AI 流式响应意外中断，未收到任何内容".to_string());
            }
            truncated = true;
        }
        if truncated {
            crate::utils::logger::log("ai", "流式响应未完整结束，内容可能被截断");
        }
        crate::utils::logger::log(
            "ai",
            &format!("流式响应完成, 内容长度: {} 字节", full_content.len()),
        );
        Ok(AiStreamOutput {
            content: full_content,
            truncated,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn assert_stalled_stream_is_cancelled(response_headers: Option<&'static str>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let sends_chunk =
            response_headers.is_some_and(|headers| headers.starts_with("HTTP/1.1 200"));
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (chunk_tx, chunk_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            socket
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                let count = socket.read(&mut buffer).unwrap();
                assert_ne!(count, 0);
                request.extend_from_slice(&buffer[..count]);
            }
            if let Some(headers) = response_headers {
                socket.write_all(headers.as_bytes()).unwrap();
                if sends_chunk {
                    let data = b"data: {\"choices\":[{\"delta\":{\"content\":\"first\"}}]}\n\n";
                    write!(socket, "{:X}\r\n", data.len()).unwrap();
                    socket.write_all(data).unwrap();
                    socket.write_all(b"\r\n").unwrap();
                }
                socket.flush().unwrap();
            }
            let _ = ready_tx.send(());
            // Keep the connection open without sending the next response bytes.
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        });
        let service = Arc::new(AiService::new(AiConfig {
            api_key: "test-key".into(),
            base_url: format!("http://{}", address),
            model: "test-model".into(),
            api_type: "openai".into(),
            max_tokens: 0,
        }));
        service.inner.lock().unwrap().http_client =
            Some(reqwest::Client::builder().no_proxy().build().unwrap());
        let request_service = Arc::clone(&service);
        let chunk_tx = Mutex::new(Some(chunk_tx));
        let mut pending = tokio::spawn(async move {
            request_service
                .call_stream("toolbar", 1, Some("stalled"), "test", None, move |_| {
                    if let Some(sender) = chunk_tx.lock().unwrap().take() {
                        let _ = sender.send(());
                    }
                })
                .await
        });
        let ready = tokio::time::timeout(Duration::from_secs(5), ready_rx).await;
        if !matches!(ready, Ok(Ok(()))) {
            pending.abort();
            let _ = release_tx.send(());
            panic!("loopback server did not receive the request: {:?}", ready);
        }
        if sends_chunk {
            // Observe a real parsed chunk before cancelling so this case tests
            // the body-read phase, rather than another wait for response headers.
            let chunk = tokio::time::timeout(Duration::from_secs(5), chunk_rx).await;
            if !matches!(chunk, Ok(Ok(()))) {
                pending.abort();
                let _ = release_tx.send(());
                server.join().unwrap();
                panic!(
                    "loopback stream did not deliver its first chunk: {:?}",
                    chunk
                );
            }
        }
        tokio::task::yield_now().await;
        service.request_cancel("toolbar", Some(1), Some("stalled"));
        let result = tokio::time::timeout(Duration::from_secs(2), &mut pending).await;
        // Always release the local server before asserting, including on timeout.
        let _ = release_tx.send(());
        server.join().unwrap();
        if result.is_err() {
            pending.abort();
            let _ = pending.await;
        }
        assert!(
            matches!(result, Ok(Ok(Err(ref error))) if error == "已取消"),
            "cancel must wake a stalled request, got {:?}",
            result
        );
        assert!(service
            .stream_cancellations
            .lock()
            .unwrap()
            .active
            .is_empty());
    }

    #[tokio::test]
    async fn test_cancel_while_waiting_for_response_headers() {
        assert_stalled_stream_is_cancelled(None).await;
    }

    #[tokio::test]
    async fn test_cancel_while_waiting_for_stream_data() {
        assert_stalled_stream_is_cancelled(Some(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
        )).await;
    }

    #[tokio::test]
    async fn test_cancel_while_waiting_for_error_body() {
        assert_stalled_stream_is_cancelled(Some(
            "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 100\r\n\r\n",
        ))
        .await;
    }

    /// 起一个只返回一段完整 SSE 的本地服务，验证流式解析的最终结果。
    async fn collect_stream(
        sse_body: &'static str,
        api_type: &str,
    ) -> Result<AiStreamOutput, String> {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            socket
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                let count = socket.read(&mut buffer).unwrap();
                assert_ne!(count, 0);
                request.extend_from_slice(&buffer[..count]);
            }
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{}",
                sse_body.len(),
                sse_body
            )
            .unwrap();
            socket.flush().unwrap();
        });
        let service = AiService::new(AiConfig {
            api_key: "test-key".into(),
            base_url: format!("http://{}", address),
            model: "test-model".into(),
            api_type: api_type.into(),
            max_tokens: 0,
        });
        service.inner.lock().unwrap().http_client =
            Some(reqwest::Client::builder().no_proxy().build().unwrap());
        let output = service
            .call_stream("toolbar", 7, Some("truncation"), "test", None, |_| {})
            .await;
        server.join().unwrap();
        output
    }

    #[tokio::test]
    async fn test_stream_reports_openai_length_truncation() {
        let output = collect_stream(
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
                "data: [DONE]\n\n"
            ),
            "openai",
        )
        .await
        .unwrap();
        assert_eq!(output.content, "Hello");
        assert!(output.truncated);
    }

    #[tokio::test]
    async fn test_stream_reports_anthropic_max_tokens_truncation() {
        let output = collect_stream(
            concat!(
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"你好\"}}\n\n",
                "event: message_delta\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"}}\n\n",
                "event: message_stop\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            ),
            "anthropic",
        )
        .await
        .unwrap();
        assert_eq!(output.content, "你好");
        assert!(output.truncated);
    }

    #[tokio::test]
    async fn test_stream_natural_end_is_not_truncated() {
        let output = collect_stream(
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"done\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            ),
            "openai",
        )
        .await
        .unwrap();
        assert_eq!(output.content, "done");
        assert!(!output.truncated);
    }

    #[tokio::test]
    async fn test_stream_without_terminal_marker_is_flagged_incomplete() {
        // 代理/网关在未发送 finish_reason 的情况下结束连接：不能当成完整结果
        let output = collect_stream(
            "data: {\"choices\":[{\"delta\":{\"content\":\"半截\"}}]}\n\n",
            "openai",
        )
        .await
        .unwrap();
        assert_eq!(output.content, "半截");
        assert!(output.truncated);
    }

    #[tokio::test]
    async fn test_stream_without_terminal_marker_and_content_is_an_error() {
        let result = collect_stream("", "openai").await;
        assert!(matches!(result, Err(ref e) if e.contains("意外中断")));
    }

    #[test]
    fn test_remounted_hook_with_same_id_is_isolated() {
        let service = AiService::new(AiConfig::default());
        let old = service
            .register_stream("toolbar", 1, Some("old-hook"))
            .unwrap();
        let current = service
            .register_stream("toolbar", 1, Some("new-hook"))
            .unwrap();
        // A cancellation without the instance scope cannot match a scoped request.
        service.request_cancel("toolbar", Some(1), None);
        assert!(!old.token.is_cancelled());
        assert!(!current.token.is_cancelled());
        service.request_cancel("toolbar", Some(1), Some("old-hook"));
        assert!(old.token.is_cancelled());
        assert!(!current.token.is_cancelled());
        drop(old);
        assert_eq!(service.stream_cancellations.lock().unwrap().active.len(), 1);
        service.request_cancel("toolbar", Some(1), Some("new-hook"));
        assert!(current.token.is_cancelled());
    }

    #[test]
    fn test_delayed_cancel_cannot_poison_replacement_hook() {
        let service = AiService::new(AiConfig::default());
        // Cancellation arrives after the old request has already left the map.
        service.request_cancel("toolbar", Some(1), Some("old-hook"));
        let current = service
            .register_stream("toolbar", 1, Some("new-hook"))
            .unwrap();
        assert!(!current.token.is_cancelled());
        assert!(
            matches!(service.register_stream("toolbar", 1, Some("old-hook")), Err(e) if e == "已取消")
        );
    }

    #[test]
    fn test_idle_cancel_does_not_cancel_any_stream() {
        let service = AiService::new(AiConfig::default());
        let toolbar = service.register_stream("toolbar", 1, None).unwrap();
        let ocr = service.register_stream("pin-ocr-result", 1, None).unwrap();
        service.request_cancel("toolbar", None, None);
        assert!(!toolbar.token.is_cancelled());
        assert!(!ocr.token.is_cancelled());
        assert!(service
            .stream_cancellations
            .lock()
            .unwrap()
            .cancelled_before_start
            .is_empty());
    }

    #[test]
    fn test_cancel_is_scoped_to_window_and_request() {
        let service = AiService::new(AiConfig::default());
        let toolbar = service.register_stream("toolbar", 1, None).unwrap();
        let next_toolbar = service.register_stream("toolbar", 2, None).unwrap();
        let ocr = service.register_stream("pin-ocr-result", 1, None).unwrap();
        service.request_cancel("toolbar", Some(1), None);
        service.request_cancel("toolbar", Some(1), None);
        assert!(toolbar.token.is_cancelled());
        assert!(!next_toolbar.token.is_cancelled());
        assert!(!ocr.token.is_cancelled());
    }

    #[test]
    fn test_early_cancel_is_scoped_and_consumed() {
        let service = AiService::new(AiConfig::default());
        service.request_cancel("toolbar", Some(1), None);
        let ocr = service.register_stream("pin-ocr-result", 1, None).unwrap();
        assert!(matches!(service.register_stream("toolbar", 1, None), Err(e) if e == "已取消"));
        assert!(!ocr.token.is_cancelled());
        // The early cancellation is consumed and cannot poison a future stream.
        assert!(service.register_stream("toolbar", 1, None).is_ok());
    }

    #[test]
    fn test_stream_guard_cleans_up_only_its_request() {
        let service = AiService::new(AiConfig::default());
        let toolbar = service.register_stream("toolbar", 1, None).unwrap();
        let ocr = service.register_stream("pin-ocr-result", 1, None).unwrap();
        assert!(service.register_stream("toolbar", 1, None).is_err());
        drop(toolbar);
        assert!(service.register_stream("toolbar", 1, None).is_ok());
        assert_eq!(service.stream_cancellations.lock().unwrap().active.len(), 1);
        service.request_cancel("pin-ocr-result", Some(1), None);
        assert!(ocr.token.is_cancelled());
        drop(ocr);
        assert!(service
            .stream_cancellations
            .lock()
            .unwrap()
            .active
            .is_empty());
    }

    #[test]
    fn test_build_request_body_anthropic() {
        let body = build_request_body("anthropic", "claude-3", "hello", Some("system msg"), 0);
        assert_eq!(body["model"], "claude-3");
        assert_eq!(body["system"], "system msg");
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"], "hello");
    }

    #[test]
    fn test_build_request_body_openai() {
        let body = build_request_body("openai", "gpt-4", "hello", Some("sys"), 0);
        assert_eq!(body["messages"].as_array().unwrap().len(), 2);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["role"], "user");
    }

    #[test]
    fn test_build_request_body_no_system() {
        let body = build_request_body("anthropic", "m", "p", None, 0);
        assert!(body.get("system").is_none());
    }

    #[test]
    fn test_build_request_body_empty_system() {
        let body = build_request_body("openai", "m", "p", Some(""), 0);
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn test_build_headers_anthropic() {
        let headers = build_headers("anthropic", "sk-123");
        assert_eq!(headers.len(), 2);
        assert_eq!(headers[0], ("x-api-key".into(), "sk-123".into()));
        assert_eq!(
            headers[1],
            ("anthropic-version".into(), "2023-06-01".into())
        );
    }

    #[test]
    fn test_build_headers_openai() {
        let headers = build_headers("openai", "sk-456");
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0], ("Authorization".into(), "Bearer sk-456".into()));
    }

    #[test]
    fn test_extract_anthropic_content() {
        let parsed = serde_json::json!({
            "content": [
                { "type": "text", "text": "hello" }
            ],
            "model": "claude-3"
        });
        let (content, thinking, truncated) = extract_content_and_thinking(&parsed, "anthropic");
        assert_eq!(content, "hello");
        assert!(thinking.is_none());
        assert!(!truncated);
    }

    #[test]
    fn test_extract_anthropic_with_thinking() {
        let parsed = serde_json::json!({
            "content": [
                { "type": "thinking", "thinking": "let me think" },
                { "type": "text", "text": "answer" }
            ]
        });
        let (content, thinking, truncated) = extract_content_and_thinking(&parsed, "anthropic");
        assert_eq!(content, "answer");
        assert_eq!(thinking.unwrap(), "let me think");
        assert!(!truncated);
    }

    #[test]
    fn test_extract_openai_content() {
        let parsed = serde_json::json!({
            "choices": [{ "message": { "content": "42" } }],
            "model": "gpt-4"
        });
        let (content, thinking, truncated) = extract_content_and_thinking(&parsed, "openai");
        assert_eq!(content, "42");
        assert!(thinking.is_none());
        assert!(!truncated);
    }

    #[test]
    fn test_extract_openai_empty() {
        let parsed = serde_json::json!({ "choices": [] });
        let (content, _, truncated) = extract_content_and_thinking(&parsed, "openai");
        assert!(content.is_empty());
        assert!(!truncated);
    }

    #[test]
    fn test_parse_sse_data_anthropic_content_block_delta() {
        let data = r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"你好"}}"#;
        let result = parse_sse_data(data, "anthropic").unwrap();
        assert_eq!(result.text, Some("你好".to_string()));
        assert!(!result.truncated);
    }

    #[test]
    fn test_parse_sse_data_anthropic_empty_text() {
        let data =
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":""}}"#;
        let result = parse_sse_data(data, "anthropic").unwrap();
        assert_eq!(result.text, Some("".to_string()));
        assert!(!result.truncated);
    }

    #[test]
    fn test_parse_sse_data_anthropic_message_start() {
        let data = r#"{"type":"message_start","message":{"id":"msg_123","model":"claude-sonnet"}}"#;
        let result = parse_sse_data(data, "anthropic").unwrap();
        assert_eq!(result, SseChunk::default());
    }

    #[test]
    fn test_parse_sse_data_anthropic_ping() {
        let data = r#"{"type":"ping"}"#;
        let result = parse_sse_data(data, "anthropic").unwrap();
        assert_eq!(result, SseChunk::default());
    }

    #[test]
    fn test_parse_sse_data_anthropic_error() {
        let data = r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        let result = parse_sse_data(data, "anthropic");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Overloaded"));
    }

    #[test]
    fn test_parse_sse_data_openai_delta_content() {
        let data = r#"{"choices":[{"index":0,"delta":{"content":"Hello"},"finish_reason":null}]}"#;
        let result = parse_sse_data(data, "openai").unwrap();
        assert_eq!(result.text, Some("Hello".to_string()));
        assert!(!result.truncated);
    }

    #[test]
    fn test_parse_sse_data_openai_role_only() {
        // 首个 chunk 通常只含 role，不含 content
        let data = r#"{"choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}"#;
        let result = parse_sse_data(data, "openai").unwrap();
        assert_eq!(result, SseChunk::default());
    }

    #[test]
    fn test_parse_sse_data_openai_finish() {
        let data = r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#;
        let result = parse_sse_data(data, "openai").unwrap();
        assert_eq!(
            result,
            SseChunk {
                text: None,
                truncated: false,
                terminal: true,
            }
        );
    }

    #[test]
    fn test_parse_sse_data_openai_empty_finish_reason_is_not_terminal() {
        // 部分兼容服务用空字符串表示「尚未结束」，不能当成终止标记
        let data = r#"{"choices":[{"index":0,"delta":{"content":"x"},"finish_reason":""}]}"#;
        let result = parse_sse_data(data, "openai").unwrap();
        assert_eq!(result.text, Some("x".to_string()));
        assert!(!result.terminal);
    }

    #[test]
    fn test_parse_sse_data_openai_error() {
        let data = r#"{"error":{"message":"Rate limit exceeded","type":"rate_limit_error"}}"#;
        let result = parse_sse_data(data, "openai");
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Rate limit exceeded"));
    }

    #[test]
    fn test_process_sse_line_preserves_unicode_delta() {
        let content = std::sync::Mutex::new(String::new());
        let mut full_content = String::new();
        let mut truncated = false;
        let mut terminal = false;
        process_sse_line(
            r#"data: {"choices":[{"delta":{"content":"中文"}}]}"#,
            "openai",
            &mut full_content,
            &mut truncated,
            &mut terminal,
            &|chunk| content.lock().unwrap().push_str(chunk),
        )
        .unwrap();
        assert_eq!(full_content, "中文");
        assert_eq!(*content.lock().unwrap(), "中文");
    }

    #[test]
    fn test_parse_sse_data_invalid_json() {
        let result = parse_sse_data("not valid json", "openai");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_sse_data_anthropic_multi_char_unicode() {
        let data = r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"🎉你好世界🌍"}}"#;
        let result = parse_sse_data(data, "anthropic").unwrap();
        assert_eq!(result.text, Some("🎉你好世界🌍".to_string()));
    }

    #[test]
    fn test_parse_sse_data_openai_empty_choices() {
        let data = r#"{"choices":[]}"#;
        let result = parse_sse_data(data, "openai").unwrap();
        assert_eq!(result, SseChunk::default());
    }

    #[tokio::test]
    #[ignore]
    async fn test_ai_call() {
        let api_key =
            std::env::var("LEVITAIRE_AI_API_KEY").expect("请设置环境变量 LEVITAIRE_AI_API_KEY");
        let base_url = std::env::var("LEVITAIRE_AI_BASE_URL")
            .unwrap_or_else(|_| "https://api.anthropic.com".to_string());
        let model =
            std::env::var("LEVITAIRE_AI_MODEL").unwrap_or_else(|_| "claude-sonnet-5".to_string());

        let config = AiConfig {
            api_key,
            base_url,
            model,
            api_type: "anthropic".to_string(),
            max_tokens: 0,
        };
        let service = AiService::new(config);
        let result = service.call("请用一句话回答：1+1等于几？", None).await;

        match &result {
            Ok(response) => {
                println!(
                    "AI 响应成功！模型: {}, 内容: {}",
                    response.model, response.content
                );
                assert!(!response.content.is_empty(), "AI 响应内容不应为空");
            }
            Err(e) => panic!("AI 调用失败: {}", e),
        }
    }

    #[test]
    fn test_effective_max_tokens_auto_scales_with_input() {
        // 极短输入也要留足空间
        assert_eq!(effective_max_tokens(0, "hi"), AUTO_MAX_TOKENS_FLOOR);
        // 8000 个汉字 → 约 12000 token，落在自动区间内
        let long = "中".repeat(8000);
        assert_eq!(effective_max_tokens(0, &long), 12000);
        // 超长输入被夹在上限，避免向服务端发送明显超出模型能力的值
        let very_long = "中".repeat(100_000);
        assert_eq!(effective_max_tokens(0, &very_long), AUTO_MAX_TOKENS_CEIL);
        // 显式配置优先
        assert_eq!(effective_max_tokens(2048, &long), 2048);
    }

    #[test]
    fn test_build_request_body_uses_configured_max_tokens() {
        let anthropic = build_request_body("anthropic", "m", "hello", None, 2048);
        assert_eq!(anthropic["max_tokens"], 2048);
        let openai = build_request_body("openai", "m", "hello", None, 2048);
        assert_eq!(openai["max_tokens"], 2048);
    }

    #[test]
    fn test_build_request_body_openai_auto_omits_max_tokens() {
        // 自动模式交给服务端按模型上限决定，写死数值可能直接报错
        let body = build_request_body("openai", "m", "hello", None, 0);
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn test_extract_openai_length_is_truncated() {
        let parsed = serde_json::json!({
            "choices": [{ "message": { "content": "half" }, "finish_reason": "length" }]
        });
        let (content, _, truncated) = extract_content_and_thinking(&parsed, "openai");
        assert_eq!(content, "half");
        assert!(truncated);
    }

    #[test]
    fn test_extract_anthropic_max_tokens_is_truncated() {
        let parsed = serde_json::json!({
            "content": [{ "type": "text", "text": "half" }],
            "stop_reason": "max_tokens"
        });
        let (_, _, truncated) = extract_content_and_thinking(&parsed, "anthropic");
        assert!(truncated);
        let parsed = serde_json::json!({
            "content": [{ "type": "text", "text": "half" }],
            "stop_reason": "model_context_window_exceeded"
        });
        assert!(extract_content_and_thinking(&parsed, "anthropic").2);
        let parsed = serde_json::json!({
            "content": [{ "type": "text", "text": "done" }],
            "stop_reason": "end_turn"
        });
        assert!(!extract_content_and_thinking(&parsed, "anthropic").2);
    }

    #[test]
    fn test_parse_sse_data_openai_length_is_truncated() {
        let data = r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#;
        let result = parse_sse_data(data, "openai").unwrap();
        assert!(result.truncated);
        assert!(result.text.is_none());
    }

    #[test]
    fn test_parse_sse_data_anthropic_max_tokens_is_truncated() {
        let data = r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}"#;
        let result = parse_sse_data(data, "anthropic").unwrap();
        assert!(result.truncated);
        // 上下文窗口耗尽同样会让回答在半途结束
        let data =
            r#"{"type":"message_delta","delta":{"stop_reason":"model_context_window_exceeded"}}"#;
        assert!(parse_sse_data(data, "anthropic").unwrap().truncated);
        // 自然结束不应误报
        let data = r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#;
        assert!(!parse_sse_data(data, "anthropic").unwrap().truncated);
    }

    #[test]
    fn test_process_sse_line_flags_truncation_and_terminal() {
        let mut full_content = String::new();
        let mut truncated = false;
        let mut terminal = false;
        process_sse_line(
            r#"data: {"type":"message_delta","delta":{"stop_reason":"max_tokens"}}"#,
            "anthropic",
            &mut full_content,
            &mut truncated,
            &mut terminal,
            &|_| {},
        )
        .unwrap();
        assert!(truncated);
        // stop_reason 非空同时代表流已正常收尾
        assert!(terminal);
        assert!(full_content.is_empty());
    }

    #[test]
    fn test_retry_body_on_output_limit() {
        let body = serde_json::json!({ "model": "m", "max_tokens": 12000 });
        // 自动模式：服务端嫌上限过大 → 按错误给出的模型上限（解析不出则保守值）重试
        let adjusted = retry_body_on_output_limit(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"max_tokens: 12000 > 8192, which is the maximum allowed"}}"#,
            &body,
            0,
        )
        .unwrap();
        assert_eq!(adjusted["max_tokens"], 8192);

        // 上下文窗口超限不是输出上限问题：不能重试、更不能把 max_tokens 调大
        assert!(retry_body_on_output_limit(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"input length and max_tokens exceed context limit: 195000 + 6000 > 200000"}}"#,
            &body,
            0,
        )
        .is_none());

        // 解析不出具体上限时用保守值
        let adjusted = retry_body_on_output_limit(
            reqwest::StatusCode::BAD_REQUEST,
            "max_tokens is not supported",
            &body,
            0,
        )
        .unwrap();
        assert_eq!(adjusted["max_tokens"], AUTO_MAX_TOKENS_FALLBACK);

        // 用户显式配置时不擅自降级，让错误暴露出来
        assert!(retry_body_on_output_limit(
            reqwest::StatusCode::BAD_REQUEST,
            "max_tokens too large",
            &body,
            12000,
        )
        .is_none());

        // 推理模型只接受 max_completion_tokens
        let body = serde_json::json!({ "model": "o1", "max_tokens": 4096 });
        let adjusted = retry_body_on_output_limit(
            reqwest::StatusCode::BAD_REQUEST,
            "Unsupported parameter: 'max_tokens' is not supported. Use 'max_completion_tokens' instead.",
            &body,
            2048,
        )
        .unwrap();
        assert!(adjusted.get("max_tokens").is_none());
        assert_eq!(adjusted["max_completion_tokens"], 2048);

        // 与服务端输出上限无关的错误不重试
        assert!(retry_body_on_output_limit(
            reqwest::StatusCode::BAD_REQUEST,
            "invalid api key",
            &body,
            0,
        )
        .is_none());
    }
}
