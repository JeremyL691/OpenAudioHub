//! AI provider presets, choosing a user's provider, and chat calls
//! (spec/ai.md "Provider presets", "Which provider and model are used", "Chat settings").

use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{Value, json};

use crate::AppState;
use crate::error::{ApiResult, AppError};

pub(crate) mod budget;
pub mod capability;
pub(crate) mod scheduler;

pub const OPENAI_BASE: &str = "https://api.openai.com/v1";
pub const GEMINI_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";
const GEMINI_OFFICIAL_HOST: &str = "generativelanguage.googleapis.com";

fn invalid_gemini_url() -> AiError {
    AiError {
        code: "INVALID_INPUT",
        message: "Invalid Google Gemini base URL.".into(),
        retryable: false,
    }
}

fn is_public_gemini_url(url: &reqwest::Url) -> bool {
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return false;
    }
    let Ok((host, literal)) = crate::webhooks::split_host(url) else {
        return false;
    };
    if crate::webhooks::blocked_name(&host) {
        return false;
    }
    if let Some(ip) = literal {
        return crate::webhooks::public_ip(ip);
    }
    true
}

pub fn is_localhost_url(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw.trim()) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower = host.trim_matches(['[', ']']).to_ascii_lowercase();
    lower == "localhost"
        || lower.ends_with(".localhost")
        || lower
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// True when `provider` is permitted to omit an API key for `base` under the deployment's local
/// trust policy. Multi-user server deployments (`allow_local == false`) never allow keyless access
/// to server localhost.
pub fn allows_empty_key(provider: &str, base: &str, allow_local: bool) -> bool {
    allow_local && matches!(provider, "Ollama" | "LM Studio") && is_localhost_url(base)
}

/// Validates and normalizes a Google Gemini base URL. Only an unconfigured/empty raw value
/// defaults to `GEMINI_BASE`; malformed URLs, bare slashes, `OPENAI_BASE`, query/fragment URLs,
/// and non-public hosts in multi-user mode return an error instead of falling back to Google.
pub fn gemini_base_url(base_url: &str, allow_local: bool) -> Result<String, AiError> {
    let raw = base_url.trim();
    if raw.is_empty() {
        return Ok(GEMINI_BASE.to_owned());
    }
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(OPENAI_BASE) {
        return Err(invalid_gemini_url());
    }
    let url = reqwest::Url::parse(trimmed).map_err(|_| invalid_gemini_url())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.host_str().is_none()
    {
        return Err(invalid_gemini_url());
    }
    if !allow_local && !is_public_gemini_url(&url) {
        return Err(invalid_gemini_url());
    }
    if url.path().is_empty() || url.path() == "/" {
        Ok(format!("{trimmed}/v1beta"))
    } else {
        Ok(trimmed.to_owned())
    }
}

pub fn gemini_endpoint(base_url: &str, model: &str, action: &str) -> Result<String, AiError> {
    gemini_endpoint_for(base_url, model, action, false)
}

pub fn gemini_endpoint_for(
    base_url: &str,
    model: &str,
    action: &str,
    allow_local: bool,
) -> Result<String, AiError> {
    let base = gemini_base_url(base_url, allow_local)?;
    let safe_model: String = model
        .trim()
        .trim_start_matches("models/")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    if safe_model.is_empty() {
        return Err(AiError {
            code: "INVALID_INPUT",
            message: "Invalid Google Gemini model.".into(),
            retryable: false,
        });
    }
    Ok(format!("{base}/models/{safe_model}:{action}"))
}

pub fn gemini_interactions_endpoint(base_url: &str, allow_local: bool) -> Result<String, AiError> {
    Ok(format!(
        "{}/interactions",
        gemini_base_url(base_url, allow_local)?
    ))
}

/// Returns a no-redirect HTTP client for a Gemini endpoint URL. In multi-user mode
/// (`allow_local == false`), custom hosts are resolved and pinned exclusively to public IP
/// addresses to block DNS rebinding to loopback or private networks.
pub async fn gemini_client_for(url: &str, allow_local: bool) -> Result<reqwest::Client, AiError> {
    let parsed = reqwest::Url::parse(url).map_err(|_| invalid_gemini_url())?;
    if allow_local
        || parsed
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case(GEMINI_OFFICIAL_HOST))
    {
        return Ok(no_redirect_client().clone());
    }
    let (host, addrs) = crate::webhooks::resolve_public_host(&parsed)
        .await
        .map_err(|_| invalid_gemini_url())?;
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .no_proxy()
        .resolve_to_addrs(&host, &addrs)
        .build()
        .map_err(|_| invalid_gemini_url())
}

/// Enforces that a configured provider has an explicit valid base URL and a permitted API key
/// before issuing outbound requests.
pub fn validate_runtime_provider(provider: &Provider) -> Result<(), AiError> {
    let base = provider.base_url.trim();
    if base.is_empty() {
        return Err(AiError {
            code: "INVALID_INPUT",
            message: "Provider base URL is required.".into(),
            retryable: false,
        });
    }
    let parsed = reqwest::Url::parse(base).map_err(|_| AiError {
        code: "INVALID_INPUT",
        message: "Provider base URL is invalid.".into(),
        retryable: false,
    })?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.host_str().is_none()
    {
        return Err(AiError {
            code: "INVALID_INPUT",
            message: "Provider base URL is invalid.".into(),
            retryable: false,
        });
    }
    if provider.api_key.trim().is_empty()
        && !allows_empty_key(&provider.name, base, provider.allow_local_base)
    {
        return Err(AiError {
            code: "AI_AUTH_FAILED",
            message: "The provider requires an API key.".into(),
            retryable: false,
        });
    }
    Ok(())
}

pub struct Preset {
    pub name: &'static str,
    pub base_url: Option<&'static str>,
    pub model: Option<&'static str>,
    pub transcribes: bool,
    /// Transcribes through `/chat/completions` with the audio attached, not `/audio/transcriptions`.
    pub chat_transcription: bool,
    pub chat_model: Option<&'static str>,
    pub lists_chat: bool,
    pub lists_audio: bool,
}

const fn preset(
    name: &'static str,
    base_url: Option<&'static str>,
    model: Option<&'static str>,
) -> Preset {
    Preset {
        name,
        base_url,
        model,
        transcribes: true,
        chat_transcription: false,
        chat_model: None,
        lists_chat: false,
        lists_audio: false,
    }
}

