//! The model client: one place where provider shapes are normalised.
//!
//! The WIT contract stays `complete(messages) -> string`; everything a provider does
//! differently lives here. Three jobs:
//!
//! 1. **Normalise the response** — the text may be a string, a block array, or missing with
//!    `reasoning_content`; the finish reason may say the reply was cut off; usage field names
//!    differ per vendor. A `Completion` is what the rest of the host sees.
//! 2. **Classify failures** — rate limits are worth retrying, a bad request is not, and a
//!    context overflow is something the guest can fix by trimming.
//! 3. **Retry** the transient ones with backoff, honouring `Retry-After`.
//!
//! Providers are not abstracted behind a plugin trait: there are two request shapes
//! (Chat Completions and Anthropic Messages) and the rest of the world speaks the first one.

use serde_json::Value;
use std::time::Duration;

/// How the request is shaped and authenticated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// OpenAI Chat Completions (and every compatible endpoint).
    OpenAi,
    /// Anthropic Messages.
    Anthropic,
}

impl Style {
    pub fn as_str(self) -> &'static str {
        match self {
            Style::OpenAi => "openai",
            Style::Anthropic => "anthropic",
        }
    }
}

/// Why the model stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finish {
    Finished,
    /// The reply hit the output limit; the caller should ask for something shorter.
    Truncated,
    /// The provider refused on policy grounds.
    Refused(String),
    /// The model answered with a tool call, which this runtime does not use.
    ToolCall,
}

impl Finish {
    pub fn as_str(&self) -> &'static str {
        match self {
            Finish::Finished => "finished",
            Finish::Truncated => "truncated",
            Finish::Refused(_) => "refused",
            Finish::ToolCall => "tool-call",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cached: u64,
    /// Some gateways report the cost of the call directly; when they do, trust it.
    pub cost_micros: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Completion {
    pub text: String,
    pub finish: Finish,
    pub usage: Usage,
}

/// Error kinds the caller can act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorKind {
    RateLimit,
    Auth,
    NotFound,
    ContextOverflow,
    BadRequest,
    Upstream,
    Network,
    Protocol,
}

impl ErrorKind {
    /// The prefix the guest sees, so it can decide to trim, shorten or give up.
    pub fn code(&self) -> &'static str {
        match self {
            ErrorKind::RateLimit => "rate-limit",
            ErrorKind::Auth => "auth",
            ErrorKind::NotFound => "model-not-found",
            ErrorKind::ContextOverflow => "context-overflow",
            ErrorKind::BadRequest => "bad-request",
            ErrorKind::Upstream => "upstream",
            ErrorKind::Network => "network",
            ErrorKind::Protocol => "protocol",
        }
    }

    pub fn retryable(&self) -> bool {
        matches!(
            self,
            ErrorKind::RateLimit | ErrorKind::Upstream | ErrorKind::Network
        )
    }
}

#[derive(Debug, Clone)]
pub struct LlmError {
    pub kind: ErrorKind,
    pub message: String,
    pub retry_after: Option<Duration>,
}

impl LlmError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retry_after: None,
        }
    }

    /// What the guest receives: a stable code, then a readable detail.
    pub fn render(&self) -> String {
        format!("{}: {}", self.kind.code(), self.message)
    }
}

impl std::fmt::Display for LlmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.render())
    }
}

fn as_u64(v: Option<&Value>) -> Option<u64> {
    v.and_then(|v| v.as_u64())
}

/// Pull usage out of either vendor's shape.
fn usage_from(v: &Value) -> Usage {
    let u = &v["usage"];
    if !u.is_object() {
        return Usage::default();
    }
    let input = as_u64(u.get("prompt_tokens"))
        .or_else(|| as_u64(u.get("input_tokens")))
        .unwrap_or(0);
    let output = as_u64(u.get("completion_tokens"))
        .or_else(|| as_u64(u.get("output_tokens")))
        .unwrap_or(0);
    let cached = as_u64(u.get("prompt_tokens_details").and_then(|d| d.get("cached_tokens")))
        .or_else(|| as_u64(u.get("cache_read_input_tokens")))
        .or_else(|| as_u64(u.get("cached_tokens")))
        .unwrap_or(0);
    // A gateway may report the call's cost outright (OpenRouter and friends).
    let cost_micros = u
        .get("cost")
        .and_then(|c| c.as_f64())
        .map(|usd| (usd * 1_000_000.0).round() as u64);
    Usage {
        input,
        output,
        cached,
        cost_micros,
    }
}

