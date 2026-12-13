//! Streaming provider calls, bounded (spec/recording-chat.md "Limits", "What the model receives").
//!
//! A chat answer arrives as server-sent events. This module turns those bytes into the text of the
//! answer, and stops as soon as a bound is reached: one frame, one response, or one answer. It does
//! not retry and does not follow redirects, so one call is one physical request and the request
//! budget counts what actually happened.

use std::time::Duration;

use reqwest::header;
use serde_json::{Value, json};

use crate::ai::scheduler::{self, Priority};
use crate::ai::{
    Provider, chat_body, client, extract_openai_content, extract_upstream_error,
    gemini_endpoint_for, read_error_body, safe_output_budget, status_error_with_body,
    with_bearer_auth, with_provider_headers_for,
};
use crate::chat::capabilities::Effort;

/// The bounds one call works within.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// The most bytes one event may hold.
    pub frame_bytes: usize,
    /// The most bytes the whole response may hold, dropped fields included.
    pub response_bytes: usize,
    /// The most characters of answer text one call keeps.
    pub answer_chars: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            frame_bytes: 64 * 1024,
            response_bytes: 4 * 1024 * 1024,
            answer_chars: 256 * 1024,
        }
    }
}

/// Why a bounded read stopped.
#[derive(Debug, PartialEq, Eq)]
pub enum LimitError {
    Frame,
    Response,
    Answer,
}

impl LimitError {
    /// The code stored with this bound, and the message shown for it.
    pub fn as_error(&self) -> (&'static str, &'static str) {
        (
            "CHAT_LIMIT_REACHED",
            "This answer grew past the size this app accepts.",
        )
    }
}

/// One server-sent event, reduced to the field the reader needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub data: String,
}

/// Reads server-sent events out of a byte stream, whatever the packet boundaries are.
pub struct SseParser {
    limits: Limits,
    /// Bytes not yet forming a whole line.
    buffer: Vec<u8>,
    /// The `data:` lines of the event being read.
    data: Vec<String>,
    /// Bytes of the whole response read so far.
    seen: usize,
}

impl SseParser {
    pub fn new(limits: Limits) -> Self {
        Self {
            limits,
            buffer: Vec::new(),
            data: Vec::new(),
            seen: 0,
        }
    }

    /// Adds bytes and returns the events they completed.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Event>, LimitError> {
        self.seen += bytes.len();
        if self.seen > self.limits.response_bytes {
            return Err(LimitError::Response);
        }
        let mut events = Vec::new();
        for byte in bytes {
            if *byte == b'\n' {
                let mut line = std::mem::take(&mut self.buffer);
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                self.line(&line, &mut events)?;
                continue;
            }
            self.buffer.push(*byte);
            if self.buffer.len() > self.limits.frame_bytes {
                return Err(LimitError::Frame);
            }
        }
        Ok(events)
    }

    /// Flushes any pending line and buffered data when the stream reaches EOF.
    pub fn finish(&mut self) -> Result<Vec<Event>, LimitError> {
        let mut events = Vec::new();
        if !self.buffer.is_empty() {
            let mut line = std::mem::take(&mut self.buffer);
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            self.line(&line, &mut events)?;
        }
        if !self.data.is_empty() {
            let joined = std::mem::take(&mut self.data).join("\n");
            if joined.len() > self.limits.frame_bytes {
                return Err(LimitError::Frame);
            }
            events.push(Event { data: joined });
        }
        Ok(events)
    }

    /// Reads one line: a blank line ends the event, `data:` adds to it, anything else is skipped.
    fn line(&mut self, line: &[u8], events: &mut Vec<Event>) -> Result<(), LimitError> {
        if line.is_empty() {
            if !self.data.is_empty() {
                let joined = std::mem::take(&mut self.data).join("\n");
                if joined.len() > self.limits.frame_bytes {
                    return Err(LimitError::Frame);
                }
                events.push(Event { data: joined });
            }
            return Ok(());
        }
        let text = String::from_utf8_lossy(line);
        if let Some(rest) = text.strip_prefix("data:") {
            let rest = rest.strip_prefix(' ').unwrap_or(rest);
            self.data.push(rest.to_owned());
            let total: usize = self.data.iter().map(|d| d.len() + 1).sum();
            if total > self.limits.frame_bytes {
                return Err(LimitError::Frame);
            }
        }
        Ok(())
    }
}

