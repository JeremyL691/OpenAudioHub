//! Sends one audio file to a provider and parses the answer (spec/transcription.md:
//! whisper style, diarized output, chat style, and size handling).

use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Bytes;
use reqwest::multipart::{Form, Part};
use serde_json::{Value, json};
use tokio::process::Command;

use super::diarize::{self, Speakers};
use super::gemini_files;
use super::{Options, Segment, Transcript};
use crate::AppState;
use crate::ai::capability::{Capability, Protocol};
use crate::ai::scheduler::{self, Priority};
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
const GEMINI_MAX_BYTES: u64 = 20 * 1024 * 1024;
const ELEVEN_MAX_BYTES: u64 = 128 * 1024 * 1024;
const ELEVEN_MAX_RESPONSE: usize = 32 * 1024 * 1024;

/// Sends one audio file to the provider and parses the answer.
pub async fn transcribe_file(
    state: &AppState,
    provider: &Provider,
    path: &Path,
    options: &Options,
) -> Result<Transcript, AiError> {
    let max_bytes = config::number("WHISPER_MAX_BYTES", DEFAULT_MAX_BYTES, 1, MAX_UPLOAD_BYTES)
        .unwrap_or(DEFAULT_MAX_BYTES);
    transcribe_file_with_limit(state, provider, path, options, max_bytes).await
}

async fn transcribe_file_with_limit(
    state: &AppState,
    provider: &Provider,
    path: &Path,
    options: &Options,
    max_bytes: u64,
) -> Result<Transcript, AiError> {
    let timeout = Duration::from_millis(
        config::number("WHISPER_REQUEST_TIMEOUT_MS", 3_600_000, 1, u64::MAX).unwrap_or(3_600_000),
    );
    transcribe_with_timeout(state, provider, path, options, timeout, max_bytes).await
}

pub(crate) async fn probe(
    state: &AppState,
    provider: &Provider,
    model: &str,
    filename: &str,
    bytes: &[u8],
    timeout: Duration,
) -> Result<(), AiError> {
    let work = Workdir::new(state)
        .await
        .map_err(|_| failed("Could not create a work folder."))?;
    let path = work.file(filename);
    tokio::fs::write(&path, bytes)
        .await
        .map_err(|_| failed("Could not prepare the probe audio."))?;
    let options = Options {
        filename: filename.into(),
        model: model.to_owned(),
        diarize: provider.capability(model, true).diarization,
        ..Options::default()
    };
    let max_bytes = config::number("WHISPER_MAX_BYTES", DEFAULT_MAX_BYTES, 1, MAX_UPLOAD_BYTES)
        .unwrap_or(DEFAULT_MAX_BYTES);
    match transcribe_with_timeout(state, provider, &path, &options, timeout, max_bytes).await {
        Ok(_) => Ok(()),
        Err(error) if error.code == "AI_EMPTY_RESPONSE" => Ok(()),
        Err(error) => Err(error),
    }
}

async fn transcribe_with_timeout(
    state: &AppState,
    provider: &Provider,
    path: &Path,
    options: &Options,
    timeout: Duration,
    max_bytes: u64,
) -> Result<Transcript, AiError> {
    ai::validate_runtime_provider(provider)?;
    let work = Workdir::new(state)
        .await
        .map_err(|_| failed("Could not create a work folder."))?;
    let capability = provider.capability(&options.model, true);
    match capability.protocol {
        Protocol::GeminiAudio | Protocol::GeminiInteraction | Protocol::GeminiTranscribe => {
            gemini_style(provider, path, options, timeout).await
        }
        Protocol::ElevenLabs => eleven_style(provider, path, options, timeout).await,
        Protocol::AudioChat => chat_style(state, provider, path, options, timeout, &work).await,
        Protocol::OpenRouterStt => {
            openrouter_stt(state, provider, path, options, timeout, &work, max_bytes).await
        }
        Protocol::OpenAiDiarized if options.diarize && provider.name != "Ollama" => {
            diarized_style(state, provider, path, options, timeout, &work).await
        }
        _ => whisper_style(provider, path, options, timeout, &work, state, max_bytes).await,
    }
}