/// Text out of an OpenAI-shaped `content`, which may be a string or an array of blocks.
fn openai_text(message: &Value) -> Option<String> {
    if let Some(s) = message["content"].as_str() {
        return Some(s.to_string());
    }
    if let Some(blocks) = message["content"].as_array() {
        let joined: String = blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("");
        if !joined.is_empty() {
            return Some(joined);
        }
    }
    // Reasoning models can leave `content` null and put the visible text in reasoning.
    if let Some(s) = message["reasoning_content"].as_str() {
        if !s.is_empty() {
            return Some(s.to_string());
        }
    }
    None
}

fn openai_finish(v: &Value) -> Finish {
    let choice = &v["choices"][0];
    if choice["message"]["tool_calls"].as_array().is_some_and(|t| !t.is_empty())
        || choice["message"]["function_call"].is_object()
    {
        return Finish::ToolCall;
    }
    match choice["finish_reason"].as_str().unwrap_or("stop") {
        "length" | "max_tokens" => Finish::Truncated,
        "content_filter" | "safety" => Finish::Refused("blocked by the provider".to_string()),
        _ => Finish::Finished,
    }
}

/// Normalise an OpenAI Chat Completions response.
pub fn normalize_openai(v: &Value) -> Result<Completion, LlmError> {
    let choice = &v["choices"][0];
    if choice.is_null() {
        return Err(LlmError::new(
            ErrorKind::Protocol,
            format!("the response had no choices: {}", snippet(v)),
        ));
    }
    let finish = openai_finish(v);
    let text = openai_text(&choice["message"]).unwrap_or_default();
    if text.is_empty() && finish == Finish::Finished {
        return Err(LlmError::new(
            ErrorKind::Protocol,
            format!("the reply had no text: {}", snippet(v)),
        ));
    }
    Ok(Completion {
        text,
        finish,
        usage: usage_from(v),
    })
}

/// Normalise an Anthropic Messages response.
pub fn normalize_anthropic(v: &Value) -> Result<Completion, LlmError> {
    let blocks = v["content"].as_array().cloned().unwrap_or_default();
    let text: String = blocks
        .iter()
        .filter(|b| b["type"].as_str() == Some("text"))
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("");
    let tool = blocks
        .iter()
        .any(|b| b["type"].as_str() == Some("tool_use"));
    let finish = if tool {
        Finish::ToolCall
    } else {
        match v["stop_reason"].as_str().unwrap_or("end_turn") {
            "max_tokens" => Finish::Truncated,
            "refusal" => Finish::Refused("refused by the provider".to_string()),
            _ => Finish::Finished,
        }
    };
    if text.is_empty() && finish == Finish::Finished {
        return Err(LlmError::new(
            ErrorKind::Protocol,
            format!("the reply had no text: {}", snippet(v)),
        ));
    }
    Ok(Completion {
        text,
        finish,
        usage: usage_from(v),
    })
}

fn snippet(v: &Value) -> String {
    let s = v.to_string();
    let taken: String = s.chars().take(300).collect();
    taken
}

/// Turn an HTTP failure into a classified error, reading the vendor's message when present.
pub fn classify_http(status: u16, body: &str, retry_after: Option<Duration>) -> LlmError {
    let detail = provider_message(body).unwrap_or_else(|| {
        let taken: String = body.chars().take(300).collect();
        taken
    });
    let lower = detail.to_lowercase();
    let kind = match status {
        429 => ErrorKind::RateLimit,
        401 | 403 => ErrorKind::Auth,
        404 => ErrorKind::NotFound,
        408 | 409 | 425 | 500..=599 => ErrorKind::Upstream,
        400 | 413 | 422 => {
            if lower.contains("context_length")
                || lower.contains("context length")
                || lower.contains("too long")
                || lower.contains("maximum context")
            {
                ErrorKind::ContextOverflow
            } else {
                ErrorKind::BadRequest
            }
        }
        _ => ErrorKind::BadRequest,
    };
    let mut err = LlmError::new(kind, format!("HTTP {status}: {detail}"));
    err.retry_after = retry_after;
    err
}

fn provider_message(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    v["error"]["message"]
        .as_str()
        .or_else(|| v["message"].as_str())
        .map(|s| s.to_string())
}