/// The output budget to send, and the effort setting when one was resolved.
pub fn openai_body_flags(effort: Option<Effort>, budget: u32) -> (Option<String>, u32) {
    (effort.map(|e| e.as_str().to_owned()), budget)
}

/// Extracted delta data from an SSE chunk.
#[derive(Debug, Clone, Default)]
pub struct ChunkData {
    pub content: Option<String>,
    pub reasoning: Option<String>,
    pub finish_reason: Option<String>,
}

/// The text of one OpenAI-compatible delta. Reasoning text is returned separately.
pub fn parse_openai_chunk(data: &str) -> Option<ChunkData> {
    if data == "[DONE]" {
        return None;
    }
    let value: Value = serde_json::from_str(data).ok()?;
    let choice = value.get("choices")?.as_array()?.first()?;
    let delta = choice.get("delta");
    let raw_content = delta
        .and_then(|d| d.get("content"))
        .or_else(|| choice.get("message").and_then(|m| m.get("content")))
        .map(extract_openai_content)
        .filter(|s| !s.is_empty());
    let reasoning = delta
        .and_then(|d| d.get("reasoning_content").or_else(|| d.get("reasoning")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let finish_reason = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some(ChunkData {
        content: raw_content,
        reasoning,
        finish_reason,
    })
}

/// Detects an in-stream JSON error frame (such as OpenRouter mid-stream SSE errors).
pub fn parse_sse_error(data: &str, secret: &str) -> Option<String> {
    if data == "[DONE]" {
        return None;
    }
    let value: Value = serde_json::from_str(data).ok()?;
    let err = value.get("error")?;
    if err.is_null() {
        return None;
    }
    let detail = extract_upstream_error(data, secret)
        .unwrap_or_else(|| "The provider returned a streaming error.".to_owned());
    Some(detail)
}

fn is_length_finish_reason(reason: Option<&str>) -> bool {
    matches!(reason, Some("length" | "MAX_TOKENS"))
}

/// Maps an effort level into Gemini 2.5 `thinkingBudget` or Gemini 3+/4 `thinkingLevel`.
pub fn gemini_thinking_config(model: &str, effort: Effort) -> Value {
    let bare = model
        .trim()
        .trim_start_matches("models/")
        .to_ascii_lowercase();
    if bare.starts_with("gemini-2.5") {
        let budget: u32 = match effort {
            Effort::Minimal => {
                if bare.contains("pro") {
                    128
                } else {
                    0
                }
            }
            Effort::Low => 1_024,
            Effort::Medium => 8_192,
            Effort::High | Effort::Xhigh | Effort::Max => 24_576,
        };
        json!({ "thinkingBudget": budget })
    } else {
        let level = match effort {
            Effort::Xhigh | Effort::Max => "high",
            other => other.as_str(),
        };
        json!({ "thinkingLevel": level })
    }
}

/// The text of one Gemini delta. A part marked as a thought is returned as reasoning.
pub fn parse_gemini_chunk(data: &str) -> Option<ChunkData> {
    let value: Value = serde_json::from_str(data).ok()?;
    let candidate = value.get("candidates")?.as_array()?.first()?;
    let finish_reason = candidate
        .get("finishReason")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let parts = candidate["content"]["parts"].as_array();
    let mut content = String::new();
    let mut reasoning = String::new();
    for part in parts.into_iter().flatten() {
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            if part.get("thought").and_then(Value::as_bool) == Some(true) {
                reasoning.push_str(text);
            } else {
                content.push_str(text);
            }
        }
    }
    Some(ChunkData {
        content: (!content.is_empty()).then_some(content),
        reasoning: (!reasoning.is_empty()).then_some(reasoning),
        finish_reason,
    })
}

pub fn openai_delta(data: &str) -> Option<String> {
    parse_openai_chunk(data).and_then(|c| c.content)
}

pub fn gemini_delta(data: &str) -> Option<String> {
    parse_gemini_chunk(data).and_then(|c| c.content)
}

/// Why a streaming call did not produce an answer.
#[derive(Debug)]
pub struct StreamError {
    pub code: &'static str,
    pub message: String,
}

impl StreamError {
    fn limit(error: LimitError) -> Self {
        let (code, message) = error.as_error();
        Self {
            code,
            message: message.to_owned(),
        }
    }

    fn from_ai(error: crate::ai::AiError) -> Self {
        Self {
            code: error.code,
            message: error.message,
        }
    }

    fn empty() -> Self {
        Self {
            code: "AI_EMPTY_RESPONSE",
            message: "The provider returned an empty answer.".to_owned(),
        }
    }

    fn incomplete() -> Self {
        Self {
            code: "AI_INCOMPLETE_RESPONSE",
            message: "The provider did not finish the answer.".to_owned(),
        }
    }
}

fn check_upstream_error(data: &str, secret: &str) -> Result<(), StreamError> {
    if let Some(detail) = parse_sse_error(data, secret) {
        return Err(StreamError {
            code: "AI_PROVIDER_API_ERROR",
            message: format!("The provider returned a streaming error: {detail}")
                .chars()
                .take(300)
                .collect(),
        });
    }
    if let Ok(value) = serde_json::from_str::<Value>(data)
        && (!value["error"].is_null() || value["choices"][0]["finish_reason"] == "error")
    {
        return Err(StreamError::incomplete());
    }
    Ok(())
}

/// What one call produced.
pub struct Completion {
    pub text: String,
}

/// One streaming request. `effort` is sent only when a level was resolved for this model.
#[allow(clippy::too_many_arguments)]
pub async fn complete(
    provider: &Provider,
    messages: &Value,
    effort: Option<Effort>,
    budget: u32,
    temperature: f64,
    timeout: Duration,
    limits: Limits,
    on_text: impl Fn(&str) + Send + 'static,
    on_thinking: impl Fn() + Send + 'static,
) -> Result<Completion, StreamError> {
    if provider.capability(&provider.chat_model(), false).protocol
        == crate::ai::capability::Protocol::GeminiChat
    {
        return gemini(
            provider,
            messages,
            effort,
            budget,
            temperature,
            timeout,
            limits,
            on_text,
            on_thinking,
        )
        .await;
    }
    openai(
        provider,
        messages,
        effort,
        budget,
        temperature,
        timeout,
        limits,
        on_text,
        on_thinking,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn openai(
    provider: &Provider,
    messages: &Value,
    effort: Option<Effort>,
    budget: u32,
    temperature: f64,
    timeout: Duration,
    limits: Limits,
    on_text: impl Fn(&str) + Send + 'static,
    on_thinking: impl Fn() + Send + 'static,
) -> Result<Completion, StreamError> {
    let model = provider.chat_model();
    crate::ai::validate_runtime_provider(provider).map_err(StreamError::from_ai)?;
    let clamped_budget = safe_output_budget(&provider.name, &model, budget);
    let (effort, budget) = openai_body_flags(effort, clamped_budget);
    let body = chat_body(
        &provider.capability(&model, false),
        messages,
        temperature,
        budget,
        effort.as_deref(),
        true,
    );
    let req = with_bearer_auth(
        client().post(format!("{}/chat/completions", provider.base_url)),
        &provider.api_key,
    );
    let request = with_provider_headers_for(
        req,
        &provider.name,
        &provider.base_url,
        provider.session_id.as_deref(),
    )
    .timeout(timeout)
    .json(&body);
    let response = scheduler::send(
        request,
        Priority::Interactive,
        scheduler::background_tokens(&body, budget),
    )
    .await
    .map_err(StreamError::from_ai)?;
    read_response(
        response,
        &provider.api_key,
        limits,
        parse_openai_chunk,
        on_text,
        on_thinking,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn gemini(
    provider: &Provider,
    messages: &Value,
    effort: Option<Effort>,
    budget: u32,
    temperature: f64,
    timeout: Duration,
    limits: Limits,
    on_text: impl Fn(&str) + Send + 'static,
    on_thinking: impl Fn() + Send + 'static,
) -> Result<Completion, StreamError> {
    let model = provider.chat_model();
    let clamped_budget = safe_output_budget(&provider.name, &model, budget);
    let (contents, system) = gemini_messages(messages);
    let mut generation = json!({ "temperature": temperature, "maxOutputTokens": clamped_budget });
    if let Some(effort) = effort {
        generation["thinkingConfig"] = gemini_thinking_config(&model, effort);
    }
    let mut body = json!({ "contents": contents, "generationConfig": generation });
    if !system.is_empty() {
        body["systemInstruction"] = json!({ "parts": system });
    }
    crate::ai::validate_runtime_provider(provider).map_err(StreamError::from_ai)?;
    let endpoint = gemini_endpoint_for(
        &provider.base_url,
        &model,
        "streamGenerateContent",
        provider.allow_local_base,
    )
    .map_err(StreamError::from_ai)?;
    let url = format!("{endpoint}?alt=sse");
    let http = crate::ai::gemini_client_for(&url, provider.allow_local_base)
        .await
        .map_err(StreamError::from_ai)?;
    let request = http
        .post(url)
        .header("x-goog-api-key", &provider.api_key)
        .timeout(timeout)
        .json(&body);
    let response = scheduler::send(
        request,
        Priority::Interactive,
        scheduler::background_tokens(&body, budget),
    )
    .await
    .map_err(StreamError::from_ai)?;
    read_response(
        response,
        &provider.api_key,
        limits,
        parse_gemini_chunk,
        on_text,
        on_thinking,
    )
    .await
}

/// Turns chat messages into Gemini contents, as the non-streaming path does.
fn gemini_messages(messages: &Value) -> (Vec<Value>, Vec<Value>) {
    let mut contents = Vec::new();
    let mut system = Vec::new();
    for message in messages.as_array().into_iter().flatten() {
        let role = message["role"].as_str().unwrap_or("user");
        let Some(text) = message["content"].as_str() else {
            continue;
        };
        if text.is_empty() {
            continue;
        }
        let part = json!({ "text": text });
        if role == "system" {
            system.push(part);
        } else {
            contents.push(json!({
                "role": if role == "assistant" { "model" } else { "user" },
                "parts": [part],
            }));
        }
    }
    (contents, system)
}

/// Reads the events of a response, keeping the answer text they carry.
async fn read_response(
    mut response: scheduler::Response,
    secret: &str,
    limits: Limits,
    parse_chunk: fn(&str) -> Option<ChunkData>,
    on_text: impl Fn(&str) + Send + 'static,
    on_thinking: impl Fn() + Send + 'static,
) -> Result<Completion, StreamError> {
    if !response.status().is_success() {
        let code = response.status();
        let body = read_error_body(response).await;
        return Err(StreamError::from_ai(status_error_with_body(
            code,
            body.as_deref(),
            secret,
        )));
    }

    let is_json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("application/json") && !ct.contains("event-stream"));

    if is_json {
        let bytes = response
            .bytes()
            .await
            .map_err(|e| StreamError::from_ai(crate::ai::upstream_error(e)))?;
        if bytes.len() > limits.response_bytes {
            return Err(StreamError::limit(LimitError::Response));
        }
        let text = String::from_utf8_lossy(&bytes);
        check_upstream_error(&text, secret)?;
        if let Some(chunk) = parse_chunk(&text) {
            if is_length_finish_reason(chunk.finish_reason.as_deref()) {
                if chunk.content.is_some() {
                    return Err(StreamError::incomplete());
                }
                return Err(StreamError {
                    code: "AI_REASONING_EXHAUSTED",
                    message: "The model exhausted its output budget during thinking. Try asking with a lower thinking level or a shorter question.".to_owned(),
                });
            }
            if let Some(content) = chunk.content {
                on_text(&content);
                return Ok(Completion { text: content });
            }
        }
        return Err(StreamError::empty());
    }

    let mut parser = SseParser::new(limits);
    let mut text = String::new();
    let mut saw_reasoning = false;
    let mut last_finish_reason = None;
    let mut saw_done = false;
    loop {
        let chunk = response
            .chunk()
            .await
            .map_err(|e| StreamError::from_ai(crate::ai::upstream_error(e)))?;
        let at_eof = chunk.is_none();
        let events = match chunk {
            Some(bytes) => parser.push(&bytes),
            None => parser.finish(),
        }
        .map_err(StreamError::limit)?;
        for event in events {
            check_upstream_error(&event.data, secret)?;
            saw_done |= event.data == "[DONE]";
            if let Some(chunk_data) = parse_chunk(&event.data) {
                if chunk_data.reasoning.is_some() {
                    saw_reasoning = true;
                    on_thinking();
                }
                if let Some(ref fr) = chunk_data.finish_reason {
                    last_finish_reason = Some(fr.clone());
                }
                if let Some(piece) = chunk_data.content {
                    on_text(&piece);
                    text.push_str(&piece);
                    if text.chars().count() > limits.answer_chars {
                        return Err(StreamError::limit(LimitError::Answer));
                    }
                }
            }
        }
        if at_eof {
            break;
        }
    }

    if text.trim().is_empty() {
        if is_length_finish_reason(last_finish_reason.as_deref()) && saw_reasoning {
            return Err(StreamError {
                code: "AI_REASONING_EXHAUSTED",
                message: "The model exhausted its output budget during thinking. Try asking with a lower thinking level or a shorter question.".to_owned(),
            });
        }
        return Err(StreamError::empty());
    }
    match last_finish_reason.as_deref() {
        Some("stop" | "STOP") => Ok(Completion { text }),
        None if saw_done => Ok(Completion { text }),
        _ => Err(StreamError::incomplete()),
    }
}

#[cfg(test)]
mod tests {
    use axum::{Router, response::IntoResponse, routing::get};

    use super::*;

    #[tokio::test]
    async fn a_stream_error_after_tokens_is_not_a_success() {
        let app = Router::new().route(
            "/",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"Partial\"}}]}\n\n",
                        "data: {\"error\":{\"code\":502}}\n\n",
                    ),
                )
                    .into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let response = scheduler::send(
            client().get(format!("http://{addr}")),
            Priority::Interactive,
            0,
        )
        .await
        .unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let received = seen.clone();
        let result = read_response(
            response,
            "",
            Limits::default(),
            parse_openai_chunk,
            move |piece| received.lock().unwrap().push_str(piece),
            || {},
        )
        .await;
        assert_eq!(seen.lock().unwrap().as_str(), "Partial");
        assert!(matches!(result, Err(e) if e.code == "AI_PROVIDER_API_ERROR"));
        server.abort();
    }
}

#[cfg(test)]
mod format_tests {
    use super::*;

    #[test]
    fn gemini_thinking_config_splits_2_5_budget_and_3_plus_level() {
        assert_eq!(
            gemini_thinking_config("gemini-2.5-flash", Effort::Minimal),
            json!({ "thinkingBudget": 0 })
        );
        assert_eq!(
            gemini_thinking_config("gemini-2.5-pro", Effort::Minimal),
            json!({ "thinkingBudget": 128 })
        );
        assert_eq!(
            gemini_thinking_config("gemini-2.5-flash", Effort::Medium),
            json!({ "thinkingBudget": 8_192 })
        );
        assert_eq!(
            gemini_thinking_config("gemini-3.8-flash", Effort::Medium),
            json!({ "thinkingLevel": "medium" })
        );
        assert_eq!(
            gemini_thinking_config("gemini-3.8-pro", Effort::Max),
            json!({ "thinkingLevel": "high" })
        );
        assert_eq!(
            gemini_thinking_config("gemini-4-argon", Effort::Xhigh),
            json!({ "thinkingLevel": "high" })
        );
    }

    #[test]
    fn parse_sse_error_catches_openrouter_and_masks_secret() {
        let frame = r#"{"error":{"code":502,"message":"Provider overloaded for key sk-abc"}}"#;
        let msg = parse_sse_error(frame, "sk-abc").unwrap();
        assert!(msg.contains("Provider overloaded"));
        assert!(!msg.contains("sk-abc"));
        assert!(parse_sse_error(r#"{"choices":[{"delta":{"content":"hi"}}]}"#, "sk-abc").is_none());
        assert!(parse_sse_error("[DONE]", "sk-abc").is_none());
    }

    #[test]
    fn parse_openai_chunk_accepts_array_content_parts() {
        let frame = r#"{"choices":[{"delta":{"content":[{"type":"text","text":"Hello "},{"type":"text","text":"world"}]},"finish_reason":null}]}"#;
        let parsed = parse_openai_chunk(frame).unwrap();
        assert_eq!(parsed.content.as_deref(), Some("Hello world"));
    }

    #[test]
    fn length_finish_reason_recognises_openai_and_gemini() {
        assert!(is_length_finish_reason(Some("length")));
        assert!(is_length_finish_reason(Some("MAX_TOKENS")));
        assert!(!is_length_finish_reason(Some("STOP")));
    }
}