async fn gemini_style(
    provider: &Provider,
    path: &Path,
    options: &Options,
    timeout: Duration,
) -> Result<Transcript, AiError> {
    let size = file_size(path).await?;
    let mime = match mime_for(path) {
        "application/octet-stream" => {
            return Err(failed("Google Gemini does not support this audio type."));
        }
        mime => mime,
    };
    let language_bytes = options
        .language
        .as_ref()
        .map_or(0, |language| language.len() as u64);
    if size.div_ceil(3) * 4 + 4096 + language_bytes * 6 > GEMINI_MAX_BYTES {
        let file = gemini_files::upload(provider, path, size, mime, timeout).await?;
        let result = gemini_transcript(provider, options, mime, "uri", &file.uri, timeout).await;
        file.delete().await;
        return result;
    }
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|_| failed("Could not read the audio file."))?;
    let encoded = base64(&bytes);
    gemini_transcript(provider, options, mime, "data", &encoded, timeout).await
}

async fn gemini_transcript(
    provider: &Provider,
    options: &Options,
    mime: &str,
    field: &str,
    audio: &str,
    timeout: Duration,
) -> Result<Transcript, AiError> {
    let model = if options.model.is_empty() {
        "gemini-2.5-flash"
    } else {
        &options.model
    };
    let req_timeout = timeout;

    let protocol = provider.capability(model, true).protocol;
    if matches!(
        protocol,
        Protocol::GeminiInteraction | Protocol::GeminiTranscribe
    ) {
        return gemini_interactions(
            provider,
            model,
            protocol == Protocol::GeminiTranscribe,
            json!({"type":"audio", "mime_type":mime, (field):audio}),
            options,
            req_timeout,
        )
        .await;
    }

    let mut prompt = String::from(
        "Transcribe the attached audio verbatim. Output only the transcript text. If there is no speech, output nothing.",
    );
    if let Some(language) = &options.language {
        prompt.push_str(&format!(" The audio language is {language}."));
    }
    let media = if field == "uri" {
        json!({"fileData":{"mimeType":mime,"fileUri":audio}})
    } else {
        json!({"inlineData":{"mimeType":mime,"data":audio}})
    };
    let body = json!({"contents":[{"parts":[{"text":prompt},media]}]});
    let endpoint = ai::gemini_endpoint_for(
        &provider.base_url,
        model,
        "generateContent",
        provider.allow_local_base,
    )?;
    let http = ai::gemini_client_for(&endpoint, provider.allow_local_base).await?;
    let res = gemini_audio_request(
        &http,
        http.post(&endpoint)
            .header("x-goog-api-key", &provider.api_key)
            .timeout(req_timeout)
            .json(&body),
    )
    .await;
    let resp = gemini_response(res?, &provider.api_key).await?;
    let value: Value = resp.json().await.map_err(ai::upstream_error)?;
    let raw_text = value["candidates"][0]["content"]["parts"]
        .as_array()
        .ok_or_else(|| failed("Gemini returned an invalid transcript."))?
        .iter()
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
    transcribe: bool,
    audio: Value,
    options: &Options,
    timeout: Duration,
) -> Result<Transcript, AiError> {
    let model_id = if transcribe && !model.starts_with("models/") {
        format!("models/{model}")
    } else {
        model.to_owned()
    };
    let body = if transcribe {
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
            "input": [audio],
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
                audio
            ]
        })
    };

    let endpoint = ai::gemini_interactions_endpoint(&provider.base_url, provider.allow_local_base)?;
    let http = ai::gemini_client_for(&endpoint, provider.allow_local_base).await?;
    let res = gemini_audio_request(
        &http,
        http.post(&endpoint)
            .header("x-goog-api-key", &provider.api_key)
            .header("Api-Revision", "2026-05-20")
            .timeout(timeout)
            .json(&body),
    )
    .await?;

    let res = gemini_response(res, &provider.api_key).await?;
    let value: Value = res.json().await.map_err(ai::upstream_error)?;
    parse_gemini_interaction(&value, options)
}

