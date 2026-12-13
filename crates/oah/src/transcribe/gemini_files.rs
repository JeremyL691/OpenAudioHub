//! Google Gemini Resumable Upload Files API client for large audio chunks.
//!
//! Strictly derives upload and cleanup URLs from `provider.base_url` without falling back to
//! Google on invalid URLs, disables automatic HTTP redirects to protect `x-goog-api-key`, streams
//! file bytes without buffering the full payload in memory, and guarantees best-effort remote
//! cleanup through an RAII guard with bounded retries.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio_util::io::ReaderStream;

use crate::ai::{self, AiError, Provider};

/// Encoded files larger than 4 MiB upload through the Gemini Files API instead of inline base64.
pub const FILES_API_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024;
const DELETE_TIMEOUT: Duration = Duration::from_secs(15);
const DELETE_MAX_ATTEMPTS: usize = 3;
const POLL_MAX_ATTEMPTS: usize = 12;

/// Reference to a temporary file hosted by the Gemini Files API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedFile {
    pub name: String,
    pub uri: String,
    pub mime_type: String,
}

/// Distinguishes a proxy that does not implement the Files upload endpoint from real upload,
/// processing, or rate-limit failures so inline fallback never duplicates an already-uploaded file.
#[derive(Debug)]
pub enum UploadError {
    /// Step 1 (`start`) explicitly returned 404, 405, or 501 before any file was created.
    Unsupported,
    /// Any other failure (including auth, 429, finalize errors, or post-upload polling failures).
    Failed(AiError),
}

/// RAII cleanup guard for a remote temporary Gemini file.
///
/// If dropped without explicit cleanup (for example on future cancellation, timeout, panic, or
/// lease loss), spawns a detached background task with bounded retries so cancellation of the
/// owning request cannot abandon the remote file.
pub struct RemoteFileGuard {
    provider: Provider,
    name: Option<String>,
}

impl RemoteFileGuard {
    fn new(provider: Provider, name: String) -> Self {
        Self {
            provider,
            name: Some(name),
        }
    }

    /// Awaits remote deletion with bounded retries via a detached background task so cancelling
    /// the caller mid-cleanup (for example during a 503 retry backoff) still completes deletion.
    pub async fn cleanup(mut self) {
        if let Some(name) = self.name.take() {
            let provider = self.provider.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let task = handle.spawn(async move {
                    delete_file_with_retries(&provider, &name).await;
                });
                let _ = task.await;
            } else {
                delete_file_with_retries(&provider, &name).await;
            }
        }
    }

    /// Dispatches detached background deletion immediately without blocking the caller.
    pub fn cleanup_in_background(mut self) {
        if let Some(name) = self.name.take() {
            spawn_delete(self.provider.clone(), name);
        }
    }
}

impl Drop for RemoteFileGuard {
    fn drop(&mut self) {
        if let Some(name) = self.name.take() {
            spawn_delete(self.provider.clone(), name);
        }
    }
}

fn spawn_delete(provider: Provider, name: String) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            delete_file_with_retries(&provider, &name).await;
        });
    }
}

/// Derives `{upload_base}/upload/v1beta/files` (or `/upload/v1/files`) strictly from
/// `provider.base_url`, failing if an explicit base URL is invalid or disallowed.
#[cfg(test)]
pub fn upload_url(base_url: &str) -> Result<String, AiError> {
    upload_url_for(base_url, cfg!(test))
}

pub fn upload_url_for(base_url: &str, allow_local: bool) -> Result<String, AiError> {
    let api_base = ai::gemini_base_url(base_url, allow_local)?;
    let trimmed = api_base.trim_end_matches('/');
    if let Some(prefix) = trimmed.strip_suffix("/v1beta") {
        Ok(format!("{prefix}/upload/v1beta/files"))
    } else if let Some(prefix) = trimmed.strip_suffix("/v1") {
        Ok(format!("{prefix}/upload/v1/files"))
    } else {
        Ok(format!("{trimmed}/upload/v1beta/files"))
    }
}

/// Validates a Gemini file resource name (`files/<id>`) and resolves its API URL.
#[cfg(test)]
pub fn file_resource_url(base_url: &str, name: &str) -> Result<Option<String>, AiError> {
    file_resource_url_for(base_url, name, cfg!(test))
}

