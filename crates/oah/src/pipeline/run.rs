//! Worker for `pipeline` jobs (spec sections 7 to 12): decode, speech detection, chunk plan,
//! chunk transcription with retries, merge, save. Every step can run again after a crash;
//! finished chunks are never sent again.

use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::{TryStreamExt, stream};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tokio::io::{AsyncReadExt as _, AsyncSeekExt as _};
use tokio::process::Command;

use super::rate_control::{AbortHandle, AcquireError, MAX_INLINE_COOLDOWN, ProviderLimiter};
use super::{MAX_JOB_ATTEMPTS, merge, plan, rate_control, vad};
use crate::AppState;
use crate::ai::{self, Provider};
use crate::jobs::{self, Job, Outcome};
use crate::routes::recordings::media;
use crate::transcribe::profiles::{self, AudioProfile, UploadCodec};
use crate::transcribe::{self, Options, Saved};

/// Tries per chunk before it fails or defers.
const CHUNK_ATTEMPTS: u32 = 6;
const MAX_DURATION_MS: i64 = 86_400_000;
const MAX_DECODED_SAMPLES: u64 = 1_382_400_320;
const MIB: u64 = 1024 * 1024;
/// Free space needed on top of the PCM for decoding.
const DECODE_RESERVE: u64 = 64 * MIB;
/// Free space a paused job waits for before it resumes (spec section 7.2).
const RESUME_RESERVE: u64 = 512 * MIB;
/// Speech detection checkpoint, next to the job's other files.
const VAD_CHECKPOINT: &str = "vad-checkpoint.bin";
/// Persisted packed-chunk virtual timeline map.
const PLAN_FILE: &str = "plan.json";
const WAIT_DECODE: &str = "Waiting for disk space to decode the source audio";
const WAIT_FINISH_DECODE: &str = "Waiting for disk space to finish decoding audio";
const ERROR_CHARS: usize = 1000;

/// Free space a decode needs to start: the PCM plus the decode reserve.
fn decode_budget(pcm_bytes: u64) -> u64 {
    pcm_bytes + DECODE_RESERVE
}

/// Free space a paused decode needs to resume. The PCM counts only while it is not on disk yet.
fn resume_budget(pcm_bytes: u64, pcm_exists: bool) -> u64 {
    let pcm = if pcm_exists { 0 } else { pcm_bytes };
    pcm + RESUME_RESERVE
}

/// Why a step stopped the job early.
pub enum Stop {
    /// Terminal failure with the stored error type and message.
    Fail { code: &'static str, message: String },
    /// The job was cancelled; its files are removed.
    Cancelled,
    /// Transient failure; the job runs again later.
    Retry(String),
    /// Sustained rate limit; completed chunks and workdir stay intact and the job resumes later.
    Defer { after: Duration, message: String },
    /// Sibling chunk already tripped the shared breaker.
    Aborted,
    /// Another worker took the job over, so this run stops without recording anything.
    LeaseLost,
}

type Step<T> = Result<T, Stop>;

/// Stops the run when a lease-guarded write wrote nothing, which means the lease was lost.
fn guard(wrote: bool) -> Step<()> {
    if wrote { Ok(()) } else { Err(Stop::LeaseLost) }
}

impl From<sqlx::Error> for Stop {
    fn from(e: sqlx::Error) -> Self {
        Stop::Retry(e.to_string())
    }
}

impl From<io::Error> for Stop {
    fn from(e: io::Error) -> Self {
        Stop::Retry(e.to_string())
    }
}

/// Options the transcription module passed in the job payload.
#[derive(Default)]
struct Payload {
    provider_id: Option<String>,
    model: Option<String>,
    language: Option<String>,
}

fn bad_payload() -> Stop {
    Stop::Fail {
        code: "INTERNAL_ERROR",
        message: "Pipeline job payload is unreadable".into(),
    }
}

/// Strictly validates the stored pipeline job payload so empty, null, malformed, or blank
/// `providerId` values fail instead of silently falling back to another transcription provider.
///
/// Only two shapes are accepted:
/// 1. Standard payloads containing a non-empty string `providerId` (plus optional `model`,
///    `language`, `trigger`).
/// 2. Historical retry payloads from older runs where `providerId` was stripped by `json_remove`,
///    explicitly recognized by having no `providerId` key, at least one of `language` or `trigger`,
///    and no unknown keys.
fn parse_payload(raw: &str) -> Step<Payload> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(bad_payload());
    }
    let val: Value = serde_json::from_str(trimmed).map_err(|_| bad_payload())?;
    let Some(obj) = val.as_object() else {
        return Err(bad_payload());
    };
    if obj.is_empty() {
        return Err(bad_payload());
    }
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "providerId" | "model" | "language" | "trigger"
        ) {
            return Err(bad_payload());
        }
    }

    let provider_id = match obj.get("providerId") {
        Some(v) => {
            let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return Err(bad_payload());
            };
            Some(s.to_owned())
        }
        None => None,
    };

    let model = match obj.get("model") {
        Some(Value::Null) | None => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Err(bad_payload());
            }
            Some(trimmed.to_owned())
        }
        Some(_) => return Err(bad_payload()),
    };

    let language = match obj.get("language") {
        Some(Value::Null) | None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(bad_payload()),
    };

    if let Some(trigger) = obj.get("trigger") {
        let valid_trigger = trigger
            .as_str()
            .is_some_and(|t| matches!(t, "manual" | "auto"));
        if !valid_trigger {
            return Err(bad_payload());
        }
    }

    if provider_id.is_none() {
        // Explicit compatibility for legacy retry rows whose providerId was stripped before upgrade
        // (older retries removed `providerId` while preserving `trigger`/`language` and often `model`).
        let has_legacy_key = obj.contains_key("language") || obj.contains_key("trigger");
        if !has_legacy_key {
            return Err(bad_payload());
        }
    }

    Ok(Payload {
        provider_id,
        model,
        language,
    })
}

/// Work directory of one job: decoded PCM, speech probabilities, and temporary chunk files.
pub fn pipeline_dir(state: &AppState, job_id: &str) -> PathBuf {
    state.config.storage_root.join(".pipeline").join(job_id)
}

/// Marks the job cancelled unless it already reached a final phase. Returns false when the job
/// finished first, so the caller can tell the user the cancel came too late.
pub(super) async fn cancel(db: &SqlitePool, job_id: &str) -> Result<bool, sqlx::Error> {
    let res = sqlx::query(
        "INSERT INTO pipeline_runs (job_id, phase, updated_at) VALUES (?, 'cancelled', ?)
         ON CONFLICT (job_id) DO UPDATE SET phase = 'cancelled', updated_at = excluded.updated_at
         WHERE pipeline_runs.phase NOT IN ('cancelled', 'completed', 'needs_alignment', 'failed')",
    )
    .bind(job_id)
    .bind(crate::db::now_ms())
    .execute(db)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Sets the phase shown to users. A cancelled job keeps its phase. A worker that lost its lease
/// writes nothing, so the run that replaced it keeps its own phase.
pub(super) async fn set_phase(
    db: &SqlitePool,
    lease: &Lease,
    phase: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO pipeline_runs (job_id, phase, updated_at) VALUES (?, ?, ?)
         ON CONFLICT (job_id) DO UPDATE SET phase = excluded.phase, updated_at = excluded.updated_at
         WHERE pipeline_runs.phase <> 'cancelled'
           AND EXISTS (SELECT 1 FROM jobs WHERE id = ? AND state = 'running' AND lease_gen = ?)",
    )
    .bind(&lease.id)
    .bind(phase)
    .bind(crate::db::now_ms())
    .bind(&lease.id)
    .bind(lease.lease_gen)
    .execute(db)
    .await?;
    Ok(())
}

/// The claim this worker holds: the job id plus the generation that identifies the claim.
pub(super) struct Lease {
    pub id: String,
    pub lease_gen: i64,
}

impl Lease {
    fn of(job: &Job) -> Self {
        Self {
            id: job.id.clone(),
            lease_gen: job.lease_gen,
        }
    }
}

async fn is_cancelled(db: &SqlitePool, job_id: &str) -> Result<bool, sqlx::Error> {
    let phase: Option<String> =
        sqlx::query_scalar("SELECT phase FROM pipeline_runs WHERE job_id = ?")
            .bind(job_id)
            .fetch_optional(db)
            .await?;
    Ok(phase.as_deref() == Some("cancelled"))
}

async fn check_cancel(db: &SqlitePool, job_id: &str) -> Step<()> {
    if is_cancelled(db, job_id).await? {
        Err(Stop::Cancelled)
    } else {
        Ok(())
    }
}

/// Optional test hook invoked right before evaluating the pre-flight send gate for a chunk.
type BeforeGateHook = Arc<dyn Fn(i64) -> BoxFuture<'static, ()> + Send + Sync>;

/// Runs one pipeline job and turns the outcome into the queue's result.
pub async fn run(state: AppState, job: Job) -> Outcome {
    run_with_profile(state, job, None, None, None).await
}

async fn run_with_profile(
    state: AppState,
    job: Job,
    profile_override: Option<AudioProfile>,
    limiter_override: Option<Arc<ProviderLimiter>>,
    before_gate_hook: Option<BeforeGateHook>,
) -> Outcome {
    match process(
        &state,
        &job,
        profile_override,
        limiter_override,
        before_gate_hook,
    )
    .await
    {
        Ok(()) => Outcome::Done,
        Err(Stop::Cancelled) => {
            let _ = tokio::fs::remove_dir_all(pipeline_dir(&state, &job.id)).await;
            Outcome::Done
        }
        Err(Stop::Fail { code, message }) => {
            let _ = set_phase(&state.db, &Lease::of(&job), "failed").await;
            if let (Some(user), Some(recording)) =
                (job.user_id.as_deref(), job.recording_id.as_deref())
            {
                crate::webhooks::emit_soft(
                    &state,
                    user,
                    recording,
                    "transcription.failed",
                    Some(&message),
                )
                .await;
            }
            Outcome::Failed {
                code,
                message: truncate(message),
            }
        }
        Err(Stop::LeaseLost) => {
            // The renewer notices the lost lease too; nothing is written either way.
            Outcome::Done
        }
        Err(Stop::Defer { after, message }) => {
            let lease = Lease::of(&job);
            let _ = reset_running_chunks(&state.db, &lease).await;
            let delay = after.max(jobs::backoff(job.attempts));
            if job.attempts >= MAX_JOB_ATTEMPTS {
                let _ = set_phase(&state.db, &lease, "failed").await;
                if let (Some(user), Some(recording)) =
                    (job.user_id.as_deref(), job.recording_id.as_deref())
                {
                    crate::webhooks::emit_soft(
                        &state,
                        user,
                        recording,
                        "transcription.failed",
                        Some(&message),
                    )
                    .await;
                }
            } else {
                let _ = set_phase(&state.db, &lease, "queued").await;
            }
            Outcome::Retry {
                code: "RATE_LIMITED",
                message: truncate(message),
                after: delay,
            }
        }
        Err(Stop::Aborted) => Outcome::Retry {
            code: "PIPELINE_RETRY",
            message: "Pipeline run was interrupted".into(),
            after: jobs::backoff(job.attempts),
        },
        Err(Stop::Retry(message)) => Outcome::Retry {
            code: "PIPELINE_RETRY",
            message: truncate(message),
            after: jobs::backoff(job.attempts),
        },
    }
}

/// Options of one pipeline run: the stored model and language, and the speaker settings read
/// when the job runs, the same way the synchronous path reads them (spec section 3.3).
async fn run_options(
    state: &AppState,
    user_id: &str,
    filename: String,
    model: String,
    language: Option<String>,
) -> Step<Options> {
    let (diarize, speaker_count) = transcribe::speaker_settings(state, user_id)
        .await
        .map_err(|e| Stop::Retry(e.message))?;
    Ok(Options {
        filename,
        model,
        language,
        diarize,
        speaker_count,
        managed_retries: true,
    })
}

fn truncate(text: String) -> String {
    text.chars().take(ERROR_CHARS).collect()
}