/// A configured client. Built once per run from the environment.
pub struct Client {
    pub style: Style,
    pub base: String,
    pub key: String,
    /// True when a credential gateway holds the key: this process sends no credential and
    /// lets the gateway add it. That is the whole point of the gateway, so the flag is
    /// carried here rather than inferred at every call site.
    pub keyless: bool,
    pub model: String,
    pub tags: Vec<String>,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
    pub json_mode: bool,
    pub retries: u32,
    pub anthropic_version: String,
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// `ORBIT_LLM_PROXY=1` means "a credential gateway holds the key". The agent then sends
/// no `Authorization` header at all, and `ORBIT_API_BASE` points at the gateway.
pub fn proxy_enabled() -> bool {
    env("ORBIT_LLM_PROXY")
        .map(|v| v != "0" && !v.eq_ignore_ascii_case("false") && !v.eq_ignore_ascii_case("no"))
        .unwrap_or(false)
}

/// Where model calls go when no base is configured: the gateway's address in proxy mode,
/// the provider's otherwise.
fn default_base(style: Style, keyless: bool) -> &'static str {
    if keyless {
        return "http://127.0.0.1:18990/v1";
    }
    match style {
        Style::Anthropic => "https://api.anthropic.com/v1",
        Style::OpenAi => "https://api.openai.com/v1",
    }
}

impl Client {
    pub fn from_env() -> Result<Self, String> {
        let keyless = proxy_enabled();
        let key = match (env("ORBIT_API_KEY"), keyless) {
            (Some(key), _) => key,
            // No key in this process is the point of the gateway.
            (None, true) => String::new(),
            (None, false) => {
                return Err("ORBIT_API_KEY is not set (or set ORBIT_LLM_PROXY=1 to use a \
                     credential gateway that holds it)"
                    .to_string())
            }
        };
        let style = match env("ORBIT_API_STYLE").as_deref() {
            Some("anthropic") => Style::Anthropic,
            Some("openai") => Style::OpenAi,
            _ => {
                let base = env("ORBIT_API_BASE").unwrap_or_default();
                if base.contains("anthropic") {
                    Style::Anthropic
                } else {
                    Style::OpenAi
                }
            }
        };
        let base = env("ORBIT_API_BASE")
            .unwrap_or_else(|| default_base(style, keyless).to_string());
        // The gateway injects the tags, so the agent must not send a second copy.
        let tags = if keyless {
            Vec::new()
        } else {
            env("ORBIT_API_TAGS")
                .map(|t| {
                    t.split(',')
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                        .map(|t| t.to_string())
                        .collect()
                })
                .unwrap_or_default()
        };
        Ok(Self {
            style,
            base: base.trim_end_matches('/').to_string(),
            key,
            keyless,
            model: env("ORBIT_MODEL").unwrap_or_else(|| "gpt-4o-mini".to_string()),
            tags,
            max_tokens: env("ORBIT_MAX_TOKENS").and_then(|v| v.parse().ok()),
            temperature: env("ORBIT_TEMPERATURE").and_then(|v| v.parse().ok()),
            json_mode: env("ORBIT_RESPONSE_FORMAT")
                .map(|v| v.eq_ignore_ascii_case("json"))
                .unwrap_or(false),
            retries: env("ORBIT_LLM_RETRIES")
                .and_then(|v| v.parse().ok())
                .unwrap_or(3),
            anthropic_version: env("ORBIT_ANTHROPIC_VERSION")
                .unwrap_or_else(|| "2023-06-01".to_string()),
        })
    }

    fn endpoint(&self) -> String {
        match self.style {
            Style::OpenAi => format!("{}/chat/completions", self.base),
            Style::Anthropic => format!("{}/messages", self.base),
        }
    }

