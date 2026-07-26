// =====================================================================
//  pet/provider.rs
//  ---------------------------------------------------------------------
//  OpenAI 兼容 Chat Completions 客户端（从 promptsoul-main/lib/server 移植）。
//
//  设计：
//    - 零运行时大依赖（用 reqwest + rustls，不引入 openai SDK）
//    - 支持 OpenAI / DeepSeek / 其他 OpenAI 兼容服务（仅配置差异）
//    - 强制非流式（stream:false），简化解析
//    - 超时 + 体积限制 + 错误码映射
//    - 禁止跟随重定向（防 SSRF）
//
//  DeepSeek 适配：完全 OpenAI 兼容，零代码改动，只需配置：
//    api_base = "https://api.deepseek.com/v1"
//    model    = "deepseek-chat" 或 "deepseek-reasoner"
// =====================================================================

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::PetAiProvider;

/// 默认请求超时（聊天场景）
const DEFAULT_CHAT_TIMEOUT_SECS: u64 = 30;
/// 默认请求超时（动作生成场景，reasoner 模型可能更慢）
const DEFAULT_MOTION_TIMEOUT_SECS: u64 = 90;
/// 请求体上限（128KB，防止过大请求）
const MAX_REQUEST_BYTES: usize = 128 * 1024;
/// 响应体上限（512KB）
const MAX_RESPONSE_BYTES: usize = 512 * 1024;

/// ChatCompletion 消息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String, // "system" | "user" | "assistant"
    pub content: String,
}

/// Provider 错误
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("provider not configured (no api key)")]
    NotConfigured,
    #[error("provider auth error (401/403): {0}")]
    AuthError(String),
    #[error("provider timeout after {0}s")]
    Timeout(u64),
    #[error("provider response invalid: {0}")]
    ResponseInvalid(String),
    #[error("provider request failed: {0}")]
    RequestFailed(String),
    #[error("provider response too large")]
    ResponseTooLarge,
}

/// 调用 Chat Completions，返回 message.content（字符串或对象序列化）。
///
/// - 自动把 apiBase 规范化为 `.../chat/completions`
/// - 强制 stream:false
/// - 体积/超时限制
pub async fn call_chat_completions(
    provider: &PetAiProvider,
    messages: &[ChatMessage],
    timeout_secs: Option<u64>,
) -> Result<String, ProviderError> {
    if provider.api_key.trim().is_empty() {
        return Err(ProviderError::NotConfigured);
    }
    let timeout = timeout_secs.unwrap_or(DEFAULT_CHAT_TIMEOUT_SECS);
    let url = normalize_chat_completions_url(&provider.api_base);

    let body = serde_json::json!({
        "model": provider.model,
        "messages": messages,
        "stream": false,
    });
    let body_bytes = serde_json::to_vec(&body).map_err(|e| ProviderError::RequestFailed(e.to_string()))?;
    if body_bytes.len() > MAX_REQUEST_BYTES {
        return Err(ProviderError::RequestFailed("request body too large".into()));
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout))
        .redirect(reqwest::redirect::Policy::none()) // 禁止重定向，防 SSRF
        .build()
        .map_err(|e| ProviderError::RequestFailed(e.to_string()))?;

    let resp = client
        .post(&url)
        .header("Authorization", format!("Bearer {}", provider.api_key))
        .header("Accept", "application/json")
        .header("Content-Type", "application/json")
        .header("User-Agent", "mate8-pet/1.0")
        .body(body_bytes)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                ProviderError::Timeout(timeout)
            } else {
                ProviderError::RequestFailed(e.to_string())
            }
        })?;

    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        if status.as_u16() == 401 || status.as_u16() == 403 {
            return Err(ProviderError::AuthError(body));
        }
        if status.as_u16() == 408 || status.as_u16() == 504 {
            return Err(ProviderError::Timeout(timeout));
        }
        return Err(ProviderError::RequestFailed(format!("HTTP {}: {}", status, truncate(&body, 200))));
    }

    // 体积限制
    if let Some(len) = resp.content_length() {
        if len as usize > MAX_RESPONSE_BYTES {
            return Err(ProviderError::ResponseTooLarge);
        }
    }

    let body = resp.bytes().await.map_err(|e| ProviderError::RequestFailed(e.to_string()))?;
    if body.len() > MAX_RESPONSE_BYTES {
        return Err(ProviderError::ResponseTooLarge);
    }

    let document: serde_json::Value = serde_json::from_slice(&body)
        .map_err(|e| ProviderError::ResponseInvalid(format!("invalid JSON: {}", e)))?;

    extract_message_content(&document)
}

/// 从 OpenAI 兼容响应提取 choices[0].message.content
fn extract_message_content(document: &serde_json::Value) -> Result<String, ProviderError> {
    let choices = document
        .get("choices")
        .and_then(|c| c.as_array())
        .ok_or_else(|| ProviderError::ResponseInvalid("missing choices array".into()))?;
    let first = choices
        .first()
        .ok_or_else(|| ProviderError::ResponseInvalid("empty choices array".into()))?;
    let message = first
        .get("message")
        .ok_or_else(|| ProviderError::ResponseInvalid("missing message".into()))?;

    // 优先 message.content（字符串）
    if let Some(content) = message.get("content") {
        if let Some(s) = content.as_str() {
            return Ok(s.to_string());
        }
        // content 可能是对象（罕见），序列化为字符串
        if !content.is_null() {
            return Ok(content.to_string());
        }
    }

    // 兜底：choice.text（旧版 API）
    if let Some(text) = first.get("text").and_then(|t| t.as_str()) {
        return Ok(text.to_string());
    }

    Err(ProviderError::ResponseInvalid("no message.content".into()))
}

/// 把 apiBase 规范化为 .../chat/completions。
///
/// 已包含 /chat/completions 时不重复追加。
fn normalize_chat_completions_url(api_base: &str) -> String {
    let trimmed = api_base.trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_string()
    } else {
        format!("{}/chat/completions", trimmed)
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}...(truncated)", &s[..max])
    }
}

/// 聊天场景的默认超时
pub fn default_chat_timeout() -> u64 {
    DEFAULT_CHAT_TIMEOUT_SECS
}

/// 动作生成场景的默认超时
pub fn default_motion_timeout() -> u64 {
    DEFAULT_MOTION_TIMEOUT_SECS
}
