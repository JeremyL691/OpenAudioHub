//! Sends one audio file to a provider and parses the answer (spec/transcription.md:
//! whisper style, diarized output, chat style, and size handling).

use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::future::BoxFuture;
use reqwest::multipart::{Form, Part};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio_util::io::ReaderStream;

use super::diarize::{self, Speakers};
use super::{Options, Segment, Transcript, gemini_files, profiles};
use crate::AppState;
use crate::ai::{self, AiError, ChatOptions, Provider};
use crate::config;
use crate::ids;
use crate::routes::recordings::media;

/// Hard upload limit of the whisper style: 25 MiB.
const MAX_UPLOAD_BYTES: u64 = 26_214_400;
const DEFAULT_MAX_BYTES: u64 = 25_165_824;
const MIN_BITRATE_KBPS: u64 = 6;
/// Longest part sent to a diarizing model, in seconds.
const PART_SECONDS: f64 = 1199.0;
const CHAT_BUDGET: u32 = 16_384;
/// Maximum raw audio bytes for Gemini base64 `inlineData` so the encoded JSON body stays under 20 MiB.
const GEMINI_INLINE_MAX_RAW_BYTES: u64 = 14 * 1024 * 1024;
/// Multipart uploads larger than 8 MiB stream from disk instead of buffering the full file in RAM.
const STREAM_UPLOAD_THRESHOLD_BYTES: u64 = 8 * 1024 * 1024;
const ELEVEN_MAX_BYTES: u64 = 128 * 1024 * 1024;
const ELEVEN_MAX_RESPONSE: usize = 32 * 1024 * 1024;

/// Error code returned when a pre-flight gate aborts a send before any business HTTP call.
pub const PREFLIGHT_ABORTED: &str = "PREFLIGHT_ABORTED";
/// Error code returned when a pre-flight gate detects an active provider cooldown before sending.
pub const PREFLIGHT_COOLDOWN: &str = "PREFLIGHT_COOLDOWN";

/// Decision from an outbound pre-flight gate evaluated immediately before a business HTTP send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateDecision {
    Proceed,
    Aborted,
    CoolingDown,
}

/// Async pre-flight gate evaluated before each outbound transcription business HTTP request
/// (including between Gemini Files upload completion and inference). Remote cleanup `DELETE`
/// requests bypass this gate so temporary remote files are always removed.
pub trait SendGate: Send + Sync {
    fn before_send(&self) -> BoxFuture<'_, GateDecision>;
}

async fn check_gate(gate: Option<&dyn SendGate>) -> Result<(), AiError> {
    let Some(gate) = gate else {
        return Ok(());
    };
    match gate.before_send().await {
        GateDecision::Proceed => Ok(()),
        GateDecision::Aborted => Err(AiError {
            code: PREFLIGHT_ABORTED,
            message: "Request cancelled before send.".into(),
            retryable: false,
            http_status: None,
            retry_after_ms: None,
        }),
        GateDecision::CoolingDown => Err(AiError {
            code: PREFLIGHT_COOLDOWN,
            message: "Provider cooldown is active.".into(),
            retryable: true,
            http_status: None,
            retry_after_ms: None,
        }),
    }
}

/// Sends one audio file to the provider and parses the answer.
pub async fn transcribe_file(
    state: &AppState,
    provider: &Provider,
    path: &Path,
    options: &Options,
) -> Result<Transcript, AiError> {
    transcribe_file_with_gate(state, provider, path, options, None).await
}

/// Sends one audio file to the provider, checking `gate` right before every outbound business
/// HTTP request (never blocking remote cleanup `DELETE` calls).
pub async fn transcribe_file_with_gate(
    state: &AppState,
    provider: &Provider,
    path: &Path,
    options: &Options,
    gate: Option<&dyn SendGate>,
) -> Result<Transcript, AiError> {
    transcribe_file_with_limit(state, provider, path, options, None, gate).await
}

async fn transcribe_file_with_limit(
    state: &AppState,
    provider: &Provider,
    path: &Path,
    options: &Options,
    max_bytes: Option<u64>,
    gate: Option<&dyn SendGate>,
) -> Result<Transcript, AiError> {
    ai::validate_runtime_provider(provider)?;
    let timeout = Duration::from_millis(
        config::number("WHISPER_REQUEST_TIMEOUT_MS", 3_600_000, 1, u64::MAX).unwrap_or(3_600_000),
    );
    let work = Workdir::new(state)
        .await
        .map_err(|_| failed("Could not create a work folder."))?;
    if provider.name == "Google Gemini" {
        gemini_style(state, provider, path, options, timeout, &work, gate).await
    } else if provider.name == "ElevenLabs" {
        eleven_style(provider, path, options, timeout, gate).await
    } else if provider.preset().is_some_and(|p| p.chat_transcription) {
        chat_style(state, provider, path, options, timeout, &work, gate).await
    } else if provider.name == "Ollama" {
        whisper_style(
            provider, path, options, timeout, &work, state, max_bytes, gate,
        )
        .await
    } else if options.model.contains("diarize") && options.diarize {
        diarized_style(state, provider, path, options, timeout, &work, gate).await
    } else {
        whisper_style(
            provider, path, options, timeout, &work, state, max_bytes, gate,
        )
        .await
    }
}

enum GeminiAudio<'a> {
    Inline { data: &'a str, mime: &'a str },
    FileUri { uri: &'a str, mime: &'a str },
}

async fn prepare_gemini_inline(
    state: &AppState,
    path: &Path,
    mime: &'static str,
    size: u64,
    work: &Workdir,
) -> Result<(String, &'static str), AiError> {
    let (send_path, fallback_mime) = if size > GEMINI_INLINE_MAX_RAW_BYTES {
        let Some(compressed) = gemini_compress(state, path, work).await else {
            return Err(failed(
                "Audio exceeds Google Gemini's 20 MB inline request limit after base64 encoding.",
            ));
        };
        (compressed, "audio/ogg")
    } else {
        (path.to_path_buf(), mime)
    };
    let bytes = tokio::fs::read(&send_path)
        .await
        .map_err(|_| failed("Could not read the audio file."))?;
    Ok((base64(&bytes), fallback_mime))
}

async fn gemini_style(
    state: &AppState,
    provider: &Provider,
    path: &Path,
    options: &Options,
    timeout: Duration,
    work: &Workdir,
    gate: Option<&dyn SendGate>,
) -> Result<Transcript, AiError> {
    ai::gemini_base_url(&provider.base_url, provider.allow_local_base)?;
    let model = if options.model.is_empty() {
        "gemini-2.5-flash"
    } else {
        &options.model
    };
    let mime = match mime_for(path) {
        "application/octet-stream" => {
            return Err(failed("Google Gemini does not support this audio type."));
        }
        "audio/mpeg" => "audio/mp3",
        m => m,
    };
    let size = file_size(path).await?;
    let profile = profiles::resolve(provider, model);

    let mut uploaded: Option<(gemini_files::UploadedFile, gemini_files::RemoteFileGuard)> = None;
    let mut inline_encoded = String::new();
    let mut inline_mime = mime;

    let prefer_files = profile.use_files_api && size > gemini_files::FILES_API_THRESHOLD_BYTES;
    if prefer_files {
        check_gate(gate).await?;
        let display = upload_name(&options.filename, path);
        match gemini_files::upload(provider, path, mime, &display, timeout).await {
            Ok((file, guard)) => {
                uploaded = Some((file, guard));
            }
            Err(gemini_files::UploadError::Unsupported) => {
                // Only fall back to inlineData when the initial upload endpoint itself is unsupported.
                let (encoded, chosen_mime) =
                    prepare_gemini_inline(state, path, mime, size, work).await?;
                inline_encoded = encoded;
                inline_mime = chosen_mime;
            }
            Err(gemini_files::UploadError::Failed(e)) => return Err(e),
        }
    } else {
        let (encoded, chosen_mime) = prepare_gemini_inline(state, path, mime, size, work).await?;
        inline_encoded = encoded;
        inline_mime = chosen_mime;
    }

    let result = match check_gate(gate).await {
        Err(e) => Err(e),
        Ok(()) => {
            let audio = match &uploaded {
                Some((file, _)) => GeminiAudio::FileUri {
                    uri: &file.uri,
                    mime: &file.mime_type,
                },
                None => GeminiAudio::Inline {
                    data: &inline_encoded,
                    mime: inline_mime,
                },
            };

            if model.contains("transcribe")
                || model.starts_with("gemini-3")
                || model.starts_with("gemini-4")
            {
                match gemini_interactions(provider, model, &audio, options, timeout).await {
                    Ok(transcript) => Ok(transcript),
                    Err(e) if !model.contains("transcribe") && e.http_status == Some(404) => {
                        match check_gate(gate).await {
                            Ok(()) => {
                                gemini_generate_content(provider, model, &audio, options, timeout)
                                    .await
                            }
                            Err(gate_err) => Err(gate_err),
                        }
                    }
                    Err(e) => Err(e),
                }
            } else {
                gemini_generate_content(provider, model, &audio, options, timeout).await
            }
        }
    };

    if let Some((_, guard)) = uploaded {
        if result.is_ok() {
            guard.cleanup().await;
        } else {
            // Return fatal/429/preflight errors immediately while DELETE runs unblocked in background.
            guard.cleanup_in_background();
        }
    }
    result
}