    /// Split a transcript into Anthropic's top-level `system` and the message list.
    fn anthropic_body(&self, messages: &Value) -> Result<Value, LlmError> {
        let list = messages.as_array().ok_or_else(|| {
            LlmError::new(ErrorKind::Protocol, "the transcript was not an array")
        })?;
        let mut system: Vec<String> = Vec::new();
        let mut turns: Vec<Value> = Vec::new();
        for m in list {
            let role = m["role"].as_str().unwrap_or("user");
            let content = m["content"].as_str().unwrap_or("").to_string();
            match role {
                "system" => system.push(content),
                "assistant" => turns.push(serde_json::json!({
                    "role": "assistant",
                    "content": [{ "type": "text", "text": content }],
                })),
                _ => turns.push(serde_json::json!({
                    "role": "user",
                    "content": [{ "type": "text", "text": content }],
                })),
            }
        }
        let mut body = serde_json::json!({
            "model": self.model,
            // Anthropic requires it; without a value the request is rejected.
            "max_tokens": self.max_tokens.unwrap_or(8192),
            "messages": turns,
        });
        if !system.is_empty() {
            body["system"] = serde_json::json!(system.join("\n\n"));
        }
        if let Some(t) = self.temperature {
            body["temperature"] = serde_json::json!(t);
        }
        Ok(body)
    }

    fn openai_body(&self, messages: &Value) -> Value {
        let mut body = serde_json::json!({
            "model": self.model,
            "messages": messages,
        });
        if let Some(t) = self.max_tokens {
            body["max_tokens"] = serde_json::json!(t);
        }
        if let Some(t) = self.temperature {
            body["temperature"] = serde_json::json!(t);
        }
        if self.json_mode {
            body["response_format"] = serde_json::json!({ "type": "json_object" });
        }
        if !self.tags.is_empty() {
            body["tags"] = serde_json::json!(self.tags);
        }
        body
    }

    /// Wait if the last request started too recently. Free tiers rate-limit by the second;
    /// `ORBIT_LLM_MIN_INTERVAL_MS` makes the harness respect that instead of hammering.
    fn pace() {
        use std::sync::{Mutex, OnceLock};
        use std::time::Instant;
        static INTERVAL: OnceLock<Option<Duration>> = OnceLock::new();
        static LAST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
        let interval = *INTERVAL.get_or_init(|| {
            std::env::var("ORBIT_LLM_MIN_INTERVAL_MS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|ms| *ms > 0)
                .map(Duration::from_millis)
        });
        let Some(interval) = interval else { return };
        let last = LAST.get_or_init(|| Mutex::new(None));
        let mut guard = last.lock().expect("pace lock");
        if let Some(previous) = *guard {
            let elapsed = previous.elapsed();
            if elapsed < interval {
                std::thread::sleep(interval - elapsed);
            }
        }
        *guard = Some(std::time::Instant::now());
    }

    /// One request, no retry. Exposed so tests can drive the shapes directly.
    pub fn request_once(&self, messages: &Value) -> Result<Completion, LlmError> {
        Self::pace();
        let body = match self.style {
            Style::OpenAi => self.openai_body(messages),
            Style::Anthropic => self.anthropic_body(messages)?,
        };
        let mut req = ureq::post(&self.endpoint())
            .set("content-type", "application/json")
            .timeout(Duration::from_secs(300));
        // In proxy mode the credential is the gateway's: sending an empty one would turn a
        // working request into a 401.
        if !self.keyless {
            req = match self.style {
                Style::OpenAi => req.set("Authorization", &format!("Bearer {}", self.key)),
                Style::Anthropic => req
                    .set("x-api-key", &self.key)
                    .set("anthropic-version", &self.anthropic_version),
            };
        }
        match req.send_string(&body.to_string()) {
            Ok(response) => {
                let text = response
                    .into_string()
                    .map_err(|e| LlmError::new(ErrorKind::Network, format!("reading the reply: {e}")))?;
                let parsed: Value = serde_json::from_str(&text).map_err(|e| {
                    LlmError::new(
                        ErrorKind::Protocol,
                        format!("the response was not JSON ({e}): {}", snippet(&Value::String(text.clone()))),
                    )
                })?;
                match self.style {
                    Style::OpenAi => normalize_openai(&parsed),
                    Style::Anthropic => normalize_anthropic(&parsed),
                }
            }
            Err(ureq::Error::Status(code, response)) => {
                let retry_after = response
                    .header("retry-after")
                    .and_then(|s| s.parse::<u64>().ok())
                    .map(Duration::from_secs);
                let body = response.into_string().unwrap_or_default();
                Err(classify_http(code, &body, retry_after))
            }
            Err(e) => Err(LlmError::new(ErrorKind::Network, format!("{e}"))),
        }
    }

    /// One completion, retrying the failures that are worth retrying.
    pub fn complete(&self, messages: &str) -> Result<Completion, LlmError> {
        let parsed: Value = serde_json::from_str(messages).map_err(|e| {
            LlmError::new(
                ErrorKind::Protocol,
                format!("the guest sent a transcript that is not JSON: {e}"),
            )
        })?;
        let mut attempt = 0u32;
        loop {
            match self.request_once(&parsed) {
                Ok(completion) => return Ok(completion),
                Err(err) => {
                    if !err.kind.retryable() || attempt >= self.retries {
                        return Err(err);
                    }
                    let wait = err.retry_after.unwrap_or_else(|| {
                        let base = if err.kind == ErrorKind::RateLimit {
                            Duration::from_secs(2)
                        } else {
                            Duration::from_millis(500)
                        };
                        base * 2u32.pow(attempt.min(4))
                    });
                    let wait = wait.min(Duration::from_secs(60));
                    eprintln!(
                        "orbitd: {} (retrying in {} ms, attempt {}/{})",
                        err.message,
                        wait.as_millis(),
                        attempt + 1,
                        self.retries
                    );
                    std::thread::sleep(wait);
                    attempt += 1;
                }
            }
        }
    }
}

/// `GET /v1/models`: what this endpoint offers, and what it costs.
pub struct ModelInfo {
    pub id: String,
    pub context: Option<u64>,
    pub price_in: Option<f64>,
    pub price_out: Option<f64>,
}

pub fn list_models(client_base: &str, key: &str, style: Style) -> Result<Vec<ModelInfo>, String> {
    let url = format!("{}/models", client_base.trim_end_matches('/'));
    let mut req = ureq::get(&url).timeout(Duration::from_secs(20));
    // An empty key means a gateway holds it: ask without a credential and let it add one.
    if !key.is_empty() {
        req = match style {
            Style::OpenAi => req.set("Authorization", &format!("Bearer {key}")),
            Style::Anthropic => req.set("x-api-key", key).set("anthropic-version", "2023-06-01"),
        };
    }
    let text = req
        .call()
        .map_err(|e| format!("{e}"))?
        .into_string()
        .map_err(|e| format!("{e}"))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("{e}"))?;
    let data = v["data"].as_array().cloned().unwrap_or_default();
    Ok(data
        .into_iter()
        .map(|m| {
            let price = |k: &str| {
                m["pricing"][k]
                    .as_str()
                    .and_then(|s| s.parse::<f64>().ok())
                    .or_else(|| m["pricing"][k].as_f64())
                    // prices are per token; the host works in USD per 1M
                    .map(|p| p * 1_000_000.0)
            };
            ModelInfo {
                id: m["id"].as_str().unwrap_or("").to_string(),
                context: as_u64(m.get("context_length")).or_else(|| {
                    as_u64(m.get("max_context_length"))
                }),
                price_in: price("prompt").or_else(|| price("input")),
                price_out: price("completion").or_else(|| price("output")),
            }
        })
        .filter(|m| !m.id.is_empty())
        .collect())
}