pub fn file_resource_url_for(
    base_url: &str,
    name: &str,
    allow_local: bool,
) -> Result<Option<String>, AiError> {
    let trimmed = name.trim().trim_start_matches('/');
    let Some(rest) = trimmed.strip_prefix("files/") else {
        return Ok(None);
    };
    if rest.is_empty()
        || rest.contains("..")
        || !rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Ok(None);
    }
    let api_base = ai::gemini_base_url(base_url, allow_local)?;
    Ok(Some(format!(
        "{}/{trimmed}",
        api_base.trim_end_matches('/')
    )))
}

fn same_origin(a: &reqwest::Url, b: &reqwest::Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

fn files_error(message: &str) -> AiError {
    AiError {
        code: "TRANSCRIPTION_FAILED",
        message: message.to_owned(),
        retryable: false,
        http_status: None,
        retry_after_ms: None,
    }
}

/// Uploads an audio file via the Gemini Resumable Upload protocol using a streaming body and
/// waits until it reaches `ACTIVE`, returning both the file metadata and its cleanup guard.
pub async fn upload(
    provider: &Provider,
    path: &Path,
    mime: &str,
    display_name: &str,
    timeout: Duration,
) -> Result<(UploadedFile, RemoteFileGuard), UploadError> {
    upload_with_poll(
        provider,
        path,
        mime,
        display_name,
        timeout,
        Duration::from_millis(500),
        POLL_MAX_ATTEMPTS,
    )
    .await
}

async fn upload_with_poll(
    provider: &Provider,
    path: &Path,
    mime: &str,
    display_name: &str,
    timeout: Duration,
    initial_poll_delay: Duration,
    max_poll_attempts: usize,
) -> Result<(UploadedFile, RemoteFileGuard), UploadError> {
    let meta = tokio::fs::metadata(path)
        .await
        .map_err(|_| UploadError::Failed(files_error("Could not read the audio file.")))?;
    let total_len = meta.len();
    let init_url_str = upload_url_for(&provider.base_url, provider.allow_local_base)
        .map_err(UploadError::Failed)?;
    let init_url = reqwest::Url::parse(&init_url_str)
        .map_err(|_| UploadError::Failed(files_error("Invalid Google Gemini upload URL.")))?;
    let http = ai::gemini_client_for(&init_url_str, provider.allow_local_base)
        .await
        .map_err(UploadError::Failed)?;

    // Step 1: start resumable upload session.
    let start_res = http
        .post(init_url.clone())
        .header("x-goog-api-key", &provider.api_key)
        .header("X-Goog-Upload-Protocol", "resumable")
        .header("X-Goog-Upload-Command", "start")
        .header("X-Goog-Upload-Header-Content-Length", total_len.to_string())
        .header("X-Goog-Upload-Header-Content-Type", mime)
        .timeout(timeout)
        .json(&json!({ "file": { "display_name": display_name } }))
        .send()
        .await
        .map_err(|e| UploadError::Failed(ai::upstream_error(e)))?;

    if !start_res.status().is_success() {
        let err = ai::status_error_with_headers(start_res.status(), start_res.headers());
        if matches!(err.http_status, Some(404 | 405 | 501)) {
            return Err(UploadError::Unsupported);
        }
        return Err(UploadError::Failed(err));
    }

    let raw_session = start_res
        .headers()
        .get("x-goog-upload-url")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            UploadError::Failed(files_error(
                "Google Gemini did not return an upload session URL.",
            ))
        })?;
    let session_url = reqwest::Url::parse(raw_session)
        .or_else(|_| init_url.join(raw_session))
        .map_err(|_| {
            UploadError::Failed(files_error(
                "Google Gemini returned an invalid upload session URL.",
            ))
        })?;
    if !same_origin(&init_url, &session_url) {
        return Err(UploadError::Failed(files_error(
            "Google Gemini returned an upload session URL on an unexpected host.",
        )));
    }

    // Step 2: stream audio bytes and finalize without buffering the full file in RAM.
    let file_handle = tokio::fs::File::open(path)
        .await
        .map_err(|_| UploadError::Failed(files_error("Could not read the audio file.")))?;
    let stream_body =
        reqwest::Body::wrap_stream(ReaderStream::with_capacity(file_handle, 256 * 1024));

    let upload_res = http
        .post(session_url)
        .header("x-goog-api-key", &provider.api_key)
        .header("Content-Length", total_len.to_string())
        .header("X-Goog-Upload-Offset", "0")
        .header("X-Goog-Upload-Command", "upload, finalize")
        .header("Content-Type", mime)
        .timeout(timeout)
        .body(stream_body)
        .send()
        .await
        .map_err(|e| UploadError::Failed(ai::upstream_error(e)))?;

    if !upload_res.status().is_success() {
        return Err(UploadError::Failed(ai::status_error_with_headers(
            upload_res.status(),
            upload_res.headers(),
        )));
    }

    let value: Value = upload_res
        .json()
        .await
        .map_err(|e| UploadError::Failed(ai::upstream_error(e)))?;
    let file = value.get("file").unwrap_or(&value);
    let name = file["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            UploadError::Failed(files_error(
                "Google Gemini upload answer omitted the file name.",
            ))
        })?
        .to_owned();

    // Register cleanup immediately once a remote file name exists so every subsequent error,
    // missing URI, poll timeout, or future cancellation triggers deletion.
    let guard = RemoteFileGuard::new(provider.clone(), name.clone());

    let uri = match file["uri"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(uri) => uri.to_owned(),
        None => {
            guard.cleanup_in_background();
            return Err(UploadError::Failed(files_error(
                "Google Gemini upload answer omitted the file URI.",
            )));
        }
    };
    let mime_type = file["mimeType"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(mime)
        .to_owned();
    let state = file["state"].as_str().unwrap_or("ACTIVE");

    if state == "PROCESSING" {
        if let Err(err) = wait_until_active(
            provider,
            &name,
            timeout,
            initial_poll_delay,
            max_poll_attempts,
        )
        .await
        {
            guard.cleanup_in_background();
            return Err(UploadError::Failed(err));
        }
    } else if state == "FAILED" {
        guard.cleanup_in_background();
        return Err(UploadError::Failed(files_error(
            "Google Gemini failed to process the uploaded audio.",
        )));
    }

    Ok((
        UploadedFile {
            name,
            uri,
            mime_type,
        },
        guard,
    ))
}