pub const PRESETS: &[Preset] = &[
    Preset {
        chat_model: Some("gemini-2.5-flash"),
        lists_audio: true,
        lists_chat: true,
        ..preset(
            "Google Gemini",
            Some(GEMINI_BASE),
            Some("gemini-3.5-transcribe"),
        )
    },
    Preset {
        lists_audio: true,
        ..preset(
            "ElevenLabs",
            Some("https://api.elevenlabs.io/v1"),
            Some("scribe_v2"),
        )
    },
    Preset {
        chat_model: Some("gpt-4o-mini"),
        lists_chat: true,
        ..preset("OpenAI", Some(OPENAI_BASE), Some("whisper-1"))
    },
    Preset {
        chat_model: Some("llama-3.1-8b-instant"),
        lists_chat: true,
        ..preset(
            "Groq",
            Some("https://api.groq.com/openai/v1"),
            Some("whisper-large-v3-turbo"),
        )
    },
    Preset {
        chat_model: Some("meta-llama/Meta-Llama-3.1-8B-Instruct-Turbo"),
        lists_chat: true,
        ..preset(
            "Together AI",
            Some("https://api.together.ai/v1"),
            Some("openai/whisper-large-v3"),
        )
    },
    Preset {
        chat_model: Some("google/gemini-2.5-flash"),
        chat_transcription: true,
        lists_audio: true,
        lists_chat: true,
        ..preset(
            "OpenRouter",
            Some("https://openrouter.ai/api/v1"),
            Some("google/gemini-2.5-flash"),
        )
    },
    Preset {
        chat_model: Some("Qwen/Qwen2.5-7B-Instruct"),
        lists_chat: true,
        ..preset(
            "SiliconFlow (China)",
            Some("https://api.siliconflow.cn/v1"),
            Some("FunAudioLLM/SenseVoiceSmall"),
        )
    },
    Preset {
        transcribes: false,
        chat_model: Some("deepseek-v4.1-flash"),
        lists_chat: true,
        ..preset(
            "OpenCode Go",
            Some("https://opencode.ai/zen/go/v1"),
            Some("deepseek-v4.1-flash"),
        )
    },
    Preset {
        transcribes: false,
        lists_chat: true,
        ..preset("LM Studio", Some("http://localhost:1234/v1"), None)
    },
    Preset {
        lists_chat: true,
        ..preset("Ollama", Some("http://localhost:11434/v1"), None)
    },
    Preset {
        lists_chat: true,
        ..preset("Custom", None, None)
    },
];

pub fn preset_named(name: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.name == name)
}

/// Unknown names can transcribe (for example a custom name on a stored row).
pub fn can_transcribe(name: &str) -> bool {
    preset_named(name).is_none_or(|p| p.transcribes)
}

pub fn can_enhance(name: &str) -> bool {
    name != "ElevenLabs"
}

pub fn is_transcription_model(model: &str) -> bool {
    const HINTS: [&str; 9] = [
        "whisper",
        "asr",
        "sensevoice",
        "telespeech",
        "transcribe",
        "scribe",
        "parakeet",
        "speech",
        "voxtral",
    ];
    let model = model.to_lowercase();
    HINTS.iter().any(|hint| model.contains(hint))
}

/// True for OpenAI reasoning models (`o1`/`o3`/`o4*`) and GPT-5 family models, including
/// vendor-prefixed ids such as `openai/o3` or `openai/gpt-5-mini`.
pub fn is_reasoning_or_gpt5_model(model: &str) -> bool {
    let bare = model
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    bare.starts_with("gpt-5")
        || bare == "o1"
        || bare.starts_with("o1-")
        || bare == "o3"
        || bare.starts_with("o3-")
        || bare == "o4"
        || bare.starts_with("o4-")
}

/// Caps the requested output token budget to a safe ceiling for the given provider and model.
pub fn safe_output_budget(provider_name: &str, model: &str, requested: u32) -> u32 {
    let bare = model
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let ceiling = if provider_name == "SiliconFlow (China)" {
        if bare.contains("r1") || bare.contains("qwen3") {
            8_192
        } else {
            4_096
        }
    } else if matches!(provider_name, "Ollama" | "LM Studio") {
        4_096
    } else if bare.starts_with("deepseek-chat")
        || bare.starts_with("deepseek-v3")
        || matches!(provider_name, "Groq" | "Together AI")
    {
        8_192
    } else if is_reasoning_or_gpt5_model(model)
        || bare.starts_with("gpt-4o")
        || bare.starts_with("gpt-4.1")
        || bare.starts_with("gemini-2.5")
        || bare.starts_with("gemini-3")
        || bare.starts_with("gemini-4")
        || bare.starts_with("claude-sonnet-4")
        || bare.starts_with("claude-opus-4")
        || bare.starts_with("claude-3-7")
        || bare.starts_with("claude-3.7")
        || bare.starts_with("deepseek-reasoner")
        || bare.contains("deepseek-r1")
        || bare.starts_with("deepseek-v4")
        || bare.starts_with("minimax-m3")
    {
        16_384
    } else if bare.starts_with("claude-3")
        && !(bare.starts_with("claude-3-5") || bare.starts_with("claude-3.5"))
    {
        4_096
    } else {
        8_192
    };
    requested.min(ceiling)
}

/// Attaches a Bearer token only when `api_key` is non-empty (so keyless localhost providers work).
pub fn with_bearer_auth(req: reqwest::RequestBuilder, api_key: &str) -> reqwest::RequestBuilder {
    let trimmed = api_key.trim();
    if trimmed.is_empty() {
        req
    } else {
        req.bearer_auth(trimmed)
    }
}

/// Extracts plain text from an OpenAI-style `content` field (string or array of text parts).
pub fn extract_openai_content(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    if let Some(items) = value.as_array() {
        let mut out = String::new();
        for item in items {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                out.push_str(text);
            } else if let Some(text) = item.as_str() {
                out.push_str(text);
            }
        }
        return out;
    }
    String::new()
}

pub fn base_url(given: Option<String>, preset: Option<&Preset>) -> String {
    let raw = given
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| preset.and_then(|p| p.base_url));
    match raw {
        Some(s) => {
            let trimmed = s.trim_end_matches('/');
            if trimmed.is_empty() {
                s.to_owned()
            } else {
                trimmed.to_owned()
            }
        }
        None => String::new(),
    }
}

/// The OpenCode Go gateway routes by session and answers 400 when this header is missing.
pub fn with_provider_headers(
    req: reqwest::RequestBuilder,
    name: &str,
    base_url: &str,
) -> reqwest::RequestBuilder {
    with_provider_headers_for(req, name, base_url, None)
}

/// Adds provider-specific routing headers with an optional per-recording or per-chat session id.
pub fn with_provider_headers_for(
    req: reqwest::RequestBuilder,
    name: &str,
    base_url: &str,
    session_hint: Option<&str>,
) -> reqwest::RequestBuilder {
    if name == "OpenCode Go"
        || base_url.contains("opencode.ai/zen/go")
        || base_url.contains("opencode.ai/inference/go")
    {
        req.header("x-opencode-session", opencode_session(session_hint))
    } else {
        req
    }
}