/// The context window to budget against: explicit env, then the model's advertised size,
/// then a conservative default. Cached: a session should not pay a round trip per run.
pub fn resolve_context_limit() -> u64 {
    static LIMIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        if let Some(v) = env("ORBIT_CTX_LIMIT").and_then(|v| v.parse::<u64>().ok()) {
            return v;
        }
        let style = env("ORBIT_API_STYLE")
            .map(|s| if s == "anthropic" { Style::Anthropic } else { Style::OpenAi })
            .unwrap_or_else(|| {
                let base = env("ORBIT_API_BASE").unwrap_or_default();
                if base.contains("anthropic") { Style::Anthropic } else { Style::OpenAi }
            });
        let base = env("ORBIT_API_BASE")
            .unwrap_or_else(|| default_base(style, proxy_enabled()).to_string());
        let model = env("ORBIT_MODEL").unwrap_or_else(|| "gpt-4o-mini".to_string());
        // Asking costs a round trip; with neither a key nor a gateway there is no one to ask.
        match (env("ORBIT_API_KEY"), proxy_enabled()) {
            (Some(key), _) => context_limit_for(&base, &key, style, &model).unwrap_or(128_000),
            (None, true) => context_limit_for(&base, "", style, &model).unwrap_or(128_000),
            (None, false) => 128_000,
        }
    })
}