async fn process(
    state: &AppState,
    job: &Job,
    profile_override: Option<AudioProfile>,
    limiter_override: Option<Arc<ProviderLimiter>>,
    before_gate_hook: Option<BeforeGateHook>,
) -> Step<()> {
    let db = &state.db;
    let lease = Lease::of(job);
    let id = job.id.as_str();
    set_phase(db, &lease, "queued").await?;
    check_cancel(db, id).await?;

    let payload = parse_payload(&job.payload)?;
    let (Some(user_id), Some(recording_id)) = (job.user_id.as_deref(), job.recording_id.as_deref())
    else {
        return Err(Stop::Fail {
            code: "INTERNAL_ERROR",
            message: "Pipeline job has no recording".into(),
        });
    };
    let row: Option<(String, String, i64, String)> = sqlx::query_as(
        "SELECT storage_type, storage_path, duration, filename FROM recordings WHERE id = ? AND user_id = ? AND deleted_at IS NULL",
    )
    .bind(recording_id)
    .bind(user_id)
    .fetch_optional(db)
    .await?;
    let Some((storage_type, storage_path, duration_ms, filename)) = row else {
        return Err(Stop::Fail {
            code: "RECORDING_NOT_FOUND",
            message: "Recording is missing or deleted".into(),
        });
    };
    // The pipeline reads a local file. Object-storage audio is fetched for this run.
    let source = match state
        .storage
        .materialize(&storage_type, &storage_path)
        .await
    {
        Ok(source) => source,
        Err(crate::storage::StorageError::NotFound) => {
            return Err(Stop::Fail {
                code: "FileNotFoundError",
                message: "Audio file is missing".into(),
            });
        }
        Err(e) => {
            return Err(Stop::Fail {
                code: "STORAGE_ERROR",
                message: e.to_string(),
            });
        }
    };
    let audio = source.path().to_path_buf();
    // The stored provider is kept across retries while it exists. Only a confirmed RowNotFound
    // falls back to the current default; database, decryption, or non-transcribable provider
    // errors never switch providers.
    let (provider, kept) = match payload.provider_id.as_deref() {
        Some(provider_id) => {
            match ai::lookup_transcription_provider(state, user_id, provider_id).await {
                Ok(ai::ProviderLookup::Found(provider)) => (*provider, true),
                Ok(ai::ProviderLookup::NotFound) => {
                    let provider = ai::transcription_provider(state, user_id, None)
                        .await
                        .map_err(|e| Stop::Fail {
                            code: e.code,
                            message: e.message,
                        })?;
                    (provider, false)
                }
                Ok(ai::ProviderLookup::NotTranscribable(name)) => {
                    return Err(Stop::Fail {
                        code: "NO_TRANSCRIPTION_PROVIDER",
                        message: format!("Provider {name} does not support transcription"),
                    });
                }
                Err(ai::ProviderLookupError::Database(e)) => {
                    return Err(Stop::Retry(e.to_string()));
                }
                Err(ai::ProviderLookupError::Decrypt(message)) => {
                    return Err(Stop::Fail {
                        code: "INTERNAL_ERROR",
                        message,
                    });
                }
            }
        }
        None => {
            let provider = ai::transcription_provider(state, user_id, None)
                .await
                .map_err(|e| Stop::Fail {
                    code: e.code,
                    message: e.message,
                })?;
            (provider, false)
        }
    };
    // A model name belongs to the provider it was chosen for.
    let model = match payload.model.clone() {
        Some(model) if kept => model,
        _ => provider.transcription_model(),
    };
    let filename = state
        .config
        .field_key
        .decrypt(&filename)
        .unwrap_or_else(|_| "recording".to_owned());
    let options = run_options(
        state,
        user_id,
        filename,
        model.clone(),
        payload.language.clone(),
    )
    .await?;

    // Duration limits (spec section 6.2).
    let probed = media::probe(&state.config.ffprobe, &audio)
        .await
        .map_or(0, |p| p.duration_ms);
    let duration_ms = duration_ms.max(probed);
    if duration_ms <= 0 {
        return Err(Stop::Fail {
            code: "AudioError",
            message: "Unable to determine source audio duration for disk budgeting".into(),
        });
    }
    if duration_ms > MAX_DURATION_MS {
        return Err(Stop::Fail {
            code: "LimitError",
            message: "Source audio exceeds the 24-hour pipeline limit".into(),
        });
    }

    let dir = pipeline_dir(state, id);
    tokio::fs::create_dir_all(&dir).await?;
    let pcm = dir.join("audio.pcm");
    if !pcm.exists() {
        let pcm_bytes = (duration_ms as u64 * 32_000).div_ceil(1000);
        decode_when_space(state, &lease, &audio, &dir, pcm_bytes).await?;
    }
    let samples = tokio::fs::metadata(&pcm).await?.len() / 2;
    if samples > MAX_DECODED_SAMPLES {
        return Err(Stop::Fail {
            code: "LimitError",
            message: "Decoded audio exceeds the 24-hour pipeline limit".into(),
        });
    }

    let profile = profile_override.unwrap_or_else(|| profiles::resolve_with_env(&provider, &model));
    let limits = plan::ChunkLimits::from_seconds(profile.target_chunk_secs, profile.max_chunk_secs);
    let probs = speech_probs(state, &lease, &dir, &pcm, samples).await?;
    let spans = plan::speech_spans(&probs, samples);
    let planned = plan::plan_chunks(&spans, &probs, samples, limits);
    let chunk_plan = ensure_plan(
        db,
        &lease,
        &dir,
        &pcm,
        samples,
        &planned,
        limits.max_samples,
    )
    .await?;

    set_phase(db, &lease, "transcribing").await?;
    guard(jobs::set_progress(db, id, lease.lease_gen, 0.68).await?)?;
    let limiter = limiter_override.unwrap_or_else(|| {
        rate_control::for_provider(&provider.id, profile.default_concurrency, profile.max_rpm)
    });
    let breaker = Arc::new(CircuitBreaker::new());
    let ctx = Ctx {
        state,
        lease: &lease,
        provider: &provider,
        options: &options,
        profile: &profile,
        limiter: &limiter,
        breaker: &breaker,
        before_gate_hook: before_gate_hook.as_ref(),
        pcm: &pcm,
        dir: &dir,
        plan: &chunk_plan,
        max_chunk_samples: limits.max_samples,
    };
    transcribe_chunks(&ctx).await?;

    let rows: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT state, response FROM pipeline_chunks WHERE job_id = ? ORDER BY idx")
            .bind(id)
            .fetch_all(db)
            .await?;
    if let Some((_, _)) = rows.iter().find(|(s, _)| s == "failed") {
        let message: String = sqlx::query_scalar(
            "SELECT error_message FROM pipeline_chunks WHERE job_id = ? AND state = 'failed' ORDER BY idx LIMIT 1",
        )
        .bind(id)
        .fetch_one(db)
        .await?;
        return Err(Stop::Fail {
            code: "ChunkFailed",
            message,
        });
    }
    let stored: Vec<merge::Stored> = rows
        .iter()
        .map(|(_, response)| {
            response
                .as_deref()
                .and_then(|r| serde_json::from_str(r).ok())
                .ok_or_else(|| Stop::Fail {
                    code: "ChunkFailed",
                    message: "Stored chunk result is unreadable".into(),
                })
        })
        .collect::<Step<_>>()?;
    let chunks: Vec<merge::ChunkIn> = stored
        .iter()
        .zip(&chunk_plan)
        .enumerate()
        .map(|(index, (result, planned))| merge::ChunkIn {
            index,
            start_sample: planned.start_sample,
            end_sample: planned.end_sample,
            spans: &planned.spans,
            overlap_prefix_samples: planned.overlap_prefix_samples,
            result,
        })
        .collect();
    let merged = merge::merge(&chunks);

    save_merged(
        state,
        &lease,
        user_id,
        recording_id,
        &provider.name,
        &model,
        &merged,
    )
    .await?;
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

/// Saves the merged result as the job's transcript. The terminal phase goes into the same
/// transaction as the transcript, and a cancel that committed first wins over the save
/// (spec section 13.1).
async fn save_merged(
    state: &AppState,
    lease: &Lease,
    user_id: &str,
    recording_id: &str,
    provider: &str,
    model: &str,
    merged: &merge::Merged,
) -> Step<()> {
    let timeline = match &merged.timestamp_source {
        Some(source) if !merged.timeline.is_empty() => {
            Some((Value::Array(merged.timeline.clone()), *source))
        }
        _ => None,
    };
    let phase = if merged.needs_alignment {
        "needs_alignment"
    } else {
        "completed"
    };
    match transcribe::save_transcript(
        state,
        Saved {
            user_id,
            recording_id,
            transcript: &merged.transcript,
            provider,
            model,
            transcription_type: "server",
            timeline,
            job: Some((&lease.id, lease.lease_gen, phase)),
        },
    )
    .await
    {
        Ok(()) => Ok(()),
        Err(e) if e.code == "JOB_CANCELLED" => Err(Stop::Cancelled),
        Err(e) if e.code == "JOB_LEASE_LOST" => Err(Stop::LeaseLost),
        Err(e) => Err(Stop::Retry(e.message)),
    }
}

/// Decodes the source to PCM once the disk budget allows it (spec section 7). A decode that
/// fails while space is short pauses the job instead of failing it.
async fn decode_when_space(
    state: &AppState,
    lease: &Lease,
    audio: &Path,
    dir: &Path,
    pcm_bytes: u64,
) -> Step<()> {
    let first = decode_budget(pcm_bytes);
    let resume = resume_budget(pcm_bytes, false);
    wait_for_space(state, lease, first, resume, WAIT_DECODE).await?;
    loop {
        set_phase(&state.db, lease, "decode").await?;
        guard(jobs::set_progress(&state.db, &lease.id, lease.lease_gen, 0.05).await?)?;
        match decode(&state.config.ffmpeg, audio, dir).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                let free = fs4::available_space(&state.config.storage_root)?;
                if free >= first {
                    return Err(Stop::Fail {
                        code: "AudioError",
                        message: format!("ffmpeg decode failed: {e}"),
                    });
                }
                wait_for_space(state, lease, first, resume, WAIT_FINISH_DECODE).await?;
            }
        }
    }
}

/// Waits until `first` bytes are free on the data volume. Once the job has paused, it resumes
/// only when `resume` bytes are free. Shows `paused_disk` with `message` while it waits.
async fn wait_for_space(
    state: &AppState,
    lease: &Lease,
    first: u64,
    resume: u64,
    message: &str,
) -> Step<()> {
    let mut need = first;
    loop {
        check_cancel(&state.db, &lease.id).await?;
        let free = fs4::available_space(&state.config.storage_root)?;
        if free >= need {
            guard(
                sqlx::query(
                    "UPDATE jobs SET error_code = NULL, error_message = NULL
                     WHERE id = ? AND state = 'running' AND lease_gen = ?",
                )
                .bind(&lease.id)
                .bind(lease.lease_gen)
                .execute(&state.db)
                .await?
                .rows_affected()
                    == 1,
            )?;
            return Ok(());
        }
        need = resume;
        set_phase(&state.db, lease, "paused_disk").await?;
        guard(
            sqlx::query(
                "UPDATE jobs SET error_code = 'DiskBudgetError', error_message = ?
                 WHERE id = ? AND state = 'running' AND lease_gen = ?",
            )
            .bind(message)
            .bind(&lease.id)
            .bind(lease.lease_gen)
            .execute(&state.db)
            .await?
            .rows_affected()
                == 1,
        )?;
        // Re-check every 30 s, but notice a cancel within a second.
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            check_cancel(&state.db, &lease.id).await?;
        }
    }
}

/// ffmpeg to 16 kHz mono s16le, written to a temporary name and renamed when complete.
async fn decode(ffmpeg: &Path, source: &Path, dir: &Path) -> Result<(), String> {
    let mut partial = TempChunkFile::new(dir.join("audio.pcm.partial"));
    let out = Command::new(ffmpeg)
        .kill_on_drop(true)
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-y", "-i"])
        .arg(source)
        .args([
            "-map",
            "0:a:0",
            "-vn",
            "-ac",
            "1",
            "-ar",
            "16000",
            "-c:a",
            "pcm_s16le",
            "-f",
            "s16le",
        ])
        .arg(partial.path())
        .output()
        .await
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    tokio::fs::File::open(partial.path())
        .await
        .map_err(|e| e.to_string())?
        .sync_all()
        .await
        .map_err(|e| e.to_string())?;
    tokio::fs::rename(partial.path(), dir.join("audio.pcm"))
        .await
        .map_err(|e| e.to_string())?;
    partial.disarm();
    Ok(())
}