async fn gemini_generate_content(
    provider: &Provider,
    model: &str,
    audio: &GeminiAudio<'_>,
    options: &Options,
    timeout: Duration,
) -> Result<Transcript, AiError> {
    let mut prompt = String::from(
        "Transcribe the attached audio verbatim. Output only the transcript text. If there is no speech, output nothing.",
    );
    if let Some(language) = &options.language {
        prompt.push_str(&format!(" The audio language is {language}."));
    }
    let audio_part = match audio {
        GeminiAudio::Inline { data, mime } => {
            json!({ "inlineData": { "mimeType": mime, "data": data } })
        }
        GeminiAudio::FileUri { uri, mime } => {
            json!({ "fileData": { "mimeType": mime, "fileUri": uri } })
        }
    };
    let body = json!({ "contents": [{ "parts": [{ "text": prompt }, audio_part] }] });
    let endpoint = ai::gemini_endpoint_for(
        &provider.base_url,
        model,
        "generateContent",
        provider.allow_local_base,
    )?;
    let http = ai::gemini_client_for(&endpoint, provider.allow_local_base).await?;
    let resp = http
        .post(&endpoint)
        .header("x-goog-api-key", &provider.api_key)
        .timeout(timeout)
        .json(&body)
        .send()
        .await
        .map_err(ai::upstream_error)?;
    if !resp.status().is_success() {
        let status = resp.status();
        let headers = resp.headers().clone();
        let err_body = ai::read_error_body(resp).await;
        return Err(ai::status_error_with_response(
            status,
            &headers,
            err_body.as_deref(),
            &provider.api_key,
        ));
    }
    let value: Value = resp.json().await.map_err(ai::upstream_error)?;
    let raw_text = value["candidates"][0]["content"]["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|part| part.get("thought").and_then(Value::as_bool) != Some(true))
        .filter_map(|part| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("")
        .trim()
        .to_owned();
    let text = if matches!(
        raw_text.as_str(),
        "(Silence)" | "[Silence]" | "(silence)" | "[silence]"
    ) {
        String::new()
    } else {
        raw_text
    };
    Ok(Transcript {
        text,
        language: options.language.clone(),
        segments: Vec::new(),
    })
}

fn normalize_gemini_language(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        return None;
    }
    let normalized = trimmed.replace('_', "-");
    let mut parts = normalized.split('-');
    let primary = parts.next()?;
    if !matches!(primary.len(), 2 | 3) || !primary.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    let mut out = vec![primary.to_ascii_lowercase()];
    for part in parts {
        if part.is_empty() || part.len() > 8 || !part.chars().all(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        out.push(part.to_owned());
    }
    Some(out.join("-"))
}

async fn gemini_interactions(
    provider: &Provider,
    model: &str,
    audio: &GeminiAudio<'_>,
    options: &Options,
    timeout: Duration,
) -> Result<Transcript, AiError> {
    let model_id = if model.contains("transcribe") && !model.starts_with("models/") {
        format!("models/{model}")
    } else {
        model.to_owned()
    };
    let audio_input = match audio {
        GeminiAudio::Inline { data, mime } => json!({
            "type": "audio",
            "data": data,
            "mime_type": mime
        }),
        GeminiAudio::FileUri { uri, mime } => json!({
            "type": "audio",
            "uri": uri,
            "mime_type": mime
        }),
    };
    let body = if model.contains("transcribe") {
        let lang_codes: Vec<String> = options
            .language
            .as_deref()
            .and_then(normalize_gemini_language)
            .into_iter()
            .collect();
        let mode = if options.diarize {
            json!({
                "type": "verbatim",
                "diarization_mode": "speaker",
                "timestamp_granularities": ["word"]
            })
        } else {
            json!({
                "type": "verbatim",
                "timestamp_granularities": ["word"]
            })
        };
        let mut transcription_config = json!({ "mode": mode });
        if !lang_codes.is_empty() {
            transcription_config["language_codes"] = json!(lang_codes);
        }
        json!({
            "model": model_id,
            "store": false,
            "input": [audio_input],
            "generation_config": {
                "transcription_config": transcription_config
            }
        })
    } else {
        let mut prompt = String::from(
            "Transcribe the attached audio verbatim. Output only the transcript text.",
        );
        if let Some(language) = &options.language {
            prompt.push_str(&format!(" The audio language is {language}."));
        }
        json!({
            "model": model_id,
            "store": false,
            "input": [
                { "type": "text", "text": prompt },
                audio_input
            ]
        })
    };

    let endpoint = ai::gemini_interactions_endpoint(&provider.base_url, provider.allow_local_base)?;
    let http = ai::gemini_client_for(&endpoint, provider.allow_local_base).await?;
    let res = http
        .post(&endpoint)
        .header("x-goog-api-key", &provider.api_key)
        .header("Api-Revision", "2026-05-20")
        .timeout(timeout)
        .json(&body)
        .send()
        .await
        .map_err(ai::upstream_error)?;

    if res.status().is_success() {
        let value: Value = res.json().await.map_err(ai::upstream_error)?;
        return parse_gemini_interaction(&value, options);
    }
    let status = res.status();
    let headers = res.headers().clone();
    let err_body = ai::read_error_body(res).await;
    Err(ai::status_error_with_response(
        status,
        &headers,
        err_body.as_deref(),
        &provider.api_key,
    ))
}

fn annotation_speaker(ann: &Value) -> Option<String> {
    let field = ann.get("speaker").or_else(|| ann.get("speaker_label"))?;
    if let Some(s) = field.as_str() {
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    } else if let Some(n) = field.as_i64() {
        Some(n.to_string())
    } else {
        field.as_u64().map(|n| n.to_string())
    }
}

fn parse_gemini_interaction(value: &Value, options: &Options) -> Result<Transcript, AiError> {
    let mut text_parts: Vec<String> = Vec::new();
    let mut segments: Vec<Segment> = Vec::new();
    let mut speakers = Speakers::default();
    let mut prev_start = 0.0f64;

    if let Some(steps) = value["steps"].as_array() {
        for step in steps {
            if let Some(contents) = step["content"].as_array() {
                for item in contents {
                    if let Some(t) = item["text"].as_str()
                        && !t.trim().is_empty()
                    {
                        text_parts.push(t.trim().to_owned());
                    }
                    if let Some(annotations) = item["annotations"].as_array() {
                        for ann in annotations {
                            if ann["type"].as_str() == Some("word_info")
                                && let Some(word) = ann["text"].as_str()
                                && !word.trim().is_empty()
                            {
                                let raw_start = parse_sec_offset(ann["start_offset"].as_str())
                                    .unwrap_or(prev_start);
                                let start = raw_start.max(prev_start);
                                let raw_end = parse_sec_offset(ann["end_offset"].as_str())
                                    .unwrap_or(start + 0.01);
                                let end = raw_end.max(start + 0.01);
                                prev_start = start;
                                let speaker = if options.diarize {
                                    annotation_speaker(ann).map(|s| speakers.label(&s))
                                } else {
                                    None
                                };
                                segments.push(Segment {
                                    start,
                                    end,
                                    text: word.to_owned(),
                                    speaker,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    if text_parts.is_empty()
        && let Some(out) = value["output_text"].as_str()
        && !out.trim().is_empty()
    {
        text_parts.push(out.trim().to_owned());
    }

    let has_speakers = options.diarize && segments.iter().any(|s| s.speaker.is_some());
    let text = if has_speakers {
        let mut lines: Vec<(String, String)> = Vec::new();
        for seg in &segments {
            let label = seg
                .speaker
                .clone()
                .or_else(|| lines.last().map(|(s, _)| s.clone()))
                .unwrap_or_else(|| UNKNOWN_SPEAKER.to_owned());
            let token = seg.text.trim();
            if token.is_empty() {
                continue;
            }
            if let Some((_, body)) = lines.last_mut().filter(|(s, _)| *s == label) {
                if !body.is_empty() && !token.starts_with(['.', ',', '!', '?', ':', ';', '\'']) {
                    body.push(' ');
                }
                body.push_str(token);
            } else {
                lines.push((label, token.to_owned()));
            }
        }
        lines
            .into_iter()
            .map(|(label, body)| format!("{label}: {body}"))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        text_parts.join("\n").trim().to_owned()
    };
    Ok(Transcript {
        text,
        language: options.language.clone(),
        segments,
    })
}

fn parse_sec_offset(raw: Option<&str>) -> Option<f64> {
    let s = raw?.trim().trim_end_matches('s');
    s.parse::<f64>().ok()
}

async fn eleven_style(
    provider: &Provider,
    path: &Path,
    options: &Options,
    timeout: Duration,
    gate: Option<&dyn SendGate>,
) -> Result<Transcript, AiError> {
    let size = file_size(path).await?;
    if size > ELEVEN_MAX_BYTES {
        return Err(AiError {
            code: "FILE_TOO_LARGE",
            message: "The audio file exceeds ElevenLabs' 128 MB limit.".into(),
            retryable: false,
            http_status: None,
            retry_after_ms: None,
        });
    }
    let language = options
        .language
        .as_deref()
        .map(normalize_language)
        .transpose()?;
    let speaker_count = if options.diarize {
        options.speaker_count
    } else {
        None
    };
    if speaker_count.is_some_and(|n| !(1..=32).contains(&n)) {
        return Err(failed("Speaker count must be between 1 and 32."));
    }
    let filename = upload_name(&options.filename, path);
    let max_internal_retries = if options.managed_retries { 0 } else { 2 };
    let mut attempt = 0;
    loop {
        let file_part = audio_file_part(path, size, &filename, mime_for(path)).await?;
        let mut form = Form::new()
            .part("file", file_part)
            .text(
                "model_id",
                if options.model.is_empty() {
                    "scribe_v2".into()
                } else {
                    options.model.clone()
                },
            )
            .text("timestamps_granularity", "word")
            .text("tag_audio_events", "false")
            .text("diarize", options.diarize.to_string());
        if let Some(language) = &language {
            form = form.text("language_code", language.clone());
        }
        if let Some(n) = speaker_count {
            form = form.text("num_speakers", n.to_string());
        }
        check_gate(gate).await?;
        let response = ai::no_redirect_client()
            .post(format!("{}/speech-to-text", provider.base_url))
            .header("xi-api-key", &provider.api_key)
            .timeout(timeout)
            .multipart(form)
            .send()
            .await;
        let response = match response {
            Ok(r) if r.status().is_success() => r,
            Ok(r)
                if attempt < max_internal_retries
                    && matches!(r.status().as_u16(), 429 | 500 | 502 | 503 | 504 | 524) =>
            {
                let err = ai::status_error_with_headers(r.status(), r.headers());
                attempt += 1;
                let wait = err
                    .retry_after_ms
                    .map(Duration::from_millis)
                    .unwrap_or_else(|| Duration::from_secs(1 << (attempt - 1)))
                    .min(Duration::from_secs(10));
                tokio::time::sleep(wait).await;
                continue;
            }
            Ok(r) => {
                let status = r.status();
                let headers = r.headers().clone();
                let err_body = ai::read_error_body(r).await;
                return Err(ai::status_error_with_response(
                    status,
                    &headers,
                    err_body.as_deref(),
                    &provider.api_key,
                ));
            }
            Err(_) if attempt < max_internal_retries => {
                attempt += 1;
                tokio::time::sleep(Duration::from_secs(1 << (attempt - 1))).await;
                continue;
            }
            Err(e) => return Err(ai::upstream_error(e)),
        };
        if response
            .content_length()
            .is_some_and(|n| n > ELEVEN_MAX_RESPONSE as u64)
        {
            return Err(failed("ElevenLabs returned a response that was too large."));
        }
        let mut response = response;
        let mut raw = Vec::new();
        loop {
            let chunk = response.chunk().await.map_err(ai::upstream_error)?;
            let Some(chunk) = chunk else {
                break;
            };
            if raw.len().saturating_add(chunk.len()) > ELEVEN_MAX_RESPONSE {
                return Err(failed("ElevenLabs returned a response that was too large."));
            }
            raw.extend_from_slice(&chunk);
        }
        let value: Value = serde_json::from_slice(&raw)
            .map_err(|_| failed("ElevenLabs returned an unreadable reply."))?;
        let (text, segments) = eleven_transcript(&value, options.diarize);
        if text.trim().is_empty() {
            return Err(AiError {
                code: "AI_EMPTY_RESPONSE",
                message: "The provider returned an empty answer.".into(),
                retryable: false,
                http_status: None,
                retry_after_ms: None,
            });
        }
        let detected = value["language_code"]
            .as_str()
            .and_then(|s| normalize_language(s).ok());
        return Ok(Transcript {
            text,
            language: detected,
            segments,
        });
    }
}

/// Normalizes a language tag to a lowercase ISO-639-1/3 primary subtag (for example `en-US` -> `en`).
fn normalize_language(value: &str) -> Result<String, AiError> {
    let trimmed = value.trim();
    let parts: Vec<&str> = trimmed.split(['-', '_']).collect();
    let primary = parts.first().copied().unwrap_or_default();
    let valid = !trimmed.is_empty()
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.len() <= 8 && p.chars().all(|c| c.is_ascii_alphanumeric()))
        && matches!(primary.len(), 2 | 3)
        && primary.chars().all(|c| c.is_ascii_alphabetic());
    if valid {
        Ok(primary.to_ascii_lowercase())
    } else {
        Err(failed(
            "Language must be a valid two- or three-letter language code.",
        ))
    }
}

/// A word's start, end and text. None when any of them is missing or of the wrong type.
fn timed_word(word: &Value) -> Option<(f64, f64, &str)> {
    Some((
        word["start"].as_f64()?,
        word["end"].as_f64()?,
        word["text"].as_str()?,
    ))
}

/// Speaker label for words that have no speaker and no earlier segment to join.
const UNKNOWN_SPEAKER: &str = "Unknown speaker";

fn eleven_transcript(value: &Value, diarize: bool) -> (String, Vec<Segment>) {
    let words = value["words"].as_array().cloned().unwrap_or_default();
    let timed: Vec<Segment> = words
        .iter()
        .filter_map(|w| {
            let (start, end, text) = timed_word(w)?;
            let speaker = w["speaker_id"].as_str().map(str::to_owned);
            Some(Segment {
                start,
                end,
                text: text.to_owned(),
                speaker,
            })
        })
        .collect();
    if diarize && !timed.is_empty() {
        let mut labels = Speakers::default();
        let mut out = Vec::<Segment>::new();
        // Each word is read on its own, so a malformed word cannot shift the words after it.
        for word in &words {
            let Some((start, end, token)) = timed_word(word) else {
                continue;
            };
            let label = match word["speaker_id"].as_str() {
                Some(raw) => labels.label(raw),
                // A word without a speaker continues the speaker before it.
                None => out
                    .last()
                    .and_then(|last| last.speaker.clone())
                    .unwrap_or_else(|| UNKNOWN_SPEAKER.to_owned()),
            };
            if let Some(last) = out
                .last_mut()
                .filter(|last| last.speaker.as_deref() == Some(label.as_str()))
            {
                last.text.push_str(token);
                last.end = end;
            } else {
                out.push(Segment {
                    start,
                    end,
                    text: token.to_owned(),
                    speaker: Some(label),
                });
            }
        }
        let text = out
            .iter()
            .map(|s| {
                format!(
                    "{}: {}",
                    s.speaker.as_deref().unwrap_or("Speaker"),
                    s.text.trim()
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        return (text, out);
    }
    (
        value["text"].as_str().unwrap_or_default().trim().to_owned(),
        timed,
    )
}

fn failed(message: &str) -> AiError {
    AiError {
        code: "TRANSCRIPTION_FAILED",
        message: message.to_owned(),
        retryable: false,
        http_status: None,
        retry_after_ms: None,
    }
}

/// Scratch folder for converted audio. Removed when dropped.
struct Workdir(PathBuf);

impl Workdir {
    async fn new(state: &AppState) -> std::io::Result<Self> {
        let dir = state
            .config
            .storage_root
            .join(".transcribe")
            .join(ids::new_id());
        tokio::fs::create_dir_all(&dir).await?;
        Ok(Self(dir))
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Workdir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[allow(clippy::too_many_arguments)]
async fn whisper_style(
    provider: &Provider,
    path: &Path,
    options: &Options,
    timeout: Duration,
    work: &Workdir,
    state: &AppState,
    max_bytes: Option<u64>,
    gate: Option<&dyn SendGate>,
) -> Result<Transcript, AiError> {
    let (upload, mime) =
        upload_copy_with_limit(state, provider, &options.model, path, work, max_bytes).await?;
    let lower_model = options.model.to_ascii_lowercase();
    let format = if lower_model.starts_with("gpt-4o") || lower_model.contains("voxtral") {
        "json"
    } else {
        "verbose_json"
    };
    let mut fields = vec![
        ("model", options.model.clone()),
        ("response_format", format.to_owned()),
    ];
    if lower_model.contains("diarize") {
        let needs_chunking = media::probe(&state.config.ffprobe, &upload)
            .await
            .is_none_or(|p| p.duration_ms > 30_000);
        if needs_chunking {
            fields.push(("chunking_strategy", "auto".to_owned()));
        }
    }
    if let Some(language) = &options.language {
        fields.push(("language", language.clone()));
    }
    let name = upload_name(&options.filename, &upload);
    let reply = post_form(
        provider,
        "/audio/transcriptions",
        file_form(&upload, &name, mime, fields).await?,
        timeout,
        gate,
    )
    .await?;
    let mut transcript = whisper_transcript(&reply, format == "verbose_json");
    if lower_model.contains("sensevoice") {
        transcript.text = strip_sensevoice_tags(&transcript.text);
        for seg in &mut transcript.segments {
            seg.text = strip_sensevoice_tags(&seg.text);
        }
    }
    Ok(transcript)
}

/// Removes SenseVoice inline metadata tags such as `<|zh|><|NEUTRAL|><|Speech|><|woitn|>`.
fn strip_sensevoice_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("<|") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find("|>") {
            let tag = &after[..end];
            if !tag.is_empty()
                && tag.len() <= 32
                && tag
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '/' | ' '))
            {
                rest = &after[end + 2..];
                continue;
            }
        }
        out.push_str("<|");
        rest = after;
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Reads a whisper style answer. Timings come from `segments`, which only verbose_json carries.
/// Filters obvious Whisper silence hallucinations using segment confidence metrics and loop checks.
fn whisper_transcript(reply: &Value, verbose: bool) -> Transcript {
    if !verbose {
        return Transcript {
            text: reply["text"].as_str().unwrap_or_default().trim().to_owned(),
            language: None,
            segments: Vec::new(),
        };
    }
    let language = reply["language"].as_str().map(str::to_owned);
    let Some(items) = reply["segments"].as_array() else {
        return Transcript {
            text: reply["text"].as_str().unwrap_or_default().trim().to_owned(),
            language,
            segments: Vec::new(),
        };
    };
    let (segments, dropped) = filter_whisper_segments(items);
    let text = if dropped == 0 {
        reply["text"].as_str().unwrap_or_default().trim().to_owned()
    } else {
        segments
            .iter()
            .map(|s| s.text.trim())
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    };
    Transcript {
        text,
        language,
        segments,
    }
}

fn filter_whisper_segments(items: &[Value]) -> (Vec<Segment>, usize) {
    let mut kept: Vec<Segment> = Vec::with_capacity(items.len());
    let mut dropped = 0usize;
    let mut last_norm = String::new();
    let mut repeat_run = 0usize;

    for s in items {
        let text = s["text"].as_str().unwrap_or_default();
        if is_whisper_hallucination_segment(s, text) {
            dropped += 1;
            continue;
        }
        let no_speech = s["no_speech_prob"].as_f64();
        let avg_logprob = s["avg_logprob"].as_f64();
        let norm = normalize_hallucination_text(text);
        if !norm.is_empty() && norm == last_norm && norm.split_whitespace().count() <= 8 {
            repeat_run += 1;
            // Missing confidence metrics are never treated as low confidence.
            let low_conf =
                no_speech.is_some_and(|p| p > 0.5) || avg_logprob.is_some_and(|lp| lp < -0.8);
            if repeat_run >= 4 && low_conf {
                dropped += 1;
                continue;
            }
        } else {
            last_norm = norm;
            repeat_run = 1;
        }
        kept.push(Segment {
            start: s["start"].as_f64().unwrap_or(0.0),
            end: s["end"].as_f64().unwrap_or(0.0),
            text: text.to_owned(),
            speaker: s["speaker"].as_str().map(str::to_owned),
        });
    }
    (kept, dropped)
}

fn is_whisper_hallucination_segment(seg: &Value, text: &str) -> bool {
    let no_speech = seg["no_speech_prob"].as_f64();
    let avg_logprob = seg["avg_logprob"].as_f64();
    let compression = seg["compression_ratio"].as_f64();

    if no_speech.is_some_and(|p| p > 0.95) && avg_logprob.is_none_or(|lp| lp < -0.5) {
        return true;
    }
    if no_speech.is_some_and(|p| p > 0.85) && avg_logprob.is_some_and(|lp| lp < -1.0) {
        return true;
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Whole-segment deletion requires explicit silence or low-confidence evidence; absent metrics
    // or high-confidence speech are never discarded.
    let low_confidence =
        no_speech.is_some_and(|p| p > 0.5) || avg_logprob.is_some_and(|lp| lp < -0.8);
    if !low_confidence {
        return false;
    }
    if compression.is_some_and(|cr| cr > 2.6) {
        return true;
    }
    if is_pure_repetitive_loop(trimmed) {
        return true;
    }
    is_known_hallucination_phrase(trimmed)
}

fn normalize_hallucination_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_space = true;
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    out.trim().to_owned()
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF
    )
}

/// Returns true only when the entire segment consists exclusively of repetitions of one phrase
/// (zero unique non-repeated tokens), so segments containing any distinct substantive word are
/// preserved.
fn is_pure_repetitive_loop(text: &str) -> bool {
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if is_cjk_char(ch) {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
            tokens.push(ch.to_lowercase().to_string());
        } else if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    let n = tokens.len();
    if n < 4 {
        return false;
    }
    for phrase_len in 1..=6.min(n / 4) {
        if !n.is_multiple_of(phrase_len) {
            continue;
        }
        let reps = n / phrase_len;
        let min_reps = if phrase_len == 1 { 5 } else { 4 };
        if reps < min_reps {
            continue;
        }
        let pat = &tokens[..phrase_len];
        if tokens.chunks_exact(phrase_len).all(|chunk| chunk == pat) {
            return true;
        }
    }
    false
}

fn is_known_hallucination_phrase(text: &str) -> bool {
    let norm = normalize_hallucination_text(text);
    if norm.is_empty() {
        return false;
    }
    const SUBTITLE_WATERMARKS: &[&str] = &[
        "subtitles by the amara org community",
        "mbc 뉴스",
        "请不吝点赞 订阅 转发 打赏支持明镜与点点栏目",
        "请不吝点赞订阅转发打赏支持明镜与点点栏目",
        "由 amara org 社群提供的字幕",
        "由amara org社群提供的字幕",
    ];
    let norm_chars = norm.chars().filter(|c| !c.is_whitespace()).count();
    if SUBTITLE_WATERMARKS.iter().any(|p| {
        norm == *p
            || (norm.contains(p) && {
                let p_chars = p.chars().filter(|c| !c.is_whitespace()).count();
                p_chars * 100 >= norm_chars.max(1) * 85
            })
    }) {
        return true;
    }
    const OUTRO_BOILERPLATE: &[&str] = &[
        "thank you for watching",
        "thanks for watching",
        "please subscribe",
        "subscribe to my channel",
        "like and subscribe",
        "感谢观看",
        "谢谢观看",
        "谢谢收看",
        "感谢收看",
        "ご視聴ありがとうございました",
    ];
    OUTRO_BOILERPLATE.contains(&norm.as_str())
}

#[cfg(test)]
async fn upload_copy(
    state: &AppState,
    provider: &Provider,
    model: &str,
    path: &Path,
    work: &Workdir,
) -> Result<(PathBuf, &'static str), AiError> {
    upload_copy_with_limit(state, provider, model, path, work, None).await
}

/// The file to upload: honors hard WAV contracts (Ollama), sends the original when it fits,
/// otherwise produces a mono Opus copy at the highest bitrate that fits.
async fn upload_copy_with_limit(
    state: &AppState,
    provider: &Provider,
    model: &str,
    path: &Path,
    work: &Workdir,
    limit_override: Option<u64>,
) -> Result<(PathBuf, &'static str), AiError> {
    let profile = profiles::resolve(provider, model);
    if provider.name == "Ollama" || profile.upload_codec == profiles::UploadCodec::Wav {
        let wav_limit = match limit_override {
            Some(v) => v,
            None if std::env::var("WHISPER_MAX_BYTES").is_ok() => {
                config::number("WHISPER_MAX_BYTES", DEFAULT_MAX_BYTES, 1, MAX_UPLOAD_BYTES)
                    .unwrap_or(DEFAULT_MAX_BYTES)
            }
            None => profile.max_bytes,
        };
        let wav_path = if mime_for(path) == "audio/wav" {
            path.to_path_buf()
        } else {
            let dst = work.file("upload.wav");
            if !to_wav(state, path, &dst).await {
                return Err(failed("Could not convert audio to WAV for upload."));
            }
            dst
        };
        if file_size(&wav_path).await? > wav_limit {
            return Err(AiError {
                code: "FILE_TOO_LARGE",
                message: "The WAV audio exceeds the provider's upload size limit.".into(),
                retryable: false,
                http_status: None,
                retry_after_ms: None,
            });
        }
        return Ok((wav_path, "audio/wav"));
    }
    let limit = limit_override.unwrap_or_else(|| {
        config::number("WHISPER_MAX_BYTES", DEFAULT_MAX_BYTES, 1, MAX_UPLOAD_BYTES)
            .unwrap_or(DEFAULT_MAX_BYTES)
    });
    if file_size(path).await? <= limit {
        return Ok((path.to_path_buf(), mime_for(path)));
    }
    let mut kbps = config::number("WHISPER_COMPRESS_BITRATE_KBPS", 12, 1, u64::MAX).unwrap_or(12);
    loop {
        let out = work.file(&format!("upload-{kbps}k.ogg"));
        if !to_opus(state, path, &out, kbps).await {
            return Err(failed("Could not re-encode the audio for upload."));
        }
        if file_size(&out).await? <= MAX_UPLOAD_BYTES {
            return Ok((out, "audio/ogg"));
        }
        if kbps <= MIN_BITRATE_KBPS {
            return Err(failed(
                "The audio is too large to upload, even at the lowest bitrate.",
            ));
        }
        kbps = (kbps / 2).max(MIN_BITRATE_KBPS);
    }
}

async fn to_wav(state: &AppState, src: &Path, dst: &Path) -> bool {
    let mut cmd = Command::new(&state.config.ffmpeg);
    cmd.args(["-y", "-v", "error", "-i"])
        .arg(src)
        .args([
            "-map",
            "0:a:0",
            "-ac",
            "1",
            "-ar",
            "16000",
            "-c:a",
            "pcm_s16le",
            "-f",
            "wav",
        ])
        .arg(dst);
    media::run(&mut cmd).await
}

fn safe_upload_stem(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | '\0' | '\r' | '\n') {
                '-'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "audio".to_owned()
    } else {
        trimmed.to_owned()
    }
}

async fn diarized_style(
    state: &AppState,
    provider: &Provider,
    path: &Path,
    options: &Options,
    timeout: Duration,
    work: &Workdir,
    gate: Option<&dyn SendGate>,
) -> Result<Transcript, AiError> {
    let existing_mp3 = if mime_for(path) == "audio/mpeg"
        && file_size(path)
            .await
            .is_ok_and(|sz| sz <= DEFAULT_MAX_BYTES)
    {
        media::probe(&state.config.ffprobe, path)
            .await
            .filter(|p| p.codec == "mp3")
            .map(|p| (path.to_path_buf(), p.duration_ms as f64 / 1000.0))
    } else {
        None
    };
    let (mp3, total) = match existing_mp3 {
        Some(pair) => pair,
        None => {
            let converted = work.file("audio.mp3");
            if !media::to_mp3(&state.config.ffmpeg, path, &converted).await {
                return Err(failed("Could not convert the audio to mp3."));
            }
            let duration = media::probe(&state.config.ffprobe, &converted)
                .await
                .map_or(0.0, |p| p.duration_ms as f64 / 1000.0);
            (converted, duration)
        }
    };
    let split = split_points(total);
    let title = safe_upload_stem(&options.filename);
    let mut speakers = Speakers::default();
    let mut rendered = Vec::new();
    let mut all = Vec::new();
    for (i, (start, len)) in split.iter().copied().enumerate() {
        let (file, name) = if split.len() == 1 {
            (mp3.clone(), format!("{title}.mp3"))
        } else {
            let local_name = format!("part-{}.mp3", i + 1);
            let upload_label = format!("{title}-part-{}.mp3", i + 1);
            let part = work.file(&local_name);
            if !cut(state, &mp3, &part, start, len).await {
                return Err(failed("Could not split the audio for diarization."));
            }
            (part, upload_label)
        };
        if file_size(&file).await? > MAX_UPLOAD_BYTES {
            return Err(AiError {
                code: "FILE_TOO_LARGE",
                message: "The diarization audio part exceeds the 25 MB upload limit.".into(),
                retryable: false,
                http_status: None,
                retry_after_ms: None,
            });
        }
        let mut fields = vec![
            ("model", options.model.clone()),
            ("response_format", "diarized_json".to_owned()),
            ("chunking_strategy", "auto".to_owned()),
        ];
        if let Some(language) = &options.language {
            fields.push(("language", language.clone()));
        }
        let reply = post_form(
            provider,
            "/audio/transcriptions",
            file_form(&file, &name, "audio/mpeg", fields).await?,
            timeout,
            gate,
        )
        .await?;
        let turns = diarize::turns(&raw_segments(&reply), start, &mut speakers);
        let text = diarize::render(&turns, i + 1);
        if !text.is_empty() {
            rendered.push(text);
        }
        all.extend(turns);
    }
    Ok(Transcript {
        text: rendered.join("\n\n"),
        language: None,
        segments: all,
    })
}

/// Equal parts of at most `PART_SECONDS`, as (start, length) in seconds. One part when short or unknown.
fn split_points(total: f64) -> Vec<(f64, f64)> {
    let n = (total / PART_SECONDS).ceil().max(1.0) as usize;
    let len = total / n as f64;
    (0..n).map(|i| (i as f64 * len, len)).collect()
}

fn raw_segments(reply: &Value) -> Vec<Segment> {
    reply["segments"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|s| Segment {
                    start: s["start"].as_f64().unwrap_or(0.0),
                    end: s["end"].as_f64().unwrap_or(0.0),
                    text: s["text"].as_str().unwrap_or_default().to_owned(),
                    speaker: s["speaker"].as_str().map(str::to_owned),
                })
                .collect()
        })
        .unwrap_or_default()
}

async fn chat_style(
    state: &AppState,
    provider: &Provider,
    path: &Path,
    options: &Options,
    timeout: Duration,
    work: &Workdir,
    gate: Option<&dyn SendGate>,
) -> Result<Transcript, AiError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let (audio, format) = if ext == "mp3" || ext == "wav" {
        (path.to_path_buf(), ext)
    } else {
        let mp3 = work.file("chat-audio.mp3");
        if !media::to_mp3(&state.config.ffmpeg, path, &mp3).await {
            return Err(failed(
                "This provider needs mp3 or wav audio, and the recording could not be converted to mp3.",
            ));
        }
        (mp3, "mp3".to_owned())
    };
    let bytes = tokio::fs::read(&audio)
        .await
        .map_err(|_| failed("Could not read the audio file."))?;
    let mut prompt =
        String::from("Transcribe the attached audio verbatim. Output only the transcript text.");
    if let Some(language) = &options.language {
        prompt.push_str(&format!(" The audio language is {language}."));
    }
    let messages = json!([{
        "role": "user",
        "content": [
            { "type": "text", "text": prompt },
            { "type": "input_audio", "input_audio": { "data": base64(&bytes), "format": format } }
        ]
    }]);
    check_gate(gate).await?;
    let reply = ai::chat_complete_with_model(
        provider,
        &options.model,
        messages,
        &ChatOptions {
            temperature: 0.0,
            budget: CHAT_BUDGET,
            timeout,
        },
    )
    .await?;
    if reply.finish_reason.as_deref() == Some("length") {
        return Err(AiError {
            code: "AI_TRUNCATED_RESPONSE",
            message: "The provider truncated the transcript at its output token limit.".into(),
            retryable: false,
            http_status: None,
            retry_after_ms: None,
        });
    }
    Ok(Transcript {
        text: reply.text,
        language: options.language.clone(),
        segments: Vec::new(),
    })
}

async fn post_form(
    provider: &Provider,
    path: &str,
    form: Form,
    timeout: Duration,
    gate: Option<&dyn SendGate>,
) -> Result<Value, AiError> {
    check_gate(gate).await?;
    let req = ai::with_provider_headers_for(
        ai::with_bearer_auth(
            ai::client().post(format!("{}{path}", provider.base_url)),
            &provider.api_key,
        ),
        &provider.name,
        &provider.base_url,
        provider.session_id.as_deref(),
    );
    let res = req
        .timeout(timeout)
        .multipart(form)
        .send()
        .await
        .map_err(ai::upstream_error)?;
    if !res.status().is_success() {
        let status = res.status();
        let headers = res.headers().clone();
        let err_body = ai::read_error_body(res).await;
        return Err(ai::status_error_with_response(
            status,
            &headers,
            err_body.as_deref(),
            &provider.api_key,
        ));
    }
    res.json::<Value>().await.map_err(ai::upstream_error)
}

/// The upload name: the sanitized recording title with the extension of the file actually sent.
fn upload_name(title: &str, upload: &Path) -> String {
    let ext = upload.extension().and_then(|e| e.to_str()).unwrap_or("bin");
    let safe = safe_upload_stem(title);
    format!("{safe}.{ext}")
}

async fn audio_file_part(path: &Path, size: u64, name: &str, mime: &str) -> Result<Part, AiError> {
    let part = if size > STREAM_UPLOAD_THRESHOLD_BYTES {
        let file = tokio::fs::File::open(path)
            .await
            .map_err(|_| failed("Could not read the audio file."))?;
        Part::stream_with_length(
            reqwest::Body::wrap_stream(ReaderStream::with_capacity(file, 256 * 1024)),
            size,
        )
    } else {
        let bytes = tokio::fs::read(path)
            .await
            .map_err(|_| failed("Could not read the audio file."))?;
        Part::bytes(bytes)
    };
    part.file_name(name.to_owned())
        .mime_str(mime)
        .map_err(|_| failed("Could not prepare the audio file."))
}

async fn file_form(
    path: &Path,
    name: &str,
    mime: &str,
    fields: Vec<(&'static str, String)>,
) -> Result<Form, AiError> {
    let size = file_size(path).await?;
    let part = audio_file_part(path, size, name, mime).await?;
    Ok(fields
        .into_iter()
        .fold(Form::new().part("file", part), |form, (name, value)| {
            form.text(name, value)
        }))
}

async fn file_size(path: &Path) -> Result<u64, AiError> {
    tokio::fs::metadata(path)
        .await
        .map(|m| m.len())
        .map_err(|_| failed("Could not read the audio file."))
}

fn mime_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("m4a" | "mp4") => "audio/mp4",
        Some("ogg" | "opus") => "audio/ogg",
        Some("webm") => "audio/webm",
        Some("flac") => "audio/flac",
        Some("aac") => "audio/aac",
        _ => "application/octet-stream",
    }
}

async fn gemini_compress(state: &AppState, src: &Path, work: &Workdir) -> Option<PathBuf> {
    let mut kbps = config::number("WHISPER_COMPRESS_BITRATE_KBPS", 12, 1, u64::MAX).unwrap_or(12);
    loop {
        let out = work.0.join("gemini-compressed.ogg");
        let mut cmd = Command::new(&state.config.ffmpeg);
        cmd.args(["-y", "-v", "error", "-i"])
            .arg(src)
            .args([
                "-map", "0:a:0", "-ac", "1", "-ar", "16000", "-c:a", "libopus", "-b:a",
            ])
            .arg(format!("{kbps}k"))
            .args(["-f", "ogg"])
            .arg(&out);
        if !media::run(&mut cmd).await {
            return None;
        }
        let size = file_size(&out).await.ok()?;
        if size > 0 && size <= GEMINI_INLINE_MAX_RAW_BYTES {
            return Some(out);
        }
        if kbps <= MIN_BITRATE_KBPS {
            return None;
        }
        kbps = (kbps / 2).max(MIN_BITRATE_KBPS);
    }
}

async fn to_opus(state: &AppState, src: &Path, dst: &Path, kbps: u64) -> bool {
    let mut cmd = Command::new(&state.config.ffmpeg);
    cmd.args(["-v", "error", "-i"])
        .arg(src)
        .args(["-map", "0:a:0", "-ac", "1", "-c:a", "libopus", "-b:a"])
        .arg(format!("{kbps}k"))
        .args(["-f", "ogg"])
        .arg(dst);
    media::run(&mut cmd).await
}

async fn cut(state: &AppState, src: &Path, dst: &Path, start: f64, len: f64) -> bool {
    let mut cmd = Command::new(&state.config.ffmpeg);
    cmd.args(["-v", "error", "-i"])
        .arg(src)
        .args([
            "-ss",
            &format!("{start:.3}"),
            "-t",
            &format!("{len:.3}"),
            "-map",
            "0:a:0",
            "-c:a",
            "copy",
            "-f",
            "mp3",
        ])
        .arg(dst);
    media::run(&mut cmd).await
}

/// Standard base64 with padding, for the chat style's inline audio.
fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        body::{Body, to_bytes},
        extract::Request,
        routing::post,
    };

    #[test]
    fn base64_matches_known_values() {
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"M"), "TQ==");
        assert_eq!(base64(b""), "");
    }

    #[test]
    fn split_points_cut_at_most_1199_seconds() {
        assert_eq!(split_points(0.0), vec![(0.0, 0.0)]);
        assert_eq!(split_points(1199.0), vec![(0.0, 1199.0)]);
        let parts = split_points(2398.0);
        assert_eq!(parts.len(), 2);
        assert!(parts.iter().all(|(_, len)| *len <= PART_SECONDS));
        assert_eq!(parts[1].0, 1199.0);
        let parts = split_points(3600.0);
        assert_eq!(parts.len(), 4);
        assert!((parts[3].0 + parts[3].1 - 3600.0).abs() < 1e-9);
    }

    #[test]
    fn verbose_json_keeps_segment_timings() {
        // Recorded shape of a whisper verbose_json answer.
        let reply = json!({
            "task": "transcribe",
            "language": "english",
            "duration": 3.0,
            "text": " Hello from the contract suite. This is a fixed transcript. ",
            "segments": [
                { "id": 0, "seek": 0, "start": 0.0, "end": 1.5, "text": " Hello from the contract suite.", "tokens": [50364], "temperature": 0.0, "avg_logprob": -0.2, "compression_ratio": 1.1, "no_speech_prob": 0.01 },
                { "id": 1, "seek": 150, "start": 1.5, "end": 3.0, "text": " This is a fixed transcript.", "tokens": [50500], "temperature": 0.0, "avg_logprob": -0.3, "compression_ratio": 1.0, "no_speech_prob": 0.02 }
            ]
        });
        let t = whisper_transcript(&reply, true);
        assert_eq!(
            t.text,
            "Hello from the contract suite. This is a fixed transcript."
        );
        assert_eq!(t.language.as_deref(), Some("english"));
        assert_eq!(
            t.segments,
            vec![
                Segment {
                    start: 0.0,
                    end: 1.5,
                    text: " Hello from the contract suite.".into(),
                    speaker: None
                },
                Segment {
                    start: 1.5,
                    end: 3.0,
                    text: " This is a fixed transcript.".into(),
                    speaker: None
                },
            ]
        );
        let plain = whisper_transcript(&reply, false);
        assert!(plain.segments.is_empty());
        assert!(plain.language.is_none());
    }

    #[test]
    fn verbose_json_filters_whisper_silence_hallucinations_and_loops() {
        let reply = json!({
            "language": "en",
            "text": "Actual speech. Phantom silence. Repeating loop. Outro.",
            "segments": [
                {
                    "start": 0.0, "end": 2.0,
                    "text": " Actual speech.",
                    "no_speech_prob": 0.02, "avg_logprob": -0.18, "compression_ratio": 1.1
                },
                {
                    "start": 2.0, "end": 4.0,
                    "text": " Thank you for watching.",
                    "no_speech_prob": 0.91, "avg_logprob": -1.35, "compression_ratio": 1.2
                },
                {
                    "start": 4.0, "end": 6.0,
                    "text": " yes yes yes yes yes yes",
                    "no_speech_prob": 0.62, "avg_logprob": -0.95, "compression_ratio": 3.1
                },
                {
                    "start": 6.0, "end": 8.0,
                    "text": " Thank you. Thank you. Thank you. Thank you. Thank you.",
                    "no_speech_prob": 0.58, "avg_logprob": -0.85, "compression_ratio": 1.9
                },
                {
                    "start": 8.0, "end": 10.0,
                    "text": " Subtitles by the Amara.org community",
                    "no_speech_prob": 0.65, "avg_logprob": -0.88, "compression_ratio": 1.2
                },
                {
                    "start": 10.0, "end": 12.0,
                    "text": " Thank you.",
                    "no_speech_prob": 0.05, "avg_logprob": -0.2, "compression_ratio": 1.0
                }
            ]
        });
        let t = whisper_transcript(&reply, true);
        assert_eq!(t.segments.len(), 2);
        assert_eq!(t.segments[0].text, " Actual speech.");
        assert_eq!(t.segments[1].text, " Thank you.");
        assert_eq!(t.text, "Actual speech. Thank you.");
    }

    #[test]
    fn mime_types_follow_extensions() {
        assert_eq!(mime_for(Path::new("a.M4A")), "audio/mp4");
        assert_eq!(mime_for(Path::new("a.unknown")), "application/octet-stream");
    }

    #[test]
    fn elevenlabs_diarization_preserves_word_spacing_and_times() {
        let value = json!({"text":"Hello there. Bye!","language_code":"en-US","words":[
            {"text":"Hello","start":0.1,"end":0.4,"speaker_id":"speaker_0"},
            {"text":" there.","start":0.4,"end":0.8,"speaker_id":"speaker_0"},
            {"text":" Bye!","start":1.0,"end":1.3,"speaker_id":"speaker_1"}
        ]});
        let (text, segments) = eleven_transcript(&value, true);
        assert_eq!(text, "Speaker 1: Hello there.\nSpeaker 2: Bye!");
        assert_eq!(segments[0].start, 0.1);
        assert_eq!(segments[0].end, 0.8);
        assert_eq!(segments[1].speaker.as_deref(), Some("Speaker 2"));
    }

    #[test]
    fn elevenlabs_uses_plain_text_when_diarization_is_off_and_validates_language() {
        let value = json!({"text":"  Plain transcript  ","words":[]});
        assert_eq!(eleven_transcript(&value, false).0, "Plain transcript");
        assert_eq!(normalize_language("zh-Hant-TW").unwrap(), "zh");
        assert_eq!(normalize_language("en-US").unwrap(), "en");
        assert_eq!(normalize_language("cmn_CN").unwrap(), "cmn");
        assert!(normalize_language("x").is_err());
    }

    #[test]
    fn elevenlabs_diarization_keeps_later_words_aligned_past_bad_words() {
        // A word with no timing is dropped; a word with no speaker joins the speaker before it.
        let value = json!({"words":[
            {"text":"Okay","start":0.0,"end":0.2},
            {"text":"Hello","start":0.2,"end":0.5,"speaker_id":"speaker_0"},
            {"text":" dropped","end":0.6,"speaker_id":"speaker_0"},
            {"text":" there.","start":0.7,"end":1.0,"speaker_id":"speaker_1"},
            {"text":" Yes","start":1.1,"end":1.3},
            {"text":" Bye!","start":1.5,"end":1.8,"speaker_id":"speaker_0"}
        ]});
        let (text, segments) = eleven_transcript(&value, true);
        assert_eq!(
            text,
            "Unknown speaker: Okay\nSpeaker 1: Hello\nSpeaker 2: there. Yes\nSpeaker 1: Bye!"
        );
        assert_eq!(segments.len(), 4);
        assert_eq!(segments[2].speaker.as_deref(), Some("Speaker 2"));
        assert_eq!(segments[2].start, 0.7);
        assert_eq!(segments[2].end, 1.3);
        assert_eq!(segments[3].start, 1.5);
        assert_eq!(segments[3].speaker.as_deref(), Some("Speaker 1"));
    }

    #[tokio::test]
    async fn a_diarizing_model_with_diarization_off_uses_the_whisper_style() {
        use std::sync::{Arc, Mutex};
        use tokio::sync::oneshot;
        async fn receive(
            tx: axum::extract::State<Arc<Mutex<Option<oneshot::Sender<String>>>>>,
            req: Request<Body>,
        ) -> axum::Json<Value> {
            let body = to_bytes(req.into_body(), 1024 * 1024).await.unwrap();
            let _ = tx
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .send(String::from_utf8_lossy(&body).into_owned());
            axum::Json(json!({"text": "Plain transcript"}))
        }
        let (tx, rx) = oneshot::channel();
        let tx = Arc::new(Mutex::new(Some(tx)));
        let app = Router::new()
            .route("/audio/transcriptions", post(receive))
            .with_state(tx);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new(
            crate::config::Config::for_tests(dir.path()),
            crate::db::open_memory().await.unwrap(),
        );
        let path = dir.path().join("fixture.wav");
        tokio::fs::write(&path, b"safe test audio bytes")
            .await
            .unwrap();
        let provider = Provider {
            id: "p".into(),
            name: "OpenAI".into(),
            base_url: format!("http://{addr}"),
            api_key: crate::ids::new_id(),
            model: Some("gpt-4o-transcribe-diarize".into()),
            ..Default::default()
        };
        let options = Options {
            filename: "Fixture".into(),
            model: "gpt-4o-transcribe-diarize".into(),
            language: None,
            diarize: false,
            speaker_count: None,
            managed_retries: false,
        };
        let transcript = transcribe_file(&state, &provider, &path, &options)
            .await
            .unwrap();
        let body = rx.await.unwrap();
        assert!(
            body.contains("name=\"response_format\"") && body.contains("json"),
            "the whisper-style request is sent: {body}"
        );
        assert!(
            !body.contains("diarized_json"),
            "no diarized request when speaker labels are off: {body}"
        );
        assert_eq!(transcript.text, "Plain transcript");
        assert!(transcript.segments.is_empty());
        assert!(
            !transcript.text.contains("Speaker"),
            "no speaker labels when speaker labels are off"
        );
    }

    #[tokio::test]
    #[allow(clippy::type_complexity)]
    async fn elevenlabs_local_http_contract_sends_key_fields_and_parses_timed_speakers() {
        use tokio::sync::oneshot;
        async fn receive(
            tx: axum::extract::State<
                std::sync::Arc<std::sync::Mutex<Option<oneshot::Sender<(String, String)>>>>,
            >,
            req: Request<Body>,
        ) -> axum::Json<Value> {
            let key = req
                .headers()
                .get("xi-api-key")
                .and_then(|h| h.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let body = to_bytes(req.into_body(), 1024 * 1024).await.unwrap();
            let _ = tx
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .send((key, String::from_utf8_lossy(&body).into_owned()));
            axum::Json(json!({"text":"Hi there","language_code":"en","words":[
                {"text":"Hi","start":0.0,"end":0.2,"speaker_id":"spk_a"},
                {"text":" there","start":0.2,"end":0.5,"speaker_id":"spk_a"}
            ]}))
        }
        let (tx, rx) = oneshot::channel();
        let tx = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));
        let app = Router::new()
            .route("/v1/speech-to-text", post(receive))
            .with_state(tx);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("fixture.wav");
        tokio::fs::write(&path, b"safe test audio bytes")
            .await
            .unwrap();
        let expected_cred = crate::ids::new_id();
        let provider = Provider {
            id: "p".into(),
            name: "ElevenLabs".into(),
            base_url: format!("http://{addr}/v1"),
            api_key: expected_cred.clone(),
            model: Some("scribe_v2".into()),
            ..Default::default()
        };
        let options = Options {
            filename: "Fixture".into(),
            model: "scribe_v2".into(),
            language: Some("en-US".into()),
            diarize: true,
            speaker_count: Some(2),
            managed_retries: false,
        };
        let transcript = eleven_style(&provider, &path, &options, Duration::from_secs(2), None)
            .await
            .unwrap();
        let (key, body) = rx.await.unwrap();
        assert_eq!(key, expected_cred);
        for field in [
            "model_id",
            "scribe_v2",
            "timestamps_granularity",
            "word",
            "tag_audio_events",
            "false",
            "diarize",
            "true",
            "language_code",
            "\r\n\r\nen\r\n",
            "num_speakers",
            "2",
        ] {
            assert!(
                body.contains(field),
                "missing multipart field/value {field}"
            );
        }
        assert_eq!(transcript.text, "Speaker 1: Hi there");
        assert_eq!(transcript.language.as_deref(), Some("en"));
        assert_eq!(transcript.segments[0].end, 0.5);
    }

    #[test]
    fn sensevoice_tags_are_stripped_and_gemini_interaction_diarizes_both_speaker_fields() {
        assert_eq!(
            strip_sensevoice_tags("<|zh|><|NEUTRAL|><|Speech|><|woitn|>你好世界 <|Happy|>再见"),
            "你好世界 再见"
        );
        let value = json!({
            "steps": [{
                "content": [{
                    "text": "Hello world. Good bye.",
                    "annotations": [
                        { "type": "word_info", "text": "Hello", "start_offset": "0.0s", "end_offset": "0.3s", "speaker_label": "spk_1" },
                        { "type": "word_info", "text": "world.", "start_offset": "0.3s", "end_offset": "0.7s", "speaker": "spk_1" },
                        { "type": "word_info", "text": "Bye.", "start_offset": "1.0s", "end_offset": "1.4s", "speaker_label": 2 }
                    ]
                }]
            }]
        });
        let opts = Options {
            filename: "a/b".into(),
            model: "gemini-3.5-transcribe".into(),
            language: Some("en-US".into()),
            diarize: true,
            speaker_count: None,
            managed_retries: false,
        };
        let t = parse_gemini_interaction(&value, &opts).unwrap();
        assert_eq!(t.text, "Speaker 1: Hello world.\nSpeaker 2: Bye.");
        assert_eq!(t.segments.len(), 3);
        assert_eq!(t.segments[2].speaker.as_deref(), Some("Speaker 2"));
        assert_eq!(safe_upload_stem("Q1/Q2\\Report"), "Q1-Q2-Report");
        assert_eq!(
            normalize_gemini_language(" en_US ").as_deref(),
            Some("en-US")
        );
        assert_eq!(normalize_gemini_language("auto"), None);
    }

    #[tokio::test]
    async fn openrouter_chat_style_preserves_requested_audio_model_id() {
        use std::sync::{Arc, Mutex};
        use tokio::sync::oneshot;
        async fn receive(
            tx: axum::extract::State<Arc<Mutex<Option<oneshot::Sender<Value>>>>>,
            req: Request<Body>,
        ) -> axum::Json<Value> {
            let body = to_bytes(req.into_body(), 2 * 1024 * 1024).await.unwrap();
            let parsed: Value = serde_json::from_slice(&body).unwrap();
            let _ = tx.lock().unwrap().take().unwrap().send(parsed);
            axum::Json(json!({
                "choices": [{ "finish_reason": "stop", "message": { "role": "assistant", "content": "Transcribed text" } }]
            }))
        }
        let (tx, rx) = oneshot::channel();
        let tx = Arc::new(Mutex::new(Some(tx)));
        let app = Router::new()
            .route("/chat/completions", post(receive))
            .with_state(tx);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new(
            crate::config::Config::for_tests(dir.path()),
            crate::db::open_memory().await.unwrap(),
        );
        let path = dir.path().join("clip.mp3");
        tokio::fs::write(&path, b"ID3fake-mp3-bytes").await.unwrap();
        let provider = Provider {
            id: "p".into(),
            name: "OpenRouter".into(),
            base_url: format!("http://{addr}"),
            api_key: "sk-or-test".into(),
            ..Default::default()
        };
        let options = Options {
            filename: "Clip".into(),
            model: "openai/gpt-4o-mini-transcribe".into(),
            language: None,
            diarize: false,
            speaker_count: None,
            managed_retries: false,
        };
        let t = transcribe_file(&state, &provider, &path, &options)
            .await
            .unwrap();
        let sent = rx.await.unwrap();
        assert_eq!(sent["model"], "openai/gpt-4o-mini-transcribe");
        assert_eq!(t.text, "Transcribed text");
    }

    #[tokio::test]
    async fn ollama_upload_copy_never_falls_back_to_mp3_on_failure_or_oversize() {
        let dir = tempfile::tempdir().unwrap();
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contract-tests/fixtures/tone-3s.mp3");
        let ollama = Provider {
            id: "ol".into(),
            name: "Ollama".into(),
            base_url: "http://127.0.0.1:11434/v1".into(),
            api_key: String::new(),
            allow_local_base: true,
            ..Default::default()
        };

        // 1. Conversion failure with broken ffmpeg must return TRANSCRIPTION_FAILED, never mp3.
        let mut bad_cfg = crate::config::Config::for_tests(dir.path());
        bad_cfg.ffmpeg = "/nonexistent-oah-ffmpeg".into();
        let bad_state = AppState::new(bad_cfg, crate::db::open_memory().await.unwrap());
        let work1 = Workdir::new(&bad_state).await.unwrap();
        let err =
            upload_copy_with_limit(&bad_state, &ollama, "", &fixture, &work1, Some(25_000_000))
                .await
                .unwrap_err();
        assert_eq!(err.code, "TRANSCRIPTION_FAILED");

        // 2. Converted WAV exceeding upload limit must return FILE_TOO_LARGE, never mp3.
        let ok_state = AppState::new(
            crate::config::Config::for_tests(dir.path()),
            crate::db::open_memory().await.unwrap(),
        );
        let work2 = Workdir::new(&ok_state).await.unwrap();
        let err2 = upload_copy_with_limit(&ok_state, &ollama, "", &fixture, &work2, Some(128))
            .await
            .unwrap_err();
        assert_eq!(err2.code, "FILE_TOO_LARGE");
    }

    #[tokio::test]
    async fn ollama_diarize_model_enforces_wav_via_transcribe_file_and_never_uploads_on_failure() {
        use axum::body::Bytes;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };

        let requests = Arc::new(AtomicUsize::new(0));
        let captured: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
        let req_clone = requests.clone();
        let cap_clone = captured.clone();

        let app = Router::new().route(
            "/v1/audio/transcriptions",
            post(move |body: Bytes| {
                let req_clone = req_clone.clone();
                let cap_clone = cap_clone.clone();
                async move {
                    req_clone.fetch_add(1, Ordering::SeqCst);
                    *cap_clone.lock().unwrap() = Some(body.to_vec());
                    axum::Json(json!({ "text": "Ollama WAV ok" }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contract-tests/fixtures/tone-3s.mp3");
        let ollama = Provider {
            id: "ol-diarize".into(),
            name: "Ollama".into(),
            base_url: format!("http://{addr}/v1"),
            api_key: String::new(),
            allow_local_base: true,
            ..Default::default()
        };
        let opts = Options {
            filename: "Meeting".into(),
            model: "whisper-diarize".into(),
            language: None,
            diarize: true,
            speaker_count: None,
            managed_retries: false,
        };

        // 1. Even with a `diarize`-named model and `diarize: true`, Ollama must convert to WAV
        //    and upload `audio/wav` rather than routing into `diarized_style` (`audio/mpeg`).
        let ok_state = AppState::new(
            crate::config::Config::for_tests(dir.path()),
            crate::db::open_memory().await.unwrap(),
        );
        let out = transcribe_file(&ok_state, &ollama, &fixture, &opts)
            .await
            .unwrap();
        assert_eq!(out.text, "Ollama WAV ok");
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        let raw_body = captured.lock().unwrap().clone().expect("uploaded body");
        let body_lossy = String::from_utf8_lossy(&raw_body);
        assert!(
            body_lossy
                .to_ascii_lowercase()
                .contains("content-type: audio/wav"),
            "expected audio/wav upload MIME in multipart body"
        );
        assert!(
            !body_lossy.to_ascii_lowercase().contains("audio/mpeg"),
            "Ollama must never upload audio/mpeg"
        );
        assert!(
            body_lossy.contains("filename=\"Meeting.wav\""),
            "expected .wav upload filename"
        );
        let riff_pos = raw_body
            .windows(4)
            .position(|w| w == b"RIFF")
            .expect("WAV RIFF header in uploaded bytes");
        assert_eq!(&raw_body[riff_pos + 8..riff_pos + 12], b"WAVE");
        assert!(raw_body.len() > 100);

        // 2. Conversion failure must abort before sending any HTTP request.
        let mut bad_cfg = crate::config::Config::for_tests(dir.path());
        bad_cfg.ffmpeg = "/nonexistent-oah-ffmpeg".into();
        let bad_state = AppState::new(bad_cfg, crate::db::open_memory().await.unwrap());
        let err_fail = transcribe_file(&bad_state, &ollama, &fixture, &opts)
            .await
            .unwrap_err();
        assert_eq!(err_fail.code, "TRANSCRIPTION_FAILED");
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "conversion failure must not send any HTTP packet"
        );

        // 3. Oversize converted WAV must return FILE_TOO_LARGE before sending any HTTP request.
        let err_size =
            transcribe_file_with_limit(&ok_state, &ollama, &fixture, &opts, Some(128), None)
                .await
                .unwrap_err();
        assert_eq!(err_size.code, "FILE_TOO_LARGE");
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "oversize WAV must not send any HTTP packet"
        );
    }

    #[tokio::test]
    async fn elevenlabs_blocks_redirects_and_gemini_interactions_sets_store_false() {
        use axum::http::{HeaderMap, StatusCode};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };

        let leaked = Arc::new(AtomicBool::new(false));
        let leaked_clone = leaked.clone();
        let trap_app = Router::new().route(
            "/leak",
            post(move |headers: HeaderMap| {
                let leaked = leaked_clone.clone();
                async move {
                    if headers.contains_key("xi-api-key") {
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

        let captured_interaction: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let cap_clone = captured_interaction.clone();
        let redirect_target = format!("http://{trap_addr}/leak");
        let app = Router::new()
            .route(
                "/speech-to-text",
                post(move || {
                    let loc = redirect_target.clone();
                    async move { (StatusCode::FOUND, [(axum::http::header::LOCATION, loc)]) }
                }),
            )
            .route(
                "/v1beta/interactions",
                post(move |axum::Json(body): axum::Json<Value>| {
                    let cap = cap_clone.clone();
                    async move {
                        *cap.lock().unwrap() = Some(body);
                        axum::Json(json!({ "output_text": "Gemini transcript" }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new(
            crate::config::Config::for_tests(dir.path()),
            crate::db::open_memory().await.unwrap(),
        );
        let clip = dir.path().join("clip.mp3");
        tokio::fs::write(&clip, b"ID3fake-mp3-bytes").await.unwrap();

        let eleven = Provider {
            id: "el".into(),
            name: "ElevenLabs".into(),
            base_url: format!("http://{addr}"),
            api_key: "xi-secret-key".into(),
            allow_local_base: true,
            ..Default::default()
        };
        let opts = Options {
            filename: "Clip".into(),
            model: "scribe_v2".into(),
            language: None,
            diarize: false,
            speaker_count: None,
            managed_retries: false,
        };
        assert!(
            transcribe_file(&state, &eleven, &clip, &opts)
                .await
                .is_err()
        );
        assert!(
            !leaked.load(Ordering::SeqCst),
            "xi-api-key must never be forwarded across HTTP redirects"
        );

        let gemini = Provider {
            id: "gm".into(),
            name: "Google Gemini".into(),
            base_url: format!("http://{addr}"),
            api_key: "gm-secret-key".into(),
            allow_local_base: true,
            ..Default::default()
        };
        let gm_opts = Options {
            filename: "Clip".into(),
            model: "gemini-3.5-transcribe".into(),
            language: None,
            diarize: false,
            speaker_count: None,
            managed_retries: false,
        };
        let out = transcribe_file(&state, &gemini, &clip, &gm_opts)
            .await
            .unwrap();
        assert_eq!(out.text, "Gemini transcript");
        assert_eq!(
            captured_interaction.lock().unwrap().as_ref().unwrap()["store"],
            false
        );
    }

    #[tokio::test]
    async fn gemini_files_api_uploads_large_audio_and_cleans_up_without_429_cascade() {
        use axum::{
            http::{HeaderMap, HeaderValue, StatusCode},
            response::IntoResponse,
            routing::delete,
        };
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };

        let interaction_calls = Arc::new(AtomicUsize::new(0));
        let uploaded_uri_seen = Arc::new(Mutex::new(None::<String>));
        let store_flag_seen = Arc::new(Mutex::new(None::<bool>));
        let deleted_file = Arc::new(Mutex::new(None::<String>));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let session_url = format!("http://{addr}/upload/v1beta/files?upload_id=s1");

        let start_upload = move |headers: HeaderMap, _body: axum::body::Bytes| {
            let session_url = session_url.clone();
            async move {
                let cmd = headers
                    .get("x-goog-upload-command")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                if cmd == "start" {
                    let mut resp = (StatusCode::OK, "").into_response();
                    resp.headers_mut().insert(
                        "x-goog-upload-url",
                        HeaderValue::from_str(&session_url).unwrap(),
                    );
                    resp
                } else {
                    axum::Json(json!({
                        "file": {
                            "name": "files/large-1",
                            "uri": format!("http://{addr}/v1beta/files/large-1"),
                            "mimeType": "audio/ogg",
                            "state": "ACTIVE"
                        }
                    }))
                    .into_response()
                }
            }
        };

        let calls_ref = Arc::clone(&interaction_calls);
        let uri_ref = Arc::clone(&uploaded_uri_seen);
        let store_ref = Arc::clone(&store_flag_seen);
        let interactions = move |axum::Json(body): axum::Json<Value>| {
            let calls_ref = Arc::clone(&calls_ref);
            let uri_ref = Arc::clone(&uri_ref);
            let store_ref = Arc::clone(&store_ref);
            async move {
                let n = calls_ref.fetch_add(1, Ordering::SeqCst);
                *store_ref.lock().unwrap() = body["store"].as_bool();
                if let Some(uri) = body["input"][0]["uri"].as_str() {
                    *uri_ref.lock().unwrap() = Some(uri.to_owned());
                }
                if n == 0 {
                    return axum::Json(json!({
                        "steps": [{
                            "content": [{
                                "text": "Transcribed via Files API",
                                "annotations": [{
                                    "type": "word_info",
                                    "text": "Transcribed via Files API",
                                    "start_offset": "0.1s",
                                    "end_offset": "0.8s",
                                    "speaker": "1"
                                }]
                            }]
                        }]
                    }))
                    .into_response();
                }
                let mut resp = (StatusCode::TOO_MANY_REQUESTS, "quota").into_response();
                resp.headers_mut()
                    .insert("retry-after", HeaderValue::from_static("45"));
                resp
            }
        };

        let del_ref = Arc::clone(&deleted_file);
        let delete_handler = move |axum::extract::Path(id): axum::extract::Path<String>| {
            let del_ref = Arc::clone(&del_ref);
            async move {
                *del_ref.lock().unwrap() = Some(format!("files/{id}"));
                StatusCode::OK
            }
        };

        let app = Router::new()
            .route("/upload/v1beta/files", post(start_upload))
            .route("/v1beta/interactions", post(interactions))
            .route("/v1beta/files/{id}", delete(delete_handler))
            .layer(axum::extract::DefaultBodyLimit::max(10 * 1024 * 1024));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new(
            crate::config::Config::for_tests(dir.path()),
            crate::db::open_memory().await.unwrap(),
        );
        let large_ogg = dir.path().join("chunk.ogg");
        tokio::fs::write(&large_ogg, vec![1u8; (4 * 1024 * 1024) + 128])
            .await
            .unwrap();
        let provider = Provider {
            id: "gem".into(),
            name: "Google Gemini".into(),
            base_url: format!("http://{addr}/v1beta"),
            api_key: "test-key".into(),
            model: Some("gemini-3.5-transcribe".into()),
            allow_local_base: true,
            ..Default::default()
        };
        let options = Options {
            filename: "Lecture".into(),
            model: "gemini-3.5-transcribe".into(),
            language: Some("en".into()),
            diarize: true,
            speaker_count: None,
            managed_retries: true,
        };

        let ok = transcribe_file(&state, &provider, &large_ogg, &options)
            .await
            .unwrap();
        assert_eq!(ok.text, "Speaker 1: Transcribed via Files API");
        assert_eq!(*store_flag_seen.lock().unwrap(), Some(false));
        assert_eq!(
            uploaded_uri_seen.lock().unwrap().as_deref(),
            Some(format!("http://{addr}/v1beta/files/large-1").as_str())
        );
        assert_eq!(
            deleted_file.lock().unwrap().as_deref(),
            Some("files/large-1")
        );

        // Second call hits 429: must return immediately with retry_after_ms=45000 and ZERO
        // fallback model cascade (only 1 additional request, not 5-6).
        let small_ogg = dir.path().join("small.ogg");
        tokio::fs::write(&small_ogg, vec![2u8; 256]).await.unwrap();
        let err = transcribe_file(&state, &provider, &small_ogg, &options)
            .await
            .unwrap_err();
        assert_eq!(err.http_status, Some(429));
        assert_eq!(err.retry_after_ms, Some(45_000));
        assert_eq!(interaction_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn elevenlabs_managed_retries_does_not_amplify_429_internally() {
        use axum::{
            http::{HeaderValue, StatusCode},
            response::IntoResponse,
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_srv = Arc::clone(&calls);
        let app = Router::new().route(
            "/v1/speech-to-text",
            post(move || {
                let calls = Arc::clone(&calls_srv);
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let mut resp = (StatusCode::TOO_MANY_REQUESTS, "slow down").into_response();
                    resp.headers_mut()
                        .insert("retry-after", HeaderValue::from_static("30"));
                    resp
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("chunk.mp3");
        tokio::fs::write(&audio, b"mp3-bytes").await.unwrap();
        let provider = Provider {
            id: "el".into(),
            name: "ElevenLabs".into(),
            base_url: format!("http://{addr}/v1"),
            api_key: "key".into(),
            ..Default::default()
        };
        let options = Options {
            filename: "Chunk".into(),
            model: "scribe_v2".into(),
            language: None,
            diarize: true,
            speaker_count: None,
            managed_retries: true,
        };
        let err = eleven_style(&provider, &audio, &options, Duration::from_secs(5), None)
            .await
            .unwrap_err();
        assert_eq!(err.http_status, Some(429));
        assert_eq!(err.retry_after_ms, Some(30_000));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn whisper_hallucination_filter_preserves_high_confidence_laughter_and_substantive_speech() {
        let reply = json!({
            "language": "zh",
            "text": "ignored when filtered",
            "segments": [
                {
                    "start": 0.0, "end": 3.0,
                    "text": "哈哈哈哈哈，明天十点签约",
                    "no_speech_prob": 0.03, "avg_logprob": -0.22, "compression_ratio": 2.9
                },
                {
                    "start": 3.0, "end": 5.0,
                    "text": "一二，一二，一二，一二，停",
                    "no_speech_prob": 0.03, "avg_logprob": -0.20, "compression_ratio": 2.7
                },
                {
                    "start": 5.0, "end": 6.5,
                    "text": "一二，一二，一二，一二，停"
                },
                {
                    "start": 6.5, "end": 8.0,
                    "text": "We used Amara.org to caption the talk.",
                    "no_speech_prob": 0.04, "avg_logprob": -0.19, "compression_ratio": 1.3
                },
                {
                    "start": 8.0, "end": 9.5,
                    "text": "哈哈哈哈哈",
                    "no_speech_prob": 0.05, "avg_logprob": -0.25, "compression_ratio": 2.2
                },
                {
                    "start": 9.5, "end": 11.0,
                    "text": "1000, 1000, 1000, total 3000",
                    "no_speech_prob": 0.04, "avg_logprob": -0.21, "compression_ratio": 2.85
                },
                // High-confidence and metric-less repeated short turns must all stay intact.
                { "start": 11.0, "end": 11.5, "text": "好的", "no_speech_prob": 0.03, "avg_logprob": -0.20 },
                { "start": 11.5, "end": 12.0, "text": "好的", "no_speech_prob": 0.03, "avg_logprob": -0.20 },
                { "start": 12.0, "end": 12.5, "text": "好的", "no_speech_prob": 0.03, "avg_logprob": -0.20 },
                { "start": 12.5, "end": 13.0, "text": "好的", "no_speech_prob": 0.03, "avg_logprob": -0.20 },
                { "start": 13.0, "end": 13.5, "text": "好的", "no_speech_prob": 0.03, "avg_logprob": -0.20 },
                { "start": 13.5, "end": 14.0, "text": "好的", "no_speech_prob": 0.03, "avg_logprob": -0.20 },
                { "start": 14.0, "end": 14.5, "text": "确认" },
                { "start": 14.5, "end": 15.0, "text": "确认" },
                { "start": 15.0, "end": 15.5, "text": "确认" },
                { "start": 15.5, "end": 16.0, "text": "确认" },
                { "start": 16.0, "end": 16.5, "text": "确认" },
                // Genuine low-confidence hallucinations and low-confidence repeat runs are dropped.
                {
                    "start": 16.5, "end": 18.0,
                    "text": "啊啊啊啊啊啊啊啊啊啊",
                    "no_speech_prob": 0.65, "avg_logprob": -0.92, "compression_ratio": 3.2
                },
                {
                    "start": 18.0, "end": 19.5,
                    "text": "哈哈哈哈哈",
                    "no_speech_prob": 0.68, "avg_logprob": -0.95, "compression_ratio": 2.7
                },
                { "start": 19.5, "end": 20.0, "text": "嗯", "no_speech_prob": 0.62, "avg_logprob": -0.90 },
                { "start": 20.0, "end": 20.5, "text": "嗯", "no_speech_prob": 0.62, "avg_logprob": -0.90 },
                { "start": 20.5, "end": 21.0, "text": "嗯", "no_speech_prob": 0.62, "avg_logprob": -0.90 },
                { "start": 21.0, "end": 21.5, "text": "嗯", "no_speech_prob": 0.62, "avg_logprob": -0.90 }
            ]
        });
        let t = whisper_transcript(&reply, true);
        let kept_texts: Vec<&str> = t.segments.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(
            kept_texts,
            vec![
                "哈哈哈哈哈，明天十点签约",
                "一二，一二，一二，一二，停",
                "一二，一二，一二，一二，停",
                "We used Amara.org to caption the talk.",
                "哈哈哈哈哈",
                "1000, 1000, 1000, total 3000",
                "好的",
                "好的",
                "好的",
                "好的",
                "好的",
                "好的",
                "确认",
                "确认",
                "确认",
                "确认",
                "确认",
                "嗯",
                "嗯",
                "嗯",
            ]
        );
    }

    #[tokio::test]
    async fn gemini_files_cleans_up_on_inference_timeout_and_never_falls_back_on_poll_404() {
        use axum::{
            http::{HeaderMap, HeaderValue, StatusCode},
            response::IntoResponse,
            routing::{delete, get},
        };
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let session_url = format!("http://{addr}/upload/v1beta/files?upload_id=s");
        let upload_seq = Arc::new(AtomicUsize::new(0));
        let interaction_calls = Arc::new(AtomicUsize::new(0));
        let deleted = Arc::new(Mutex::new(Vec::<String>::new()));

        let seq_srv = Arc::clone(&upload_seq);
        let start_upload = move |headers: HeaderMap, _body: axum::body::Bytes| {
            let session_url = session_url.clone();
            let seq_srv = Arc::clone(&seq_srv);
            async move {
                let cmd = headers
                    .get("x-goog-upload-command")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                if cmd == "start" {
                    let mut resp = (StatusCode::OK, "").into_response();
                    resp.headers_mut().insert(
                        "x-goog-upload-url",
                        HeaderValue::from_str(&session_url).unwrap(),
                    );
                    resp
                } else {
                    let n = seq_srv.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        axum::Json(json!({
                            "file": {
                                "name": "files/timeout-case",
                                "uri": format!("http://{addr}/v1beta/files/timeout-case"),
                                "mimeType": "audio/ogg",
                                "state": "ACTIVE"
                            }
                        }))
                        .into_response()
                    } else {
                        axum::Json(json!({
                            "file": {
                                "name": "files/poll-404-case",
                                "uri": format!("http://{addr}/v1beta/files/poll-404-case"),
                                "mimeType": "audio/ogg",
                                "state": "PROCESSING"
                            }
                        }))
                        .into_response()
                    }
                }
            }
        };

        let ic_srv = Arc::clone(&interaction_calls);
        let slow_interactions = move || {
            let ic_srv = Arc::clone(&ic_srv);
            async move {
                ic_srv.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(5)).await;
                StatusCode::OK
            }
        };

        let del_srv = Arc::clone(&deleted);
        let delete_handler = move |axum::extract::Path(id): axum::extract::Path<String>| {
            let del_srv = Arc::clone(&del_srv);
            async move {
                del_srv.lock().unwrap().push(format!("files/{id}"));
                StatusCode::OK
            }
        };

        let app = Router::new()
            .route("/upload/v1beta/files", post(start_upload))
            .route("/v1beta/interactions", post(slow_interactions))
            .route(
                "/v1beta/files/{id}",
                get(|| async { StatusCode::NOT_FOUND }),
            )
            .route("/v1beta/files/{id}", delete(delete_handler))
            .layer(axum::extract::DefaultBodyLimit::max(10 * 1024 * 1024));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new(
            crate::config::Config::for_tests(dir.path()),
            crate::db::open_memory().await.unwrap(),
        );
        let large_ogg = dir.path().join("chunk.ogg");
        tokio::fs::write(&large_ogg, vec![1u8; (4 * 1024 * 1024) + 64])
            .await
            .unwrap();
        let provider = Provider {
            id: "gem".into(),
            name: "Google Gemini".into(),
            base_url: format!("http://{addr}/v1beta"),
            api_key: "test-key".into(),
            model: Some("gemini-3.5-transcribe".into()),
            allow_local_base: true,
            ..Default::default()
        };
        let options = Options {
            filename: "Lecture".into(),
            model: "gemini-3.5-transcribe".into(),
            language: None,
            diarize: false,
            speaker_count: None,
            managed_retries: true,
        };
        let work = Workdir::new(&state).await.unwrap();

        // Case 1: inference times out -> returns timeout error immediately and cleans up remote file.
        let err1 = gemini_style(
            &state,
            &provider,
            &large_ogg,
            &options,
            Duration::from_secs(1),
            &work,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err1.code, "AI_PROVIDER_API_ERROR");
        assert!(err1.message.contains("in time"), "got: {}", err1.message);
        assert!(err1.retryable);
        assert_eq!(
            interaction_calls.load(Ordering::SeqCst),
            1,
            "Case 1 must upload and reach inference before timing out"
        );

        // Case 2: post-upload poll returns 404 -> fails directly, cleans up, NO inline fallback.
        let before_interactions = interaction_calls.load(Ordering::SeqCst);
        let err2 = gemini_style(
            &state,
            &provider,
            &large_ogg,
            &options,
            Duration::from_secs(5),
            &work,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err2.http_status, Some(404));
        assert_eq!(
            interaction_calls.load(Ordering::SeqCst),
            before_interactions,
            "post-upload polling 404 must never fall back to inline inference"
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let names = deleted.lock().unwrap().clone();
            if names.iter().any(|n| n == "files/timeout-case")
                && names.iter().any(|n| n == "files/poll-404-case")
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "expected both remote files cleaned up, saw {names:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn chat_style_rejects_length_truncation_and_propagates_retry_429() {
        use axum::{
            http::{HeaderValue, StatusCode},
            response::IntoResponse,
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_srv = Arc::clone(&calls);
        let app = Router::new().route(
            "/chat/completions",
            post(move || {
                let calls = Arc::clone(&calls_srv);
                async move {
                    match calls.fetch_add(1, Ordering::SeqCst) {
                        0 => axum::Json(json!({
                            "choices": [{
                                "message": { "content": "Cut off mid senten" },
                                "finish_reason": "length"
                            }]
                        }))
                        .into_response(),
                        1 => axum::Json(json!({
                            "choices": [{
                                "message": { "content": "" },
                                "finish_reason": "length"
                            }]
                        }))
                        .into_response(),
                        _ => {
                            let mut resp =
                                (StatusCode::TOO_MANY_REQUESTS, "rate limited").into_response();
                            resp.headers_mut()
                                .insert("retry-after", HeaderValue::from_static("40"));
                            resp
                        }
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new(
            crate::config::Config::for_tests(dir.path()),
            crate::db::open_memory().await.unwrap(),
        );
        let wav = dir.path().join("sample.wav");
        tokio::fs::write(&wav, b"wav-bytes").await.unwrap();
        let provider = Provider {
            id: "or".into(),
            name: "OpenRouter".into(),
            base_url: format!("http://{addr}"),
            api_key: "key".into(),
            model: Some("google/gemini-2.5-flash".into()),
            ..Default::default()
        };
        let options = Options {
            filename: "Sample".into(),
            model: "google/gemini-2.5-flash".into(),
            language: None,
            diarize: false,
            speaker_count: None,
            managed_retries: true,
        };

        let truncated = transcribe_file(&state, &provider, &wav, &options)
            .await
            .unwrap_err();
        assert_eq!(truncated.code, "AI_TRUNCATED_RESPONSE");

        let propagated = transcribe_file(&state, &provider, &wav, &options)
            .await
            .unwrap_err();
        assert_eq!(propagated.http_status, Some(429));
        assert_eq!(propagated.retry_after_ms, Some(40_000));
    }

    #[tokio::test]
    async fn ollama_upload_copy_preserves_wav_and_rejects_oversized_without_ogg_conversion() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new(
            crate::config::Config::for_tests(dir.path()),
            crate::db::open_memory().await.unwrap(),
        );
        let work = Workdir::new(&state).await.unwrap();
        let wav = dir.path().join("clip.wav");
        tokio::fs::write(&wav, vec![0u8; 1024]).await.unwrap();

        let ollama = Provider {
            id: "ol".into(),
            name: "Ollama".into(),
            base_url: "http://127.0.0.1:11434/v1".into(),
            api_key: String::new(),
            ..Default::default()
        };
        let (chosen, mime) = upload_copy(&state, &ollama, "whisper", &wav, &work)
            .await
            .unwrap();
        assert_eq!(chosen, wav);
        assert_eq!(mime, "audio/wav");

        // Oversized WAV for Ollama must error as FILE_TOO_LARGE rather than re-encoding to OGG.
        let big_wav = dir.path().join("huge.wav");
        let file = std::fs::File::create(&big_wav).unwrap();
        file.set_len(51 * 1024 * 1024).unwrap();
        let err = upload_copy(&state, &ollama, "whisper", &big_wav, &work)
            .await
            .unwrap_err();
        assert_eq!(err.code, "FILE_TOO_LARGE");
    }

    #[tokio::test]
    async fn diarized_style_reuses_existing_mp3_without_reencoding() {
        use tokio::sync::oneshot;

        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new(
            crate::config::Config::for_tests(dir.path()),
            crate::db::open_memory().await.unwrap(),
        );
        // Generate a tiny real 48 kbps mono MP3 using ffmpeg.
        let mp3_path = dir.path().join("chunk-48k.mp3");
        let mut cmd = Command::new(&state.config.ffmpeg);
        cmd.args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1",
            "-ac",
            "1",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "48k",
            "-f",
            "mp3",
        ])
        .arg(&mp3_path);
        assert!(media::run(&mut cmd).await, "ffmpeg generated 48k mp3");
        let orig_bytes = tokio::fs::read(&mp3_path).await.unwrap();

        type BodyTx = std::sync::Arc<std::sync::Mutex<Option<oneshot::Sender<Vec<u8>>>>>;
        let (tx, rx) = oneshot::channel::<Vec<u8>>();
        let tx: BodyTx = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));
        let app = Router::new()
            .route(
                "/audio/transcriptions",
                post(
                    move |tx: axum::extract::State<BodyTx>, req: Request<Body>| async move {
                        let body = to_bytes(req.into_body(), 4 * 1024 * 1024).await.unwrap();
                        if let Some(sender) = tx.lock().unwrap().take() {
                            let _ = sender.send(body.to_vec());
                        }
                        axum::Json(json!({
                            "segments": [{
                                "start": 0.0,
                                "end": 1.0,
                                "text": "Hello",
                                "speaker": "A"
                            }]
                        }))
                    },
                ),
            )
            .with_state(tx);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let provider = Provider {
            id: "oai".into(),
            name: "OpenAI".into(),
            base_url: format!("http://{addr}"),
            api_key: "key".into(),
            model: Some("gpt-4o-transcribe-diarize".into()),
            ..Default::default()
        };
        let options = Options {
            filename: "Chunk".into(),
            model: "gpt-4o-transcribe-diarize".into(),
            language: None,
            diarize: true,
            speaker_count: None,
            managed_retries: true,
        };
        let t = transcribe_file(&state, &provider, &mp3_path, &options)
            .await
            .unwrap();
        assert!(t.text.contains("Speaker 1"));

        let uploaded_body = rx.await.unwrap();
        // Original 48k MP3 bytes must appear verbatim in the multipart body (not re-encoded to 128k).
        assert!(
            uploaded_body
                .windows(orig_bytes.len())
                .any(|w| w == orig_bytes.as_slice()),
            "diarized_style should reuse existing compliant MP3 without re-encoding"
        );
    }

    #[tokio::test]
    async fn gemini_send_gate_blocks_inference_after_upload_while_allowing_delete_cleanup() {
        use axum::{
            http::{HeaderMap, HeaderValue, StatusCode},
            response::IntoResponse,
            routing::delete,
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        struct AbortAfterFirstCall(AtomicUsize);
        impl SendGate for AbortAfterFirstCall {
            fn before_send(&self) -> BoxFuture<'_, GateDecision> {
                let n = self.0.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    if n == 0 {
                        GateDecision::Proceed
                    } else {
                        GateDecision::Aborted
                    }
                })
            }
        }

        let interaction_calls = Arc::new(AtomicUsize::new(0));
        let delete_calls = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let session_url = format!("http://{addr}/upload/v1beta/files?upload_id=g");

        let upload_handler = move |headers: HeaderMap, _body: axum::body::Bytes| {
            let session_url = session_url.clone();
            async move {
                let cmd = headers
                    .get("x-goog-upload-command")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                if cmd == "start" {
                    let mut resp = (StatusCode::OK, "").into_response();
                    resp.headers_mut().insert(
                        "x-goog-upload-url",
                        HeaderValue::from_str(&session_url).unwrap(),
                    );
                    resp
                } else {
                    axum::Json(json!({
                        "file": {
                            "name": "files/gated-1",
                            "uri": format!("http://{addr}/v1beta/files/gated-1"),
                            "mimeType": "audio/ogg",
                            "state": "ACTIVE"
                        }
                    }))
                    .into_response()
                }
            }
        };

        let ic_srv = Arc::clone(&interaction_calls);
        let del_srv = Arc::clone(&delete_calls);
        let app = Router::new()
            .route("/upload/v1beta/files", post(upload_handler))
            .route(
                "/v1beta/interactions",
                post(move || {
                    let ic = Arc::clone(&ic_srv);
                    async move {
                        ic.fetch_add(1, Ordering::SeqCst);
                        StatusCode::OK
                    }
                }),
            )
            .route(
                "/v1beta/files/{id}",
                delete(move || {
                    let del = Arc::clone(&del_srv);
                    async move {
                        del.fetch_add(1, Ordering::SeqCst);
                        StatusCode::OK
                    }
                }),
            )
            .layer(axum::extract::DefaultBodyLimit::max(10 * 1024 * 1024));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new(
            crate::config::Config::for_tests(dir.path()),
            crate::db::open_memory().await.unwrap(),
        );
        let large_ogg = dir.path().join("chunk.ogg");
        tokio::fs::write(&large_ogg, vec![1u8; (4 * 1024 * 1024) + 64])
            .await
            .unwrap();
        let provider = Provider {
            id: "gem".into(),
            name: "Google Gemini".into(),
            base_url: format!("http://{addr}/v1beta"),
            api_key: "test-key".into(),
            model: Some("gemini-3.5-transcribe".into()),
            allow_local_base: true,
            ..Default::default()
        };
        let options = Options {
            filename: "Chunk".into(),
            model: "gemini-3.5-transcribe".into(),
            language: None,
            diarize: false,
            speaker_count: None,
            managed_retries: true,
        };
        let gate = AbortAfterFirstCall(AtomicUsize::new(0));
        let err = transcribe_file_with_gate(&state, &provider, &large_ogg, &options, Some(&gate))
            .await
            .unwrap_err();
        assert_eq!(err.code, PREFLIGHT_ABORTED);
        assert_eq!(
            interaction_calls.load(Ordering::SeqCst),
            0,
            "inference request must be blocked by SendGate after Files API upload"
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while delete_calls.load(Ordering::SeqCst) < 1 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "remote DELETE cleanup must not be blocked by SendGate"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}