async fn gemini_response(
    res: scheduler::Response,
    secret: &str,
) -> Result<scheduler::Response, AiError> {
    let status = res.status();
    if status.is_success() {
        return Ok(res);
    }
    let err_body = ai::read_error_body(res).await;
    Err(ai::status_error_with_body(
        status,
        err_body.as_deref(),
        secret,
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

async fn gemini_audio_request(
    http: &reqwest::Client,
    request: reqwest::RequestBuilder,
) -> Result<scheduler::Response, AiError> {
    let request = request.build().map_err(ai::upstream_error)?;
    if request
        .body()
        .and_then(reqwest::Body::as_bytes)
        .is_some_and(|bytes| bytes.len() as u64 > GEMINI_MAX_BYTES)
    {
        return Err(failed(
            "The encoded Gemini audio request exceeds the inline size limit.",
        ));
    }
    scheduler::execute(http, request, Priority::Background, 0).await
}

fn parse_gemini_interaction(value: &Value, options: &Options) -> Result<Transcript, AiError> {
    if !value["steps"].is_array() && !value["output_text"].is_string() {
        return Err(failed("Gemini returned an invalid transcript."));
    }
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
) -> Result<Transcript, AiError> {
    let size = file_size(path).await?;
    if size > ELEVEN_MAX_BYTES {
        return Err(AiError {
            code: "FILE_TOO_LARGE",
            message: "The audio file exceeds ElevenLabs' 128 MB limit.".into(),
            retryable: false,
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
    // Shared buffer: each attempt clones the handle, not the audio.
    let bytes: Bytes = tokio::fs::read(path)
        .await
        .map(Bytes::from)
        .map_err(|_| failed("Could not read the audio file."))?;
    let filename = upload_name(&options.filename, path);
    {
        let mut form = Form::new()
            .part(
                "file",
                Part::stream_with_length(reqwest::Body::from(bytes.clone()), bytes.len() as u64)
                    .file_name(filename.clone())
                    .mime_str(mime_for(path))
                    .map_err(|_| failed("Could not prepare the audio file."))?,
            )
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
        let request = ai::no_redirect_client()
            .post(format!("{}/speech-to-text", provider.base_url))
            .header("xi-api-key", &provider.api_key)
            .timeout(timeout)
            .multipart(form);
        let response = scheduler::send(request, Priority::Background, 0).await?;
        if !response.status().is_success() {
            let status = response.status();
            let body = ai::read_error_body(response).await;
            return Err(ai::status_error_with_body(
                status,
                body.as_deref(),
                &provider.api_key,
            ));
        }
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
        required_text(&value)?;
        let (text, segments) = eleven_transcript(&value, options.diarize);
        if text.trim().is_empty() {
            return Err(AiError {
                code: "AI_EMPTY_RESPONSE",
                message: "The provider returned an empty answer.".into(),
                retryable: false,
            });
        }
        let detected = value["language_code"]
            .as_str()
            .and_then(|s| normalize_language(s).ok());
        Ok(Transcript {
            text,
            language: detected,
            segments,
        })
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

async fn whisper_style(
    provider: &Provider,
    path: &Path,
    options: &Options,
    timeout: Duration,
    work: &Workdir,
    state: &AppState,
    max_bytes: u64,
) -> Result<Transcript, AiError> {
    let (upload, mime) = upload_copy_with_limit(state, provider, path, work, max_bytes).await?;
    let (fields, verbose) = multipart_fields(
        &provider.capability(&options.model, true),
        options.language.as_deref(),
    );
    let mut fields = fields;
    if options.model.to_ascii_lowercase().contains("diarize")
        && media::probe(&state.config.ffprobe, &upload)
            .await
            .is_none_or(|p| p.duration_ms > 30_000)
    {
        fields.push(("chunking_strategy", "auto".into()));
    }
    let name = upload_name(&options.filename, &upload);
    let reply = post_form(
        provider,
        "/audio/transcriptions",
        file_form(&upload, &name, mime, fields).await?,
        timeout,
    )
    .await?;
    required_text(&reply)?;
    let mut transcript = whisper_transcript(&reply, verbose);
    if options.model.to_ascii_lowercase().contains("sensevoice") {
        transcript.text = strip_sensevoice_tags(&transcript.text);
        for seg in &mut transcript.segments {
            seg.text = strip_sensevoice_tags(&seg.text);
        }
    }
    Ok(transcript)
}

async fn openrouter_stt(
    state: &AppState,
    provider: &Provider,
    path: &Path,
    options: &Options,
    timeout: Duration,
    work: &Workdir,
    max_bytes: u64,
) -> Result<Transcript, AiError> {
    let (path, _) = upload_copy_with_limit(state, provider, path, work, max_bytes).await?;
    let format = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|_| failed("Could not read the audio file."))?;
    let (fields, verbose) = multipart_fields(
        &provider.capability(&options.model, true),
        options.language.as_deref(),
    );
    let mut body = json!({"input_audio": {"data": base64(&bytes), "format": format}});
    for (key, value) in fields {
        body[key] = value.into();
    }
    let response = scheduler::send(
        ai::client()
            .post(format!("{}/audio/transcriptions", provider.base_url))
            .bearer_auth(&provider.api_key)
            .timeout(timeout)
            .json(&body),
        Priority::Background,
        0,
    )
    .await?;
    if !response.status().is_success() {
        return Err(ai::status_error(response.status()));
    }
    let reply = response.json().await.map_err(ai::upstream_error)?;
    required_text(&reply)?;
    Ok(whisper_transcript(&reply, verbose))
}

fn multipart_fields(
    capability: &Capability,
    language: Option<&str>,
) -> (Vec<(&'static str, String)>, bool) {
    let mut fields = vec![("model", capability.model.clone())];
    let verbose = capability.timestamps && capability.protocol != Protocol::OpenAiDiarized;
    if capability.response_format {
        fields.push((
            "response_format",
            if verbose { "verbose_json" } else { "json" }.to_owned(),
        ));
    }
    if let Some(language) = language
        && capability.language
    {
        fields.push(("language", language.to_owned()));
    }
    (fields, verbose)
}

pub(crate) fn required_text(reply: &Value) -> Result<&str, AiError> {
    reply["text"].as_str().ok_or_else(|| AiError {
        code: "AI_MALFORMED_RESPONSE",
        message: "The provider response did not contain transcript text.".to_owned(),
        retryable: false,
    })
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
fn whisper_transcript(reply: &Value, verbose: bool) -> Transcript {
    Transcript {
        text: reply["text"].as_str().unwrap_or_default().trim().to_owned(),
        language: if verbose {
            reply["language"].as_str().map(str::to_owned)
        } else {
            None
        },
        segments: if verbose {
            raw_segments(reply)
        } else {
            Vec::new()
        },
    }
}

/// The file to upload: the original when it fits, else a mono Opus copy at the highest bitrate
/// that fits. Ollama strictly requires WAV audio and never falls back to MP3/OGG.
async fn upload_copy_with_limit(
    state: &AppState,
    provider: &Provider,
    path: &Path,
    work: &Workdir,
    limit: u64,
) -> Result<(PathBuf, &'static str), AiError> {
    if provider.name == "Ollama" {
        if mime_for(path) == "audio/wav" && file_size(path).await? <= limit {
            return Ok((path.to_path_buf(), "audio/wav"));
        }
        let wav = work.file("upload.wav");
        if !to_wav(state, path, &wav).await {
            return Err(failed("Could not convert audio to WAV for Ollama."));
        }
        if file_size(&wav).await? > limit {
            return Err(AiError {
                code: "FILE_TOO_LARGE",
                message: "Converted WAV audio exceeds the upload limit for Ollama.".into(),
                retryable: false,
            });
        }
        return Ok((wav, "audio/wav"));
    }
    if file_size(path).await? <= limit {
        return Ok((path.to_path_buf(), mime_for(path)));
    }
    let mut kbps = config::number("WHISPER_COMPRESS_BITRATE_KBPS", 12, 1, u64::MAX).unwrap_or(12);
    loop {
        let out = work.file(&format!("upload-{kbps}k.ogg"));
        if !to_opus(state, path, &out, kbps).await {
            return Err(failed("Could not re-encode the audio for upload."));
        }
        if file_size(&out).await? <= limit {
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
) -> Result<Transcript, AiError> {
    let mp3 = work.file("audio.mp3");
    if !media::to_mp3(&state.config.ffmpeg, path, &mp3).await {
        return Err(failed("Could not convert the audio to mp3."));
    }
    let total = media::probe(&state.config.ffprobe, &mp3)
        .await
        .map_or(0.0, |p| p.duration_ms as f64 / 1000.0);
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
    let messages = audio_chat_messages(&bytes, &format, options.language.as_deref());
    let text = ai::chat_compatible(
        provider,
        &provider.capability(&options.model, true),
        messages,
        &ChatOptions {
            temperature: 0.0,
            budget: CHAT_BUDGET,
            timeout,
        },
    )
    .await?;
    Ok(Transcript {
        text,
        language: options.language.clone(),
        segments: Vec::new(),
    })
}

pub(crate) fn audio_chat_messages(bytes: &[u8], format: &str, language: Option<&str>) -> Value {
    let mut prompt =
        String::from("Transcribe the attached audio verbatim. Output only the transcript text.");
    if let Some(language) = language {
        prompt.push_str(&format!(" The audio language is {language}."));
    }
    json!([{
        "role": "user",
        "content": [
            { "type": "text", "text": prompt },
            { "type": "input_audio", "input_audio": { "data": base64(bytes), "format": format } }
        ]
    }])
}

async fn post_form(
    provider: &Provider,
    path: &str,
    form: Form,
    timeout: Duration,
) -> Result<Value, AiError> {
    let req = ai::with_provider_headers_for(
        ai::with_bearer_auth(
            ai::client().post(format!("{}{path}", provider.base_url)),
            &provider.api_key,
        ),
        &provider.name,
        &provider.base_url,
        provider.session_id.as_deref(),
    );
    let request = req.timeout(timeout).multipart(form);
    let res = scheduler::send(request, Priority::Background, 0).await?;
    if !res.status().is_success() {
        let status = res.status();
        let err_body = ai::read_error_body(res).await;
        return Err(ai::status_error_with_body(
            status,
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

async fn file_form(
    path: &Path,
    name: &str,
    mime: &str,
    fields: Vec<(&'static str, String)>,
) -> Result<Form, AiError> {
    let bytes = tokio::fs::read(path)
        .await
        .map_err(|_| failed("Could not read the audio file."))?;
    let file = Part::bytes(bytes)
        .file_name(name.to_owned())
        .mime_str(mime)
        .map_err(|_| failed("Could not prepare the audio file."))?;
    Ok(fields
        .into_iter()
        .fold(Form::new().part("file", file), |form, (name, value)| {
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
        };
        let transcript = eleven_style(&provider, &path, &options, Duration::from_secs(2))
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
        let err = upload_copy_with_limit(&bad_state, &ollama, &fixture, &work1, 25_000_000)
            .await
            .unwrap_err();
        assert_eq!(err.code, "TRANSCRIPTION_FAILED");

        // 2. Converted WAV exceeding upload limit must return FILE_TOO_LARGE, never mp3.
        let ok_state = AppState::new(
            crate::config::Config::for_tests(dir.path()),
            crate::db::open_memory().await.unwrap(),
        );
        let work2 = Workdir::new(&ok_state).await.unwrap();
        let err2 = upload_copy_with_limit(&ok_state, &ollama, &fixture, &work2, 128)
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
        let err_size = transcribe_file_with_limit(&ok_state, &ollama, &fixture, &opts, 128)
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
                    if headers.contains_key("xi-api-key") || headers.contains_key("x-goog-api-key")
                    {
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
        let gemini_redirect = redirect_target.clone();
        let app = Router::new()
            .route(
                "/speech-to-text",
                post(move || {
                    let loc = redirect_target.clone();
                    async move { (StatusCode::FOUND, [(axum::http::header::LOCATION, loc)]) }
                }),
            )
            .route(
                "/v1beta/models/gemini-2.5-flash:generateContent",
                post(move || {
                    let loc = gemini_redirect.clone();
                    async move {
                        (
                            StatusCode::TEMPORARY_REDIRECT,
                            [(axum::http::header::LOCATION, loc)],
                        )
                    }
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
        };
        let redirected = Options {
            model: "gemini-2.5-flash".into(),
            ..gm_opts.clone()
        };
        assert!(
            transcribe_file(&state, &gemini, &clip, &redirected)
                .await
                .is_err()
        );
        assert!(!leaked.load(Ordering::SeqCst));
        assert!(captured_interaction.lock().unwrap().is_none());
        let out = transcribe_file(&state, &gemini, &clip, &gm_opts)
            .await
            .unwrap();
        assert_eq!(out.text, "Gemini transcript");
        assert_eq!(
            captured_interaction.lock().unwrap().as_ref().unwrap()["store"],
            false
        );
    }
}