/// Speech probabilities, from the saved file when it is complete, otherwise computed.
/// A checkpoint is saved after each block, so an interrupted run resumes at the last block.
async fn speech_probs(
    state: &AppState,
    lease: &Lease,
    dir: &Path,
    pcm: &Path,
    samples: u64,
) -> Step<Vec<u8>> {
    let marker = dir.join("vad.complete");
    let probs_path = dir.join("vad-probabilities.u8");
    let expected_frames = samples.div_ceil(512);
    if let (Ok(text), Ok(meta)) = (
        tokio::fs::read_to_string(&marker).await,
        tokio::fs::metadata(&probs_path).await,
    ) && text == samples.to_string()
        && meta.len() == expected_frames
    {
        return Ok(tokio::fs::read(&probs_path).await?);
    }

    set_phase(&state.db, lease, "vad").await?;
    guard(jobs::set_progress(&state.db, &lease.id, lease.lease_gen, 0.10).await?)?;
    let checkpoint_path = dir.join(VAD_CHECKPOINT);
    // A damaged or mismatched checkpoint is ignored, so the run starts from block 0.
    let resume = tokio::fs::read(&checkpoint_path)
        .await
        .ok()
        .and_then(|bytes| vad::decode_checkpoint(&bytes, samples as usize));
    let handle = tokio::runtime::Handle::current();
    let db = state.db.clone();
    let pid = lease.id.clone();
    let (progress_id, progress_gen) = (pid.clone(), lease.lease_gen);
    let pcm_path = pcm.to_owned();
    let ckpt_path = checkpoint_path.clone();
    let probs = tokio::task::spawn_blocking(move || -> Result<Option<Vec<u8>>, String> {
        use std::io::Read as _;
        let mut session = vad::load()?;
        let mut file = std::fs::File::open(&pcm_path).map_err(|e| e.to_string())?;
        let read = move |start: usize, count: usize| -> Result<Vec<f32>, String> {
            let mut bytes = vec![0u8; count * 2];
            file.seek(SeekFrom::Start(start as u64 * 2))
                .map_err(|e| e.to_string())?;
            let mut filled = 0;
            while filled < bytes.len() {
                let n = file.read(&mut bytes[filled..]).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            Ok(bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| i16::from_le_bytes(*b) as f32 / 32768.0)
                .collect())
        };
        let progress = move |fraction: f64, cp: &vad::Checkpoint| -> bool {
            // A failed checkpoint only costs time after a crash, so it is logged and the run goes on.
            let bytes = vad::encode_checkpoint(samples as usize, cp);
            if let Err(e) = write_atomic(&ckpt_path, &bytes) {
                tracing::warn!(job = %pid, error = %e, "could not save speech detection checkpoint");
            }
            handle.block_on(async {
                // A lost lease stops the detection instead of reporting progress for a run that
                // no longer exists.
                let held = jobs::set_progress(&db, &progress_id, progress_gen, 0.10 + 0.55 * fraction)
                    .await
                    .unwrap_or(false);
                held && !matches!(is_cancelled(&db, &pid).await, Ok(true))
            })
        };
        vad::speech_probs(&mut session, samples as usize, resume, read, progress)
    })
    .await
    .map_err(|e| Stop::Retry(e.to_string()))?
    .map_err(Stop::Retry)?;
    let Some(probs) = probs else {
        return Err(Stop::Cancelled);
    };

    write_atomic(&probs_path, &probs)?;
    write_atomic(&marker, samples.to_string().as_bytes())?;
    let _ = tokio::fs::remove_file(&checkpoint_path).await;
    Ok(probs)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PersistedPlan {
    chunks: Vec<PersistedChunk>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct PersistedChunk {
    chunk_id: String,
    #[serde(flatten)]
    plan: plan::PlannedChunk,
}

type ExistingChunkRow = (i64, String, i64, i64, String);

fn compute_chunk_id(
    job_id: &str,
    index: usize,
    start_sample: u64,
    end_sample: u64,
    pcm_bytes: &[u8],
) -> String {
    let digest = hex::encode(Sha256::digest(pcm_bytes));
    let full = hex::encode(Sha256::digest(
        format!("{job_id}:{index}:{start_sample}:{end_sample}:{digest}").as_bytes(),
    ));
    full[..24].to_owned()
}

async fn load_matching_plan(
    plan_path: &Path,
    rows: &[ExistingChunkRow],
    total_samples: u64,
) -> Option<Vec<plan::PlannedChunk>> {
    let bytes = tokio::fs::read(plan_path).await.ok()?;
    let persisted = serde_json::from_slice::<PersistedPlan>(&bytes).ok()?;
    if persisted.chunks.len() != rows.len() {
        return None;
    }
    let valid = persisted.chunks.iter().zip(rows).enumerate().all(
        |(i, (pc, (idx, cid, start, end, _)))| {
            *idx == i as i64
                && pc.chunk_id == *cid
                && pc.plan.start_sample == *start as u64
                && pc.plan.end_sample == *end as u64
                && pc.plan.is_valid(total_samples)
        },
    );
    valid.then(|| persisted.chunks.into_iter().map(|c| c.plan).collect())
}

/// Verifies cryptographically that stored rows without a `plan.json` are a genuine non-overlapping
/// legacy contiguous plan by recomputing every `chunk_id` against `audio.pcm[start..end]`.
async fn verify_legacy_contiguous_plan(
    job_id: &str,
    pcm: &Path,
    rows: &[ExistingChunkRow],
    total_samples: u64,
    max_chunk_samples: u64,
) -> Step<Option<Vec<plan::PlannedChunk>>> {
    let mut chunks = Vec::with_capacity(rows.len());
    let mut prev_end: u64 = 0;
    for (i, (idx, cid, start, end, _)) in rows.iter().enumerate() {
        if *idx != i as i64 || *start < 0 || *end <= *start {
            return Ok(None);
        }
        let s = *start as u64;
        let e = *end as u64;
        if e > total_samples || (e - s) > max_chunk_samples {
            return Ok(None);
        }
        if i > 0 && s < prev_end {
            return Ok(None);
        }
        let candidate = plan::PlannedChunk::contiguous(s, e);
        let pcm_bytes = build_chunk_pcm(pcm, &candidate).await?;
        let expected = compute_chunk_id(job_id, i, s, e, &pcm_bytes);
        if expected != *cid {
            return Ok(None);
        }
        prev_end = e;
        chunks.push(candidate);
    }
    Ok(Some(chunks))
}

/// Writes the chunk plan and `plan.json` once under lease protection. Later runs validate and
/// reuse the stored plan so completed chunks never shift positions across crashes or retries.
async fn ensure_plan(
    db: &SqlitePool,
    lease: &Lease,
    dir: &Path,
    pcm: &Path,
    total_samples: u64,
    planned: &[plan::PlannedChunk],
    max_chunk_samples: u64,
) -> Step<Vec<plan::PlannedChunk>> {
    let job_id = lease.id.as_str();
    let existing: Vec<ExistingChunkRow> = sqlx::query_as(
        "SELECT idx, chunk_id, start_sample, end_sample, state FROM pipeline_chunks WHERE job_id = ? ORDER BY idx",
    )
    .bind(job_id)
    .fetch_all(db)
    .await?;

    let plan_path = dir.join(PLAN_FILE);
    if !existing.is_empty() {
        if let Some(valid) = load_matching_plan(&plan_path, &existing, total_samples).await {
            return Ok(valid);
        }

        // Only treat missing plan.json as a legacy contiguous plan when every chunk_id SHA-256
        // matches contiguous audio.pcm[start..end] and adjacent ranges do not overlap.
        if !plan_path.exists()
            && let Some(legacy) = verify_legacy_contiguous_plan(
                job_id,
                pcm,
                &existing,
                total_samples,
                max_chunk_samples,
            )
            .await?
        {
            return Ok(legacy);
        }

        // If any chunk completed, refuse to rebuild and risk shifting timestamps.
        if existing.iter().any(|(_, _, _, _, st)| st == "completed") {
            return Err(Stop::Fail {
                code: "ChunkFailed",
                message: "Stored chunk plan is missing or unreadable".into(),
            });
        }
    }

    let mut persisted_chunks = Vec::with_capacity(planned.len());
    for (index, chunk) in planned.iter().enumerate() {
        let pcm_bytes = build_chunk_pcm(pcm, chunk).await?;
        let chunk_id = compute_chunk_id(
            job_id,
            index,
            chunk.start_sample,
            chunk.end_sample,
            &pcm_bytes,
        );
        persisted_chunks.push(PersistedChunk {
            chunk_id,
            plan: chunk.clone(),
        });
    }

    let encoded = serde_json::to_vec(&PersistedPlan {
        chunks: persisted_chunks
            .iter()
            .map(|c| PersistedChunk {
                chunk_id: c.chunk_id.clone(),
                plan: c.plan.clone(),
            })
            .collect(),
    })
    .map_err(|e| Stop::Retry(e.to_string()))?;

    let mut tx = crate::db::begin_write(db).await?;
    let lease_held: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM jobs WHERE id = ? AND state = 'running' AND lease_gen = ?",
    )
    .bind(job_id)
    .bind(lease.lease_gen)
    .fetch_one(&mut *tx)
    .await?;
    guard(lease_held == 1)?;

    let live_rows: Vec<ExistingChunkRow> = sqlx::query_as(
        "SELECT idx, chunk_id, start_sample, end_sample, state FROM pipeline_chunks WHERE job_id = ? ORDER BY idx",
    )
    .bind(job_id)
    .fetch_all(&mut *tx)
    .await?;
    if !live_rows.is_empty() {
        if let Some(valid) = load_matching_plan(&plan_path, &live_rows, total_samples).await {
            return Ok(valid);
        }
        if live_rows.iter().any(|(_, _, _, _, st)| st == "completed") {
            return Err(Stop::Fail {
                code: "ChunkFailed",
                message: "Stored chunk plan is missing or unreadable".into(),
            });
        }
        sqlx::query("DELETE FROM pipeline_chunks WHERE job_id = ?")
            .bind(job_id)
            .execute(&mut *tx)
            .await?;
    }

    // Write plan.json atomically only after confirming the write transaction holds the live lease.
    write_atomic(&plan_path, &encoded)?;
    for (index, pc) in persisted_chunks.iter().enumerate() {
        sqlx::query(
            "INSERT INTO pipeline_chunks (job_id, idx, chunk_id, start_sample, end_sample) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(job_id)
        .bind(index as i64)
        .bind(&pc.chunk_id)
        .bind(pc.plan.start_sample as i64)
        .bind(pc.plan.end_sample as i64)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(planned.to_vec())
}

enum BreakerReason {
    Fatal { message: String },
    RateLimited { after: Duration, message: String },
}

/// Shared job-level circuit breaker stopping remaining chunks immediately on fatal account/config
/// errors or sustained rate-limit deferral.
struct CircuitBreaker {
    abort: AbortHandle,
    reason: Mutex<Option<BreakerReason>>,
}

impl CircuitBreaker {
    fn new() -> Self {
        Self {
            abort: AbortHandle::new(),
            reason: Mutex::new(None),
        }
    }

    fn is_tripped(&self) -> bool {
        self.abort.is_tripped()
    }

    fn trip_fatal(&self, message: String) {
        let mut slot = self.reason.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(*slot, Some(BreakerReason::Fatal { .. })) {
            *slot = Some(BreakerReason::Fatal { message });
        }
        drop(slot);
        self.abort.trip();
    }

    fn trip_rate_limited(&self, after: Duration, message: String) {
        let mut slot = self.reason.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(BreakerReason::RateLimited { after, message });
        }
        drop(slot);
        self.abort.trip();
    }

    fn to_stop(&self) -> Stop {
        let slot = self.reason.lock().unwrap_or_else(|e| e.into_inner());
        match slot.as_ref() {
            Some(BreakerReason::Fatal { message }) => Stop::Fail {
                code: "ChunkFailed",
                message: message.clone(),
            },
            Some(BreakerReason::RateLimited { after, message }) => Stop::Defer {
                after: *after,
                message: message.clone(),
            },
            None => Stop::Aborted,
        }
    }
}

/// RAII temporary chunk file removed automatically on drop unless disarmed.
struct TempChunkFile(Option<PathBuf>);

impl TempChunkFile {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn path(&self) -> &Path {
        self.0
            .as_deref()
            .expect("TempChunkFile path accessed after disarm")
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempChunkFile {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Pre-flight send gate shared by all outbound business HTTP requests of one chunk.
struct PipelineSendGate {
    chunk_index: i64,
    limiter: Arc<ProviderLimiter>,
    breaker: Arc<CircuitBreaker>,
    before_hook: Option<BeforeGateHook>,
}

impl transcribe::SendGate for PipelineSendGate {
    fn before_send(&self) -> BoxFuture<'_, transcribe::GateDecision> {
        Box::pin(async move {
            if let Some(hook) = &self.before_hook {
                hook(self.chunk_index).await;
            }
            if self.breaker.is_tripped() {
                transcribe::GateDecision::Aborted
            } else if self.limiter.is_cooling_down() {
                transcribe::GateDecision::CoolingDown
            } else {
                transcribe::GateDecision::Proceed
            }
        })
    }
}

/// Everything a chunk send needs.
struct Ctx<'a> {
    state: &'a AppState,
    lease: &'a Lease,
    provider: &'a Provider,
    options: &'a Options,
    profile: &'a AudioProfile,
    limiter: &'a Arc<ProviderLimiter>,
    breaker: &'a Arc<CircuitBreaker>,
    before_gate_hook: Option<&'a BeforeGateHook>,
    pcm: &'a Path,
    dir: &'a Path,
    plan: &'a [plan::PlannedChunk],
    max_chunk_samples: u64,
}

/// Sends every chunk that is not completed, bounded by the provider profile concurrency and
/// dynamic AIMD rate controller.
async fn transcribe_chunks(ctx: &Ctx<'_>) -> Step<()> {
    let db = &ctx.state.db;
    let todo: Vec<i64> = sqlx::query_scalar(
        "SELECT idx FROM pipeline_chunks WHERE job_id = ? AND state <> 'completed' ORDER BY idx",
    )
    .bind(&ctx.lease.id)
    .fetch_all(db)
    .await?;
    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pipeline_chunks WHERE job_id = ?")
        .bind(&ctx.lease.id)
        .fetch_one(db)
        .await?;
    let concurrency = ctx.profile.default_concurrency.max(1);
    let outcome = stream::iter(todo.into_iter().map(Ok::<_, Stop>))
        .try_for_each_concurrent(concurrency, |index| async move {
            if ctx.breaker.is_tripped() {
                return Err(Stop::Aborted);
            }
            let planned = ctx.plan.get(index as usize).ok_or_else(|| Stop::Fail {
                code: "ChunkFailed",
                message: "Stored chunk plan is missing or unreadable".into(),
            })?;
            transcribe_one(ctx, index, planned).await?;
            let done: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pipeline_chunks WHERE job_id = ? AND state = 'completed'",
            )
            .bind(&ctx.lease.id)
            .fetch_one(&ctx.state.db)
            .await?;
            let progress = 0.68 + 0.30 * done as f64 / total.max(1) as f64;
            guard(
                jobs::set_progress(&ctx.state.db, &ctx.lease.id, ctx.lease.lease_gen, progress)
                    .await?,
            )?;
            Ok(())
        })
        .await;
    match outcome {
        Err(Stop::Aborted) => Err(ctx.breaker.to_stop()),
        other => other,
    }
}

/// Encodes one chunk's 16 kHz mono PCM according to `profile.upload_codec`, falling back to WAV
/// when `ffmpeg` encoding fails or when the profile requests WAV directly.
async fn prepare_chunk_file(
    ffmpeg: &Path,
    dir: &Path,
    index: i64,
    pcm: &[u8],
    profile: &AudioProfile,
) -> io::Result<(TempChunkFile, u64)> {
    if profile.upload_codec != UploadCodec::Wav {
        let pcm_tmp = TempChunkFile::new(dir.join(format!("chunk-{index:05}.pcm")));
        write_atomic(pcm_tmp.path(), pcm)?;
        let out_path = dir.join(format!(
            "chunk-{index:05}.{}",
            profile.upload_codec.extension()
        ));
        let mut kbps = profile.upload_bitrate_kbps.max(16);
        for _ in 0..2 {
            // Register output path for automatic cleanup before spawning ffmpeg.
            let out_guard = TempChunkFile::new(out_path.clone());
            if encode_pcm(
                ffmpeg,
                pcm_tmp.path(),
                out_guard.path(),
                profile.upload_codec,
                kbps,
            )
            .await
                && let Ok(meta) = tokio::fs::metadata(out_guard.path()).await
                && meta.len() > 0
            {
                if meta.len() <= profile.max_bytes || kbps <= 16 {
                    return Ok((out_guard, meta.len()));
                }
                kbps = (kbps / 2).max(16);
                continue;
            }
            break;
        }
    }

    let wav = wav_bytes(pcm);
    let wav_len = wav.len() as u64;
    let wav_guard = TempChunkFile::new(dir.join(format!("chunk-{index:05}.wav")));
    write_atomic(wav_guard.path(), &wav)?;
    Ok((wav_guard, wav_len))
}

async fn encode_pcm(
    ffmpeg: &Path,
    src_pcm: &Path,
    dst: &Path,
    codec: UploadCodec,
    kbps: u32,
) -> bool {
    let mut cmd = Command::new(ffmpeg);
    cmd.args([
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "s16le",
        "-ar",
        "16000",
        "-ac",
        "1",
        "-i",
    ])
    .arg(src_pcm);
    match codec {
        UploadCodec::OpusOgg => {
            cmd.args(["-c:a", "libopus", "-b:a"])
                .arg(format!("{kbps}k"))
                .args(["-application", "voip", "-f", "ogg"]);
        }
        UploadCodec::Mp3 => {
            cmd.args(["-c:a", "libmp3lame", "-b:a"])
                .arg(format!("{kbps}k"))
                .args(["-f", "mp3"]);
        }
        UploadCodec::Wav => return false,
    }
    cmd.arg(dst);
    media::run(&mut cmd).await
}

/// Sends one chunk with AIMD pacing, fatal circuit breaking, and rate-limit deferral.
async fn transcribe_one(ctx: &Ctx<'_>, index: i64, planned: &plan::PlannedChunk) -> Step<()> {
    let db = &ctx.state.db;
    if ctx.breaker.is_tripped() {
        return Err(Stop::Aborted);
    }
    check_cancel(db, &ctx.lease.id).await?;
    let samples = planned.packed_samples;
    if samples > ctx.max_chunk_samples {
        return record_failure(
            db,
            ctx.lease,
            index,
            "LimitError",
            "Chunk exceeds provider duration limit",
        )
        .await;
    }
    let pcm = build_chunk_pcm(ctx.pcm, planned).await?;
    let (upload_file, upload_size) =
        prepare_chunk_file(&ctx.state.config.ffmpeg, ctx.dir, index, &pcm, ctx.profile).await?;
    if upload_size > ctx.profile.max_bytes {
        return record_failure(
            db,
            ctx.lease,
            index,
            "LimitError",
            "Chunk exceeds provider file-size limit",
        )
        .await;
    }

    let mut attempt = 0;
    loop {
        if ctx.breaker.is_tripped() {
            return Err(Stop::Aborted);
        }
        check_cancel(db, &ctx.lease.id).await?;
        let permit = match ctx
            .limiter
            .acquire(&ctx.breaker.abort, MAX_INLINE_COOLDOWN)
            .await
        {
            Ok(permit) => permit,
            Err(AcquireError::Aborted) => return Err(Stop::Aborted),
            Err(AcquireError::LongCooldown(after)) => {
                let message = "The provider is rate limiting requests.".to_owned();
                ctx.breaker.trip_rate_limited(after, message.clone());
                reset_chunk_queued(db, ctx.lease, index).await?;
                return Err(Stop::Defer { after, message });
            }
        };
        if ctx.breaker.is_tripped() {
            drop(permit);
            return Err(Stop::Aborted);
        }
        check_cancel(db, &ctx.lease.id).await?;

        attempt += 1;
        mark_running(db, ctx.lease, index, attempt).await?;

        // Final pre-flight gate after async DB prep: do not issue an HTTP request if a sibling
        // tripped the breaker or entered global cooldown while we were marking the chunk running.
        if ctx.breaker.is_tripped() {
            drop(permit);
            return Err(Stop::Aborted);
        }
        if ctx.limiter.is_cooling_down() {
            drop(permit);
            attempt -= 1;
            reset_chunk_queued(db, ctx.lease, index).await?;
            continue;
        }

        let gate = PipelineSendGate {
            chunk_index: index,
            limiter: Arc::clone(ctx.limiter),
            breaker: Arc::clone(ctx.breaker),
            before_hook: ctx.before_gate_hook.cloned(),
        };
        let result = transcribe::transcribe_file_with_gate(
            ctx.state,
            ctx.provider,
            upload_file.path(),
            ctx.options,
            Some(&gate),
        )
        .await;

        match result {
            Ok(t) => {
                ctx.limiter.on_success();
                drop(permit);
                let response = serde_json::to_string(&merge::Stored {
                    text: t.text,
                    language: t.language,
                    segments: t.segments,
                })
                .map_err(|e| Stop::Retry(e.to_string()))?;
                store_success(db, ctx.lease, index, &response).await?;
                break;
            }
            Err(e) if e.code == transcribe::PREFLIGHT_ABORTED => {
                drop(permit);
                reset_chunk_queued(db, ctx.lease, index).await?;
                return Err(Stop::Aborted);
            }
            Err(e) if e.code == transcribe::PREFLIGHT_COOLDOWN => {
                drop(permit);
                attempt -= 1;
                reset_chunk_queued(db, ctx.lease, index).await?;
                continue;
            }
            Err(e) if e.code == "AI_EMPTY_RESPONSE" => {
                ctx.limiter.on_success();
                drop(permit);
                let response = serde_json::to_string(&merge::Stored {
                    text: String::new(),
                    language: ctx.options.language.clone(),
                    segments: Vec::new(),
                })
                .map_err(|e| Stop::Retry(e.to_string()))?;
                store_success(db, ctx.lease, index, &response).await?;
                break;
            }
            Err(e) if e.is_fatal_account_or_config() => {
                // Trip the shared breaker synchronously before releasing the concurrency permit
                // or awaiting DB writes so waiting siblings cannot fire another request.
                ctx.breaker.trip_fatal(e.message.clone());
                drop(permit);
                record_failure(db, ctx.lease, index, e.code, &e.message).await?;
                return Err(Stop::Fail {
                    code: "ChunkFailed",
                    message: e.message,
                });
            }
            Err(e) if e.is_rate_limited() => {
                // Record cooldown and AIMD backoff synchronously before releasing the permit.
                let wait = ctx
                    .limiter
                    .on_rate_limit(e.retry_after_ms.map(Duration::from_millis));
                if wait > MAX_INLINE_COOLDOWN || attempt >= CHUNK_ATTEMPTS {
                    ctx.breaker.trip_rate_limited(wait, e.message.clone());
                    drop(permit);
                    reset_chunk_queued(db, ctx.lease, index).await?;
                    return Err(Stop::Defer {
                        after: wait,
                        message: e.message,
                    });
                }
                drop(permit);
            }
            Err(e) if e.retryable && attempt < CHUNK_ATTEMPTS => {
                drop(permit);
                let delay = retry_delay(attempt);
                let aborted = ctx.breaker.abort.notified();
                tokio::pin!(aborted);
                aborted.as_mut().enable();
                if ctx.breaker.is_tripped() {
                    return Err(Stop::Aborted);
                }
                tokio::select! {
                    biased;
                    () = &mut aborted => return Err(Stop::Aborted),
                    () = tokio::time::sleep(delay) => {}
                }
                check_cancel(db, &ctx.lease.id).await?;
            }
            Err(e) => {
                drop(permit);
                record_failure(db, ctx.lease, index, e.code, &e.message).await?;
                break;
            }
        }
    }
    Ok(())
}

/// Resets one unfinished chunk back to `queued` when deferring due to sustained rate limits.
async fn reset_chunk_queued(db: &SqlitePool, lease: &Lease, index: i64) -> Step<()> {
    let wrote = sqlx::query(
        "UPDATE pipeline_chunks SET state = 'queued', error_code = NULL, error_message = NULL \
         WHERE job_id = ? AND idx = ? AND state <> 'completed' \
           AND EXISTS (SELECT 1 FROM jobs WHERE id = ? AND state = 'running' AND lease_gen = ?)",
    )
    .bind(&lease.id)
    .bind(index)
    .bind(&lease.id)
    .bind(lease.lease_gen)
    .execute(db)
    .await?
    .rows_affected();
    // Row may already be completed or queued; only check lease when zero rows matched.
    if wrote == 0 {
        let held: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM jobs WHERE id = ? AND state = 'running' AND lease_gen = ?",
        )
        .bind(&lease.id)
        .bind(lease.lease_gen)
        .fetch_one(db)
        .await?;
        guard(held == 1)?;
    }
    Ok(())
}

/// Resets any still-running chunks back to `queued` before handing a deferred job back to the queue.
async fn reset_running_chunks(db: &SqlitePool, lease: &Lease) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE pipeline_chunks SET state = 'queued' \
         WHERE job_id = ? AND state = 'running' \
           AND EXISTS (SELECT 1 FROM jobs WHERE id = ? AND state = 'running' AND lease_gen = ?)",
    )
    .bind(&lease.id)
    .bind(&lease.id)
    .bind(lease.lease_gen)
    .execute(db)
    .await?;
    Ok(())
}