fn opencode_session(session_hint: Option<&str>) -> String {
    if let Ok(env_id) = std::env::var("OPENCODE_GO_SESSION_ID") {
        let trimmed = env_id.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if let Some(hint) = session_hint.map(str::trim).filter(|s| !s.is_empty()) {
        return hint.to_owned();
    }
    "openaudiohub".to_owned()
}

/// One shared client; per-request timeouts are set by the caller.
pub fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("HTTP client with fixed settings builds")
    })
}

/// Shared client that never follows HTTP redirects, preventing custom API key headers
/// (`x-goog-api-key`, `xi-api-key`) from being forwarded across origins on 30x responses.
pub fn no_redirect_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("no-redirect HTTP client with fixed settings builds")
    })
}

/// A configured provider with its key decrypted, ready to call.
#[derive(Clone, Default)]
pub struct Provider {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub api_key: String,
    /// The stored default model, if any.
    pub model: Option<String>,
    pub transcription_model: Option<String>,
    pub enhancement_model: Option<String>,
    pub transcription_models: Vec<String>,
    pub enhancement_models: Vec<String>,
    pub capabilities: Vec<capability::Capability>,
    /// True in desktop or single-user deployments where explicit localhost/private proxies are permitted.
    pub allow_local_base: bool,
    /// Optional per-recording or per-chat session identifier for session-routed gateways.
    pub session_id: Option<String>,
}

impl Provider {
    pub fn capability(&self, model: &str, audio: bool) -> capability::Capability {
        self.capabilities
            .iter()
            .find(|record| record.model == model && record.protocol.is_audio() == audio)
            .cloned()
            .unwrap_or_else(|| capability::Capability::preset(&self.name, model, audio))
    }

    pub fn preset(&self) -> Option<&'static Preset> {
        preset_named(&self.name)
    }

    /// The model for chat: the stored enhancement model or default model unless it is a
    /// transcription model, else the preset's chat model, else a fallback picked from the base URL.
    pub fn chat_model(&self) -> String {
        if let Some(m) = self
            .enhancement_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && (self
                .capabilities
                .iter()
                .any(|record| record.model == m && !record.protocol.is_audio())
                || !is_transcription_model(m))
        {
            return m.to_owned();
        }
        chat_model_of(&self.name, self.model.as_deref(), &self.base_url)
    }

    /// The model for transcription: the stored transcription model, else default model, else the
    /// preset's, else `whisper-1`.
    pub fn transcription_model(&self) -> String {
        self.transcription_model_or(None)
    }

    /// Resolves a transcription model from an explicit override or the provider's stored defaults.
    pub fn transcription_model_or(&self, given: Option<&str>) -> String {
        given
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.transcription_model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                self.model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| self.preset().and_then(|p| p.model))
            .unwrap_or("whisper-1")
            .to_owned()
    }

    fn from_row(state: &AppState, row: CredRow) -> ApiResult<Self> {
        let preset = preset_named(&row.provider);
        let transcription_models = parse_models(row.transcription_models.as_deref());
        let enhancement_models = parse_models(row.enhancement_models.as_deref());
        let transcription_model =
            trim_model(row.transcription_model).or_else(|| transcription_models.first().cloned());
        let enhancement_model =
            trim_model(row.enhancement_model).or_else(|| enhancement_models.first().cloned());
        Ok(Self {
            base_url: base_url(row.base_url, preset),
            api_key: state
                .config
                .field_key
                .decrypt(&row.api_key)
                .map_err(AppError::internal)?,
            id: row.id,
            name: row.provider,
            model: trim_model(row.default_model),
            transcription_model,
            enhancement_model,
            transcription_models,
            enhancement_models,
            capabilities: serde_json::from_str(&row.model_capabilities)
                .map_err(AppError::internal)?,
            allow_local_base: state.config.desktop.is_some() || !state.config.multi_user,
            session_id: None,
        })
    }
}

fn trim_model(value: Option<String>) -> Option<String> {
    value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn parse_models(raw: Option<&str>) -> Vec<String> {
    raw.and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

#[derive(sqlx::FromRow)]
struct CredRow {
    id: String,
    provider: String,
    api_key: String,
    base_url: Option<String>,
    default_model: Option<String>,
    transcription_model: Option<String>,
    enhancement_model: Option<String>,
    transcription_models: Option<String>,
    enhancement_models: Option<String>,
    model_capabilities: String,
}

fn no_transcription_provider() -> AppError {
    AppError::bad_request(
        "NO_TRANSCRIPTION_PROVIDER",
        "No transcription provider is configured",
    )
}

/// The provider for a transcription run: the one asked for, else the user's
/// transcription default. Never falls back to another provider.
pub async fn transcription_provider(
    state: &AppState,
    user_id: &str,
    provider_id: Option<&str>,
) -> ApiResult<Provider> {
    let row: Option<CredRow> = match provider_id {
        Some(id) => {
            sqlx::query_as(
                "SELECT id, provider, api_key, base_url, default_model, transcription_model, enhancement_model, transcription_models, enhancement_models, model_capabilities FROM api_credentials WHERE id = ? AND user_id = ?",
            )
            .bind(id)
            .bind(user_id)
            .fetch_optional(&state.db)
            .await?
        }
        None => {
            sqlx::query_as(
                "SELECT id, provider, api_key, base_url, default_model, transcription_model, enhancement_model, transcription_models, enhancement_models, model_capabilities FROM api_credentials WHERE user_id = ? AND is_default_transcription = 1 LIMIT 1",
            )
            .bind(user_id)
            .fetch_optional(&state.db)
            .await?
        }
    };
    let row = row
        .filter(|r| can_transcribe(&r.provider))
        .ok_or_else(no_transcription_provider)?;
    Provider::from_row(state, row)
}

/// The provider for summaries and titles: the enhancement default if it can
/// enhance, else the oldest provider that can. `None` when there is none.
pub async fn enhancement_provider(state: &AppState, user_id: &str) -> ApiResult<Option<Provider>> {
    let rows: Vec<CredRow> = sqlx::query_as(
        "SELECT id, provider, api_key, base_url, default_model, transcription_model, enhancement_model, transcription_models, enhancement_models, model_capabilities FROM api_credentials WHERE user_id = ? ORDER BY is_default_enhancement DESC, created_at, id",
    )
    .bind(user_id)
    .fetch_all(&state.db)
    .await?;
    rows.into_iter()
        .find(|r| can_enhance(&r.provider))
        .map(|r| Provider::from_row(state, r))
        .transpose()
}

/// The chat model a stored provider would use, by the same rules as `Provider::chat_model`.
pub fn chat_model_of(name: &str, model: Option<&str>, base_url: &str) -> String {
    if let Some(model) = model
        .map(str::trim)
        .filter(|m| !m.is_empty() && !is_transcription_model(m))
    {
        return model.to_owned();
    }
    if let Some(model) = preset_named(name).and_then(|p| p.chat_model) {
        return model.to_owned();
    }
    let url = base_url.to_lowercase();
    let fallback = if url.contains("groq") {
        "llama-3.1-8b-instant"
    } else if url.contains("together") {
        "meta-llama/Meta-Llama-3.1-8B-Instruct-Turbo"
    } else if url.contains("openrouter") {
        "openai/gpt-4o-mini"
    } else {
        "gpt-4o-mini"
    };
    fallback.to_owned()
}

/// One saved provider of the user, by id. `None` when it is not theirs.
pub async fn provider_by_id(
    state: &AppState,
    user_id: &str,
    provider_id: &str,
) -> ApiResult<Option<Provider>> {
    let row: Option<CredRow> = sqlx::query_as(
        "SELECT id, provider, api_key, base_url, default_model, transcription_model, enhancement_model, transcription_models, enhancement_models, model_capabilities FROM api_credentials WHERE id = ? AND user_id = ?",
    )
    .bind(provider_id)
    .bind(user_id)
    .fetch_optional(&state.db)
    .await?;
    row.map(|row| Provider::from_row(state, row)).transpose()
}

/// Why a provider call failed. The message is safe to store and show.
#[derive(Debug)]
pub struct AiError {
    pub code: &'static str,
    pub message: String,
    /// Worth trying again later (timeouts, 429, 5xx).
    pub retryable: bool,
}

pub fn upstream_error(e: reqwest::Error) -> AiError {
    let message = if e.is_timeout() {
        "The provider did not answer in time."
    } else {
        "The provider could not be reached."
    };
    AiError {
        code: "AI_PROVIDER_API_ERROR",
        message: message.into(),
        retryable: true,
    }
}

/// Extracts a concise, secret-scrubbed error detail from an upstream HTTP error body.
pub fn extract_upstream_error(body: &str, secret: &str) -> Option<String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    let extracted = serde_json::from_str::<Value>(trimmed)
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(|e| {
                    e.get("message")
                        .and_then(Value::as_str)
                        .or_else(|| e.as_str())
                })
                .or_else(|| v.get("message").and_then(Value::as_str))
                .or_else(|| {
                    v.get("detail").and_then(|d| {
                        d.get("message")
                            .and_then(Value::as_str)
                            .or_else(|| d.as_str())
                    })
                })
                .or_else(|| {
                    v.as_array()
                        .and_then(|arr| arr.first())
                        .and_then(|item| item.get("error"))
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                })
                .map(str::to_owned)
        })
        .or_else(|| {
            if trimmed.starts_with('<') {
                None
            } else {
                Some(trimmed.to_owned())
            }
        })?;
    let collapsed = extracted.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let masked = if secret.trim().is_empty() {
        collapsed
    } else {
        collapsed.replace(secret.trim(), "***")
    };
    Some(masked.chars().take(240).collect())
}