/// Context window of one model, if the endpoint advertises it.
pub fn context_limit_for(base: &str, key: &str, style: Style, model: &str) -> Option<u64> {
    list_models(base, key, style)
        .ok()?
        .into_iter()
        .find(|m| m.id == model)
        .and_then(|m| m.context)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_plain_text() {
        let v: Value = serde_json::json!({
            "choices": [{ "message": { "content": "{\"action\":\"done\"}" }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 5 }
        });
        let c = normalize_openai(&v).unwrap();
        assert_eq!(c.text, "{\"action\":\"done\"}");
        assert_eq!(c.finish, Finish::Finished);
        assert_eq!(c.usage.input, 10);
        assert_eq!(c.usage.output, 5);
    }

    #[test]
    fn openai_block_array() {
        let v: Value = serde_json::json!({
            "choices": [{ "message": { "content": [{ "type": "text", "text": "a" }, { "type": "text", "text": "b" }] } }]
        });
        assert_eq!(normalize_openai(&v).unwrap().text, "ab");
    }

    #[test]
    fn openai_null_content_falls_back_to_reasoning() {
        let v: Value = serde_json::json!({
            "choices": [{ "message": { "content": null, "reasoning_content": "the answer" } }]
        });
        assert_eq!(normalize_openai(&v).unwrap().text, "the answer");
    }

    #[test]
    fn truncated_reply_is_reported() {
        let v: Value = serde_json::json!({
            "choices": [{ "message": { "content": "{\"action\":" }, "finish_reason": "length" }]
        });
        assert_eq!(normalize_openai(&v).unwrap().finish, Finish::Truncated);
    }

    #[test]
    fn blocked_reply_is_a_refusal() {
        let v: Value = serde_json::json!({
            "choices": [{ "message": { "content": "" }, "finish_reason": "content_filter" }]
        });
        assert_eq!(
            normalize_openai(&v).unwrap().finish,
            Finish::Refused("blocked by the provider".to_string())
        );
    }

    #[test]
    fn tool_call_is_not_text() {
        let v: Value = serde_json::json!({
            "choices": [{ "message": { "content": null, "tool_calls": [{ "id": "1" }] } }]
        });
        assert_eq!(normalize_openai(&v).unwrap().finish, Finish::ToolCall);
    }

    #[test]
    fn gateway_cost_is_used_when_present() {
        let v: Value = serde_json::json!({
            "choices": [{ "message": { "content": "x" } }],
            "usage": { "prompt_tokens": 1, "completion_tokens": 2, "cost": 0.0042 }
        });
        assert_eq!(normalize_openai(&v).unwrap().usage.cost_micros, Some(4200));
    }

    #[test]
    fn anthropic_blocks_and_usage() {
        let v: Value = serde_json::json!({
            "content": [{ "type": "thinking", "thinking": "hmm" }, { "type": "text", "text": "hello" }],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 12, "output_tokens": 3, "cache_read_input_tokens": 4 }
        });
        let c = normalize_anthropic(&v).unwrap();
        assert_eq!(c.text, "hello");
        assert_eq!(c.usage.input, 12);
        assert_eq!(c.usage.output, 3);
        assert_eq!(c.usage.cached, 4);
    }

    #[test]
    fn anthropic_max_tokens_is_truncation() {
        let v: Value = serde_json::json!({
            "content": [{ "type": "text", "text": "partial" }],
            "stop_reason": "max_tokens"
        });
        assert_eq!(normalize_anthropic(&v).unwrap().finish, Finish::Truncated);
    }

    #[test]
    fn http_errors_are_classified() {
        assert_eq!(classify_http(429, "", None).kind, ErrorKind::RateLimit);
        assert_eq!(classify_http(401, "", None).kind, ErrorKind::Auth);
        assert_eq!(classify_http(503, "", None).kind, ErrorKind::Upstream);
        let overflow = classify_http(
            400,
            r#"{"error":{"message":"This model's maximum context length is 8192 tokens"}}"#,
            None,
        );
        assert_eq!(overflow.kind, ErrorKind::ContextOverflow);
        assert!(classify_http(429, "", None).kind.retryable());
        assert!(!classify_http(400, "", None).kind.retryable());
    }

    #[test]
    fn retry_after_is_read() {
        let err = classify_http(429, "", Some(Duration::from_secs(7)));
        assert_eq!(err.retry_after, Some(Duration::from_secs(7)));
    }
}