/// Marks a chunk as being sent. Only the worker that holds the lease can start a send, so a
/// replaced run cannot make a chunk look busy to the run that owns it.
async fn mark_running(db: &SqlitePool, lease: &Lease, index: i64, attempt: u32) -> Step<()> {
    let wrote = sqlx::query(
        "UPDATE pipeline_chunks SET state = 'running', attempts = ? \
         WHERE job_id = ? AND idx = ? AND EXISTS (SELECT 1 FROM jobs WHERE id = ? AND state = 'running' AND lease_gen = ?)",
    )
    .bind(i64::from(attempt))
    .bind(&lease.id)
    .bind(index)
    .bind(&lease.id)
    .bind(lease.lease_gen)
    .execute(db)
    .await?
    .rows_affected()
        == 1;
    guard(wrote)
}

/// Stores a finished chunk. The response is what the next run would reuse, so it is written
/// only while this worker still holds the lease.
async fn store_success(db: &SqlitePool, lease: &Lease, index: i64, response: &str) -> Step<()> {
    let wrote = sqlx::query(
        "UPDATE pipeline_chunks SET state = 'completed', response = ?, error_code = NULL, error_message = NULL \
         WHERE job_id = ? AND idx = ? AND EXISTS (SELECT 1 FROM jobs WHERE id = ? AND state = 'running' AND lease_gen = ?)",
    )
    .bind(response)
    .bind(&lease.id)
    .bind(index)
    .bind(&lease.id)
    .bind(lease.lease_gen)
    .execute(db)
    .await?
    .rows_affected()
        == 1;
    guard(wrote)
}

async fn record_failure(
    db: &SqlitePool,
    lease: &Lease,
    index: i64,
    code: &str,
    message: &str,
) -> Step<()> {
    let wrote = sqlx::query(
        "UPDATE pipeline_chunks SET state = 'failed', error_code = ?, error_message = ? \
         WHERE job_id = ? AND idx = ? AND EXISTS (SELECT 1 FROM jobs WHERE id = ? AND state = 'running' AND lease_gen = ?)",
    )
    .bind(code)
    .bind(truncate(message.to_owned()))
    .bind(&lease.id)
    .bind(index)
    .bind(&lease.id)
    .bind(lease.lease_gen)
    .execute(db)
    .await?
    .rows_affected()
        == 1;
    guard(wrote)
}

/// Exponential delay from 2 s, capped at 120 s, with up to 1 s of jitter (spec 8.5).
fn retry_delay(attempt: u32) -> Duration {
    let delay = (2.0 * 2f64.powi(attempt as i32 - 1)).min(120.0);
    let jitter = rand::random_range(0.0..=(0.2 * delay).min(1.0));
    Duration::from_secs_f64(delay + jitter)
}

/// Materializes a packed chunk's 16 kHz mono s16le PCM bytes from the decoded audio file,
/// leaving exact zero-sample silence in the gaps between packed spans.
async fn build_chunk_pcm(path: &Path, chunk: &plan::PlannedChunk) -> io::Result<Vec<u8>> {
    let mut out = vec![0u8; (chunk.packed_samples * 2) as usize];
    let mut file = tokio::fs::File::open(path).await?;
    for span in &chunk.spans {
        let len_bytes = (span.len_samples() * 2) as usize;
        let dst_start = (span.packed_start_sample * 2) as usize;
        file.seek(SeekFrom::Start(span.orig_start_sample * 2))
            .await?;
        file.read_exact(&mut out[dst_start..dst_start + len_bytes])
            .await?;
    }
    Ok(out)
}

