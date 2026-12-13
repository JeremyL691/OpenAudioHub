//! AI provider settings (spec/ai.md: "Provider presets" and the provider endpoints).
//! Google Gemini and ElevenLabs use their own APIs; every other preset is OpenAI-compatible.

use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Sqlite, Transaction};

use crate::AppState;
use crate::ai::capability::{Capability, Protocol, Source};
use crate::ai::{
    PRESETS, Preset, allows_empty_key, base_url, can_enhance, can_transcribe, client,
    extract_upstream_error, gemini_base_url, is_transcription_model, read_error_body,
    with_bearer_auth,
};
use crate::auth::CurrentUser;
use crate::db::now_ms;
use crate::error::{ApiResult, AppError};
use crate::ids::new_id;
use crate::time::iso;

const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
const LIST_TIMEOUT: Duration = Duration::from_secs(10);
const EXCLUDED_CHAT_MODELS: &[&str] = &[
    "embed",
    "bge-",
    "gte-",
    "rerank",
    "tts",
    "kokoro",
    "cosyvoice",
    "fish-speech",
    "dall-e",
    "imagen",
    "flux",
    "stable-diffusion",
    "sdxl",
    "midjourney",
    "cogview",
    "kolors",
    "janus",
    "moderation",
    "realtime",
];

fn is_excluded_chat_model(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    EXCLUDED_CHAT_MODELS.iter().any(|word| lower.contains(word)) || is_transcription_model(id)
}

fn allow_local_deployment(state: &AppState) -> bool {
    state.config.desktop.is_some() || !state.config.multi_user
}

fn same_url_origin(a: &str, b: &str) -> bool {
    let (Ok(ua), Ok(ub)) = (reqwest::Url::parse(a.trim()), reqwest::Url::parse(b.trim())) else {
        return false;
    };
    ua.scheme() == ub.scheme()
        && ua.host_str().map(str::to_ascii_lowercase) == ub.host_str().map(str::to_ascii_lowercase)
        && ua.port_or_known_default() == ub.port_or_known_default()
}

