use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use reqwest::{Client, Url, header};
use serde_json::{Value, json};
use tokio_util::io::ReaderStream;

use crate::ai::scheduler::{self, Priority, Response};
use crate::ai::{self, AiError, Provider};

pub(super) struct Uploaded {
    cleanup: Option<(String, String)>,
    pub uri: String,
}

impl Uploaded {
    pub async fn delete(mut self) {
        if let Some((url, key)) = self.cleanup.clone() {
            delete(url, key).await;
            self.cleanup = None;
        }
    }
}

impl Drop for Uploaded {
    fn drop(&mut self) {
        if let Some((url, key)) = self.cleanup.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(scheduler::audio_attempt(false, delete(url, key)));
        }
    }
}

fn client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("HTTP client with fixed settings builds")
    })
}

async fn send(request: reqwest::RequestBuilder) -> Result<Response, AiError> {
    let response = scheduler::send(request, Priority::Background, 0).await?;
    if !response.status().is_success() {
        return Err(ai::status_error(response.status()));
    }
    Ok(response)
}

async fn delete(url: String, key: String) {
    if let Err(error) = send(
        client()
            .delete(url)
            .header("x-goog-api-key", key)
            .timeout(Duration::from_secs(15)),
    )
    .await
    {
        tracing::warn!(code = error.code, "Could not delete Gemini upload");
    }
}

fn malformed() -> AiError {
    AiError {
        code: "AI_MALFORMED_RESPONSE",
        message: "The Gemini Files API returned invalid upload information.".into(),
        retryable: false,
    }
}

fn endpoints(base: &str) -> Option<(Url, String)> {
    let mut url = Url::parse(base).ok()?;
    if url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    let path = url.path().trim_end_matches('/');
    let (prefix, version) = path.rsplit_once('/')?;
    let upload_path = if matches!(version, "v1beta" | "v1" | "v1alpha") {
        format!("{prefix}/upload/{version}/files")
    } else {
        format!("{path}/upload/v1beta/files")
    };
    let resource_root = format!("{}/", url.as_str().trim_end_matches('/'));
    url.set_path(&upload_path);
    Some((url, resource_root))
}

fn session_url(start: &Url, target: &str) -> Option<Url> {
    let target = start.join(target).ok()?;
    (start.origin() == target.origin()
        && target.username().is_empty()
        && target.password().is_none()
        && target.fragment().is_none())
    .then_some(target)
}

pub(super) async fn upload(
    provider: &Provider,
    path: &Path,
    size: u64,
    mime: &str,
    timeout: Duration,
) -> Result<Uploaded, AiError> {
    let base = ai::gemini_base(&provider.base_url).ok_or_else(malformed)?;
    let (start, resource_root) = endpoints(&base).ok_or_else(malformed)?;
    let file_name = format!("files/oah-{:032x}", rand::random::<u128>());
    let resource = format!("{resource_root}{file_name}");
    let key = &provider.api_key;
    let response = send(
        client()
            .post(start.clone())
            .header("x-goog-api-key", key)
            .header("x-goog-upload-protocol", "resumable")
            .header("x-goog-upload-command", "start")
            .header("x-goog-upload-header-content-length", size)
            .header("x-goog-upload-header-content-type", mime)
            .timeout(timeout)
            .json(&json!({"file":{"name":file_name,"displayName":"OpenAudioHub audio"}})),
    )
    .await?;
    let mut uploaded = Uploaded {
        cleanup: Some((resource.clone(), key.clone())),
        uri: String::new(),
    };
    let session = response
        .headers()
        .get("x-goog-upload-url")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| session_url(&start, v))
        .ok_or_else(malformed)?;
    drop(response);
    let stream = tokio::fs::File::open(path).await.map_err(|_| AiError {
        code: "AI_AUDIO_ERROR",
        message: "Could not read audio for Gemini upload.".into(),
        retryable: false,
    })?;
    let value: Value = send(
        client()
            .post(session)
            .header(header::CONTENT_LENGTH, size)
            .header("x-goog-upload-offset", "0")
            .header("x-goog-upload-command", "upload, finalize")
            .timeout(timeout)
            .body(reqwest::Body::wrap_stream(ReaderStream::new(stream))),
    )
    .await?
    .json()
    .await
    .map_err(|_| malformed())?;
    let mut file = value.get("file").cloned().ok_or_else(malformed)?;
    if file["name"].as_str() != Some(&file_name) {
        return Err(malformed());
    }
    let deadline = tokio::time::Instant::now() + timeout;
    while file["state"] == "PROCESSING" {
        file = tokio::time::timeout_at(deadline, async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            send(
                client()
                    .get(&resource)
                    .header("x-goog-api-key", key)
                    .timeout(timeout),
            )
            .await?
            .json()
            .await
            .map_err(|_| malformed())
        })
        .await
        .map_err(|_| AiError {
            code: "AI_PROVIDER_API_ERROR",
            message: "Gemini did not finish processing the audio upload in time.".into(),
            retryable: true,
        })??;
    }
    if file["state"] != "ACTIVE" {
        return Err(AiError {
            code: "AI_AUDIO_ERROR",
            message: "Gemini could not process the uploaded audio.".into(),
            retryable: false,
        });
    }
    uploaded.uri = file["uri"]
        .as_str()
        .filter(|uri| !uri.is_empty())
        .ok_or_else(malformed)?
        .to_owned();
    Ok(uploaded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_endpoints_keep_proxy_prefix_and_reject_foreign_upload_sessions() {
        let (start, resource) = endpoints("https://proxy.example/bridge/v1beta").unwrap();
        assert_eq!(
            start.as_str(),
            "https://proxy.example/bridge/upload/v1beta/files"
        );
        assert_eq!(resource, "https://proxy.example/bridge/v1beta/");
        assert!(session_url(&start, "/bridge/upload/session?id=1").is_some());
        assert!(session_url(&start, "https://outside.example/upload").is_none());
    }
}