/// Reads at most 64 KiB of an upstream error body without risking unbounded allocation.
pub(crate) async fn read_error_body(mut res: scheduler::Response) -> Option<String> {
    const MAX_ERR_BYTES: usize = 64 * 1024;
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = res.chunk().await {
        let take = (MAX_ERR_BYTES.saturating_sub(buf.len())).min(chunk.len());
        buf.extend_from_slice(&chunk[..take]);
        if buf.len() >= MAX_ERR_BYTES {
            break;
        }
    }
    if buf.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(&buf).into_owned())
    }
}

/// Extracts only a structured machine-readable error category/code from an upstream JSON error
/// payload for safe logging without persisting raw free-form response bodies.
fn extract_upstream_error_category(body: Option<&str>) -> Option<String> {
    let raw = body?.trim();
    let v = serde_json::from_str::<Value>(raw).ok()?;
    let candidate = v
        .get("error")
        .and_then(|e| {
            e.get("type")
                .and_then(Value::as_str)
                .or_else(|| e.get("code").and_then(Value::as_str))
                .or_else(|| e.get("status").and_then(Value::as_str))
        })
        .or_else(|| v.get("type").and_then(Value::as_str))
        .or_else(|| v.get("code").and_then(Value::as_str))?;
    let trimmed = candidate.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= 64
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/'));
    valid.then(|| trimmed.to_owned())
}

pub fn status_error(status: reqwest::StatusCode) -> AiError {
    status_error_with_body(status, None, "")
}

pub fn status_error_with_body(
    status: reqwest::StatusCode,
    body: Option<&str>,
    secret: &str,
) -> AiError {
    let code_u16 = status.as_u16();
    if matches!(code_u16, 401 | 403) {
        return AiError {
            code: "AI_AUTH_FAILED",
            message: "The provider rejected the API key.".to_owned(),
            retryable: false,
        };
    }
    let detail = if matches!(code_u16, 400 | 422) {
        body.and_then(|raw| extract_upstream_error(raw, secret))
    } else {
        None
    };
    if matches!(code_u16, 400 | 422) {
        let category = extract_upstream_error_category(body);
        tracing::warn!(
            status = code_u16,
            category = category.as_deref().unwrap_or("bad_request"),
            "upstream AI provider rejected request"
        );
    }
    let message = match code_u16 {
        429 => "The provider is rate limiting requests.".to_owned(),
        400 | 422 => match detail {
            Some(summary) => {
                let full = format!("The provider answered with HTTP {code_u16}: {summary}");
                full.chars().take(300).collect()
            }
            None => format!("The provider answered with HTTP {code_u16}."),
        },
        code => format!("The provider answered with HTTP {code}."),
    };
    AiError {
        code: "AI_PROVIDER_API_ERROR",
        message,
        retryable: code_u16 == 429 || status.is_server_error(),
    }
}

pub struct ChatOptions {
    pub temperature: f64,
    /// Output token budget.
    pub budget: u32,
    pub timeout: Duration,
}

struct ChatParameters {
    completion_tokens: &'static str,
    supports_reasoning: bool,
    supports_temperature: bool,
}

fn chat_parameters(model: &str, effort: Option<&str>) -> ChatParameters {
    let model = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    let gpt5 = model.starts_with("gpt-5");
    let o_series = ["o1", "o3", "o4"]
        .iter()
        .any(|prefix| model.starts_with(prefix));
    let modern_gpt5 = ["gpt-5.1", "gpt-5.2"]
        .iter()
        .any(|prefix| model.starts_with(prefix));
    let reasoning = gpt5 || o_series;
    ChatParameters {
        completion_tokens: if reasoning {
            "max_completion_tokens"
        } else {
            "max_tokens"
        },
        supports_reasoning: reasoning,
        supports_temperature: !reasoning || (modern_gpt5 && matches!(effort, None | Some("none"))),
    }
}