async fn wait_until_active(
    provider: &Provider,
    name: &str,
    timeout: Duration,
    initial_delay: Duration,
    max_attempts: usize,
) -> Result<(), AiError> {
    let Some(url) = file_resource_url_for(&provider.base_url, name, provider.allow_local_base)?
    else {
        return Ok(());
    };
    let http = ai::gemini_client_for(&url, provider.allow_local_base).await?;
    let mut delay = initial_delay;
    for _ in 0..max_attempts {
        tokio::time::sleep(delay).await;
        let res = http
            .get(&url)
            .header("x-goog-api-key", &provider.api_key)
            .timeout(timeout.min(Duration::from_secs(30)))
            .send()
            .await
            .map_err(ai::upstream_error)?;
        if !res.status().is_success() {
            return Err(ai::status_error_with_headers(res.status(), res.headers()));
        }
        let body: Value = res.json().await.map_err(ai::upstream_error)?;
        let file = body.get("file").unwrap_or(&body);
        match file["state"].as_str().unwrap_or("ACTIVE") {
            "ACTIVE" => return Ok(()),
            "FAILED" => {
                return Err(files_error(
                    "Google Gemini failed to process the uploaded audio.",
                ));
            }
            _ => {
                delay = (delay * 2).min(Duration::from_secs(4));
            }
        }
    }
    Err(AiError {
        code: "AI_PROVIDER_API_ERROR",
        message: "The provider did not finish preparing the uploaded audio in time.".into(),
        retryable: true,
        http_status: None,
        retry_after_ms: None,
    })
}