/// A 16 kHz mono 16-bit WAV file around `pcm`.
fn wav_bytes(pcm: &[u8]) -> Vec<u8> {
    let len = pcm.len() as u32;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend((36 + len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(16_000u32.to_le_bytes());
    out.extend(32_000u32.to_le_bytes());
    out.extend(2u16.to_le_bytes());
    out.extend(16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend(len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

/// Writes through a temporary name, syncs, then renames, so a crash never leaves a partial file.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let mut tmp = TempChunkFile::new(path.with_file_name(format!("{name}.partial")));
    {
        let mut file = std::fs::File::create(tmp.path())?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(tmp.path(), path)?;
    tmp.disarm();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn run_options_read_the_speaker_settings_when_the_job_runs() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new(
            crate::config::Config::for_tests(dir.path()),
            crate::db::open_memory().await.unwrap(),
        );
        sqlx::query(
            "INSERT INTO users (id, email, created_at, updated_at) VALUES ('u', 'u@x.test', 0, 0)",
        )
        .execute(&state.db)
        .await
        .unwrap();
        let defaults = run_options(&state, "u", "Fixture".into(), "whisper-1".into(), None)
            .await
            .ok()
            .unwrap();
        assert!(defaults.diarize);
        assert_eq!(defaults.speaker_count, None);
        sqlx::query("INSERT INTO user_settings (user_id, data, updated_at) VALUES ('u', ?, 0)")
            .bind(
                serde_json::json!({"speakerDiarization": false, "diarizationSpeakerCount": 4})
                    .to_string(),
            )
            .execute(&state.db)
            .await
            .unwrap();
        let stored = run_options(
            &state,
            "u",
            "Fixture".into(),
            "whisper-1".into(),
            Some("en".into()),
        )
        .await
        .ok()
        .unwrap();
        assert!(!stored.diarize);
        assert_eq!(stored.speaker_count, Some(4));
        assert_eq!(stored.language.as_deref(), Some("en"));
    }

    async fn save_state() -> (AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new(
            crate::config::Config::for_tests(dir.path()),
            crate::db::open_memory().await.unwrap(),
        );
        sqlx::query(
            "INSERT INTO users (id, email, created_at, updated_at) VALUES ('u', 'u@x.test', 0, 0)",
        )
        .execute(&state.db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO recordings (id, user_id, device_sn, plaud_file_id, filename, duration, start_time, end_time, filesize, file_md5, storage_type, storage_path, plaud_version, created_at, updated_at)
             VALUES ('r', 'u', 'd', 'p', 'f', 0, 0, 0, 0, '', 'local', 'x', '1', 0, 0)",
        )
        .execute(&state.db)
        .await
        .unwrap();
        sqlx::query("INSERT INTO jobs (id, kind, user_id, recording_id, state, payload, run_after, created_at, updated_at) VALUES ('j', 'pipeline', 'u', 'r', 'running', '{}', 0, 0, 0)")
            .execute(&state.db)
            .await
            .unwrap();
        (state, dir)
    }

    /// The claim of the job `save_state` seeds: its first claim, generation 0.
    fn test_lease() -> Lease {
        Lease {
            id: "j".into(),
            lease_gen: 0,
        }
    }

    fn merged(text: &str) -> merge::Merged {
        merge::Merged {
            transcript: transcribe::Transcript {
                text: text.into(),
                language: Some("en".into()),
                segments: Vec::new(),
            },
            timeline: Vec::new(),
            timestamp_source: None,
            needs_alignment: true,
        }
    }

    /// How many provider answers are served before the rest are held, so an interrupted run
    /// always leaves work for the restart.
    const HOLD_AFTER: usize = 4;

    /// A run interrupted after some chunks were finished: the next claim keeps those chunks,
    /// finds the saved speech detection, and only sends what is left.
    ///
    /// Needs a real recording and `ffmpeg`, so it runs only when `OAH_PIPELINE_FIXTURE` names a
    /// speech file: `cargo test -p oah --lib -- --ignored a_restart_reuses`.
    #[tokio::test]
    #[ignore]
    async fn a_restart_reuses_the_saved_speech_detection_and_finished_chunks() {
        // A run without the fixture proves nothing, so it is reported as skipped rather than
        // passing quietly: CI sets the variable, and a person running it locally gets told.
        let Ok(fixture) = std::env::var("OAH_PIPELINE_FIXTURE") else {
            panic!(
                "set OAH_PIPELINE_FIXTURE to a speech recording; this test cannot prove the \
                 restart without one"
            );
        };
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::for_tests(dir.path());
        config.pipeline_enabled = true;
        // A file-backed database: each `:memory:` connection is a separate database, so a pool
        // that reopens one would lose the migrations and the rows written so far.
        let db = crate::db::open(&dir.path().join("test.sqlite"))
            .await
            .unwrap();
        let state = AppState::new(config, db);
        // Storage keys are relative to the storage root.
        let storage = state.config.storage_root.join("r.wav");
        tokio::fs::create_dir_all(&state.config.storage_root)
            .await
            .unwrap();
        tokio::fs::copy(&fixture, &storage).await.unwrap();
        crate::pipeline::tests_support::seed_user_recording(&state, "r", "r.wav").await;

        // A provider that answers the first few chunks and then holds, so the run always stops
        // with chunks still owed. Without the hold a fast machine finished every chunk before the
        // test could interrupt it, which made the restart untested rather than failing loudly.
        let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // Held answers wait for this flag, which the test sets once the crash has been simulated.
        // A flag rather than a notification: a request that starts after the flag is set sees it
        // immediately instead of waiting for a signal that was already sent.
        let gate = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let counter = asked.clone();
        let waiter = gate.clone();
        let app = axum::Router::new().route(
            "/audio/transcriptions",
            axum::routing::post(move |body: axum::body::Bytes| {
                let counter = counter.clone();
                let waiter = waiter.clone();
                async move {
                    let served = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if served >= HOLD_AFTER {
                        // Parked until the test opens the gate, so the interrupted run always has
                        // chunks still owed. A bounded wait keeps a mistake from hanging the run.
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(120);
                        while !waiter.load(std::sync::atomic::Ordering::SeqCst) {
                            if std::time::Instant::now() >= deadline {
                                break;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        }
                    }
                    // Two one-second spans per chunk, matching a real answer's shape.
                    axum::Json(serde_json::json!({
                        "text": "First part. Second part.",
                        "language": "en",
                        "duration": 2,
                        "segments": [
                            {"id": 0, "start": 0, "end": 1, "text": "First part."},
                            {"id": 1, "start": 1, "end": 2, "text": "Second part."}
                        ],
                        "_bytes": body.len(),
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        crate::pipeline::tests_support::seed_provider(&state, "u", &format!("http://{addr}")).await;

        let id = crate::jobs::enqueue(
            &state.db,
            crate::jobs::NewJob {
                kind: "pipeline",
                user_id: Some("u"),
                recording_id: Some("r"),
                payload: serde_json::json!({"language": null}),
            },
        )
        .await
        .unwrap();
        let first = crate::jobs::claim(&state.db, "pipeline", std::time::Duration::from_secs(120))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.id, id);
        let test_profile = AudioProfile {
            target_chunk_secs: 20,
            max_chunk_secs: 25,
            max_bytes: 24 * MIB,
            upload_codec: UploadCodec::Mp3,
            upload_bitrate_kbps: 48,
            default_concurrency: 2,
            max_rpm: None,
            use_files_api: false,
            supports_long_native: false,
        };
        // The run is stopped the way a crash stops it: the task is dropped after the provider
        // has answered a few chunks, so nothing writes an outcome and the work folder stays.
        let running = tokio::spawn(run_with_profile(
            state.clone(),
            first.clone(),
            Some(test_profile.clone()),
            None,
            None,
        ));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while asked.load(std::sync::atomic::Ordering::SeqCst) < 3 {
            assert!(
                std::time::Instant::now() < deadline,
                "the run never reached a provider call"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        // At least one chunk should finish before the crash, so the restart has stored work to
        // keep. Without it the check about finished chunks would pass without proving anything.
        // The same loop notes the speech-detection marker, which is written before the first
        // chunk is sent: a finished run removes the whole work folder, so the marker is observed
        // while the run is alive rather than looked for afterwards.
        let work = pipeline_dir(&state, &id);
        let finished_deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let mut saw_marker = false;
        loop {
            if work.join("vad.complete").exists() {
                saw_marker = true;
            }
            let done: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pipeline_chunks WHERE job_id = ? AND state = 'completed'",
            )
            .bind(&id)
            .fetch_one(&state.db)
            .await
            .unwrap();
            // The provider holds from `HOLD_AFTER` onwards, so reaching that count means every
            // remaining chunk is parked. Combined with one stored chunk and the speech marker,
            // the run is in the state the test exists to interrupt.
            if done > 0
                && saw_marker
                && asked.load(std::sync::atomic::Ordering::SeqCst) >= HOLD_AFTER
            {
                break;
            }
            assert!(
                std::time::Instant::now() < finished_deadline,
                "no chunk finished before the crash"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        running.abort();
        let _ = running.await;
        let sent_first = asked.load(std::sync::atomic::Ordering::SeqCst);
        // A run that finished before the abort removed its work folder, and finishing requires
        // speech detection to have completed, so a missing folder counts as the marker.
        let vad_done = saw_marker || !work.exists();

        let plan: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pipeline_chunks WHERE job_id = ?")
            .bind(&id)
            .fetch_one(&state.db)
            .await
            .unwrap();
        assert!(plan > 0, "the run planned its chunks");
        let finished: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pipeline_chunks WHERE job_id = ? AND state = 'completed'",
        )
        .bind(&id)
        .fetch_one(&state.db)
        .await
        .unwrap();
        // The point of the test is that the *remaining* chunks are the ones sent again. A first
        // run that finished everything would make the restart check meaningless, so it fails here
        // instead of passing on a library small enough to complete in one go.
        assert!(
            finished > 0,
            "the first run finished no chunk, so there is nothing to reuse"
        );
        assert!(
            finished < plan,
            "the first run finished every chunk ({finished} of {plan}), so no restart was exercised"
        );

        // Simulate the crash: the lease is gone, the job is claimed again.
        sqlx::query("UPDATE jobs SET lease_until = 0, state = 'running'")
            .execute(&state.db)
            .await
            .unwrap();
        // The restarted run has to finish, so the provider answers everything from here on: the
        // chunks it already stored are not sent again, which is what the assertions below check.
        gate.store(true, std::sync::atomic::Ordering::SeqCst);
        let second = crate::jobs::claim(&state.db, "pipeline", std::time::Duration::from_secs(120))
            .await
            .unwrap()
            .unwrap();
        assert!(second.lease_gen > first.lease_gen);
        // The speech detection is not recomputed, which is what the marker proves.
        assert!(vad_done, "the first run saved its speech detection");
        let _ = run_with_profile(state.clone(), second, Some(test_profile), None, None).await;
        let sent_after = asked.load(std::sync::atomic::Ordering::SeqCst);

        let done: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM transcriptions WHERE recording_id = 'r' AND user_id = 'u'",
        )
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(done, 1, "the restarted run stores one transcript");
        assert!(
            sent_after - sent_first < plan as usize,
            "finished chunks were not sent again: {finished} of {plan} were done, \
             {} calls in total",
            sent_after
        );
    }

    #[tokio::test]
    async fn the_worker_save_is_stopped_by_a_cancel_that_committed_first() {
        let (state, _dir) = save_state().await;
        sqlx::query(
            "INSERT INTO pipeline_runs (job_id, phase, updated_at) VALUES ('j', 'cancelled', 0)",
        )
        .execute(&state.db)
        .await
        .unwrap();
        let outcome = save_merged(
            &state,
            &test_lease(),
            "u",
            "r",
            "OpenAI",
            "whisper-1",
            &merged("late"),
        )
        .await;
        assert!(matches!(outcome, Err(Stop::Cancelled)));
        let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM transcriptions")
            .fetch_one(&state.db)
            .await
            .unwrap();
        assert_eq!(stored, 0, "a cancelled job stores no transcript");
    }

    #[tokio::test]
    async fn the_worker_save_is_refused_after_the_lease_moved_on() {
        let (state, _dir) = save_state().await;
        // Another worker claimed the job after the lease expired.
        sqlx::query("UPDATE jobs SET lease_gen = 1")
            .execute(&state.db)
            .await
            .unwrap();
        let outcome = save_merged(
            &state,
            &test_lease(),
            "u",
            "r",
            "OpenAI",
            "whisper-1",
            &merged("stale"),
        )
        .await;
        assert!(matches!(outcome, Err(Stop::LeaseLost)));
        let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM transcriptions")
            .fetch_one(&state.db)
            .await
            .unwrap();
        assert_eq!(stored, 0, "a replaced run stores no transcript");
    }

    /// Seeds one planned chunk for the job `save_state` created.
    async fn seed_chunk(state: &AppState, index: i64) {
        sqlx::query(
            "INSERT INTO pipeline_chunks (job_id, idx, chunk_id, start_sample, end_sample) VALUES ('j', ?, 'c', 0, 16000)",
        )
        .bind(index)
        .execute(&state.db)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_chunk_that_was_taken_over_is_not_marked_running() {
        let (state, _dir) = save_state().await;
        seed_chunk(&state, 0).await;
        // Another worker claimed the job after this one lost its lease.
        sqlx::query("UPDATE jobs SET lease_gen = 1")
            .execute(&state.db)
            .await
            .unwrap();
        let stale = test_lease();
        let outcome = mark_running(&state.db, &stale, 0, 1).await;
        assert!(
            matches!(outcome, Err(Stop::LeaseLost)),
            "a stale worker cannot start a chunk"
        );
        // The worker that does hold the lease can.
        let holder = Lease {
            id: "j".into(),
            lease_gen: 1,
        };
        mark_running(&state.db, &holder, 0, 1).await.ok().unwrap();
        let started: String =
            sqlx::query_scalar("SELECT state FROM pipeline_chunks WHERE job_id = 'j' AND idx = 0")
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(started, "running", "the current holder starts the chunk");
    }

    #[tokio::test]
    async fn a_chunk_result_from_a_lost_lease_is_dropped() {
        let (state, _dir) = save_state().await;
        seed_chunk(&state, 0).await;
        let stale = Lease {
            id: "j".into(),
            lease_gen: 0,
        };
        mark_running(&state.db, &stale, 0, 1).await.ok().unwrap();
        // The lease moves on while the provider request is in flight.
        sqlx::query("UPDATE jobs SET lease_gen = 1")
            .execute(&state.db)
            .await
            .unwrap();
        let outcome = store_success(&state.db, &stale, 0, "stale words").await;
        assert!(
            matches!(outcome, Err(Stop::LeaseLost)),
            "a response from a lost lease is refused"
        );
        let stored: Option<String> = sqlx::query_scalar(
            "SELECT response FROM pipeline_chunks WHERE job_id = 'j' AND idx = 0",
        )
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(stored, None, "the replaced run keeps its own chunk state");
    }

    #[tokio::test]
    async fn a_chunk_failure_from_a_lost_lease_is_dropped() {
        let (state, _dir) = save_state().await;
        seed_chunk(&state, 0).await;
        let stale = Lease {
            id: "j".into(),
            lease_gen: 0,
        };
        sqlx::query("UPDATE jobs SET lease_gen = 3")
            .execute(&state.db)
            .await
            .unwrap();
        let outcome = record_failure(&state.db, &stale, 0, "UpstreamError", "boom").await;
        assert!(
            matches!(outcome, Err(Stop::LeaseLost)),
            "a failure from a lost lease is refused"
        );
        let chunk_state: String =
            sqlx::query_scalar("SELECT state FROM pipeline_chunks WHERE job_id = 'j' AND idx = 0")
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(chunk_state, "queued", "a stale failure changes nothing");
    }

    #[tokio::test]
    async fn the_current_lease_still_records_its_chunks() {
        let (state, _dir) = save_state().await;
        seed_chunk(&state, 0).await;
        let lease = test_lease();
        mark_running(&state.db, &lease, 0, 1).await.ok().unwrap();
        store_success(&state.db, &lease, 0, "kept words")
            .await
            .ok()
            .unwrap();
        let (chunk_state, response): (String, Option<String>) = sqlx::query_as(
            "SELECT state, response FROM pipeline_chunks WHERE job_id = 'j' AND idx = 0",
        )
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(chunk_state, "completed");
        assert!(response.unwrap().contains("kept words"));
    }

    #[tokio::test]
    async fn the_worker_save_writes_the_transcript_and_its_phase() {
        let (state, _dir) = save_state().await;
        sqlx::query(
            "INSERT INTO pipeline_runs (job_id, phase, updated_at) VALUES ('j', 'transcribing', 0)",
        )
        .execute(&state.db)
        .await
        .unwrap();
        save_merged(
            &state,
            &test_lease(),
            "u",
            "r",
            "OpenAI",
            "whisper-1",
            &merged("words"),
        )
        .await
        .ok()
        .unwrap();
        let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM transcriptions")
            .fetch_one(&state.db)
            .await
            .unwrap();
        let phase: String =
            sqlx::query_scalar("SELECT phase FROM pipeline_runs WHERE job_id = 'j'")
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!((stored, phase.as_str()), (1, "needs_alignment"));
    }

    #[tokio::test]
    async fn unreadable_speaker_settings_are_a_retry_not_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new(
            crate::config::Config::for_tests(dir.path()),
            crate::db::open_memory().await.unwrap(),
        );
        sqlx::query(
            "INSERT INTO users (id, email, created_at, updated_at) VALUES ('u', 'u@x.test', 0, 0)",
        )
        .execute(&state.db)
        .await
        .unwrap();
        // Stored settings that cannot be parsed make the read fail.
        sqlx::query(
            "INSERT INTO user_settings (user_id, data, updated_at) VALUES ('u', 'not json', 0)",
        )
        .execute(&state.db)
        .await
        .unwrap();
        let outcome = run_options(&state, "u", "Fixture".into(), "whisper-1".into(), None).await;
        assert!(
            matches!(outcome, Err(Stop::Retry(_))),
            "an unreadable settings row is retried, not failed"
        );
    }

    #[test]
    fn wav_header_matches_pcm_length() {
        let wav = wav_bytes(&[1, 2, 3, 4]);
        assert_eq!(wav.len(), 48);
        assert_eq!(&wav[40..44], &4u32.to_le_bytes());
        assert_eq!(&wav[4..8], &40u32.to_le_bytes());
    }

    #[test]
    fn disk_budgets_follow_spec_section_12() {
        let pcm = 100;
        assert_eq!(decode_budget(pcm), pcm + 64 * MIB);
        // A paused job waits for the larger resume reserve; the PCM counts until it is on disk.
        assert_eq!(resume_budget(pcm, false), pcm + 512 * MIB);
        assert_eq!(resume_budget(pcm, true), 512 * MIB);
    }

    #[test]
    fn retry_delays_grow_and_cap() {
        assert!(
            retry_delay(1) >= Duration::from_secs(2)
                && retry_delay(1) <= Duration::from_secs_f64(2.4)
        );
        assert!(
            retry_delay(10) >= Duration::from_secs(120)
                && retry_delay(10) <= Duration::from_secs_f64(121.0)
        );
    }

    async fn seed_preplanned_job(
        state: &AppState,
        dir: &Path,
        job_id: &str,
        provider_id: &str,
        model: &str,
        chunk_count: usize,
    ) {
        let samples_per_chunk = 16_000u64; // 1 s per chunk
        let total_samples = samples_per_chunk * chunk_count as u64;
        let work = pipeline_dir(state, job_id);
        tokio::fs::create_dir_all(&work).await.unwrap();
        let pcm_path = work.join("audio.pcm");
        tokio::fs::write(&pcm_path, vec![0u8; (total_samples * 2) as usize])
            .await
            .unwrap();
        let expected_frames = total_samples.div_ceil(512) as usize;
        tokio::fs::write(
            work.join("vad-probabilities.u8"),
            vec![200u8; expected_frames],
        )
        .await
        .unwrap();
        tokio::fs::write(work.join("vad.complete"), total_samples.to_string())
            .await
            .unwrap();

        let source = state.config.storage_root.join("src.wav");
        tokio::fs::create_dir_all(&state.config.storage_root)
            .await
            .unwrap();
        tokio::fs::write(&source, wav_bytes(&vec![0u8; 3200]))
            .await
            .unwrap();
        let _ = dir;

        sqlx::query(
            "INSERT OR IGNORE INTO users (id, email, created_at, updated_at) VALUES ('u', 'u@x.test', 0, 0)",
        )
        .execute(&state.db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT OR IGNORE INTO recordings (id, user_id, device_sn, plaud_file_id, filename, duration, start_time, end_time, filesize, file_md5, storage_type, storage_path, plaud_version, created_at, updated_at)
             VALUES ('r', 'u', 'd', 'p', 'f', 60000, 0, 60000, 100, '', 'local', 'src.wav', '1', 0, 0)",
        )
        .execute(&state.db)
        .await
        .unwrap();
        let payload = serde_json::json!({
            "providerId": provider_id,
            "model": model,
            "language": null
        });
        sqlx::query(
            "INSERT INTO jobs (id, kind, user_id, recording_id, state, payload, run_after, created_at, updated_at)
             VALUES (?, 'pipeline', 'u', 'r', 'queued', ?, 0, 0, 0)",
        )
        .bind(job_id)
        .bind(payload.to_string())
        .execute(&state.db)
        .await
        .unwrap();

        let planned: Vec<plan::PlannedChunk> = (0..chunk_count as u64)
            .map(|i| {
                plan::PlannedChunk::contiguous(i * samples_per_chunk, (i + 1) * samples_per_chunk)
            })
            .collect();
        // Temporarily mark running with lease_gen 0 while seeding the initial plan, then return to queued.
        sqlx::query("UPDATE jobs SET state = 'running', lease_gen = 0 WHERE id = ?")
            .bind(job_id)
            .execute(&state.db)
            .await
            .unwrap();
        let seed_lease = Lease {
            id: job_id.to_owned(),
            lease_gen: 0,
        };
        ensure_plan(
            &state.db,
            &seed_lease,
            &work,
            &pcm_path,
            total_samples,
            &planned,
            samples_per_chunk * 10,
        )
        .await
        .ok()
        .unwrap();
        sqlx::query("UPDATE jobs SET state = 'queued' WHERE id = ?")
            .bind(job_id)
            .execute(&state.db)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn fatal_402_and_401_trip_circuit_breaker_on_50_chunk_job() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        for fatal_status in [
            axum::http::StatusCode::PAYMENT_REQUIRED,
            axum::http::StatusCode::UNAUTHORIZED,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = crate::config::Config::for_tests(dir.path());
            config.pipeline_enabled = true;
            let state = AppState::new(config, crate::db::open_memory().await.unwrap());

            let hits = Arc::new(AtomicUsize::new(0));
            let hits_srv = Arc::clone(&hits);
            let app = axum::Router::new().route(
                "/audio/transcriptions",
                axum::routing::post(move || {
                    let hits = Arc::clone(&hits_srv);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        fatal_status
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

            let prov_id = format!("p-{}", fatal_status.as_u16());
            let key = state.config.field_key.encrypt("test-key");
            sqlx::query(
                "INSERT INTO users (id, email, created_at, updated_at) VALUES ('u', 'u@x.test', 0, 0)",
            )
            .execute(&state.db)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO api_credentials (id, user_id, provider, api_key, base_url, default_model,
                 is_default_transcription, is_default_enhancement, created_at, updated_at)
                 VALUES (?, 'u', 'Custom', ?, ?, 'whisper-1', 1, 1, 0, 0)",
            )
            .bind(&prov_id)
            .bind(key)
            .bind(format!("http://{addr}"))
            .execute(&state.db)
            .await
            .unwrap();

            seed_preplanned_job(&state, dir.path(), "j50", &prov_id, "whisper-1", 50).await;
            let job = crate::jobs::claim(&state.db, "pipeline", Duration::from_secs(120))
                .await
                .unwrap()
                .unwrap();

            let profile = AudioProfile {
                target_chunk_secs: 60,
                max_chunk_secs: 120,
                max_bytes: 24 * MIB,
                upload_codec: UploadCodec::Wav,
                upload_bitrate_kbps: 256,
                default_concurrency: 2,
                max_rpm: None,
                use_files_api: false,
                supports_long_native: false,
            };
            let limiter = ProviderLimiter::new(profile.default_concurrency, None);
            let outcome =
                run_with_profile(state.clone(), job, Some(profile), Some(limiter), None).await;
            assert!(
                matches!(
                    outcome,
                    Outcome::Failed {
                        code: "ChunkFailed",
                        ..
                    }
                ),
                "expected fatal failure for {}, got {outcome:?}",
                fatal_status.as_u16()
            );
            let total_requests = hits.load(Ordering::SeqCst);
            assert!(
                (1..=2).contains(&total_requests),
                "circuit breaker must stop 50-chunk job after <= concurrency requests on {}, got {total_requests}",
                fatal_status.as_u16()
            );
        }
    }

    #[tokio::test]
    async fn rate_limit_429_defers_job_keeps_progress_and_preserves_provider_on_resume() {
        use axum::response::IntoResponse as _;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::for_tests(dir.path());
        config.pipeline_enabled = true;
        let state = AppState::new(config, crate::db::open_memory().await.unwrap());

        let p1_hits = Arc::new(AtomicUsize::new(0));
        let p1_throttle = Arc::new(AtomicBool::new(true));
        let hits1 = Arc::clone(&p1_hits);
        let throttle1 = Arc::clone(&p1_throttle);
        let app1 = axum::Router::new().route(
            "/audio/transcriptions",
            axum::routing::post(move || {
                let hits = Arc::clone(&hits1);
                let throttle = Arc::clone(&throttle1);
                async move {
                    let n = hits.fetch_add(1, Ordering::SeqCst);
                    if n >= 1 && throttle.load(Ordering::SeqCst) {
                        let mut resp = (axum::http::StatusCode::TOO_MANY_REQUESTS, "rate limited")
                            .into_response();
                        resp.headers_mut()
                            .insert("retry-after", axum::http::HeaderValue::from_static("300"));
                        return resp;
                    }
                    axum::Json(serde_json::json!({
                        "text": format!("chunk {n}"),
                        "language": "en",
                        "segments": [{"start": 0.0, "end": 0.9, "text": format!("chunk {n}")}]
                    }))
                    .into_response()
                }
            }),
        );
        let listener1 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr1 = listener1.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener1, app1).await.unwrap() });

        let p2_hits = Arc::new(AtomicUsize::new(0));
        let hits2 = Arc::clone(&p2_hits);
        let app2 = axum::Router::new().route(
            "/audio/transcriptions",
            axum::routing::post(move || {
                let hits = Arc::clone(&hits2);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({
                        "text": "wrong provider",
                        "language": "en",
                        "segments": [{"start": 0.0, "end": 0.9, "text": "wrong provider"}]
                    }))
                }
            }),
        );
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener2, app2).await.unwrap() });

        sqlx::query(
            "INSERT INTO users (id, email, created_at, updated_at) VALUES ('u', 'u@x.test', 0, 0)",
        )
        .execute(&state.db)
        .await
        .unwrap();
        let key = state.config.field_key.encrypt("test-key");
        // p1 is the job's original provider; p2 is the current default provider.
        sqlx::query(
            "INSERT INTO api_credentials (id, user_id, provider, api_key, base_url, default_model,
             is_default_transcription, is_default_enhancement, created_at, updated_at)
             VALUES ('p1', 'u', 'Custom', ?, ?, 'orig-model', 0, 0, 0, 0),
                    ('p2', 'u', 'Custom', ?, ?, 'other-model', 1, 1, 1, 1)",
        )
        .bind(&key)
        .bind(format!("http://{addr1}"))
        .bind(&key)
        .bind(format!("http://{addr2}"))
        .execute(&state.db)
        .await
        .unwrap();

        seed_preplanned_job(&state, dir.path(), "j429", "p1", "orig-model", 3).await;

        let profile = AudioProfile {
            target_chunk_secs: 60,
            max_chunk_secs: 120,
            max_bytes: 24 * MIB,
            upload_codec: UploadCodec::Wav,
            upload_bitrate_kbps: 256,
            default_concurrency: 1,
            max_rpm: None,
            use_files_api: false,
            supports_long_native: false,
        };

        // Claim 1: chunk 0 succeeds, chunk 1 hits 429 Retry-After: 300 -> job defers.
        let job1 = crate::jobs::claim(&state.db, "pipeline", Duration::from_secs(120))
            .await
            .unwrap()
            .unwrap();
        let limiter1 = ProviderLimiter::new(1, None);
        let outcome1 = run_with_profile(
            state.clone(),
            job1.clone(),
            Some(profile.clone()),
            Some(limiter1),
            None,
        )
        .await;
        match &outcome1 {
            Outcome::Retry { code, after, .. } => {
                assert_eq!(*code, "RATE_LIMITED");
                assert!(*after >= Duration::from_secs(299));
            }
            other => panic!("expected Outcome::Retry for long 429 cooldown, got {other:?}"),
        }
        crate::jobs::finish(&state.db, &job1, outcome1, MAX_JOB_ATTEMPTS)
            .await
            .unwrap();

        // Workdir, completed chunk 0, and original providerId stay intact.
        assert!(pipeline_dir(&state, "j429").join("plan.json").exists());
        let completed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pipeline_chunks WHERE job_id = 'j429' AND state = 'completed'",
        )
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(completed, 1);

        // Simulate cooldown elapsing and provider recovering.
        p1_throttle.store(false, Ordering::SeqCst);
        sqlx::query("UPDATE jobs SET run_after = 0 WHERE id = 'j429'")
            .execute(&state.db)
            .await
            .unwrap();
        let job2 = crate::jobs::claim(&state.db, "pipeline", Duration::from_secs(120))
            .await
            .unwrap()
            .unwrap();
        let limiter2 = ProviderLimiter::new(1, None);
        let outcome2 =
            run_with_profile(state.clone(), job2, Some(profile), Some(limiter2), None).await;
        assert!(matches!(outcome2, Outcome::Done));

        // Original provider p1 handled the remaining 2 chunks (never switched to default p2,
        // and never re-sent completed chunk 0).
        assert_eq!(p2_hits.load(Ordering::SeqCst), 0);
        assert_eq!(p1_hits.load(Ordering::SeqCst), 4); // 1 ok + 1 429 + 2 resumed chunks
        let stored_model: String =
            sqlx::query_scalar("SELECT model FROM transcriptions WHERE recording_id = 'r'")
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(stored_model, "orig-model");
    }

    #[tokio::test]
    async fn compressed_chunk_encoding_produces_opus_mp3_and_wav_smaller_than_pcm() {
        let dir = tempfile::tempdir().unwrap();
        // 4 seconds of 16 kHz mono s16le audio (128,000 bytes uncompressed).
        let pcm: Vec<u8> = (0..64_000usize)
            .flat_map(|i| {
                let sample = (((i as f32) * 0.12).sin() * 8000.0) as i16;
                sample.to_le_bytes()
            })
            .collect();

        let opus_profile = AudioProfile {
            target_chunk_secs: 600,
            max_chunk_secs: 720,
            max_bytes: 24 * MIB,
            upload_codec: UploadCodec::OpusOgg,
            upload_bitrate_kbps: 32,
            default_concurrency: 1,
            max_rpm: Some(15),
            use_files_api: false,
            supports_long_native: false,
        };
        let (ogg_file, ogg_len) =
            prepare_chunk_file(Path::new("ffmpeg"), dir.path(), 0, &pcm, &opus_profile)
                .await
                .unwrap();
        assert_eq!(
            ogg_file.path().extension().and_then(|e| e.to_str()),
            Some("ogg")
        );
        assert!(ogg_len > 0 && ogg_len < (pcm.len() as u64) / 4);

        let mp3_profile = AudioProfile {
            upload_codec: UploadCodec::Mp3,
            upload_bitrate_kbps: 48,
            ..opus_profile.clone()
        };
        let (mp3_file, mp3_len) =
            prepare_chunk_file(Path::new("ffmpeg"), dir.path(), 1, &pcm, &mp3_profile)
                .await
                .unwrap();
        assert_eq!(
            mp3_file.path().extension().and_then(|e| e.to_str()),
            Some("mp3")
        );
        assert!(mp3_len > 0 && mp3_len < (pcm.len() as u64) / 3);

        let wav_profile = AudioProfile {
            upload_codec: UploadCodec::Wav,
            upload_bitrate_kbps: 256,
            ..opus_profile
        };
        let (wav_file, wav_len) =
            prepare_chunk_file(Path::new("ffmpeg"), dir.path(), 2, &pcm, &wav_profile)
                .await
                .unwrap();
        assert_eq!(
            wav_file.path().extension().and_then(|e| e.to_str()),
            Some("wav")
        );
        assert_eq!(wav_len, pcm.len() as u64 + 44);
    }

    #[tokio::test]
    async fn resumed_job_never_switches_provider_on_corrupt_payload_or_decrypt_error() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::for_tests(dir.path());
        config.pipeline_enabled = true;
        let state = AppState::new(config, crate::db::open_memory().await.unwrap());

        let fallback_hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&fallback_hits);
        let app = axum::Router::new().route(
            "/audio/transcriptions",
            axum::routing::post(move || {
                let hits = Arc::clone(&hits_srv);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({ "text": "wrong provider" }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        sqlx::query(
            "INSERT INTO users (id, email, created_at, updated_at) VALUES ('u', 'u@x.test', 0, 0)",
        )
        .execute(&state.db)
        .await
        .unwrap();
        let good_key = state.config.field_key.encrypt("valid-key");
        // p1 has unreadable v1: api_key ciphertext; p2 is the working default provider.
        sqlx::query(
            "INSERT INTO api_credentials (id, user_id, provider, api_key, base_url, default_model,
             is_default_transcription, is_default_enhancement, created_at, updated_at)
             VALUES ('p1', 'u', 'Custom', 'v1:corrupted-ciphertext', ?, 'm1', 0, 0, 0, 0),
                    ('p2', 'u', 'Custom', ?, ?, 'm2', 1, 1, 1, 1)",
        )
        .bind(format!("http://{addr}"))
        .bind(&good_key)
        .bind(format!("http://{addr}"))
        .execute(&state.db)
        .await
        .unwrap();

        // Case 1: un-decryptable api_key on original provider p1 must fail, never fall back to p2.
        seed_preplanned_job(&state, dir.path(), "j-decrypt", "p1", "m1", 2).await;
        let job_decrypt = crate::jobs::claim(&state.db, "pipeline", Duration::from_secs(120))
            .await
            .unwrap()
            .unwrap();
        let out_decrypt =
            run_with_profile(state.clone(), job_decrypt.clone(), None, None, None).await;
        assert!(
            matches!(
                out_decrypt,
                Outcome::Failed {
                    code: "INTERNAL_ERROR",
                    ..
                }
            ),
            "expected INTERNAL_ERROR on decrypt failure, got {out_decrypt:?}"
        );
        crate::jobs::finish(&state.db, &job_decrypt, out_decrypt, MAX_JOB_ATTEMPTS)
            .await
            .unwrap();
        assert_eq!(fallback_hits.load(Ordering::SeqCst), 0);

        // Case 2: empty, null, empty-object, blank providerId, wrong-type, and corrupt payloads
        // must all fail with INTERNAL_ERROR and never default to p2.
        for (idx, bad_payload) in [
            "{invalid-json",
            "",
            "   ",
            "null",
            "{}",
            r#"{"providerId":""}"#,
            r#"{"providerId":"   "}"#,
            r#"{"providerId":null}"#,
            r#"{"providerId":123}"#,
            r#"{"unexpected":true}"#,
        ]
        .into_iter()
        .enumerate()
        {
            let jid = format!("j-bad-{idx}");
            sqlx::query(
                "INSERT INTO jobs (id, kind, user_id, recording_id, state, payload, run_after, created_at, updated_at)
                 VALUES (?, 'pipeline', 'u', 'r', 'queued', ?, 0, 0, 0)",
            )
            .bind(&jid)
            .bind(bad_payload)
            .execute(&state.db)
            .await
            .unwrap();
            let job_bad = crate::jobs::claim(&state.db, "pipeline", Duration::from_secs(120))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(job_bad.id, jid);
            let out_bad = run_with_profile(state.clone(), job_bad.clone(), None, None, None).await;
            assert!(
                matches!(
                    out_bad,
                    Outcome::Failed {
                        code: "INTERNAL_ERROR",
                        ..
                    }
                ),
                "expected INTERNAL_ERROR for payload {bad_payload:?}, got {out_bad:?}"
            );
            crate::jobs::finish(&state.db, &job_bad, out_bad, MAX_JOB_ATTEMPTS)
                .await
                .unwrap();
        }
        assert_eq!(fallback_hits.load(Ordering::SeqCst), 0);

        // Case 3: an existing non-transcribable provider (OpenCode Go) is never treated as deleted.
        sqlx::query(
            "INSERT INTO api_credentials (id, user_id, provider, api_key, base_url, default_model,
             is_default_transcription, is_default_enhancement, created_at, updated_at)
             VALUES ('p-chat-only', 'u', 'OpenCode Go', ?, ?, 'deepseek-v4.1-flash', 0, 0, 2, 2)",
        )
        .bind(&good_key)
        .bind(format!("http://{addr}"))
        .execute(&state.db)
        .await
        .unwrap();
        seed_preplanned_job(
            &state,
            dir.path(),
            "j-nontranscribe",
            "p-chat-only",
            "deepseek-v4.1-flash",
            1,
        )
        .await;
        let job_nt = crate::jobs::claim(&state.db, "pipeline", Duration::from_secs(120))
            .await
            .unwrap()
            .unwrap();
        let out_nt = run_with_profile(state.clone(), job_nt.clone(), None, None, None).await;
        assert!(
            matches!(
                out_nt,
                Outcome::Failed {
                    code: "NO_TRANSCRIPTION_PROVIDER",
                    ..
                }
            ),
            "non-transcribable provider must fail instead of falling back to p2, got {out_nt:?}"
        );
        crate::jobs::finish(&state.db, &job_nt, out_nt, MAX_JOB_ATTEMPTS)
            .await
            .unwrap();
        assert_eq!(fallback_hits.load(Ordering::SeqCst), 0);

        // Case 4: confirmed RowNotFound (deleted providerId) falls back to default provider p2.
        seed_preplanned_job(&state, dir.path(), "j-deleted-prov", "p-gone", "m1", 1).await;
        let job_del = crate::jobs::claim(&state.db, "pipeline", Duration::from_secs(120))
            .await
            .unwrap()
            .unwrap();
        let out_del = run_with_profile(state.clone(), job_del, None, None, None).await;
        assert!(matches!(out_del, Outcome::Done), "got {out_del:?}");
        assert_eq!(fallback_hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn missing_plan_json_requires_sha_proof_and_stale_lease_cannot_overwrite_plan() {
        let (state, dir) = save_state().await;
        let work = dir.path().join("plan-work");
        tokio::fs::create_dir_all(&work).await.unwrap();
        let total_samples = 160_000u64; // 10 s
        let pcm_path = work.join("audio.pcm");
        // Non-zero PCM bytes so packed spans hash differently from contiguous slices.
        let pcm_data: Vec<u8> = (0..(total_samples * 2) as usize)
            .map(|i| ((i * 31) % 251) as u8)
            .collect();
        tokio::fs::write(&pcm_path, &pcm_data).await.unwrap();

        let lease = test_lease();

        // Case 1: packed chunk whose outer span (6 s) fits max_chunk_samples (10 s) has plan.json
        // deleted after chunk 0 completed -> must fail instead of misreading as contiguous PCM.
        let packed = vec![plan::PlannedChunk {
            start_sample: 0,
            end_sample: 96_000,
            packed_samples: 38_400,
            spans: vec![
                plan::SpanEntry {
                    packed_start_sample: 0,
                    packed_end_sample: 16_000,
                    orig_start_sample: 0,
                    orig_end_sample: 16_000,
                },
                plan::SpanEntry {
                    packed_start_sample: 22_400,
                    packed_end_sample: 38_400,
                    orig_start_sample: 80_000,
                    orig_end_sample: 96_000,
                },
            ],
            overlap_prefix_samples: 0,
        }];
        ensure_plan(
            &state.db,
            &lease,
            &work,
            &pcm_path,
            total_samples,
            &packed,
            160_000,
        )
        .await
        .ok()
        .unwrap();
        sqlx::query("UPDATE pipeline_chunks SET state = 'completed', response = '{}' WHERE job_id = 'j' AND idx = 0")
            .execute(&state.db)
            .await
            .unwrap();
        tokio::fs::remove_file(work.join(PLAN_FILE)).await.unwrap();

        let missing_packed = ensure_plan(
            &state.db,
            &lease,
            &work,
            &pcm_path,
            total_samples,
            &packed,
            160_000,
        )
        .await;
        assert!(
            matches!(
                missing_packed,
                Err(Stop::Fail {
                    code: "ChunkFailed",
                    ..
                })
            ),
            "missing plan.json on packed completed chunk must fail"
        );

        // Case 2: genuine legacy contiguous rows without plan.json recover when SHA-256 matches.
        sqlx::query("DELETE FROM pipeline_chunks WHERE job_id = 'j'")
            .execute(&state.db)
            .await
            .unwrap();
        let legacy = vec![
            plan::PlannedChunk::contiguous(0, 32_000),
            plan::PlannedChunk::contiguous(32_000, 64_000),
        ];
        ensure_plan(
            &state.db,
            &lease,
            &work,
            &pcm_path,
            total_samples,
            &legacy,
            160_000,
        )
        .await
        .ok()
        .unwrap();
        tokio::fs::remove_file(work.join(PLAN_FILE)).await.unwrap();
        let recovered = ensure_plan(
            &state.db,
            &lease,
            &work,
            &pcm_path,
            total_samples,
            &packed,
            160_000,
        )
        .await
        .ok()
        .unwrap();
        assert_eq!(recovered, legacy);

        // Case 3: stale lease_gen cannot overwrite plan.json or pipeline_chunks.
        sqlx::query("DELETE FROM pipeline_chunks WHERE job_id = 'j'")
            .execute(&state.db)
            .await
            .unwrap();
        sqlx::query("UPDATE jobs SET lease_gen = 2 WHERE id = 'j'")
            .execute(&state.db)
            .await
            .unwrap();
        let stale_res = ensure_plan(
            &state.db,
            &lease,
            &work,
            &pcm_path,
            total_samples,
            &packed,
            160_000,
        )
        .await;
        assert!(matches!(stale_res, Err(Stop::LeaseLost)));
        assert!(!work.join(PLAN_FILE).exists());
        let row_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM pipeline_chunks WHERE job_id = 'j'")
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(row_count, 0);
    }

    #[tokio::test]
    async fn breaker_and_cooldown_block_sibling_requests_while_first_chunk_db_write_is_blocked() {
        use axum::response::IntoResponse as _;
        use std::sync::atomic::{AtomicUsize, Ordering};

        for is_rate_limit in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = crate::config::Config::for_tests(dir.path());
            config.pipeline_enabled = true;
            // File-backed SQLite so a second connection can hold a real write lock while chunk 0
            // finishes its HTTP call and attempts record_failure / reset_chunk_queued.
            let db_path = dir.path().join("race.sqlite");
            let db = crate::db::open(&db_path).await.unwrap();
            let blocker_pool = crate::db::open(&db_path).await.unwrap();
            let state = AppState::new(config, db);

            let hits = Arc::new(AtomicUsize::new(0));
            let first_hit_notify = Arc::new(tokio::sync::Notify::new());
            let release_first_http = Arc::new(tokio::sync::Notify::new());

            let hits_srv = Arc::clone(&hits);
            let hit_notify_srv = Arc::clone(&first_hit_notify);
            let release_srv = Arc::clone(&release_first_http);
            let app = axum::Router::new().route(
                "/audio/transcriptions",
                axum::routing::post(move || {
                    let hits = Arc::clone(&hits_srv);
                    let hit_notify = Arc::clone(&hit_notify_srv);
                    let release = Arc::clone(&release_srv);
                    async move {
                        let n = hits.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            hit_notify.notify_one();
                            release.notified().await;
                        }
                        if is_rate_limit {
                            let mut resp =
                                (axum::http::StatusCode::TOO_MANY_REQUESTS, "quota exceeded")
                                    .into_response();
                            resp.headers_mut()
                                .insert("retry-after", axum::http::HeaderValue::from_static("300"));
                            resp
                        } else {
                            axum::http::StatusCode::PAYMENT_REQUIRED.into_response()
                        }
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

            sqlx::query(
                "INSERT INTO users (id, email, created_at, updated_at) VALUES ('u', 'u@x.test', 0, 0)",
            )
            .execute(&state.db)
            .await
            .unwrap();
            let key = state.config.field_key.encrypt("test-key");
            sqlx::query(
                "INSERT INTO api_credentials (id, user_id, provider, api_key, base_url, default_model,
                 is_default_transcription, is_default_enhancement, created_at, updated_at)
                 VALUES ('p', 'u', 'Custom', ?, ?, 'whisper-1', 1, 1, 0, 0)",
            )
            .bind(key)
            .bind(format!("http://{addr}"))
            .execute(&state.db)
            .await
            .unwrap();

            seed_preplanned_job(&state, dir.path(), "j-race", "p", "whisper-1", 6).await;
            let job = crate::jobs::claim(&state.db, "pipeline", Duration::from_secs(120))
                .await
                .unwrap()
                .unwrap();

            // Concurrency=2 workers run concurrently, while limiter starts at 1 slot so chunk 1 is
            // parked inside limiter.acquire() ready to race the instant chunk 0 releases its slot.
            let profile = AudioProfile {
                target_chunk_secs: 60,
                max_chunk_secs: 120,
                max_bytes: 24 * MIB,
                upload_codec: UploadCodec::Wav,
                upload_bitrate_kbps: 256,
                default_concurrency: 2,
                max_rpm: None,
                use_files_api: false,
                supports_long_native: false,
            };
            let limiter = ProviderLimiter::new(1, None);
            let run_task = tokio::spawn(run_with_profile(
                state.clone(),
                job,
                Some(profile),
                Some(limiter),
                None,
            ));

            // Wait until chunk 0 is inside the HTTP handler and chunk 1 is queued behind its permit.
            first_hit_notify.notified().await;
            tokio::time::sleep(Duration::from_millis(40)).await;

            // Acquire a SQLite write lock on another connection to deliberately stall chunk 0's
            // post-error DB write (record_failure / reset_chunk_queued).
            let lock_tx = crate::db::begin_write(&blocker_pool).await.unwrap();
            release_first_http.notify_one();

            // Keep the DB write blocked for 120 ms so any race releasing permit before updating
            // breaker/cooldown would immediately allow chunk 1 to fire a second HTTP request.
            tokio::time::sleep(Duration::from_millis(120)).await;
            assert_eq!(
                hits.load(Ordering::SeqCst),
                1,
                "sibling must not fire a second HTTP request while post-error DB write is stalled (is_rate_limit={is_rate_limit})"
            );
            lock_tx.rollback().await.unwrap();

            let outcome = run_task.await.unwrap();
            assert_eq!(hits.load(Ordering::SeqCst), 1);
            if is_rate_limit {
                assert!(matches!(
                    outcome,
                    Outcome::Retry {
                        code: "RATE_LIMITED",
                        ..
                    }
                ));
            } else {
                assert!(matches!(
                    outcome,
                    Outcome::Failed {
                        code: "ChunkFailed",
                        ..
                    }
                ));
            }
        }
    }

    #[tokio::test]
    async fn preflight_send_gate_intercepts_paused_second_chunk_with_two_live_permits() {
        use axum::response::IntoResponse as _;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        #[derive(Clone, Copy)]
        enum Scenario {
            Fatal402,
            LongRateLimit429,
            ShortCooldown429,
        }

        for scenario in [
            Scenario::Fatal402,
            Scenario::LongRateLimit429,
            Scenario::ShortCooldown429,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut config = crate::config::Config::for_tests(dir.path());
            config.pipeline_enabled = true;
            let state = AppState::new(config, crate::db::open_memory().await.unwrap());

            let hits = Arc::new(AtomicUsize::new(0));
            let first_chunk_served = Arc::new(tokio::sync::Notify::new());
            let release_first_http = Arc::new(tokio::sync::Notify::new());

            let hits_srv = Arc::clone(&hits);
            let served_srv = Arc::clone(&first_chunk_served);
            let rel_http_srv = Arc::clone(&release_first_http);
            let app = axum::Router::new().route(
                "/audio/transcriptions",
                axum::routing::post(move || {
                    let hits = Arc::clone(&hits_srv);
                    let served = Arc::clone(&served_srv);
                    let rel_http = Arc::clone(&rel_http_srv);
                    async move {
                        let n = hits.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            rel_http.notified().await;
                            served.notify_one();
                            return match scenario {
                                Scenario::Fatal402 => {
                                    axum::http::StatusCode::PAYMENT_REQUIRED.into_response()
                                }
                                Scenario::LongRateLimit429 => {
                                    let mut resp = (
                                        axum::http::StatusCode::TOO_MANY_REQUESTS,
                                        "quota exceeded",
                                    )
                                        .into_response();
                                    resp.headers_mut().insert(
                                        "retry-after",
                                        axum::http::HeaderValue::from_static("300"),
                                    );
                                    resp
                                }
                                Scenario::ShortCooldown429 => {
                                    let mut resp = (
                                        axum::http::StatusCode::TOO_MANY_REQUESTS,
                                        "brief cooldown",
                                    )
                                        .into_response();
                                    resp.headers_mut().insert(
                                        "retry-after",
                                        axum::http::HeaderValue::from_static("1"),
                                    );
                                    resp
                                }
                            };
                        }
                        axum::Json(serde_json::json!({
                            "text": format!("ok {n}"),
                            "language": "en",
                            "segments": [{"start": 0.0, "end": 0.9, "text": format!("ok {n}")}]
                        }))
                        .into_response()
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

            sqlx::query(
                "INSERT INTO users (id, email, created_at, updated_at) VALUES ('u', 'u@x.test', 0, 0)",
            )
            .execute(&state.db)
            .await
            .unwrap();
            let key = state.config.field_key.encrypt("test-key");
            sqlx::query(
                "INSERT INTO api_credentials (id, user_id, provider, api_key, base_url, default_model,
                 is_default_transcription, is_default_enhancement, created_at, updated_at)
                 VALUES ('p', 'u', 'Custom', ?, ?, 'whisper-1', 1, 1, 0, 0)",
            )
            .bind(key)
            .bind(format!("http://{addr}"))
            .execute(&state.db)
            .await
            .unwrap();

            seed_preplanned_job(&state, dir.path(), "j-gate", "p", "whisper-1", 2).await;
            let job = crate::jobs::claim(&state.db, "pipeline", Duration::from_secs(120))
                .await
                .unwrap()
                .unwrap();

            // Concurrency = 2 AND limiter genuinely grants 2 simultaneous permits.
            let profile = AudioProfile {
                target_chunk_secs: 60,
                max_chunk_secs: 120,
                max_bytes: 24 * MIB,
                upload_codec: UploadCodec::Wav,
                upload_bitrate_kbps: 256,
                default_concurrency: 2,
                max_rpm: None,
                use_files_api: false,
                supports_long_native: false,
            };
            let limiter = ProviderLimiter::new(2, None);

            // Pause chunk 1 once right inside the pre-flight gate (after acquiring permit #2 and
            // building the HTTP multipart form, right before .send()).
            let chunk1_paused = Arc::new(tokio::sync::Notify::new());
            let release_chunk1 = Arc::new(tokio::sync::Notify::new());
            let paused_once = Arc::new(AtomicBool::new(false));
            let c1_paused_hook = Arc::clone(&chunk1_paused);
            let rel_c1_hook = Arc::clone(&release_chunk1);
            let paused_once_hook = Arc::clone(&paused_once);
            let hook: BeforeGateHook = Arc::new(move |idx: i64| {
                let c1_paused = Arc::clone(&c1_paused_hook);
                let rel_c1 = Arc::clone(&rel_c1_hook);
                let once = Arc::clone(&paused_once_hook);
                Box::pin(async move {
                    if idx == 1 && !once.swap(true, Ordering::SeqCst) {
                        c1_paused.notify_one();
                        rel_c1.notified().await;
                    }
                })
            });

            let run_task = tokio::spawn(run_with_profile(
                state.clone(),
                job,
                Some(profile),
                Some(Arc::clone(&limiter)),
                Some(hook),
            ));

            // Confirm chunk 1 has acquired permit #2 and is parked at the pre-flight gate.
            chunk1_paused.notified().await;
            // Let chunk 0 finish its HTTP call and return 402 / 429.
            release_first_http.notify_one();
            first_chunk_served.notified().await;

            match scenario {
                Scenario::Fatal402 => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    release_chunk1.notify_one();
                    let outcome = run_task.await.unwrap();
                    assert!(matches!(
                        outcome,
                        Outcome::Failed {
                            code: "ChunkFailed",
                            ..
                        }
                    ));
                    assert_eq!(
                        hits.load(Ordering::SeqCst),
                        1,
                        "chunk 1 holding permit #2 must be intercepted by SendGate after 402"
                    );
                }
                Scenario::LongRateLimit429 => {
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                    while !limiter.is_cooling_down() {
                        assert!(tokio::time::Instant::now() < deadline);
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    release_chunk1.notify_one();
                    let outcome = run_task.await.unwrap();
                    assert!(matches!(
                        outcome,
                        Outcome::Retry {
                            code: "RATE_LIMITED",
                            ..
                        }
                    ));
                    assert_eq!(
                        hits.load(Ordering::SeqCst),
                        1,
                        "chunk 1 holding permit #2 must be intercepted by SendGate after long 429"
                    );
                }
                Scenario::ShortCooldown429 => {
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
                    while !limiter.is_cooling_down() {
                        assert!(tokio::time::Instant::now() < deadline);
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    // Release chunk 1 while the 1s cooldown is active: SendGate must intercept it
                    // so zero additional HTTP requests fire during the cooldown window.
                    release_chunk1.notify_one();
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    assert_eq!(
                        hits.load(Ordering::SeqCst),
                        1,
                        "chunk 1 must not send HTTP during active 429 cooldown"
                    );
                    let outcome = run_task.await.unwrap();
                    assert!(matches!(outcome, Outcome::Done));
                    // 1 initial 429 + 2 successful chunks after cooldown elapsed.
                    assert_eq!(hits.load(Ordering::SeqCst), 3);
                }
            }
        }
    }
}