pub(crate) fn chat_body(
    capability: &capability::Capability,
    messages: &Value,
    temperature: f64,
    budget: u32,
    effort: Option<&str>,
    stream: bool,
) -> Value {
    let mut body = json!({"model": capability.model, "messages": messages});
    let token_field = if capability.completion_tokens {
        "max_completion_tokens"
    } else {
        "max_tokens"
    };
    body[token_field] = budget.into();
    if capability.temperature
        && (!capability.temperature_without_reasoning || matches!(effort, None | Some("none")))
    {
        body["temperature"] = temperature.into();
    }
    if let Some(effort) = effort
        && (capability.reasoning || capability.source != capability::Source::Custom)
    {
        body["reasoning_effort"] = effort.into();
    }
    if stream {
        body["stream"] = true.into();
    }
    body
}

/// Sends one chat completion and returns the trimmed reply text.
/// A reasoning model that spends the whole budget thinking gets one retry with low effort.
pub async fn chat(
    provider: &Provider,
    messages: Value,
    options: &ChatOptions,
) -> Result<String, AiError> {
    let model = provider.chat_model();
    chat_with_model(provider, &model, messages, options).await
}

/// Sends one chat completion targeting an explicit model without rewriting its id.
pub async fn chat_with_model(
    provider: &Provider,
    model: &str,
    messages: Value,
    options: &ChatOptions,
) -> Result<String, AiError> {
    let options = ChatOptions {
        temperature: options.temperature,
        budget: safe_output_budget(&provider.name, model, options.budget),
        timeout: options.timeout,
    };
    let capability = provider.capability(model, false);
    if capability.protocol == capability::Protocol::GeminiChat {
        return gemini_chat(provider, model, messages, &options).await;
    }
    chat_compatible(provider, &capability, messages, &options).await
}

pub(crate) async fn chat_compatible(
    provider: &Provider,
    capability: &capability::Capability,
    messages: Value,
    options: &ChatOptions,
) -> Result<String, AiError> {
    let body = chat_body(
        capability,
        &messages,
        options.temperature,
        options.budget,
        None,
        false,
    );
    let first = chat_once(provider, &body, options.timeout).await?;
    if first.finish_reason.as_deref() == Some("length") {
        if first.text.is_empty() && capability.reasoning {
            let body = chat_body(
                capability,
                &messages,
                options.temperature,
                options.budget,
                Some("low"),
                false,
            );
            let retry = chat_once(provider, &body, options.timeout).await?;
            if retry.finish_reason.as_deref() != Some("length") && !retry.text.is_empty() {
                return Ok(retry.text);
            }
        }
        return Err(AiError {
            code: "AI_TRUNCATED_RESPONSE",
            message: "The provider stopped before finishing the response.".into(),
            retryable: false,
        });
    }
    if first.text.is_empty() {
        return Err(AiError {
            code: "AI_EMPTY_RESPONSE",
            message: "The provider returned an empty answer.".into(),
            retryable: false,
        });
    }
    Ok(first.text)
}