/// Best-effort cleanup of a remote temporary Gemini file with bounded retries.
pub async fn delete_file_with_retries(provider: &Provider, name: &str) {
    let Ok(Some(url)) = file_resource_url_for(&provider.base_url, name, provider.allow_local_base)
    else {
        return;
    };
    let Ok(http) = ai::gemini_client_for(&url, provider.allow_local_base).await else {
        return;
    };
    let mut backoff = Duration::from_millis(200);
    for attempt in 1..=DELETE_MAX_ATTEMPTS {
        let res = http
            .delete(&url)
            .header("x-goog-api-key", &provider.api_key)
            .timeout(DELETE_TIMEOUT)
            .send()
            .await;
        match res {
            Ok(resp) if resp.status().is_success() || resp.status().as_u16() == 404 => return,
            Ok(resp)
                if attempt < DELETE_MAX_ATTEMPTS
                    && (resp.status().as_u16() == 429 || resp.status().is_server_error()) =>
            {
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 3).min(Duration::from_secs(2));
            }
            Ok(resp) => {
                tracing::warn!(
                    file = name,
                    status = resp.status().as_u16(),
                    attempt,
                    "could not delete temporary Gemini file"
                );
                return;
            }
            Err(e) if attempt < DELETE_MAX_ATTEMPTS => {
                tracing::warn!(
                    file = name,
                    error = %e,
                    attempt,
                    "temporary Gemini file delete attempt failed; retrying"
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 3).min(Duration::from_secs(2));
            }
            Err(e) => {
                tracing::warn!(
                    file = name,
                    error = %e,
                    attempt,
                    "could not delete temporary Gemini file"
                );
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        body::Bytes,
        extract::State,
        http::{HeaderMap, HeaderValue, StatusCode},
        response::IntoResponse,
        routing::{delete, get, post},
    };
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn derives_upload_and_resource_urls_and_rejects_invalid_base_urls() {
        assert_eq!(
            upload_url("").unwrap(),
            "https://generativelanguage.googleapis.com/upload/v1beta/files"
        );
        assert_eq!(
            upload_url("https://my-proxy.example.com/").unwrap(),
            "https://my-proxy.example.com/upload/v1beta/files"
        );
        assert_eq!(
            upload_url("https://my-proxy.example.com/custom/v1beta/").unwrap(),
            "https://my-proxy.example.com/custom/upload/v1beta/files"
        );
        assert_eq!(
            file_resource_url("https://my-proxy.example.com/custom/v1beta", "files/abc123")
                .unwrap()
                .as_deref(),
            Some("https://my-proxy.example.com/custom/v1beta/files/abc123")
        );
        assert_eq!(
            file_resource_url("https://my-proxy.example.com/v1beta", "../evil").unwrap(),
            None
        );
        assert_eq!(
            upload_url("not-a-valid-url").unwrap_err().code,
            "INVALID_PROVIDER_URL"
        );
        assert_eq!(
            upload_url("http://192.168.0.10/v1beta").unwrap_err().code,
            "INVALID_PROVIDER_URL"
        );
    }

    #[tokio::test]
    async fn resumable_upload_and_delete_follow_custom_base_url() {
        #[derive(Default)]
        struct Seen {
            started: bool,
            uploaded_len: usize,
            deleted_name: Option<String>,
        }
        let seen = Arc::new(Mutex::new(Seen::default()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let session_url = format!("http://{addr}/upload/v1beta/files?upload_id=u1");

        let s1 = Arc::clone(&seen);
        let session_for_start = session_url.clone();
        let start_or_upload = move |headers: HeaderMap, body: Bytes| {
            let seen = Arc::clone(&s1);
            let session_for_start = session_for_start.clone();
            async move {
                let cmd = headers
                    .get("x-goog-upload-command")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                if cmd == "start" {
                    seen.lock().unwrap().started = true;
                    let mut resp = (StatusCode::OK, "").into_response();
                    resp.headers_mut().insert(
                        "x-goog-upload-url",
                        HeaderValue::from_str(&session_for_start).unwrap(),
                    );
                    resp
                } else {
                    seen.lock().unwrap().uploaded_len = body.len();
                    axum::Json(json!({
                        "file": {
                            "name": "files/chunk-001",
                            "uri": format!("http://{addr}/v1beta/files/chunk-001"),
                            "mimeType": "audio/ogg",
                            "state": "ACTIVE"
                        }
                    }))
                    .into_response()
                }
            }
        };

        let s2 = Arc::clone(&seen);
        let del = move |State(seen): State<Arc<Mutex<Seen>>>,
                        axum::extract::Path(id): axum::extract::Path<String>| async move {
            seen.lock().unwrap().deleted_name = Some(format!("files/{id}"));
            StatusCode::OK
        };

        let app = Router::new()
            .route("/upload/v1beta/files", post(start_or_upload))
            .route("/v1beta/files/{id}", delete(del).with_state(s2));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("chunk.ogg");
        tokio::fs::write(&audio, vec![7u8; 1024]).await.unwrap();
        let provider = Provider {
            id: "g".into(),
            name: "Google Gemini".into(),
            base_url: format!("http://{addr}/v1beta"),
            api_key: "test-key".into(),
            allow_local_base: true,
            ..Default::default()
        };

        let (uploaded, guard) = upload(
            &provider,
            &audio,
            "audio/ogg",
            "chunk.ogg",
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(uploaded.name, "files/chunk-001");
        assert_eq!(
            uploaded.uri,
            format!("http://{addr}/v1beta/files/chunk-001")
        );
        assert_eq!(uploaded.mime_type, "audio/ogg");

        guard.cleanup().await;
        let snapshot = seen.lock().unwrap();
        assert!(snapshot.started);
        assert_eq!(snapshot.uploaded_len, 1024);
        assert_eq!(snapshot.deleted_name.as_deref(), Some("files/chunk-001"));
    }

    async fn wait_for_deletes(counter: &AtomicUsize, target: usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while counter.load(Ordering::SeqCst) < target {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {target} delete calls (got {})",
                counter.load(Ordering::SeqCst)
            );
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    #[tokio::test]
    async fn cleans_up_remote_file_on_missing_uri_poll_error_poll_timeout_cancel_and_delete_retry()
    {
        let delete_attempts = Arc::new(AtomicUsize::new(0));
        let deleted_ok = Arc::new(AtomicUsize::new(0));
        let mode = Arc::new(Mutex::new("missing_uri".to_owned()));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let session_url = format!("http://{addr}/upload/v1beta/files?upload_id=u2");

        let mode_up = Arc::clone(&mode);
        let session_for_start = session_url.clone();
        let upload_handler = move |headers: HeaderMap, _body: Bytes| {
            let mode = Arc::clone(&mode_up);
            let session_for_start = session_for_start.clone();
            async move {
                let cmd = headers
                    .get("x-goog-upload-command")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                if cmd == "start" {
                    let mut resp = (StatusCode::OK, "").into_response();
                    resp.headers_mut().insert(
                        "x-goog-upload-url",
                        HeaderValue::from_str(&session_for_start).unwrap(),
                    );
                    return resp;
                }
                let cur = mode.lock().unwrap().clone();
                match cur.as_str() {
                    "missing_uri" => axum::Json(json!({
                        "file": { "name": "files/no-uri", "mimeType": "audio/ogg", "state": "ACTIVE" }
                    }))
                    .into_response(),
                    "poll_404" | "poll_timeout" | "cancel_during_poll" => axum::Json(json!({
                        "file": {
                            "name": format!("files/{cur}"),
                            "uri": format!("http://{addr}/v1beta/files/{cur}"),
                            "mimeType": "audio/ogg",
                            "state": "PROCESSING"
                        }
                    }))
                    .into_response(),
                    _ => axum::Json(json!({
                        "file": {
                            "name": "files/retry-del",
                            "uri": format!("http://{addr}/v1beta/files/retry-del"),
                            "mimeType": "audio/ogg",
                            "state": "ACTIVE"
                        }
                    }))
                    .into_response(),
                }
            }
        };

        let mode_get = Arc::clone(&mode);
        let poll_handler = move || {
            let mode = Arc::clone(&mode_get);
            async move {
                let cur = mode.lock().unwrap().clone();
                match cur.as_str() {
                    "poll_404" => StatusCode::NOT_FOUND.into_response(),
                    "cancel_during_poll" => {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        axum::Json(json!({ "file": { "state": "PROCESSING" } })).into_response()
                    }
                    _ => axum::Json(json!({ "file": { "state": "PROCESSING" } })).into_response(),
                }
            }
        };

        let del_att = Arc::clone(&delete_attempts);
        let del_ok = Arc::clone(&deleted_ok);
        let del_handler = move |axum::extract::Path(id): axum::extract::Path<String>| {
            let del_att = Arc::clone(&del_att);
            let del_ok = Arc::clone(&del_ok);
            async move {
                let n = del_att.fetch_add(1, Ordering::SeqCst);
                // Fail the first delete attempt for `retry-del` with 503 to verify bounded retries.
                if id == "retry-del" && n == 4 {
                    return StatusCode::SERVICE_UNAVAILABLE;
                }
                del_ok.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            }
        };

        let app = Router::new()
            .route("/upload/v1beta/files", post(upload_handler))
            .route("/v1beta/files/{id}", get(poll_handler).delete(del_handler));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("chunk.ogg");
        tokio::fs::write(&audio, vec![5u8; 512]).await.unwrap();
        let provider = Provider {
            id: "g".into(),
            name: "Google Gemini".into(),
            base_url: format!("http://{addr}/v1beta"),
            api_key: "test-key".into(),
            allow_local_base: true,
            ..Default::default()
        };

        // 1. Missing URI triggers remote cleanup and returns Failed (not Unsupported).
        *mode.lock().unwrap() = "missing_uri".into();
        let err = upload_with_poll(
            &provider,
            &audio,
            "audio/ogg",
            "c.ogg",
            Duration::from_secs(5),
            Duration::from_millis(5),
            2,
        )
        .await
        .err()
        .unwrap();
        assert!(matches!(err, UploadError::Failed(_)));
        wait_for_deletes(&deleted_ok, 1).await;

        // 2. Post-upload polling 404 cleans up remote file and returns Failed (never Unsupported).
        *mode.lock().unwrap() = "poll_404".into();
        let err = upload_with_poll(
            &provider,
            &audio,
            "audio/ogg",
            "c.ogg",
            Duration::from_secs(5),
            Duration::from_millis(5),
            2,
        )
        .await
        .err()
        .unwrap();
        assert!(matches!(err, UploadError::Failed(e) if e.http_status == Some(404)));
        wait_for_deletes(&deleted_ok, 2).await;

        // 3. Polling timeout cleans up remote file.
        *mode.lock().unwrap() = "poll_timeout".into();
        let err = upload_with_poll(
            &provider,
            &audio,
            "audio/ogg",
            "c.ogg",
            Duration::from_secs(5),
            Duration::from_millis(5),
            2,
        )
        .await
        .err()
        .unwrap();
        assert!(matches!(err, UploadError::Failed(e) if e.retryable));
        wait_for_deletes(&deleted_ok, 3).await;

        // 4. Aborting/dropping the future mid-poll triggers Drop detached cleanup.
        *mode.lock().unwrap() = "cancel_during_poll".into();
        let p_clone = provider.clone();
        let a_clone = audio.clone();
        let task = tokio::spawn(async move {
            let _ = upload_with_poll(
                &p_clone,
                &a_clone,
                "audio/ogg",
                "c.ogg",
                Duration::from_secs(5),
                Duration::from_millis(5),
                2,
            )
            .await;
        });
        tokio::time::sleep(Duration::from_millis(60)).await;
        task.abort();
        let _ = task.await;
        wait_for_deletes(&deleted_ok, 4).await;

        // 5. Transient 503 on DELETE retries and succeeds.
        *mode.lock().unwrap() = "retry_del".into();
        let (_file, guard) = upload_with_poll(
            &provider,
            &audio,
            "audio/ogg",
            "c.ogg",
            Duration::from_secs(5),
            Duration::from_millis(5),
            2,
        )
        .await
        .unwrap();
        guard.cleanup().await;
        assert_eq!(deleted_ok.load(Ordering::SeqCst), 5);
        assert_eq!(delete_attempts.load(Ordering::SeqCst), 6);
    }

    #[tokio::test]
    async fn cleanup_completes_remote_delete_when_caller_cancelled_during_503_retry_backoff() {
        use axum::{Router, http::StatusCode, routing::delete};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let attempts = Arc::new(AtomicUsize::new(0));
        let succeeded = Arc::new(AtomicUsize::new(0));
        let first_503_sent = Arc::new(tokio::sync::Notify::new());

        let attempts_srv = Arc::clone(&attempts);
        let succeeded_srv = Arc::clone(&succeeded);
        let notify_srv = Arc::clone(&first_503_sent);
        let app = Router::new().route(
            "/v1beta/files/{id}",
            delete(move || {
                let attempts = Arc::clone(&attempts_srv);
                let succeeded = Arc::clone(&succeeded_srv);
                let notify = Arc::clone(&notify_srv);
                async move {
                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        notify.notify_one();
                        return StatusCode::SERVICE_UNAVAILABLE;
                    }
                    succeeded.fetch_add(1, Ordering::SeqCst);
                    StatusCode::OK
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let provider = Provider {
            id: "gem".into(),
            name: "Google Gemini".into(),
            base_url: format!("http://{addr}/v1beta"),
            api_key: "test-key".into(),
            allow_local_base: true,
            ..Default::default()
        };
        let guard = RemoteFileGuard::new(provider, "files/cancel-mid-retry".into());

        let caller = tokio::spawn(async move {
            guard.cleanup().await;
        });
        // Cancel the caller right after the first DELETE receives 503 while backoff is sleeping.
        first_503_sent.notified().await;
        caller.abort();
        let _ = caller.await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while succeeded.load(Ordering::SeqCst) < 1 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "detached cleanup task must complete second DELETE after caller abort; attempts={}",
                attempts.load(Ordering::SeqCst)
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(succeeded.load(Ordering::SeqCst), 1);
    }
}