#[derive(sqlx::FromRow)]
struct Row {
    id: String,
    provider: String,
    api_key: String,
    base_url: Option<String>,
    default_model: Option<String>,
    transcription_model: Option<String>,
    enhancement_model: Option<String>,
    transcription_models: String,
    enhancement_models: String,
    model_capabilities: String,
    is_default_transcription: bool,
    is_default_enhancement: bool,
    created_at: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderBody {
    provider: Option<String>,
    api_key: Option<String>,
    base_url: Option<String>,
    default_model: Option<String>,
    #[serde(default)]
    transcription_model: Option<String>,
    #[serde(default)]
    enhancement_model: Option<String>,
    #[serde(default)]
    transcription_models: Option<Vec<String>>,
    #[serde(default)]
    enhancement_models: Option<Vec<String>>,
    capability_override: Option<CapabilityOverride>,
    #[serde(default)]
    is_default_transcription: bool,
    #[serde(default)]
    is_default_enhancement: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TestBody {
    provider: Option<String>,
    model: Option<String>,
    api_key: Option<String>,
    base_url: Option<String>,
    id: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    capability_override: Option<CapabilityOverride>,
    open_router_capability: Option<OpenRouterProbeCapability>,
}

#[derive(Deserialize)]
struct OpenRouterProbeCapability {
    protocol: Protocol,
    timestamps: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CapabilityOverride {
    model: String,
    protocol: Protocol,
    temperature: Option<bool>,
    completion_tokens: Option<bool>,
    reasoning: Option<bool>,
    language: Option<bool>,
    response_format: Option<bool>,
    timestamps: Option<bool>,
    context_window: Option<usize>,
    max_bytes: Option<u64>,
    max_duration_seconds: Option<u64>,
}

fn read_capabilities(row: &Row) -> ApiResult<Vec<Capability>> {
    serde_json::from_str(&row.model_capabilities).map_err(AppError::internal)
}

fn merge_capability(records: &mut Vec<Capability>, record: Capability) {
    if let Some(current) = records
        .iter_mut()
        .find(|c| c.model == record.model && c.protocol.is_audio() == record.protocol.is_audio())
    {
        *current = record;
    } else {
        records.push(record);
    }
}

fn apply_override(
    provider: &str,
    records: &mut Vec<Capability>,
    spec: Option<CapabilityOverride>,
) -> ApiResult<()> {
    let Some(spec) = spec else {
        return Ok(());
    };
    let model = spec.model.trim();
    if provider != "Custom"
        || model.is_empty()
        || model.len() > 255
        || !matches!(
            spec.protocol,
            Protocol::Chat | Protocol::OpenAiAudio | Protocol::AudioChat | Protocol::OpenAiDiarized
        )
        || spec
            .context_window
            .is_some_and(|n| !(1024..=10_000_000).contains(&n))
        || spec.max_bytes == Some(0)
        || spec.max_duration_seconds == Some(0)
    {
        return Err(refuse("capabilityOverride"));
    }
    let previous = records
        .iter()
        .find(|c| c.model == model && c.protocol.is_audio() == spec.protocol.is_audio());
    let mut record = previous
        .filter(|c| c.protocol == spec.protocol && c.source == Source::Custom)
        .cloned()
        .unwrap_or_else(|| Capability::for_protocol(provider, model, spec.protocol));
    record.source = Source::Custom;
    record.temperature = spec.temperature.unwrap_or(record.temperature);
    record.completion_tokens = spec.completion_tokens.unwrap_or(record.completion_tokens);
    record.reasoning = spec.reasoning.unwrap_or(record.reasoning);
    record.language = spec.language.unwrap_or(record.language);
    record.response_format = spec.response_format.unwrap_or(record.response_format);
    record.timestamps = spec.timestamps.unwrap_or(record.timestamps);
    record.context_window = spec.context_window.or(record.context_window);
    record.max_bytes = spec.max_bytes.or(record.max_bytes);
    record.max_duration_seconds = spec.max_duration_seconds.or(record.max_duration_seconds);
    if let Some(current) = previous {
        record.discovered = current.discovered;
        record.verified = current.verified;
        if *current != record {
            record.verified = false;
        }
    }
    merge_capability(records, record);
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelsBody {
    id: Option<String>,
    provider: Option<String>,
    api_key: Option<String>,
    base_url: Option<String>,
    kind: Option<String>,
    #[serde(default)]
    refresh: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ListedResponse {
    Wrapped(Listed),
    Bare(Vec<ListedModel>),
}

impl ListedResponse {
    fn into_vec(self) -> Vec<ListedModel> {
        match self {
            Self::Wrapped(listed) => listed.data,
            Self::Bare(models) => models,
        }
    }
}

#[derive(Deserialize)]
struct Listed {
    #[serde(default)]
    data: Vec<ListedModel>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Catalog {
    Wrapped { data: Vec<ListedModel> },
    Array(Vec<ListedModel>),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiCatalog {
    models: Vec<GeminiModel>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiModel {
    name: String,
    display_name: Option<String>,
    #[serde(default)]
    supported_generation_methods: Vec<String>,
}

#[derive(Deserialize)]
struct ElevenModel {
    model_id: String,
    name: Option<String>,
}

#[derive(Deserialize)]
struct ListedModel {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    architecture: Option<Architecture>,
    #[serde(default)]
    output_modalities: Vec<Value>,
}

#[derive(Deserialize)]
struct Architecture {
    #[serde(default)]
    input_modalities: Vec<String>,
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/settings/ai/providers", get(list).post(create))
        .route(
            "/api/settings/ai/providers/{id}",
            put(update).delete(remove),
        )
        .route(
            "/api/settings/ai/providers/default-transcription",
            put(set_default_transcription),
        )
        .route(
            "/api/settings/ai/providers/default-enhancement",
            put(set_default_enhancement),
        )
        .route("/api/settings/ai/providers/test", post(probe))
        .route(
            "/api/settings/ai/providers/{id}/chat-models",
            get(saved_chat_models),
        )
        .route("/api/settings/ai/providers/models", post(models))
}

/// The chat models a saved provider offers, with what this server has verified about them
/// (spec/recording-chat.md). The key is used here and never returned.
async fn saved_chat_models(
    State(state): State<AppState>,
    user: CurrentUser,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> ApiResult<Json<Value>> {
    let row: Option<Row> = sqlx::query_as(
        "SELECT id, provider, api_key, base_url, default_model, \
         transcription_model, enhancement_model, transcription_models, enhancement_models, model_capabilities, \
         is_default_transcription, is_default_enhancement, created_at FROM api_credentials WHERE id = ? AND user_id = ?",
    )
    .bind(&id)
    .bind(&user.id)
    .fetch_optional(&state.db)
    .await?;
    let row = row.ok_or_else(|| AppError::not_found("NOT_FOUND", "Provider not found"))?;
    let preset = crate::ai::preset_named(&row.provider);
    let base = crate::ai::base_url(row.base_url.clone(), preset);
    let api_key = state
        .config
        .field_key
        .decrypt(&row.api_key)
        .map_err(AppError::internal)?;
    // A provider that publishes its models is asked; otherwise the configured model and the
    // preset's suggestions are offered, so a picker is never empty for a working provider.
    let mut models: Vec<Value> = Vec::new();
    for id in parse_stored_models(&row.enhancement_models) {
        if !is_transcription_model(&id)
            && !models.iter().any(|m| m["id"].as_str() == Some(id.as_str()))
        {
            models.push(json!({ "id": id, "name": id }));
        }
    }
    let allow_local = allow_local_deployment(&state);
    if row.provider == "Google Gemini" {
        for id in gemini_chat_models() {
            if !models.iter().any(|m| m["id"].as_str() == Some(id)) {
                models.push(json!({ "id": id, "name": id }));
            }
        }
    } else if preset.is_some_and(|p| p.lists_chat)
        && !base.is_empty()
        && (!api_key.trim().is_empty() || allows_empty_key(&row.provider, &base, allow_local))
    {
        let request = crate::ai::with_provider_headers(
            with_bearer_auth(client().get(format!("{base}/models")), &api_key),
            &row.provider,
            &base,
        );
        let mut upstream_models: Vec<Value> = Vec::new();
        if let Ok(response) = call(request, LIST_TIMEOUT, &api_key).await
            && let Ok(listed) = response.json::<ListedResponse>().await
        {
            for model in listed.into_vec() {
                let id = model.id;
                if is_excluded_chat_model(&id) {
                    continue;
                }
                upstream_models
                    .push(json!({ "id": id, "name": model.name.unwrap_or_else(|| id.clone()) }));
            }
        }
        upstream_models.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        for item in upstream_models {
            if let Some(id) = item["id"].as_str()
                && !models.iter().any(|m| m["id"].as_str() == Some(id))
            {
                models.push(item);
            }
        }
    }
    let configured = non_empty(row.enhancement_model.clone())
        .or_else(|| non_empty(row.default_model.clone()).filter(|m| !is_transcription_model(m)));
    let answer = json!({
        "models": models,
        "configuredModel": configured,
        "managedModel": crate::ai::chat_model_of(&row.provider, configured.as_deref(), &base),
    });
    Ok(Json(answer))
}

async fn list(State(state): State<AppState>, user: CurrentUser) -> ApiResult<Json<Value>> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, provider, api_key, base_url, default_model, \
         transcription_model, enhancement_model, transcription_models, enhancement_models, model_capabilities, \
         is_default_transcription, is_default_enhancement, created_at FROM api_credentials WHERE user_id = ? ORDER BY created_at, id",
    )
    .bind(&user.id)
    .fetch_all(&state.db)
    .await?;
    Ok(Json(
        json!({ "providers": rows.iter().map(view).collect::<Vec<_>>() }),
    ))
}

async fn create(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(body): Json<ProviderBody>,
) -> ApiResult<Json<Value>> {
    let allow_local = allow_local_deployment(&state);
    let provider = non_empty(body.provider).ok_or_else(|| missing("provider"))?;
    let preset = preset_for_use(&provider)?;
    let resolved_base = base_url(body.base_url.clone(), preset);
    let api_key = match non_empty(body.api_key) {
        Some(key) => key,
        None if allows_empty_key(&provider, &resolved_base, allow_local) => String::new(),
        None => return Err(missing("apiKey")),
    };
    validate_provider_base(
        &provider,
        body.base_url.as_deref(),
        &resolved_base,
        allow_local,
    )
    .await?;
    if body.is_default_enhancement && !can_enhance(&provider) {
        return Err(refuse("isDefaultEnhancement"));
    }
    if body.is_default_transcription && !preset.is_none_or(|p| p.transcribes) {
        return Err(refuse("isDefaultTranscription"));
    }
    let now = now_ms();
    let mut capabilities = Vec::new();
    apply_override(&provider, &mut capabilities, body.capability_override)?;
    let normalized = normalize_models(
        &provider,
        body.default_model,
        body.transcription_model,
        body.enhancement_model,
        body.transcription_models,
        body.enhancement_models,
    );
    let row = Row {
        id: new_id(),
        provider,
        api_key: state.config.field_key.encrypt(&api_key),
        base_url: non_empty(body.base_url),
        default_model: normalized.default_model,
        transcription_model: normalized.transcription_model,
        enhancement_model: normalized.enhancement_model,
        transcription_models: serde_json::to_string(&normalized.transcription_models)
            .unwrap_or_else(|_| "[]".to_owned()),
        enhancement_models: serde_json::to_string(&normalized.enhancement_models)
            .unwrap_or_else(|_| "[]".to_owned()),
        model_capabilities: serde_json::to_string(&capabilities).map_err(AppError::internal)?,
        is_default_transcription: body.is_default_transcription,
        is_default_enhancement: body.is_default_enhancement,
        created_at: now,
    };

    let mut tx = crate::db::begin_write(&state.db).await?;
    if row.is_default_transcription {
        clear_default(&mut tx, &user.id, true).await?;
    }
    if row.is_default_enhancement {
        clear_default(&mut tx, &user.id, false).await?;
    }
    sqlx::query(
        "INSERT INTO api_credentials (id, user_id, provider, api_key, base_url, default_model,
         transcription_model, enhancement_model, transcription_models, enhancement_models, model_capabilities,
         is_default_transcription, is_default_enhancement, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&row.id)
    .bind(&user.id)
    .bind(&row.provider)
    .bind(&row.api_key)
    .bind(&row.base_url)
    .bind(&row.default_model)
    .bind(&row.transcription_model)
    .bind(&row.enhancement_model)
    .bind(&row.transcription_models)
    .bind(&row.enhancement_models)
    .bind(&row.model_capabilities)
    .bind(row.is_default_transcription)
    .bind(row.is_default_enhancement)
    .bind(now)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(json!({ "provider": view(&row) })))
}

async fn update(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
    Json(body): Json<ProviderBody>,
) -> ApiResult<Json<Value>> {
    let allow_local = allow_local_deployment(&state);
    let mut tx = crate::db::begin_write(&state.db).await?;
    let row = find(&mut *tx, &user.id, &id)
        .await?
        .ok_or_else(missing_provider)?;
    let preset = preset_for_use(&row.provider)?;
    let effective_base = base_url(body.base_url.clone(), preset);
    // A missing or empty key keeps the stored one, validated against the final effective base URL.
    let next_key = non_empty(body.api_key);
    let (api_key, plain_key) = match &next_key {
        Some(key) => (state.config.field_key.encrypt(key), key.clone()),
        None => {
            let existing = state
                .config
                .field_key
                .decrypt(&row.api_key)
                .map_err(AppError::internal)?;
            (row.api_key.clone(), existing)
        }
    };
    if plain_key.trim().is_empty() && !allows_empty_key(&row.provider, &effective_base, allow_local)
    {
        return Err(missing("apiKey"));
    }
    validate_provider_base(
        &row.provider,
        body.base_url.as_deref(),
        &effective_base,
        allow_local,
    )
    .await?;
    if body.is_default_enhancement && !can_enhance(&row.provider) {
        return Err(refuse("isDefaultEnhancement"));
    }
    if body.is_default_transcription && !can_transcribe(&row.provider) {
        return Err(refuse("isDefaultTranscription"));
    }
    // A missing or empty key keeps the stored one.
    let next_base = non_empty(body.base_url);
    let mut capabilities = read_capabilities(&row)?;
    if next_key.is_some()
        || resolve_effective_base(&row.provider, next_base.clone())
            != resolve_effective_base(&row.provider, row.base_url.clone())
    {
        capabilities.retain(|capability| capability.source == Source::Custom);
        for capability in &mut capabilities {
            capability.discovered = false;
            capability.verified = false;
        }
    }
    apply_override(&row.provider, &mut capabilities, body.capability_override)?;
    let normalized = normalize_models(
        &row.provider,
        body.default_model,
        body.transcription_model,
        body.enhancement_model,
        body.transcription_models,
        body.enhancement_models,
    );
    let transcription_models =
        serde_json::to_string(&normalized.transcription_models).unwrap_or_else(|_| "[]".to_owned());
    let enhancement_models =
        serde_json::to_string(&normalized.enhancement_models).unwrap_or_else(|_| "[]".to_owned());
    if body.is_default_transcription {
        clear_default(&mut tx, &user.id, true).await?;
    }
    if body.is_default_enhancement {
        clear_default(&mut tx, &user.id, false).await?;
    }
    sqlx::query(
        "UPDATE api_credentials SET api_key = ?, base_url = ?, default_model = ?,
         transcription_model = ?, enhancement_model = ?, transcription_models = ?, enhancement_models = ?, model_capabilities = ?,
         is_default_transcription = ?, is_default_enhancement = ?, updated_at = ?
         WHERE id = ? AND user_id = ?",
    )
    .bind(api_key)
    .bind(next_base)
    .bind(normalized.default_model)
    .bind(normalized.transcription_model)
    .bind(normalized.enhancement_model)
    .bind(transcription_models)
    .bind(enhancement_models)
    .bind(serde_json::to_string(&capabilities).map_err(AppError::internal)?)
    .bind(body.is_default_transcription)
    .bind(body.is_default_enhancement)
    .bind(now_ms())
    .bind(&id)
    .bind(&user.id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(json!({ "success": true })))
}

async fn remove(
    State(state): State<AppState>,
    user: CurrentUser,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    // Deleting the row also clears it as the transcription default. Unknown ids are not an error.
    sqlx::query("DELETE FROM api_credentials WHERE id = ? AND user_id = ?")
        .bind(&id)
        .bind(&user.id)
        .execute(&state.db)
        .await?;
    Ok(Json(json!({ "success": true })))
}

async fn set_default_transcription(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let Some(id) = body
        .get("providerId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Err(
            AppError::bad_request("INVALID_INPUT", "Invalid request body")
                .detail("issues", json!(["providerId must be a non-empty string"])),
        );
    };
    let mut tx = crate::db::begin_write(&state.db).await?;
    let row = find(&mut *tx, &user.id, id)
        .await?
        .ok_or_else(missing_provider)?;
    if !can_transcribe(&row.provider) {
        return Err(refuse("isDefaultTranscription"));
    }
    clear_default(&mut tx, &user.id, true).await?;
    if let Some(model) = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        sqlx::query(
            "UPDATE api_credentials SET is_default_transcription = 1, transcription_model = ?, updated_at = ? WHERE id = ? AND user_id = ?",
        )
        .bind(model)
        .bind(now_ms())
        .bind(id)
        .bind(&user.id)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query("UPDATE api_credentials SET is_default_transcription = 1, updated_at = ? WHERE id = ? AND user_id = ?")
            .bind(now_ms())
            .bind(id)
            .bind(&user.id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(Json(json!({ "success": true })))
}

async fn set_default_enhancement(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let Some(id) = body
        .get("providerId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Err(
            AppError::bad_request("INVALID_INPUT", "Invalid request body")
                .detail("issues", json!(["providerId must be a non-empty string"])),
        );
    };
    let mut tx = crate::db::begin_write(&state.db).await?;
    let row = find(&mut *tx, &user.id, id)
        .await?
        .ok_or_else(missing_provider)?;
    if !can_enhance(&row.provider) {
        return Err(refuse("isDefaultEnhancement"));
    }
    clear_default(&mut tx, &user.id, false).await?;
    if let Some(model) = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        sqlx::query(
            "UPDATE api_credentials SET is_default_enhancement = 1, enhancement_model = ?, updated_at = ? WHERE id = ? AND user_id = ?",
        )
        .bind(model)
        .bind(now_ms())
        .bind(id)
        .bind(&user.id)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query(
            "UPDATE api_credentials SET is_default_enhancement = 1, updated_at = ? WHERE id = ? AND user_id = ?",
        )
        .bind(now_ms())
        .bind(id)
        .bind(&user.id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(Json(json!({ "success": true })))
}

/// Tests a connection with one small upstream call. Upstream failures are reported inside a 200.
async fn probe(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(body): Json<TestBody>,
) -> ApiResult<Json<Value>> {
    let allow_local = allow_local_deployment(&state);
    let stored = match non_empty(body.id) {
        Some(id) => Some(
            find(&state.db, &user.id, &id)
                .await?
                .ok_or_else(missing_provider)?,
        ),
        None => None,
    };
    let provider = non_empty(body.provider)
        .or_else(|| stored.as_ref().map(|row| row.provider.clone()))
        .ok_or_else(|| missing("provider"))?;
    let preset = preset_for_use(&provider)?;
    let requested_raw_base = non_empty(body.base_url);
    let base = base_url(
        requested_raw_base
            .clone()
            .or_else(|| stored.as_ref().and_then(|row| row.base_url.clone())),
        preset,
    );
    let key = match (non_empty(body.api_key), &stored) {
        (Some(key), _) => key,
        (None, Some(row)) => {
            let stored_base =
                base_url(row.base_url.clone(), crate::ai::preset_named(&row.provider));
            if provider != row.provider
                || (requested_raw_base.is_some() && !same_url_origin(&stored_base, &base))
            {
                return Err(AppError::bad_request(
                    "MISSING_REQUIRED_FIELD",
                    "apiKey is required when testing a different provider origin",
                )
                .detail("field", "apiKey"));
            }
            let decrypted = state
                .config
                .field_key
                .decrypt(&row.api_key)
                .map_err(AppError::internal)?;
            if decrypted.trim().is_empty() && !allows_empty_key(&provider, &base, allow_local) {
                return Err(missing("apiKey"));
            }
            decrypted
        }
        (None, None) if allows_empty_key(&provider, &base, allow_local) => String::new(),
        (None, None) => return Err(missing("apiKey")),
    };
    validate_provider_base(
        &provider,
        requested_raw_base
            .as_deref()
            .or_else(|| stored.as_ref().and_then(|row| row.base_url.as_deref())),
        &base,
        allow_local,
    )
    .await?;
    let model = non_empty(body.model).or_else(|| {
        if body.kind.as_deref() == Some("chat") {
            stored
                .as_ref()
                .and_then(|row| non_empty(row.enhancement_model.clone()))
                .or_else(|| {
                    stored
                        .as_ref()
                        .and_then(|row| non_empty(row.default_model.clone()))
                        .filter(|m| !is_transcription_model(m))
                })
                .or_else(|| preset.and_then(|p| p.chat_model).map(str::to_owned))
                .or_else(|| {
                    stored
                        .as_ref()
                        .and_then(|row| non_empty(row.default_model.clone()))
                })
                .or_else(|| preset.and_then(|p| p.model).map(str::to_owned))
        } else {
            stored
                .as_ref()
                .and_then(|row| non_empty(row.transcription_model.clone()))
                .or_else(|| {
                    stored
                        .as_ref()
                        .and_then(|row| non_empty(row.default_model.clone()))
                })
                .or_else(|| {
                    stored
                        .as_ref()
                        .and_then(|row| non_empty(row.enhancement_model.clone()))
                })
                .or_else(|| preset.and_then(|p| p.model).map(str::to_owned))
        }
    });
    let Some(model) = model else {
        return Ok(Json(
            json!({ "ok": false, "kind": "chat", "error": "No model is set." }),
        ));
    };

    let transcription = match body.kind.as_deref() {
        Some("chat") => !can_enhance(&provider),
        Some("transcription" | "audio") => can_transcribe(&provider),
        _ => {
            !can_enhance(&provider)
                || is_transcription_model(&model)
                || (provider == "Google Gemini" && gemini_audio_models().contains(&model.as_str()))
        }
    };
    let kind = if transcription {
        "transcription"
    } else {
        "chat"
    };
    let mut records = stored
        .as_ref()
        .map(read_capabilities)
        .transpose()?
        .unwrap_or_default();
    if let Some(row) = stored.as_ref()
        && !matches_saved_connection(&state, row, &base, &key)?
    {
        records.retain(|record| record.source == Source::Custom);
    }
    apply_override(&provider, &mut records, body.capability_override)?;
    let mut capability = records
        .into_iter()
        .find(|record| record.model == model && record.protocol.is_audio() == transcription)
        .unwrap_or_else(|| {
            if provider == "OpenRouter"
                && transcription
                && let Some(OpenRouterProbeCapability {
                    protocol: protocol @ (Protocol::OpenRouterStt | Protocol::AudioChat),
                    timestamps,
                }) = body.open_router_capability
            {
                let mut capability = Capability::for_protocol(&provider, &model, protocol);
                capability.source = Source::Catalog;
                capability.discovered = true;
                capability.timestamps = protocol == Protocol::OpenRouterStt && timestamps;
                capability
            } else {
                Capability::preset(&provider, &model, transcription)
            }
        });
    let started = Instant::now();
    let connection = crate::ai::Provider {
        id: stored
            .as_ref()
            .map(|row| row.id.clone())
            .unwrap_or_default(),
        name: provider.clone(),
        base_url: if provider == "Google Gemini" {
            gemini_base_url(&base, allow_local)
                .map_err(|e| AppError::bad_request(e.code, e.message))?
        } else {
            base.clone()
        },
        api_key: key.clone(),
        model: None,
        transcription_model: None,
        enhancement_model: Some(model.clone()),
        transcription_models: Vec::new(),
        enhancement_models: Vec::new(),
        capabilities: vec![capability.clone()],
        allow_local_base: allow_local,
        session_id: None,
    };
    let outcome = tokio::time::timeout(PROBE_TIMEOUT, async {
        if transcription {
            let (filename, sample) = if provider == "Ollama" {
                ("probe.wav", silent_wav())
            } else {
                ("probe.mp3", silent_mp3())
            };
            crate::transcribe::engine::probe(
                &state,
                &connection,
                &model,
                filename,
                &sample,
                PROBE_TIMEOUT,
            )
            .await
        } else {
            let options = crate::ai::ChatOptions {
                temperature: 0.0,
                budget: 256,
                timeout: PROBE_TIMEOUT,
            };
            let messages = json!([{ "role": "user", "content": "Reply with OK." }]);
            if capability.protocol == Protocol::GeminiChat {
                crate::ai::gemini_chat(&connection, &model, messages, &options)
                    .await
                    .map(|_| ())
            } else {
                crate::ai::chat_compatible(&connection, &capability, messages, &options)
                    .await
                    .map(|_| ())
            }
        }
    })
    .await;
    Ok(Json(match outcome {
        Ok(Ok(())) => {
            capability.verified = true;
            if let Some(row) = stored.as_ref()
                && matches_saved_connection(&state, row, &base, &key)?
            {
                let saved = read_capabilities(row)?
                    .into_iter()
                    .find(|record| {
                        record.model == model && record.protocol.is_audio() == transcription
                    })
                    .unwrap_or_else(|| Capability::preset(&provider, &model, transcription));
                let mut verified = saved;
                verified.verified = true;
                if verified == capability {
                    save_discoveries(&state, &user.id, row, vec![capability.clone()]).await?;
                }
            }
            json!({ "ok": true, "kind": kind, "capability": capability, "latencyMs": started.elapsed().as_millis() as u64 })
        }
        failure => {
            let message = match failure {
                Ok(Err(error)) => error.message,
                _ => probe_error(Upstream::Timeout),
            };
            json!({ "ok": false, "kind": kind, "error": mask_key(&message, &key) })
        }
    }))
}

fn resolve_effective_base(provider: &str, given: Option<String>) -> String {
    let base = base_url(given, crate::ai::preset_named(provider));
    if provider == "Google Gemini" {
        gemini_base_url(&base, true).unwrap_or(base)
    } else {
        base
    }
}

fn matches_saved_connection(state: &AppState, row: &Row, base: &str, key: &str) -> ApiResult<bool> {
    let saved = resolve_effective_base(&row.provider, row.base_url.clone());
    let effective = resolve_effective_base(&row.provider, Some(base.to_owned()));
    Ok(saved == effective
        && state
            .config
            .field_key
            .decrypt(&row.api_key)
            .map_err(AppError::internal)?
            == key)
}

async fn save_discoveries(
    state: &AppState,
    user: &str,
    row: &Row,
    incoming: Vec<Capability>,
) -> ApiResult<()> {
    let mut tx = crate::db::begin_write(&state.db).await?;
    let Some(current) = find(&mut *tx, user, &row.id).await? else {
        return Ok(());
    };
    if current.api_key != row.api_key
        || resolve_effective_base(&current.provider, current.base_url.clone())
            != resolve_effective_base(&row.provider, row.base_url.clone())
    {
        return Ok(());
    }
    let mut records = read_capabilities(&current)?;
    for mut record in incoming {
        if let Some(previous) = records.iter().find(|c| {
            c.model == record.model && c.protocol.is_audio() == record.protocol.is_audio()
        }) {
            if record.verified {
                let mut candidate = previous.clone();
                candidate.verified = true;
                if candidate != record {
                    continue;
                }
            } else if previous.source == Source::Custom {
                record = previous.clone();
                record.discovered = true;
            } else {
                let mut candidate = previous.clone();
                candidate.verified = false;
                record.verified = previous.verified && candidate == record;
            }
        }
        merge_capability(&mut records, record);
    }
    sqlx::query("UPDATE api_credentials SET model_capabilities = ? WHERE id = ? AND user_id = ?")
        .bind(serde_json::to_string(&records).map_err(AppError::internal)?)
        .bind(&row.id)
        .bind(user)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Lists models for the picker. Nothing is saved.
async fn models(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(body): Json<ModelsBody>,
) -> ApiResult<Json<Value>> {
    if body.refresh {
        return refresh_models(&state, &user, body).await;
    }
    let allow_local = allow_local_deployment(&state);
    let provider = non_empty(body.provider).ok_or_else(|| missing("provider"))?;
    let preset_opt = preset_for_use(&provider)?;
    let raw_base = non_empty(body.base_url);
    let resolved_base = base_url(raw_base.clone(), preset_opt);
    let key = match non_empty(body.api_key) {
        Some(key) => key,
        None if allows_empty_key(&provider, &resolved_base, allow_local) => String::new(),
        None => return Err(missing("apiKey")),
    };
    validate_provider_base(&provider, raw_base.as_deref(), &resolved_base, allow_local).await?;
    let chat = body.kind.as_deref() == Some("chat");
    if provider == "Google Gemini" {
        let list: &[&str] = if chat {
            &gemini_chat_models()
        } else {
            &gemini_audio_models()
        };
        let models = list
            .iter()
            .map(|id| json!({"id": *id, "name": *id}))
            .collect::<Vec<_>>();
        return Ok(Json(json!({"models": models})));
    }
    if provider == "ElevenLabs" && !chat {
        let models = ["scribe_v2", "scribe_v2_medical", "scribe_v1"]
            .into_iter()
            .map(|id| json!({"id":id,"name":id}))
            .collect::<Vec<_>>();
        return Ok(Json(json!({"models":models})));
    }
    // Anything other than chat is audio, as the spec says.
    let Some(preset) = preset_opt.filter(|p| if chat { p.lists_chat } else { p.lists_audio })
    else {
        return Ok(Json(json!({ "models": [] })));
    };
    let base = base_url(raw_base, Some(preset));
    let url = format!("{base}/models");
    let req = crate::ai::with_provider_headers(
        with_bearer_auth(client().get(url), &key),
        &provider,
        &base,
    );
    let res = call(req, LIST_TIMEOUT, &key).await.map_err(listing_error)?;
    let listed: ListedResponse = res.json().await.map_err(|_| {
        AppError::new(
            StatusCode::BAD_GATEWAY,
            "AI_PROVIDER_API_ERROR",
            "The provider sent an unreadable reply.",
        )
    })?;
    let items = listed.into_vec();
    let models = if chat {
        chat_models(items)
    } else {
        audio_models(items)
    };
    Ok(Json(json!({ "models": models })))
}

async fn refresh_models(
    state: &AppState,
    user: &CurrentUser,
    body: ModelsBody,
) -> ApiResult<Json<Value>> {
    let allow_local = allow_local_deployment(state);
    let stored = match non_empty(body.id) {
        Some(id) => Some(
            find(&state.db, &user.id, &id)
                .await?
                .ok_or_else(missing_provider)?,
        ),
        None => None,
    };
    let requested_provider = non_empty(body.provider);
    let provider = match (&stored, requested_provider) {
        (Some(row), Some(req)) if req != row.provider => {
            return Err(AppError::bad_request(
                "INVALID_INPUT",
                "Saved provider key cannot be reused with a different provider",
            )
            .detail("field", "provider"));
        }
        (Some(row), _) => row.provider.clone(),
        (None, Some(req)) => req,
        (None, None) => return Err(missing("provider")),
    };
    let preset_opt = preset_for_use(&provider)?;
    let raw_base = match body.base_url {
        Some(base) => non_empty(Some(base)),
        None => stored.as_ref().and_then(|row| row.base_url.clone()),
    };
    let resolved_base = base_url(raw_base.clone(), preset_opt);
    let key = match (non_empty(body.api_key), &stored) {
        (Some(key), _) => key,
        (None, Some(row)) => {
            let stored_base = base_url(row.base_url.clone(), preset_opt);
            if !same_url_origin(&stored_base, &resolved_base) {
                return Err(AppError::bad_request(
                    "INVALID_INPUT",
                    "Enter an API key when changing the provider base URL origin",
                )
                .detail("field", "apiKey"));
            }
            let decrypted = state
                .config
                .field_key
                .decrypt(&row.api_key)
                .map_err(AppError::internal)?;
            if decrypted.trim().is_empty()
                && !allows_empty_key(&provider, &resolved_base, allow_local)
            {
                return Err(missing("apiKey"));
            }
            decrypted
        }
        (None, None) if allows_empty_key(&provider, &resolved_base, allow_local) => String::new(),
        (None, None) => return Err(missing("apiKey")),
    };
    validate_provider_base(&provider, raw_base.as_deref(), &resolved_base, allow_local).await?;
    let chat = body.kind.as_deref() == Some("chat");
    if (chat && !can_enhance(&provider)) || (!chat && !can_transcribe(&provider)) {
        return Ok(Json(json!({ "models": [] })));
    }
    let base = if provider == "Google Gemini" {
        crate::ai::gemini_base_url(raw_base.as_deref().unwrap_or(""), allow_local)
            .map_err(|e| AppError::bad_request(e.code, e.message).detail("field", "baseUrl"))?
    } else {
        resolved_base
    };

    let mut stt = BTreeMap::new();
    let catalog = tokio::time::timeout(
        LIST_TIMEOUT,
        live_catalog(&provider, &base, &key, chat, &mut stt, allow_local),
    )
    .await
    .map_err(|_| listing_error(Upstream::Timeout))??;
    let mut discoveries = Vec::new();
    let models: Vec<_> = catalog
        .into_iter()
        .map(|(id, name)| {
            let mut capability = if let Some(timestamps) = stt.get(&id) {
                let mut value = Capability::for_protocol(&provider, &id, Protocol::OpenRouterStt);
                value.timestamps = *timestamps;
                value
            } else if provider == "OpenRouter" && !chat {
                Capability::for_protocol(&provider, &id, Protocol::AudioChat)
            } else {
                Capability::preset(&provider, &id, !chat)
            };
            capability.source = Source::Catalog;
            capability.discovered = true;
            discoveries.push(capability.clone());
            json!({ "id": id, "name": name, "capability": capability })
        })
        .collect();
    if let Some(row) = stored.as_ref()
        && matches_saved_connection(state, row, &base, &key)?
    {
        save_discoveries(state, &user.id, row, discoveries).await?;
    }
    Ok(Json(json!({ "models": models })))
}

async fn live_catalog(
    provider: &str,
    base: &str,
    key: &str,
    chat: bool,
    stt: &mut BTreeMap<String, bool>,
    allow_local: bool,
) -> ApiResult<BTreeMap<String, String>> {
    let url = format!("{base}/models");
    let mut models = BTreeMap::new();
    let mut add = |id: String, name: Option<String>| {
        if !id.trim().is_empty() {
            let name = name
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| id.clone());
            models.entry(id).or_insert(name);
        }
    };
    if provider == "Google Gemini" {
        let client = crate::ai::gemini_client_for(base, allow_local)
            .await
            .map_err(|e| AppError::bad_request(e.code, e.message).detail("field", "baseUrl"))?;
        let mut url = reqwest::Url::parse(&url).map_err(|_| unreadable_catalog())?;
        let mut token: Option<String> = None;
        let mut seen = HashSet::new();
        loop {
            {
                let mut query = url.query_pairs_mut();
                query.clear().append_pair("pageSize", "1000");
                if let Some(token) = &token {
                    query.append_pair("pageToken", token);
                }
            }
            let page: GeminiCatalog =
                catalog_reply(client.get(url.clone()).header("x-goog-api-key", key), key).await?;
            for model in page.models {
                let Some(id) = model.name.strip_prefix("models/") else {
                    continue;
                };
                if !id.starts_with("gemini-") {
                    continue;
                }
                let generates_content = model
                    .supported_generation_methods
                    .iter()
                    .any(|method| method == "generateContent");
                if (generates_content && eligible_chat_model(id) && !id.contains("image"))
                    || (!chat && id.contains("transcribe"))
                {
                    add(id.to_owned(), model.display_name);
                }
            }
            let Some(next) = page.next_page_token.filter(|t| !t.is_empty()) else {
                break;
            };
            if !seen.insert(next.clone()) {
                return Err(unreadable_catalog());
            }
            token = Some(next);
        }
    } else if provider == "ElevenLabs" {
        let client = crate::ai::no_redirect_client();
        let listed: Vec<ElevenModel> =
            catalog_reply(client.get(&url).header("xi-api-key", key), key).await?;
        for model in listed {
            if is_transcription_model(&model.model_id) && !model.model_id.ends_with("_realtime") {
                add(model.model_id, model.name);
            }
        }
    } else {
        let client = crate::ai::no_redirect_client();
        let request = crate::ai::with_provider_headers(
            with_bearer_auth(client.get(&url), key),
            provider,
            base,
        );
        let (Catalog::Wrapped { data } | Catalog::Array(data)) =
            catalog_reply(request, key).await?;
        for model in data {
            let eligible = if chat {
                eligible_chat_model(&model.id)
            } else if provider == "OpenRouter" {
                model
                    .architecture
                    .as_ref()
                    .is_some_and(|a| a.input_modalities.iter().any(|m| m == "audio"))
            } else {
                is_transcription_model(&model.id)
            };
            if eligible {
                add(model.id, model.name);
            }
        }
        if provider == "OpenRouter" && !chat {
            let request = client
                .get(format!("{base}/audio/transcriptions/models"))
                .bearer_auth(key);
            if let Ok(Catalog::Wrapped { data } | Catalog::Array(data)) =
                catalog_reply(request, key).await
            {
                for model in data {
                    let timestamps = model.output_modalities.iter().any(|entry| {
                        entry["supported_parameters"]["response_format"]["values"]
                            .as_array()
                            .is_some_and(|values| {
                                values.iter().any(|value| value == "verbose_json")
                            })
                    });
                    stt.insert(model.id.clone(), timestamps);
                    add(model.id, model.name);
                }
            }
        }
    }
    Ok(models)
}

fn eligible_chat_model(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    !is_transcription_model(&lower) && !EXCLUDED_CHAT_MODELS.iter().any(|word| lower.contains(word))
}

async fn catalog_reply<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
    secret: &str,
) -> ApiResult<T> {
    call(request, LIST_TIMEOUT, secret)
        .await
        .map_err(listing_error)?
        .json()
        .await
        .map_err(|_| unreadable_catalog())
}

fn unreadable_catalog() -> AppError {
    AppError::new(
        StatusCode::BAD_GATEWAY,
        "AI_PROVIDER_API_ERROR",
        "The provider sent an unreadable reply.",
    )
}

// ---- upstream calls -------------------------------------------------------

/// Why an upstream call failed.
enum Upstream {
    Timeout,
    Unreachable,
    Refused(u16, Option<String>),
}

async fn call(
    req: reqwest::RequestBuilder,
    timeout: Duration,
    secret: &str,
) -> Result<crate::ai::scheduler::Response, Upstream> {
    let res = crate::ai::scheduler::send_raw(
        req.timeout(timeout),
        crate::ai::scheduler::Priority::Background,
        0,
    )
    .await
    .map_err(|e| {
        if e.is_timeout() {
            Upstream::Timeout
        } else {
            Upstream::Unreachable
        }
    })?;
    if res.status().is_success() {
        Ok(res)
    } else {
        let code = res.status().as_u16();
        let detail = if matches!(code, 400 | 422) {
            read_error_body(res)
                .await
                .and_then(|raw| extract_upstream_error(&raw, secret))
        } else {
            None
        };
        Err(Upstream::Refused(code, detail))
    }
}

fn gemini_audio_models() -> [&'static str; 9] {
    [
        "gemini-3.5-transcribe",
        "gemini-3.8-flash",
        "gemini-3.8-pro",
        "gemini-4-argon",
        "gemini-3.5-flash-lite",
        "gemini-3.6-flash",
        "gemini-2.5-flash",
        "gemini-2.5-pro",
        "gemini-2.5-flash-lite",
    ]
}

fn gemini_chat_models() -> [&'static str; 8] {
    [
        "gemini-3.8-flash",
        "gemini-3.8-pro",
        "gemini-4-argon",
        "gemini-3.5-flash-lite",
        "gemini-3.6-flash",
        "gemini-2.5-flash",
        "gemini-2.5-pro",
        "gemini-2.5-flash-lite",
    ]
}

fn silent_wav() -> Vec<u8> {
    let samples: u32 = 8_000;
    let data_bytes: u32 = samples * 2;
    let riff_size: u32 = 36 + data_bytes;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&16_000u32.to_le_bytes()); // sample rate
    out.extend_from_slice(&32_000u32.to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    out.resize(44 + data_bytes as usize, 0);
    out
}

/// One second of silent MPEG-1 Layer III audio: 38 frames of 417 bytes (128 kbps, 44.1 kHz).
fn silent_mp3() -> Vec<u8> {
    let mut frame = vec![0u8; 417];
    frame[..4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
    frame.repeat(38)
}

fn probe_error(failure: Upstream) -> String {
    match failure {
        Upstream::Timeout => "The provider did not answer in time.".into(),
        Upstream::Unreachable => "Connection error.".into(),
        Upstream::Refused(401 | 403, _) => "The provider rejected the API key.".into(),
        Upstream::Refused(code @ (400 | 422), Some(detail)) => {
            format!("The provider answered with HTTP {code}: {detail}")
        }
        Upstream::Refused(code, _) => format!("The provider answered with HTTP {code}."),
    }
}

fn listing_error(failure: Upstream) -> AppError {
    const CODE: &str = "AI_PROVIDER_API_ERROR";
    match failure {
        Upstream::Timeout => AppError::new(
            StatusCode::GATEWAY_TIMEOUT,
            CODE,
            "The provider did not answer in time.",
        ),
        Upstream::Unreachable => AppError::new(
            StatusCode::BAD_GATEWAY,
            CODE,
            "The provider could not be reached.",
        ),
        Upstream::Refused(401 | 403, _) => AppError::new(
            StatusCode::UNAUTHORIZED,
            CODE,
            "The provider rejected the API key.",
        ),
        Upstream::Refused(_, _) => AppError::new(
            StatusCode::BAD_GATEWAY,
            CODE,
            "The provider returned an error.",
        ),
    }
}

// ---- rules and helpers ----------------------------------------------------

fn preset_for_use(name: &str) -> ApiResult<Option<&'static Preset>> {
    Ok(PRESETS.iter().find(|p| p.name == name))
}

fn is_valid_http_base(raw: &str) -> bool {
    reqwest::Url::parse(raw.trim()).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
            && url.host_str().is_some()
    })
}

async fn validate_provider_base(
    name: &str,
    raw_given: Option<&str>,
    effective_base: &str,
    allow_local: bool,
) -> ApiResult<()> {
    let raw_non_empty = raw_given.map(str::trim).filter(|s| !s.is_empty());
    if name == "Google Gemini" {
        if let Some(given) = raw_non_empty {
            let normalized = gemini_base_url(given, allow_local).map_err(|_| {
                AppError::bad_request("INVALID_INPUT", "Invalid Google Gemini base URL")
                    .detail("field", "baseUrl")
            })?;
            if !allow_local {
                let parsed = reqwest::Url::parse(&normalized).map_err(|_| {
                    AppError::bad_request("INVALID_INPUT", "Invalid Google Gemini base URL")
                        .detail("field", "baseUrl")
                })?;
                if parsed
                    .host_str()
                    .is_none_or(|h| !h.eq_ignore_ascii_case("generativelanguage.googleapis.com"))
                {
                    crate::webhooks::resolve_public_host(&parsed)
                        .await
                        .map_err(|_| {
                            AppError::bad_request(
                                "INVALID_INPUT",
                                "Google Gemini base URL must resolve to a public address",
                            )
                            .detail("field", "baseUrl")
                        })?;
                }
            }
        }
        return Ok(());
    }

    let requires_explicit_base = crate::ai::preset_named(name)
        .and_then(|p| p.base_url)
        .is_none();
    if requires_explicit_base {
        if effective_base.trim().is_empty() || !is_valid_http_base(effective_base) {
            return Err(AppError::bad_request(
                "INVALID_INPUT",
                "A valid http or https base URL is required",
            )
            .detail("field", "baseUrl"));
        }
        return Ok(());
    }

    if let Some(given) = raw_non_empty
        && !is_valid_http_base(given)
    {
        return Err(
            AppError::bad_request("INVALID_INPUT", format!("Invalid {name} base URL"))
                .detail("field", "baseUrl"),
        );
    }
    Ok(())
}

/// Removes the key from error text and keeps it within 300 characters.
fn mask_key(text: &str, key: &str) -> String {
    let masked = if key.is_empty() {
        text.to_owned()
    } else {
        text.replace(key, "***")
    };
    masked.chars().take(300).collect()
}

fn chat_models(listed: Vec<ListedModel>) -> Vec<Value> {
    let mut ids: Vec<String> = listed
        .into_iter()
        .map(|m| m.id)
        .filter(|id| !is_excluded_chat_model(id))
        .collect();
    ids.sort();
    ids.into_iter()
        .map(|id| json!({ "id": id, "name": id }))
        .collect()
}

fn audio_models(listed: Vec<ListedModel>) -> Vec<Value> {
    let mut models: Vec<(String, String)> = listed
        .into_iter()
        .filter(|m| {
            m.architecture
                .as_ref()
                .is_some_and(|a| a.input_modalities.iter().any(|x| x == "audio"))
        })
        .map(|m| {
            (
                m.name
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| m.id.clone()),
                m.id,
            )
        })
        .collect();
    models.sort();
    models
        .into_iter()
        .map(|(name, id)| json!({ "id": id, "name": name }))
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
struct NormalizedModels {
    default_model: Option<String>,
    transcription_model: Option<String>,
    enhancement_model: Option<String>,
    transcription_models: Vec<String>,
    enhancement_models: Vec<String>,
}

fn clean_model_list(list: Option<Vec<String>>) -> Vec<String> {
    let mut out = Vec::new();
    for item in list.unwrap_or_default() {
        let trimmed = item.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_owned());
        }
    }
    out
}

fn parse_stored_models(raw: &str) -> Vec<String> {
    clean_model_list(serde_json::from_str::<Vec<String>>(raw).ok())
}

fn normalize_models(
    provider: &str,
    default_model: Option<String>,
    transcription_model: Option<String>,
    enhancement_model: Option<String>,
    transcription_models: Option<Vec<String>>,
    enhancement_models: Option<Vec<String>>,
) -> NormalizedModels {
    let single_model_only = transcription_model.is_none()
        && enhancement_model.is_none()
        && transcription_models.is_none()
        && enhancement_models.is_none();
    let raw_default = non_empty(default_model);
    let mut transcription_model = non_empty(transcription_model);
    let mut enhancement_model = non_empty(enhancement_model);
    let mut transcription_models = clean_model_list(transcription_models);
    let mut enhancement_models = clean_model_list(enhancement_models);

    if single_model_only && let Some(dm) = &raw_default {
        if !can_enhance(provider)
            || is_transcription_model(dm)
            || provider == "Google Gemini"
            || provider == "OpenRouter"
        {
            transcription_model = Some(dm.clone());
            transcription_models = vec![dm.clone()];
        }
        if can_enhance(provider) && !is_transcription_model(dm) {
            enhancement_model = Some(dm.clone());
            enhancement_models = vec![dm.clone()];
        }
    }

    if can_transcribe(provider) {
        if let Some(tm) = &transcription_model {
            if !transcription_models.contains(tm) {
                transcription_models.insert(0, tm.clone());
            }
        } else if !transcription_models.is_empty() {
            transcription_model = Some(transcription_models[0].clone());
        }
    } else {
        transcription_model = None;
        transcription_models.clear();
    }

    if can_enhance(provider) {
        if let Some(em) = &enhancement_model {
            if !enhancement_models.contains(em) {
                enhancement_models.insert(0, em.clone());
            }
        } else if !enhancement_models.is_empty() {
            enhancement_model = Some(enhancement_models[0].clone());
        }
    } else {
        enhancement_model = None;
        enhancement_models.clear();
    }

    let default_model = raw_default
        .or_else(|| transcription_model.clone())
        .or_else(|| enhancement_model.clone());

    NormalizedModels {
        default_model,
        transcription_model,
        enhancement_model,
        transcription_models,
        enhancement_models,
    }
}

fn view(row: &Row) -> Value {
    let mut transcription_models = parse_stored_models(&row.transcription_models);
    let mut enhancement_models = parse_stored_models(&row.enhancement_models);
    let mut transcription_model = non_empty(row.transcription_model.clone())
        .or_else(|| transcription_models.first().cloned());
    let mut enhancement_model =
        non_empty(row.enhancement_model.clone()).or_else(|| enhancement_models.first().cloned());
    if transcription_model.is_none()
        && enhancement_model.is_none()
        && transcription_models.is_empty()
        && enhancement_models.is_empty()
        && row.default_model.is_some()
    {
        let fallback = normalize_models(
            &row.provider,
            row.default_model.clone(),
            None,
            None,
            None,
            None,
        );
        transcription_model = fallback.transcription_model;
        enhancement_model = fallback.enhancement_model;
        transcription_models = fallback.transcription_models;
        enhancement_models = fallback.enhancement_models;
    }
    let default_model = non_empty(row.default_model.clone())
        .or_else(|| transcription_model.clone())
        .or_else(|| enhancement_model.clone());
    let mut capabilities = read_capabilities(row).unwrap_or_default();
    for (audio, models) in [(true, &transcription_models), (false, &enhancement_models)] {
        for model in models {
            if !capabilities
                .iter()
                .any(|record| record.model == *model && record.protocol.is_audio() == audio)
            {
                capabilities.push(Capability::preset(&row.provider, model, audio));
            }
        }
    }
    for record in &mut capabilities {
        record.configured = if record.protocol.is_audio() {
            transcription_models.contains(&record.model)
                || transcription_model.as_ref() == Some(&record.model)
        } else {
            enhancement_models.contains(&record.model)
                || enhancement_model.as_ref() == Some(&record.model)
        };
    }
    json!({
        "modelCapabilities": capabilities,
        "id": row.id,
        "provider": row.provider,
        "baseUrl": row.base_url,
        "defaultModel": default_model,
        "transcriptionModel": transcription_model,
        "enhancementModel": enhancement_model,
        "transcriptionModels": transcription_models,
        "enhancementModels": enhancement_models,
        "isDefaultTranscription": row.is_default_transcription,
        "isDefaultEnhancement": row.is_default_enhancement,
        "createdAt": iso(row.created_at),
    })
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn missing(field: &str) -> AppError {
    AppError::bad_request("MISSING_REQUIRED_FIELD", format!("{field} is required"))
        .detail("field", field)
}

fn missing_provider() -> AppError {
    AppError::not_found("NOT_FOUND", "Provider not found")
}

fn refuse(field: &str) -> AppError {
    AppError::bad_request("INVALID_INPUT", "Provider cannot be used for this setting")
        .detail("field", field)
}

async fn find(
    db: impl sqlx::Executor<'_, Database = Sqlite>,
    user: &str,
    id: &str,
) -> sqlx::Result<Option<Row>> {
    sqlx::query_as(
        "SELECT id, provider, api_key, base_url, default_model, \
         transcription_model, enhancement_model, transcription_models, enhancement_models, model_capabilities, \
         is_default_transcription, is_default_enhancement, created_at FROM api_credentials WHERE id = ? AND user_id = ?",
    )
    .bind(id)
    .bind(user)
    .fetch_optional(db)
    .await
}

async fn clear_default(
    tx: &mut Transaction<'_, Sqlite>,
    user: &str,
    transcription: bool,
) -> sqlx::Result<()> {
    if transcription {
        sqlx::query("UPDATE api_credentials SET is_default_transcription = 0 WHERE user_id = ?")
            .bind(user)
            .execute(&mut **tx)
            .await?;
    } else {
        sqlx::query("UPDATE api_credentials SET is_default_enhancement = 0 WHERE user_id = ?")
            .bind(user)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_preset_url_has_the_same_effective_endpoint() {
        let implicit = resolve_effective_base("OpenRouter", None);
        assert_eq!(
            resolve_effective_base("OpenRouter", Some(format!("{implicit}/"))),
            implicit
        );
        assert_ne!(
            resolve_effective_base("OpenRouter", Some("https://proxy.example/v1".into())),
            implicit
        );
    }

    #[tokio::test]
    async fn saving_the_same_gemini_proxy_preserves_discovery_and_verification() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::for_tests(dir.path());
        config.multi_user = false;
        let state = AppState::new(config, crate::db::open_memory().await.unwrap());
        let user = CurrentUser {
            id: "u".into(),
            email: "u@example.test".into(),
            name: None,
            session_id: "session".into(),
        };
        sqlx::query("INSERT INTO users (id, email, created_at, updated_at) VALUES (?, ?, 0, 0)")
            .bind(&user.id)
            .bind(&user.email)
            .execute(&state.db)
            .await
            .unwrap();
        let proxy = "http://localhost:8080";
        let Json(created) = create(
            State(state.clone()),
            user.clone(),
            Json(
                serde_json::from_value(json!({
                    "provider": "Google Gemini",
                    "baseUrl": proxy,
                    "apiKey": "test-key",
                    "enhancementModel": "gemini-2.5-flash",
                }))
                .unwrap(),
            ),
        )
        .await
        .unwrap();
        let id = created["provider"]["id"].as_str().unwrap().to_owned();
        let row = find(&state.db, &user.id, &id).await.unwrap().unwrap();
        let mut record = Capability::preset("Google Gemini", "gemini-2.5-flash", false);
        record.source = Source::Catalog;
        record.discovered = true;
        save_discoveries(&state, &user.id, &row, vec![record.clone()])
            .await
            .unwrap();
        let row = find(&state.db, &user.id, &id).await.unwrap().unwrap();
        record.verified = true;
        save_discoveries(&state, &user.id, &row, vec![record.clone()])
            .await
            .unwrap();
        let row = find(&state.db, &user.id, &id).await.unwrap().unwrap();
        assert!(read_capabilities(&row).unwrap().contains(&record));
        for (base, preserved) in [
            (proxy, true),
            ("http://localhost:8080/v1beta", true),
            ("http://localhost:8081", false),
        ] {
            let Json(result) = update(
                State(state.clone()),
                user.clone(),
                Path(id.clone()),
                Json(serde_json::from_value(json!({"baseUrl": base})).unwrap()),
            )
            .await
            .unwrap();
            assert_eq!(result, json!({"success": true}));
            let row = find(&state.db, &user.id, &id).await.unwrap().unwrap();
            assert_eq!(
                read_capabilities(&row).unwrap().contains(&record),
                preserved,
                "{base}"
            );
        }
    }

    #[tokio::test]
    async fn live_together_catalog_accepts_bare_model_arrays() {
        let upstream = Router::new().route(
            "/v1/models",
            get(|| async {
                Json(json!([
                    {"id": "openai/whisper-large-v3"},
                    {"id": "vendor/new-chat", "name": "New Chat"}
                ]))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let models = live_catalog(
            "Together AI",
            &base,
            "test-key",
            true,
            &mut BTreeMap::new(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            models,
            BTreeMap::from([("vendor/new-chat".into(), "New Chat".into())])
        );
        server.abort();
    }

    #[tokio::test]
    async fn live_gemini_catalog_follows_pages_and_filters_for_the_picker() {
        use axum::extract::Query;
        use axum::http::HeaderMap;

        let upstream = Router::new().route(
            "/v1beta/models",
            get(|headers: HeaderMap, Query(query): Query<BTreeMap<String, String>>| async move {
                assert_eq!(headers["x-goog-api-key"], "test-key");
                Json(if query.contains_key("pageToken") {
                    assert_eq!(query["pageToken"], "next+page");
                    json!({"models": [
                        {"name": "models/gemini-new-transcribe"},
                        {"name": "models/gemini-new-image", "supportedGenerationMethods": ["generateContent"]},
                        {"name": "models/gemini-new-embed", "supportedGenerationMethods": ["embedContent"]}
                    ]})
                } else {
                    json!({"models": [
                        {"name": "models/gemini-new-flash", "displayName": "New Flash",
                         "supportedGenerationMethods": ["generateContent"]}
                    ], "nextPageToken": "next+page"})
                })
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1beta", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let chat = live_catalog(
            "Google Gemini",
            &base,
            "test-key",
            true,
            &mut BTreeMap::new(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            chat,
            BTreeMap::from([("gemini-new-flash".into(), "New Flash".into())])
        );
        let audio = live_catalog(
            "Google Gemini",
            &base,
            "test-key",
            false,
            &mut BTreeMap::new(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            audio,
            BTreeMap::from([
                ("gemini-new-flash".into(), "New Flash".into()),
                (
                    "gemini-new-transcribe".into(),
                    "gemini-new-transcribe".into()
                ),
            ])
        );
        server.abort();
    }

    #[tokio::test]
    async fn live_elevenlabs_catalog_uses_native_auth_and_keeps_scribe_models() {
        use axum::http::HeaderMap;

        let upstream = Router::new().route(
            "/v1/models",
            get(|headers: HeaderMap| async move {
                assert_eq!(headers["xi-api-key"], "test-key");
                Json(json!([
                    {"model_id": "eleven_multilingual_v2", "name": "Text to speech"},
                    {"model_id": "scribe_v3", "name": "Scribe 3"}
                ]))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let models = live_catalog(
            "ElevenLabs",
            &base,
            "test-key",
            false,
            &mut BTreeMap::new(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            models,
            BTreeMap::from([("scribe_v3".into(), "Scribe 3".into())])
        );
        server.abort();
    }

    #[test]
    fn masks_the_key_and_caps_the_length() {
        assert_eq!(mask_key("bad key sk-1 here", "sk-1"), "bad key *** here");
        assert_eq!(mask_key("no key", ""), "no key");
        assert_eq!(mask_key(&"x".repeat(400), "k").chars().count(), 300);
    }

    #[test]
    fn native_providers_are_supported_and_custom_names_accepted() {
        assert_eq!(
            preset_for_use("ElevenLabs").unwrap().unwrap().model,
            Some("scribe_v2")
        );
        assert_eq!(
            preset_for_use("Google Gemini").unwrap().unwrap().model,
            Some("gemini-3.5-transcribe")
        );
        assert!(preset_for_use("Gemini").is_ok());
        assert!(preset_for_use("Custom").is_ok());
    }

    #[tokio::test]
    async fn elevenlabs_and_custom_base_urls_require_http_without_credentials() {
        assert!(
            validate_provider_base(
                "ElevenLabs",
                Some("https://localhost:3320/v1"),
                "https://localhost:3320/v1",
                true
            )
            .await
            .is_ok()
        );
        assert!(
            validate_provider_base("ElevenLabs", Some("file:///tmp/x"), "file:///tmp/x", true)
                .await
                .is_err()
        );
        assert!(
            validate_provider_base(
                "ElevenLabs",
                Some("https://user:pass@example.com/v1"),
                "https://user:pass@example.com/v1",
                true
            )
            .await
            .is_err()
        );
        assert!(
            validate_provider_base("Custom", None, "", true)
                .await
                .is_err()
        );
        assert!(
            validate_provider_base(
                "Custom",
                Some("https://proxy.example.com/v1"),
                "https://proxy.example.com/v1",
                true
            )
            .await
            .is_ok()
        );
        assert!(same_url_origin(
            "http://127.0.0.1:3299/v1",
            "http://127.0.0.1:3299/v2"
        ));
        assert!(!same_url_origin(
            "http://127.0.0.1:3299/v1",
            "https://evil.example/v1"
        ));
        assert!(!same_url_origin(
            "http://127.0.0.1:3299/v1",
            "http://127.0.0.1:3300/v1"
        ));
    }

    #[test]
    fn chat_only_presets_are_refused_as_transcriber() {
        assert!(!can_transcribe("OpenCode Go"));
        assert!(!can_transcribe("LM Studio"));
        assert!(can_transcribe("Custom"));
        assert!(can_transcribe("my-own-server"));
    }

    #[test]
    fn transcription_models_are_recognised_by_name() {
        assert!(is_transcription_model("fake-whisper-1"));
        assert!(is_transcription_model("FunAudioLLM/SenseVoiceSmall"));
        assert!(is_transcription_model("scribe_v2"));
        assert!(is_transcription_model("voxtral-small-2507"));
        assert!(!is_transcription_model("fake-chat-1"));
        assert!(!is_transcription_model("deepseek-v4.1-flash"));
    }

    #[test]
    fn chat_models_drop_excluded_ids_and_accept_bare_arrays() {
        let wrapped: ListedResponse = serde_json::from_value(json!({
            "data": [
                { "id": "b-chat" },
                { "id": "text-embedding-3" },
                { "id": "dall-e-3" },
                { "id": "omni-moderation-latest" },
                { "id": "whisper-1" },
                { "id": "gpt-4o-realtime-preview" },
                { "id": "a-chat" }
            ]
        }))
        .unwrap();
        let models = chat_models(wrapped.into_vec());
        assert_eq!(
            models,
            vec![
                json!({ "id": "a-chat", "name": "a-chat" }),
                json!({ "id": "b-chat", "name": "b-chat" })
            ]
        );

        let bare: ListedResponse = serde_json::from_value(json!([
            { "id": "meta-llama/Llama-3.3-70B-Instruct-Turbo" },
            { "id": "black-forest-labs/FLUX.1-schnell" },
            { "id": "openai/whisper-large-v3" }
        ]))
        .unwrap();
        let bare_models = chat_models(bare.into_vec());
        assert_eq!(
            bare_models,
            vec![json!({
                "id": "meta-llama/Llama-3.3-70B-Instruct-Turbo",
                "name": "meta-llama/Llama-3.3-70B-Instruct-Turbo"
            })]
        );
    }

    #[test]
    fn keyless_localhost_is_allowed_only_for_local_presets_in_local_deployments() {
        assert!(allows_empty_key(
            "Ollama",
            "http://localhost:11434/v1",
            true
        ));
        assert!(allows_empty_key(
            "LM Studio",
            "http://127.0.0.1:1234/v1",
            true
        ));
        assert!(!allows_empty_key(
            "Ollama",
            "http://localhost:11434/v1",
            false
        ));
        assert!(!allows_empty_key(
            "LM Studio",
            "http://127.0.0.1:1234/v1",
            false
        ));
        assert!(!allows_empty_key(
            "Ollama",
            "https://remote.example.com/v1",
            true
        ));
        assert!(!allows_empty_key(
            "Custom",
            "http://127.0.0.1:1234/v1",
            true
        ));
    }

    #[test]
    fn retired_models_are_removed_from_static_catalogs() {
        assert!(!gemini_audio_models().contains(&"gemini-2.0-flash"));
        assert!(!gemini_chat_models().contains(&"gemini-2.0-flash"));
        assert_eq!(&silent_wav()[..4], b"RIFF");
        assert_eq!(&silent_wav()[8..12], b"WAVE");
    }

    #[test]
    fn audio_models_need_audio_input_and_sort_by_name() {
        let listed: Listed = serde_json::from_value(json!({
            "data": [
                { "id": "x/text", "name": "Zed", "architecture": { "input_modalities": ["text"] } },
                { "id": "x/audio", "name": "Ada", "architecture": { "input_modalities": ["text", "audio"] } },
                { "id": "x/plain" },
                { "id": "x/noname", "architecture": { "input_modalities": ["audio"] } }
            ]
        }))
        .unwrap();
        let models = audio_models(listed.data);
        assert_eq!(
            models,
            vec![
                json!({ "id": "x/audio", "name": "Ada" }),
                json!({ "id": "x/noname", "name": "x/noname" })
            ]
        );
    }

    #[test]
    fn silent_clip_is_mp3_frames() {
        let clip = silent_mp3();
        assert_eq!(clip.len(), 417 * 38);
        assert_eq!(&clip[..4], &[0xFF, 0xFB, 0x90, 0x64]);
    }

    #[test]
    fn normalize_models_handles_single_and_dual_model_inputs() {
        let gemini_single = normalize_models(
            "Google Gemini",
            Some("gemini-2.0-flash".into()),
            None,
            None,
            None,
            None,
        );
        assert_eq!(
            gemini_single,
            NormalizedModels {
                default_model: Some("gemini-2.0-flash".into()),
                transcription_model: Some("gemini-2.0-flash".into()),
                enhancement_model: Some("gemini-2.0-flash".into()),
                transcription_models: vec!["gemini-2.0-flash".into()],
                enhancement_models: vec!["gemini-2.0-flash".into()],
            }
        );

        let dual = normalize_models(
            "Google Gemini",
            None,
            Some("gemini-3.5-transcribe".into()),
            Some("gemini-2.5-pro".into()),
            Some(vec![
                "gemini-2.5-flash".into(),
                "gemini-3.5-transcribe".into(),
                "gemini-2.5-flash".into(),
            ]),
            Some(vec!["gemini-2.5-flash".into()]),
        );
        assert_eq!(dual.default_model.as_deref(), Some("gemini-3.5-transcribe"));
        assert_eq!(
            dual.transcription_model.as_deref(),
            Some("gemini-3.5-transcribe")
        );
        assert_eq!(
            dual.transcription_models,
            vec!["gemini-2.5-flash", "gemini-3.5-transcribe"]
        );
        assert_eq!(dual.enhancement_model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(
            dual.enhancement_models,
            vec!["gemini-2.5-pro", "gemini-2.5-flash"]
        );

        let eleven = normalize_models(
            "ElevenLabs",
            None,
            Some("scribe_v2".into()),
            Some("ignored-chat".into()),
            None,
            Some(vec!["ignored-chat".into()]),
        );
        assert_eq!(eleven.transcription_model.as_deref(), Some("scribe_v2"));
        assert_eq!(eleven.transcription_models, vec!["scribe_v2"]);
        assert!(eleven.enhancement_model.is_none());
        assert!(eleven.enhancement_models.is_empty());

        assert!(gemini_audio_models().contains(&"gemini-3.5-transcribe"));
        assert!(gemini_chat_models().contains(&"gemini-2.5-flash"));
    }
}