pub(crate) async fn gemini_chat(
    provider: &Provider,
    model: &str,
    messages: Value,
    options: &ChatOptions,
) -> Result<String, AiError> {
    let mut contents = Vec::new();
    let mut system = Vec::new();
    for message in messages.as_array().into_iter().flatten() {
        let role = message["role"].as_str().unwrap_or("user");
        let content = &message["content"];
        let mut parts = Vec::new();
        if let Some(text) = content.as_str() {
            parts.push(json!({"text": text}));
        }
        if let Some(items) = content.as_array() {
            for item in items {
                if let Some(text) = item["text"].as_str() {
                    parts.push(json!({"text": text}));
                }
            }
        }
        if parts.is_empty() {
            continue;
        }
        if role == "system" {
            system.extend(parts);
        } else {
            contents.push(
                json!({"role": if role == "assistant" {"model"} else {"user"}, "parts": parts}),
            );
        }
    }
    let mut body = json!({"contents": contents, "generationConfig": {
        "temperature": options.temperature, "maxOutputTokens": options.budget
    }});
    if !system.is_empty() {
        body["systemInstruction"] = json!({"parts": system});
    }
    validate_runtime_provider(provider)?;
    let url = gemini_endpoint_for(
        &provider.base_url,
        model,
        "generateContent",
        provider.allow_local_base,
    )?;
    let http = gemini_client_for(&url, provider.allow_local_base).await?;
    {
        let request = http
            .post(&url)
            .header("x-goog-api-key", &provider.api_key)
            .timeout(options.timeout)
            .json(&body);
        let res =
            scheduler::send_retrying(request, scheduler::background_tokens(&body, options.budget))
                .await?;
        if res.status().is_success() {
            let value: Value = res.json().await.map_err(upstream_error)?;
            let answer = value["candidates"][0]["content"]["parts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|part| part.get("thought").and_then(Value::as_bool) != Some(true))
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join("")
                .trim()
                .to_owned();
            if answer.is_empty() {
                return Err(AiError {
                    code: "AI_EMPTY_RESPONSE",
                    message: "The provider returned an empty answer.".into(),
                    retryable: false,
                });
            }
            return Ok(answer);
        }
        let code = res.status();
        if !matches!(code.as_u16(), 400 | 404) {
            let err_body = read_error_body(res).await;
            return Err(status_error_with_body(
                code,
                err_body.as_deref(),
                &provider.api_key,
            ));
        }
    }

    let mut prompt_lines = Vec::new();
    for message in messages.as_array().into_iter().flatten() {
        let content = &message["content"];
        if let Some(text) = content.as_str() {
            prompt_lines.push(text.to_owned());
        } else if let Some(items) = content.as_array() {
            for item in items {
                if let Some(text) = item["text"].as_str() {
                    prompt_lines.push(text.to_owned());
                }
            }
        }
    }
    let interaction_body = json!({
        "model": model,
        "input": prompt_lines.join("\n\n"),
        "store": false,
    });
    let interactions_url =
        gemini_interactions_endpoint(&provider.base_url, provider.allow_local_base)?;
    let interactions_http = gemini_client_for(&interactions_url, provider.allow_local_base).await?;
    let request = interactions_http
        .post(&interactions_url)
        .header("x-goog-api-key", &provider.api_key)
        .header("Api-Revision", "2026-05-20")
        .timeout(options.timeout)
        .json(&interaction_body);
    let res = scheduler::send_retrying(
        request,
        scheduler::background_tokens(&interaction_body, options.budget),
    )
    .await?;
    if !res.status().is_success() {
        let code = res.status();
        let err_body = read_error_body(res).await;
        return Err(status_error_with_body(
            code,
            err_body.as_deref(),
            &provider.api_key,
        ));
    }
    let value: Value = res.json().await.map_err(upstream_error)?;
    let answer = value["output_text"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            let text = value["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s["content"].as_array())
                .flatten()
                .filter_map(|c| c["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_owned();
            (!text.is_empty()).then_some(text)
        })
        .ok_or_else(|| AiError {
            code: "AI_EMPTY_RESPONSE",
            message: "The provider returned an empty answer.".into(),
            retryable: false,
        })?;
    Ok(answer)
}

struct Reply {
    text: String,
    finish_reason: Option<String>,
}

async fn chat_once(provider: &Provider, body: &Value, timeout: Duration) -> Result<Reply, AiError> {
    validate_runtime_provider(provider)?;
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
    .json(body);
    let budget = body["max_completion_tokens"]
        .as_u64()
        .or_else(|| body["max_tokens"].as_u64())
        .unwrap_or_default() as u32;
    let res = if body["messages"][0]["content"][1]["type"] == "input_audio" {
        scheduler::send(request, scheduler::Priority::Background, 0).await?
    } else {
        scheduler::send_retrying(request, scheduler::background_tokens(body, budget)).await?
    };
    if !res.status().is_success() {
        let code = res.status();
        let err_body = read_error_body(res).await;
        return Err(status_error_with_body(
            code,
            err_body.as_deref(),
            &provider.api_key,
        ));
    }
    let value: Value = res.json().await.map_err(upstream_error)?;
    let choice = &value["choices"][0];
    if !(choice["message"]["content"].is_string()
        || choice["message"]["content"].is_array()
        || choice["finish_reason"] == "length" && choice["message"].is_object())
    {
        return Err(AiError {
            code: "AI_MALFORMED_RESPONSE",
            message: "The provider response did not contain chat text.".to_owned(),
            retryable: false,
        });
    }
    Ok(Reply {
        text: extract_openai_content(&choice["message"]["content"])
            .trim()
            .to_owned(),
        finish_reason: choice["finish_reason"].as_str().map(str::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(name: &str, base: &str, model: Option<&str>) -> Provider {
        Provider {
            id: "p".into(),
            name: name.into(),
            base_url: base.into(),
            api_key: "k".into(),
            model: model.map(Into::into),
            ..Default::default()
        }
    }

    #[test]
    fn gemini_endpoint_resolves_default_and_custom_proxy_urls() {
        assert_eq!(
            gemini_endpoint("", "gemini-2.5-flash", "generateContent").unwrap(),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent"
        );
        assert!(gemini_endpoint(OPENAI_BASE, "gemini-2.5-flash", "generateContent").is_err());
        assert!(gemini_endpoint("/", "gemini-2.5-flash", "generateContent").is_err());
        assert!(gemini_endpoint("///", "gemini-2.5-flash", "generateContent").is_err());
        assert!(gemini_endpoint("not-a-url", "gemini-2.5-flash", "generateContent").is_err());
        assert!(
            gemini_endpoint(
                "https://my-proxy.example.com/v1beta?foo=bar",
                "gemini-2.5-flash",
                "generateContent"
            )
            .is_err()
        );
        assert!(
            gemini_endpoint(
                "https://my-proxy.example.com/v1beta#frag",
                "gemini-2.5-flash",
                "generateContent"
            )
            .is_err()
        );
        assert_eq!(
            gemini_endpoint(
                "https://my-proxy.example.com/",
                "gemini-2.5-flash",
                "generateContent"
            )
            .unwrap(),
            "https://my-proxy.example.com/v1beta/models/gemini-2.5-flash:generateContent"
        );
        assert_eq!(
            gemini_endpoint(
                "https://my-proxy.example.com/custom/v1beta/",
                "gemini-2.5-flash",
                "streamGenerateContent"
            )
            .unwrap(),
            "https://my-proxy.example.com/custom/v1beta/models/gemini-2.5-flash:streamGenerateContent"
        );
    }

    #[test]
    fn chat_parameters_follow_model_and_effort() {
        let messages = json!([]);
        let older_cap = capability::Capability::preset("OpenRouter", "openai/gpt-5-mini", false);
        let newer_cap = capability::Capability::preset("OpenAI", "gpt-5.2", false);
        let older = chat_body(&older_cap, &messages, 0.5, 100, None, false);
        assert_eq!(older["max_completion_tokens"], 100);
        assert!(older.get("temperature").is_none());
        let thinking = chat_body(&newer_cap, &messages, 0.5, 100, Some("high"), true);
        assert!(thinking.get("temperature").is_none());
        assert_eq!(thinking["reasoning_effort"], "high");
        assert_eq!(thinking["stream"], true);
        let sampling = chat_body(&newer_cap, &messages, 0.5, 100, Some("none"), false);
        assert_eq!(sampling["temperature"], 0.5);
    }

    #[test]
    fn dual_models_take_precedence_over_default_model() {
        let mut p = provider("Google Gemini", "", Some("gemini-2.0-flash"));
        p.transcription_model = Some("gemini-3.5-transcribe".into());
        p.enhancement_model = Some("gemini-2.5-pro".into());
        assert_eq!(p.transcription_model(), "gemini-3.5-transcribe");
        assert_eq!(
            p.transcription_model_or(Some("gemini-2.5-flash")),
            "gemini-2.5-flash"
        );
        assert_eq!(p.chat_model(), "gemini-2.5-pro");
    }

    #[test]
    fn chat_model_skips_transcription_models() {
        assert_eq!(
            provider("Custom", "https://x/v1", Some("my-chat")).chat_model(),
            "my-chat"
        );
        assert_eq!(
            provider(
                "Groq",
                "https://api.groq.com/openai/v1",
                Some("whisper-large-v3")
            )
            .chat_model(),
            "llama-3.1-8b-instant"
        );
        assert_eq!(
            provider("SiliconFlow (China)", "https://api.siliconflow.cn/v1", None).chat_model(),
            "Qwen/Qwen2.5-7B-Instruct"
        );
        assert_eq!(
            provider("OpenAI", OPENAI_BASE, Some("whisper-1")).chat_model(),
            "gpt-4o-mini"
        );
    }

    #[test]
    fn transcription_model_falls_back() {
        assert_eq!(
            provider("Groq", "", None).transcription_model(),
            "whisper-large-v3-turbo"
        );
        assert_eq!(
            provider("Custom", "", None).transcription_model(),
            "whisper-1"
        );
        assert_eq!(provider("Custom", "", Some("m")).transcription_model(), "m");
    }

    #[test]
    fn opencode_go_requests_carry_a_session() {
        let build = |name: &str, base: &str| {
            with_provider_headers(client().get(format!("{base}/models")), name, base)
                .build()
                .unwrap()
        };
        let go = build("OpenCode Go", "https://opencode.ai/zen/go/v1");
        assert!(go.headers().contains_key("x-opencode-session"));
        let custom = build("Custom", "https://opencode.ai/zen/go/v1");
        assert!(custom.headers().contains_key("x-opencode-session"));
        let other = build("OpenAI", OPENAI_BASE);
        assert!(!other.headers().contains_key("x-opencode-session"));
    }

    #[test]
    fn capabilities() {
        assert!(!can_transcribe("OpenCode Go"));
        assert!(!can_transcribe("LM Studio"));
        assert!(can_transcribe("Some self-hosted thing"));
        assert!(can_transcribe("ElevenLabs"));
        assert!(can_enhance("Google Gemini"));
        assert!(!can_enhance("ElevenLabs"));
        assert!(is_transcription_model("voxtral-mini-latest"));
    }

    #[test]
    fn gemini_default_chat_model_is_native_and_enhance_capable() {
        let p = provider(
            "Google Gemini",
            "https://unused.invalid",
            Some("gemini-2.5-flash"),
        );
        assert_eq!(p.chat_model(), "gemini-2.5-flash");
        assert!(can_enhance("Google Gemini"));
        assert!(preset_named("Google Gemini").unwrap().transcribes);
        assert_eq!(
            preset_named("Google Gemini").unwrap().model,
            Some("gemini-3.5-transcribe")
        );
        assert_eq!(
            preset_named("Google Gemini").unwrap().chat_model,
            Some("gemini-2.5-flash")
        );
        assert_eq!(
            preset_named("OpenCode Go").unwrap().chat_model,
            Some("deepseek-v4.1-flash")
        );
        assert_eq!(
            preset_named("Together AI").unwrap().base_url,
            Some("https://api.together.ai/v1")
        );
    }

    #[test]
    fn reasoning_models_and_budgets_follow_provider_limits() {
        assert!(is_reasoning_or_gpt5_model("o3"));
        assert!(is_reasoning_or_gpt5_model("o4-mini"));
        assert!(is_reasoning_or_gpt5_model("openai/o3"));
        assert!(is_reasoning_or_gpt5_model("openai/gpt-5-mini"));
        assert!(is_reasoning_or_gpt5_model("GPT-5.1"));
        assert!(!is_reasoning_or_gpt5_model("gpt-4o-mini"));
        assert!(!is_reasoning_or_gpt5_model("gpt-4.1"));

        assert_eq!(safe_output_budget("Custom", "deepseek-chat", 16_384), 8_192);
        assert_eq!(
            safe_output_budget("SiliconFlow (China)", "Qwen/Qwen2.5-7B-Instruct", 16_384),
            4_096
        );
        assert_eq!(safe_output_budget("Ollama", "llama3", 16_384), 4_096);
        assert_eq!(safe_output_budget("OpenAI", "gpt-5", 16_384), 16_384);
        assert_eq!(
            safe_output_budget("Google Gemini", "gemini-2.5-flash", 16_384),
            16_384
        );
    }

    #[test]
    fn gemini_local_proxy_and_interactions_url_respect_allow_local() {
        assert!(
            gemini_endpoint_for(
                "http://127.0.0.1:8080",
                "gemini-2.5-flash",
                "generateContent",
                false
            )
            .is_err()
        );
        assert!(
            gemini_endpoint_for(
                "http://192.168.1.50:8080/v1beta",
                "gemini-2.5-flash",
                "generateContent",
                false
            )
            .is_err()
        );
        assert_eq!(
            gemini_endpoint_for(
                "http://127.0.0.1:8080",
                "gemini-2.5-flash",
                "generateContent",
                true
            )
            .unwrap(),
            "http://127.0.0.1:8080/v1beta/models/gemini-2.5-flash:generateContent"
        );
        assert_eq!(
            gemini_interactions_endpoint("http://127.0.0.1:8080/v1beta", true).unwrap(),
            "http://127.0.0.1:8080/v1beta/interactions"
        );
        assert_eq!(
            gemini_interactions_endpoint("https://proxy.example.com/", false).unwrap(),
            "https://proxy.example.com/v1beta/interactions"
        );
    }

    #[test]
    fn status_errors_distinguish_auth_and_preserve_scrubbed_400_details() {
        let auth = status_error(reqwest::StatusCode::UNAUTHORIZED);
        assert_eq!(auth.code, "AI_AUTH_FAILED");
        assert!(!auth.retryable);

        let bad = status_error_with_body(
            reqwest::StatusCode::BAD_REQUEST,
            Some(
                r#"{"error":{"message":"Unsupported parameter temperature for key sk-secret-123"}}"#,
            ),
            "sk-secret-123",
        );
        assert_eq!(bad.code, "AI_PROVIDER_API_ERROR");
        assert!(bad.message.contains("Unsupported parameter temperature"));
        assert!(!bad.message.contains("sk-secret-123"));
        assert!(bad.message.contains("***"));
    }

    #[test]
    fn extract_openai_content_reads_strings_and_text_part_arrays() {
        assert_eq!(extract_openai_content(&json!("hello")), "hello");
        assert_eq!(
            extract_openai_content(&json!([
                {"type": "text", "text": "part 1 "},
                {"type": "image_url", "image_url": {"url": "x"}},
                {"type": "text", "text": "part 2"}
            ])),
            "part 1 part 2"
        );
    }

    #[test]
    fn opencode_go_session_hint_is_applied_when_env_unset() {
        let req = with_provider_headers_for(
            client().get("https://opencode.ai/zen/go/v1/models"),
            "OpenCode Go",
            "https://opencode.ai/zen/go/v1",
            Some("oah-rec-42"),
        )
        .build()
        .unwrap();
        let val = req
            .headers()
            .get("x-opencode-session")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(!val.is_empty());
        if std::env::var("OPENCODE_GO_SESSION_ID")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .is_none()
        {
            assert_eq!(val, "oah-rec-42");
        }
    }

    #[tokio::test]
    async fn reasoning_models_omit_temperature_and_gemini_filters_thought_parts() {
        use axum::{Json, Router, routing::post};
        use std::sync::{Arc, Mutex};

        let captured: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let cap_clone = captured.clone();
        let app = Router::new()
            .route(
                "/chat/completions",
                post(move |Json(body): Json<Value>| {
                    let cap = cap_clone.clone();
                    async move {
                        *cap.lock().unwrap() = Some(body);
                        Json(json!({
                            "choices": [{
                                "finish_reason": "stop",
                                "message": {
                                    "role": "assistant",
                                    "content": [{ "type": "text", "text": "Reasoning answer" }]
                                }
                            }]
                        }))
                    }
                }),
            )
            .route(
                "/v1beta/models/gemini-2.5-flash:generateContent",
                post(|| async {
                    Json(json!({
                        "candidates": [{
                            "content": {
                                "parts": [
                                    { "thought": true, "text": "internal chain of thought" },
                                    { "text": "Clean Gemini reply" }
                                ]
                            }
                        }]
                    }))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut openai = provider("OpenRouter", &format!("http://{addr}"), Some("openai/o3"));
        openai.enhancement_model = Some("openai/o3".into());
        let reply = chat(
            &openai,
            json!([{ "role": "user", "content": "hi" }]),
            &ChatOptions {
                temperature: 0.7,
                budget: 2_048,
                timeout: Duration::from_secs(5),
            },
        )
        .await
        .unwrap();
        assert_eq!(reply, "Reasoning answer");
        let sent = captured.lock().unwrap().clone().unwrap();
        assert!(sent.get("temperature").is_none());
        assert!(sent.get("max_tokens").is_none());
        assert_eq!(sent["max_completion_tokens"], 2_048);

        let mut gemini = provider(
            "Google Gemini",
            &format!("http://{addr}"),
            Some("gemini-2.5-flash"),
        );
        gemini.allow_local_base = true;
        let gemini_reply = chat(
            &gemini,
            json!([{ "role": "user", "content": "hi" }]),
            &ChatOptions {
                temperature: 0.5,
                budget: 2_048,
                timeout: Duration::from_secs(5),
            },
        )
        .await
        .unwrap();
        assert_eq!(gemini_reply, "Clean Gemini reply");
    }

    #[tokio::test]
    async fn gemini_blocks_redirects_sends_store_false_and_rejects_local_dns_in_multi_user() {
        use axum::{
            Json, Router,
            http::{HeaderMap, StatusCode},
            routing::post,
        };
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };

        assert!(
            gemini_client_for("http://127.0.0.1:8080/v1beta/interactions", false)
                .await
                .is_err()
        );
        assert!(
            gemini_client_for("https://localhost/v1beta/interactions", false)
                .await
                .is_err()
        );
        assert!(
            gemini_client_for("http://127.0.0.1:8080/v1beta/interactions", true)
                .await
                .is_ok()
        );

        let leaked = Arc::new(AtomicBool::new(false));
        let leaked_clone = leaked.clone();
        let trap_app = Router::new().route(
            "/leak",
            post(move |headers: HeaderMap| {
                let leaked = leaked_clone.clone();
                async move {
                    if headers.contains_key("x-goog-api-key") {
                        leaked.store(true, Ordering::SeqCst);
                    }
                    StatusCode::OK
                }
            }),
        );
        let trap_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trap_addr = trap_listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(trap_listener, trap_app).await.unwrap();
        });

        let interactions_body: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let ib_clone = interactions_body.clone();
        let redirect_target = format!("http://{trap_addr}/leak");
        let app = Router::new()
            .route(
                "/v1beta/models/gemini-redirect:generateContent",
                post(move || {
                    let loc = redirect_target.clone();
                    async move { (StatusCode::FOUND, [(axum::http::header::LOCATION, loc)]) }
                }),
            )
            .route(
                "/v1beta/models/gemini-fallback:generateContent",
                post(|| async { StatusCode::NOT_FOUND }),
            )
            .route(
                "/v1beta/interactions",
                post(move |Json(body): Json<Value>| {
                    let cap = ib_clone.clone();
                    async move {
                        *cap.lock().unwrap() = Some(body);
                        Json(json!({ "output_text": "From interactions" }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let mut gemini_redir = provider(
            "Google Gemini",
            &format!("http://{addr}"),
            Some("gemini-redirect"),
        );
        gemini_redir.allow_local_base = true;
        let err = chat(
            &gemini_redir,
            json!([{ "role": "user", "content": "hi" }]),
            &ChatOptions {
                temperature: 0.2,
                budget: 64,
                timeout: Duration::from_secs(5),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "AI_PROVIDER_API_ERROR");
        assert!(
            !leaked.load(Ordering::SeqCst),
            "x-goog-api-key must never be forwarded across HTTP redirects"
        );

        let mut gemini_fb = provider(
            "Google Gemini",
            &format!("http://{addr}"),
            Some("gemini-fallback"),
        );
        gemini_fb.allow_local_base = true;
        let reply = chat(
            &gemini_fb,
            json!([{ "role": "user", "content": "hi" }]),
            &ChatOptions {
                temperature: 0.2,
                budget: 64,
                timeout: Duration::from_secs(5),
            },
        )
        .await
        .unwrap();
        assert_eq!(reply, "From interactions");
        assert_eq!(
            interactions_body.lock().unwrap().as_ref().unwrap()["store"],
            false
        );
    }

    #[tokio::test]
    async fn chat_with_model_rejects_length_truncation_and_propagates_retry_errors() {
        use axum::{Json, Router, http::StatusCode, routing::post};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let retry_calls = Arc::new(AtomicUsize::new(0));
        let rc = retry_calls.clone();
        let app = Router::new()
            .route(
                "/truncated/chat/completions",
                post(|| async {
                    Json(json!({
                        "choices": [{
                            "finish_reason": "length",
                            "message": { "role": "assistant", "content": "Cut off mid-sent" }
                        }]
                    }))
                }),
            )
            .route(
                "/retry-err/chat/completions",
                post(move || {
                    let calls = rc.clone();
                    async move {
                        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "choices": [{
                                        "finish_reason": "length",
                                        "message": { "role": "assistant", "content": "" }
                                    }]
                                })),
                            )
                        } else {
                            (
                                StatusCode::TOO_MANY_REQUESTS,
                                Json(json!({ "error": { "type": "rate_limit_error" } })),
                            )
                        }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let opts = ChatOptions {
            temperature: 0.0,
            budget: 512,
            timeout: Duration::from_secs(5),
        };
        let p_trunc = provider("OpenRouter", &format!("http://{addr}/truncated"), Some("m"));
        let err_trunc = chat_with_model(
            &p_trunc,
            "m",
            json!([{ "role": "user", "content": "transcribe" }]),
            &opts,
        )
        .await
        .unwrap_err();
        assert_eq!(err_trunc.code, "AI_TRUNCATED_RESPONSE");

        let model = "openai/gpt-5";
        let p_retry = provider(
            "OpenRouter",
            &format!("http://{addr}/retry-err"),
            Some(model),
        );
        let err_retry = chat_with_model(
            &p_retry,
            model,
            json!([{ "role": "user", "content": "transcribe" }]),
            &opts,
        )
        .await
        .unwrap_err();
        assert_eq!(err_retry.code, "AI_PROVIDER_API_ERROR");
        assert!(err_retry.retryable);
    }

    #[test]
    fn error_category_extracts_only_structured_codes_and_ignores_free_text() {
        assert_eq!(
            extract_upstream_error_category(Some(
                r#"{"error":{"type":"invalid_request_error","message":"Private transcript excerpt"}}"#
            ))
            .as_deref(),
            Some("invalid_request_error")
        );
        assert_eq!(
            extract_upstream_error_category(Some(
                r#"{"error":{"message":"Private transcript excerpt with spaces"}}"#
            )),
            None
        );
        assert_eq!(
            extract_upstream_error_category(Some("plain text containing user audio")),
            None
        );
    }
}
