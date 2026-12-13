# Audio pipeline

This file describes how a transcription job for a long recording runs inside the
server: source access, decoding, speech detection, chunk planning, chunk
transcription with retries, merging, saving, cancel and retry, and the routes that
report and change a job.

The pipeline is part of the server process. It has no separate service and no
internal HTTP interface.

Related files: `transcription.md` (transcription requests and provider list),
`workers.md` (background queue and automatic transcription), `recordings.md`
(recording audio), `settings.md` (transcription settings), `deployment.md`
(environment variables), `ai.md` (provider configuration and summaries).

---

## 1. Modes and configuration

| Setting | Default | Meaning |
|---------|---------|---------|
| `AUDIO_PIPELINE_ENABLED` | `true` | `true`, `1`, `yes`, `on` enable the pipeline; `false`, `0`, `no`, `off` disable it. Any other value stops startup. |
| `FFMPEG_PATH` | `ffmpeg` | Decoder executable. |
| `FFPROBE_PATH` | `ffprobe` | Probe executable, used for the duration. |
| `LOCAL_STORAGE_PATH` | `<data dir>/storage` | Recording storage root. Work files are kept under `.pipeline/` in this folder. |
| `WHISPER_REQUEST_TIMEOUT_MS` | `3600000` | Timeout of one provider request, in milliseconds (shared with the synchronous path). |
| `AUDIO_PIPELINE_TARGET_CHUNK_SECS` | from provider profile | Optional target packed speech duration per chunk in seconds (10 to 3600). |
| `AUDIO_PIPELINE_MAX_CHUNK_SECS` | from provider profile | Optional maximum packed duration per chunk in seconds (15 to 3600). |

- With the pipeline enabled, every transcription run (manual or automatic) becomes a
  pipeline job.
- With the pipeline disabled, a run is transcribed in the request (manual) or in the
  transcription worker (automatic) without chunking. The status route then reports
  no job for any recording.
- Speech detection uses a Silero VAD v5 model built into the server binary. It runs
  with ONNX Runtime and one intra-op thread. There is no setting for the model.

---

## 2. Fixed limits

| Item | Value |
|------|-------|
| Working format | 16 000 Hz, mono, signed 16-bit little-endian (32 000 bytes per second) |
| Maximum recording length | 24 hours = 86 400 000 ms |
| Maximum decoded samples | 1 382 400 320 (checked as "more than") |
| Speech detection frame | 512 samples = 32 ms |
| Speech detection context | 64 samples before each frame |
| Speech detection block | 1024 frames; a checkpoint is written after each block |
| Speech detection sections | at least 300 s each (9375 frames); at most 16 sections |
| Minimum speech span | 8 frames (256 ms) |
| Inter-span silence buffer in packed chunks | 400 ms (6400 samples) |
| Overlap on hard monologue splits | 2.0 s (32 000 samples) |
| Chunk duration, size, codec and concurrency | set by the provider audio profile (section 10.1) |
| Gap that separates runs | 1.5 s (24 000 samples) |
| Timestamp guard after a run | 50 ms (800 samples) |
| Speech padding around each span | 250 ms (4000 samples) |
| Timestamp overshoot accepted | up to 1.0 s (clamped to the chunk end) |
| Minor backward overlap accepted | up to 0.5 s (clamped monotonically) |
| Pipeline jobs at once | 1 per server process |
| Inline rate-limit wait cap | 120 s before deferring the job back to the queue |
| Attempts per chunk per run | 6 |
| Claims per job (queue) | 3 |
| Job lease | 120 s, renewed every 40 s |
| Disk reserve for decoding | 64 MiB above the PCM size |
| Disk reserve to resume a paused decode | 512 MiB above the PCM size |
| Disk re-check interval while paused | 30 s |
| Stored error text | first 1000 characters |

---

## 3. Starting a job

### 3.1 Manual run

`POST /api/recordings/{id}/transcribe` (see `transcription.md`). With the pipeline
enabled, the request:

1. Finds the recording. A missing, deleted or other user's recording gives
   `404 RECORDING_NOT_FOUND`.
2. Resolves the transcription provider (the requested one, else the user's default).
   If none is available, it gives `400 NO_TRANSCRIPTION_PROVIDER` and creates no job.
3. Refuses a recording whose stored duration is over 24 hours with
   `413 TRANSCRIPTION_FAILED`, message `Recordings over 24 hours cannot be transcribed`.
4. Cancels the recording's queued or running pipeline job and deletes its work folder
   (section 13.3). A job whose transcript was already saved keeps its result and is
   recorded as done.
5. Creates the new pipeline job and answers `202 { "jobId": "<id>", "status": "queued" }`.

Concurrent identical manual requests for the same recording and provider share one run.

### 3.2 Automatic run

When automatic transcription is on (`autoTranscribe`) and a recording is added by an
upload or a Plaud sync, a `transcribe` job is queued (see `workers.md`). When that job
runs, it:

- does nothing if the recording still exists and already has a transcript;
- otherwise creates the pipeline job (no cancel step) and finishes.

For an automatic run, a recording that already has an active pipeline job gets that job back
instead of a second one.

### 3.3 Job payload

A pipeline job stores:

| Field | Value |
|-------|-------|
| `providerId` | The provider chosen when the job was created. |
| `model` | The model chosen for that provider (the request's model, or the provider's default). |
| `language` | The `defaultTranscriptionLanguage` setting when the job was created, or null. |
| `trigger` | `manual` or `auto`. |

Speaker settings (`speakerDiarization`, `diarizationSpeakerCount`) are not stored in the
payload. The worker reads them from the user's effective settings when the job runs, the
same way a synchronous run does (section 10.3).

### 3.4 Provider and model at run time

- If the stored provider still exists, it is used with the stored model.
- Only when the stored `providerId` is confirmed absent (`RowNotFound`) in `api_credentials`
  does the worker fall back to the user's current default transcription provider and that
  provider's default model.
- Existing providers that do not support transcription fail with `NO_TRANSCRIPTION_PROVIDER`
  without switching providers. Database errors retry the job without switching providers.
  Empty, null, malformed, or blank-`providerId` payloads and credential decryption failures
  fail the job with `INTERNAL_ERROR` without switching providers.
- A manual or automatic retry keeps the stored provider and model while that provider exists,
  so one recording does not mix outputs from different providers. The stored language is kept.

---

## 4. Status values

The job has a queue state and a phase. The API reports one status value, computed as
follows (first matching row wins):

| Queue state | Phase | API status |
|-------------|-------|------------|
| any | `cancelled` | `cancelled` |
| `cancelled` | any | `cancelled` |
| `failed` | any | `failed` |
| `done` | `completed` | `completed` |
| `done` | `needs_alignment` | `needs_alignment` |
| `queued` | any | `queued` |
| not `queued` | `paused_disk` | `paused_disk` |
| any other | any | `running` |

Phase values written by the pipeline: `queued`, `decode`, `vad`, `transcribing`,
`paused_disk`, `completed`, `needs_alignment`, `failed`, `cancelled`.

### 4.1 Progress

Progress is a number from 0 to 1. The value only goes up, except that a retry resets it to 0.

| Step | Progress |
|------|----------|
| Decoding starts | 0.05 |
| Speech detection starts | 0.10, then rises with each block to 0.65 |
| Chunk transcription starts | 0.68 |
| Each finished chunk | 0.68 + 0.30 × (finished chunks ÷ total chunks) |
| Job done (`completed` or `needs_alignment`) | 1.0 |

A failed job keeps the progress it had. A step that is skipped because its work already
exists (reused decoded audio or speech probabilities) sets no progress.

---

## 5. Queue, leases and queue retries

- One pipeline job runs at a time per server process. Pipeline jobs and transcription
  jobs use separate workers.
- A worker claims the oldest due job and holds a lease of 120 s, renewed every 40 s. Every
  claim gives the job a new lease generation, a counter that only grows. The phase write, the
  progress write, the disk-pause error fields, the lease renewal, the outcome write and the
  transcript save all match on that generation, so a worker that lost its lease writes
  nothing and cannot overwrite the run that replaced it. If the lease is lost, the job's
  handler is stopped and its result is discarded.
- The retry counter (`attempts`) and the lease generation are separate. An explicit retry
  resets the retry counter, so the counter repeats; the generation never does, which is why
  the generation is what identifies a claim.
- Chunk rows are shared between runs of the same job, so their writes follow the same rule as
  the transcript save: marking a chunk as sending, storing its result and recording its
  failure each apply only while the job is still running under the generation this worker
  claimed. A worker whose lease was taken over writes no chunk state, so the run that replaced
  it cannot read a result that belongs to a claim it never held. Chunk results that were fully
  stored before a takeover stay reusable (section 11).
- A job whose lease has expired (for example after a crash or restart) is claimed again.
  Stored work is reused (section 11).
- A transient failure (a database or file error, or a failed save) returns the job to
  `queued` with error code `PIPELINE_RETRY`. The next claim waits 30 s × 2^(n-1) (n is
  the claim number), capped at 1 hour, plus up to 20 % random extra.
- Sustained upstream rate limits (HTTP 429 requiring a cooldown over 120 s, or exhausting the
  per-chunk retry budget) return the job to `queued` with error code `RATE_LIMITED` and a delay
  of at least the larger of the upstream retry delay and the queue backoff. Completed chunks
  and the work folder stay intact for the resumed claim.
- After the third claim, a transient or rate-limited deferral makes the job `failed`.
- A manual retry resets the claim counter to 0, so the retried job gets its three claims
  again (section 13.2).
- Terminal failures (section 12) are never retried by the queue.

---

## 6. Source access, duration and limits

### 6.1 Source

- The recording row must exist and not be deleted. Otherwise the job fails with
  `RECORDING_NOT_FOUND`, message `Recording is missing or deleted`.
- A local recording is read in place.
- An object-storage recording is downloaded for the run to `<storage root>/.materialized/`
  and removed when the run ends. The download checks that the file size fits the free
  space on that volume.
- A missing file fails the job with `FileNotFoundError`, message `Audio file is missing`.
  Other storage errors fail it with `STORAGE_ERROR`.

### 6.2 Duration

- The duration is the larger of the recording's stored duration and the probed duration.
  The probed duration is the container's format duration, rounded to milliseconds. A
  probe that fails counts as 0.
- If the duration is 0 or less, the job fails with `AudioError`, message
  `Unable to determine source audio duration for disk budgeting`.
- If the duration is over 86 400 000 ms, the job fails with `LimitError`, message
  `Source audio exceeds the 24-hour pipeline limit`.

---

## 7. Decoding and disk budget

### 7.1 Decoding

- Command: ffmpeg with quiet logging, no input from stdin, overwrite allowed. It reads
  the first audio stream (`0:a:0`), drops video, and writes 16 kHz mono signed 16-bit
  little-endian raw samples with no container.
- Output goes to `audio.pcm.partial` in the job's work folder and is renamed to
  `audio.pcm` when complete. Cancelling the decode terminates `ffmpeg` and deletes
  `audio.pcm.partial`.
- The sample count is the file size divided by 2. An empty output is valid: the job has
  no speech and no chunks, and completes with an empty transcript.
- A decoded sample count above 1 382 400 320 fails the job with `LimitError`, message
  `Decoded audio exceeds the 24-hour pipeline limit`.
- If ffmpeg fails and free space is still enough for the decode, the job fails with
  `AudioError`, message `ffmpeg decode failed: ` followed by the trimmed error output. The
  partial file is deleted.

### 7.2 Disk budget (decoding only)

PCM bytes = ceil(duration_ms × 32 000 ÷ 1000). Free space is measured on the volume that
holds the storage root.

| Point | Requirement | When not met |
|-------|-------------|--------------|
| Before decoding | free ≥ PCM bytes + 64 MiB | pause, message `Waiting for disk space to decode the source audio` |
| Decode fails and free space is short | free < PCM bytes + 64 MiB | pause, message `Waiting for disk space to finish decoding audio` |
| While paused | free ≥ PCM bytes + 512 MiB | keep waiting; re-check every 30 s |

- A pause sets the phase `paused_disk` and error type `DiskBudgetError` with the message
  above. The job keeps its worker slot while it waits.
- A cancel is noticed within 1 second while paused.
- When space is enough, the error fields are cleared and the job continues.

---

## 8. Speech detection

### 8.1 Model and layout

- The model runs on 512-sample frames. Each frame gets one probability. Each frame is
  fed 64 samples of context before it.
- The recording is split into sections of equal length. The number of sections is the
  number of whole 300-second spans in the recording, between 1 and 16. Each section starts with
  a zero model state and zero context.
- The sections run together, one frame step at a time. Frames are processed in blocks of
  1024 per section.

### 8.2 Probability bytes

- Each probability is stored as one byte: `floor(p × 255 + 0.5)`, limited to 0 to 255.
- The probabilities are kept in `vad-probabilities.u8`, one byte per frame.

### 8.3 Checkpoints and resume

- After each block, the probabilities, model state and context are written to
  `vad-checkpoint.bin` (atomic write).
- A checkpoint is used only if its header matches the recording (sample count, section
  count and section length) and its size is exact. Otherwise the run starts at block 0.
- When speech detection finishes, the checkpoint is deleted, and two files are written:
  `vad-probabilities.u8` and `vad.complete` (text: the sample count).
- A later run reuses the probabilities when `vad.complete` holds the same sample count
  and the probability file has exactly ceil(samples ÷ 512) bytes.
- A cancel is checked after each block. The run then stops without a result.

### 8.4 Speech spans

Thresholds in bytes: start at 128 (probability 0.5); quiet below 89 (probability 0.35).

- A span starts at the first frame at or above 128 after silence.
- A span ends when 13 consecutive silence frames accumulate starting from a frame below 89,
  with no frame at or above 89 in between. The span ends at the first of those quiet frames.
- Frames between 89 and 127 do not start a span, keep an active span open, and clear any
  pending silence countdown so soft speech is not cut prematurely.
- A span with fewer than 8 frames (256 ms) is dropped to filter short coughs and taps.
- A span still open at the end of the recording ends at the last frame.
- Each span is widened by 250 ms on both sides. The start is not below 0, and the end is
  not after the last sample. Spans that overlap or touch after widening are merged.

---

## 9. Chunk plan

Chunks pack detected speech from the decoded audio up to the provider profile's target length,
excising long silences and recording an exact virtual timeline map back to original sample
positions.

### 9.1 Runs and bin packing

- Spans separated by 1.5 s or less form one contiguous speech run. A longer gap starts a new
  run.
- A run starts at its first span's start. It ends at its last span's end plus the 50 ms
  guard, but never after the start of the next run or the end of the recording.
- Audio outside all runs is omitted.
- Discrete runs that fit within the profile's maximum chunk length are greedily bin-packed
  in order into one chunk up to `target_chunk_secs` (or up to `max_chunk_secs` while the open
  chunk is below 75 % of target).
- Adjacent runs packed into the same chunk are separated by a 400 ms (6400-sample) zero buffer.
- Each chunk stores an ordered `spans` map of `{ packed_start_sample, packed_end_sample,
  orig_start_sample, orig_end_sample }` entries so every packed timestamp maps back to the
  original recording timeline.

### 9.2 Splitting continuous speech

When a single continuous run exceeds `max_chunk_secs`, any open bin is flushed first and the
run is cut from `cursor` in order:

1. If the remaining run is at most `max_chunk_secs`, it forms the final piece (and stays open
   for subsequent short runs if it is shorter than `target_chunk_secs`).
2. Otherwise the cut lies between `lower` (at least 65 % of `target_chunk_secs` and at least
   twice the overlap) and `upper` (`cursor + max_chunk_secs`).
3. Pause cut: among inter-span gaps of at least 250 ms inside the run whose next span starts
   in `[lower, upper]`, choose the longest gap (ties go to the cut nearest
   `cursor + target_chunk_secs`, then the earlier cut). A clean pause cut uses no overlap.
4. Hard monologue cut: if no pause of at least 250 ms exists, choose the frame with the lowest
   VAD probability in `[cursor + target_chunk_secs, upper]` (or `upper` without probabilities),
   emit `[cursor, cut)`, and start the next chunk at `cut - overlap` (2.0 s overlap, recorded
   as `overlap_prefix_samples`) so words at the cut boundary are not severed.

### 9.3 Identity

- Each chunk has an index counted from 0, the original `start_sample` of its first span, and
  the original `end_sample` of its last span.
- Chunk id: the first 24 hexadecimal characters of the SHA-256 of
  `<job id>:<index>:<start>:<end>:<PCM digest>`. The PCM digest is the SHA-256 of the
  chunk's packed raw samples.

### 9.4 Plan storage

- The plan is written once per job: inside a write transaction that verifies the live job lease
  (`state = 'running'` and matching `lease_gen`) and ensures no completed chunks are
  overwritten, `plan.json` (containing `chunk_id`, `packed_samples`, `spans`, and
  `overlap_prefix_samples`) is written atomically in the work folder before committing
  `pipeline_chunks` rows.
- Later runs validate `plan.json` against the stored database rows and reuse it unchanged.
  When `plan.json` is absent, existing rows are treated as a legacy contiguous plan only if
  adjacent ranges do not overlap and every stored `chunk_id` matches the recomputed SHA-256 of
  `audio.pcm[start..end]`. If verification fails while any chunk is already completed, the job
  fails with `ChunkFailed` (`Stored chunk plan is missing or unreadable`).
- A recording with no speech has no chunks. The job then completes with an empty transcript.

---

## 10. Chunk transcription

### 10.1 Provider audio profiles and encoding

Before planning and sending chunks, the worker resolves an audio profile from the provider
and model (with optional `AUDIO_PIPELINE_TARGET_CHUNK_SECS` and `AUDIO_PIPELINE_MAX_CHUNK_SECS`
overrides):

| Provider / model | Target / max length | Upload format | Size limit | Default concurrency | RPM cap |
|------------------|---------------------|---------------|------------|---------------------|---------|
| Google Gemini (`gemini-3*`, `gemini-4*`, `*-transcribe`) | 1500 s / 1800 s (1200 s target for older models) | 32 kbps mono Ogg/Opus (Files API above 4 MiB) | 100 MiB | 2 | 30 |
| ElevenLabs (`scribe_v2`, `scribe_v1`, `scribe_v2_medical`) | 2700 s / 3600 s | 48 kbps mono MP3 | 128 MiB | 2 | 20 |
| OpenAI `gpt-4o*` | 720 s / 900 s | 48 kbps mono MP3 | 24 MiB | 2 | 50 |
| OpenAI `whisper-1` and other models | 900 s / 1200 s | 48 kbps mono MP3 | 24 MiB | 3 | 50 |
| Groq (`whisper-large-v3*`) | 600 s / 720 s | 32 kbps mono Ogg/Opus | 24 MiB | 1 | 15 |
| SiliconFlow short-window (`SenseVoice`, `TeleSpeech`, `XingChen`) | 150 s / 240 s | 48 kbps mono MP3 | 24 MiB | 2 | 30 |
| SiliconFlow other ASR models | 300 s / 360 s | 48 kbps mono MP3 | 24 MiB | 2 | 30 |
| OpenRouter / chat-based | 300 s / 420 s | 32 kbps mono MP3 | 15 MiB | 2 | 30 |
| Together AI, Mistral Voxtral, LM Studio, Custom | 600 s / 720 s | 48 kbps mono MP3 | 24 MiB | 2 | none |
| Ollama | 240 s / 300 s | 16 kHz mono WAV | 50 MiB | 1 | none |

For each unfinished chunk, in index order, up to the profile concurrency:

1. Check cancellation and the job circuit breaker, then verify packed length does not exceed
   `max_chunk_secs`; otherwise record `LimitError` (`Chunk exceeds provider duration limit`).
2. Assemble packed 16 kHz mono PCM from `audio.pcm` with 400 ms zero buffers between packed
   spans, and encode to the profile codec via `ffmpeg` (retrying once at half bitrate if over
   `max_bytes`, or falling back to 16 kHz mono WAV when `ffmpeg` encoding fails). Encoding
   subprocesses terminate on drop and temporary output files are registered before encoding so
   cancellation or fallback never leaves partial chunk files behind.
3. If the prepared file still exceeds `max_bytes`, record `LimitError`
   (`Chunk exceeds provider file-size limit`) without sending it.
4. Acquire a slot from the shared per-provider AIMD rate controller, mark the chunk `running`,
   and send it through the provider call with `managed_retries` enabled and a pre-flight send
   gate evaluated right before every outbound business HTTP request (including between Gemini
   Files API upload completion and inference; remote `DELETE` cleanup bypasses the gate).
5. A completed chunk stores its response as JSON (`text`, `language`, `segments`) and state
   `completed`. An `AI_EMPTY_RESPONSE` answer stores an empty completed chunk.
6. Temporary chunk audio files are removed automatically when the chunk step exits.

A chunk's state is one of `queued`, `running`, `completed`, `failed`.

### 10.2 Rate control, circuit breaker and retries

Each configured `provider_id` shares an outbound rate controller:

- Token-bucket pacing enforces the profile's `max_rpm` cap when set.
- Dynamic AIMD concurrency starts at `default_concurrency`, halves (minimum 1) on any HTTP 429,
  and increases by 1 after 4 consecutive successful chunk requests up to `default_concurrency`.
- On HTTP 429, `cooldown_until` advances monotonically using the upstream `Retry-After`
  (seconds or HTTP-date), `x-ratelimit-reset-requests`, or `x-ratelimit-reset-tokens` headers
  (or exponential backoff starting at 2 s when no header is present). All in-flight chunks for
  the same provider wait out the global cooldown before sending.

| Outcome of an attempt | Next step |
|-----------------------|-----------|
| Success or `AI_EMPTY_RESPONSE` | Stored as `completed` and counted toward AIMD recovery. |
| HTTP 401, 402, 403, 404, or `INVALID_PROVIDER_URL` | The job circuit breaker trips synchronously before releasing the concurrency slot or awaiting database writes, cancels remaining unsent chunks, records the failure, and fails the job with `ChunkFailed`. |
| HTTP 429 within inline cooldown (<= 120 s) and attempts remaining | Global cooldown and AIMD halving update synchronously before releasing the slot; retried after cooldown expires. |
| HTTP 429 with cooldown > 120 s or attempts exhausted | Global cooldown and job deferral trip synchronously before releasing the slot; unfinished chunks reset to `queued`, completed chunks and work files stay intact, and the job defers back to the queue with `RATE_LIMITED`. |
| Network error, timeout, or HTTP 5xx | Retried up to 6 attempts with exponential delay (2, 4, 8, 16, 32 s plus jitter, capped at 120 s). |
| Any other non-retryable error (such as HTTP 400, 422, or `AI_TRUNCATED_RESPONSE`) | Recorded as `failed` on the chunk. |

### 10.3 Provider routing

The provider is called with the job's model and language, and with the user's speaker
settings read when the job runs. `speakerDiarization` off means no speaker labels are
requested: a diarizing model then uses the whisper-style request instead of the diarized
one. `diarizationSpeakerCount` is sent as the speaker count hint when it is set and
diarization is on; a style that has no such field ignores it. Pipeline runs set
`managed_retries` so inner provider retries and multi-model 429 cascades are disabled:

| Style | Request | What the pipeline gets back |
|-------|---------|-----------------------------|
| Google Gemini | Interactions API (`{baseUrl}/interactions` with `"store": false`) for `*-transcribe`, Gemini 3, and Gemini 4 models, or `generateContent` for earlier models. Invalid explicit base URLs fail immediately and HTTP redirects are disabled. Files over 4 MiB stream via the Resumable Upload Files API (`{uploadBase}/upload/v1beta/files`) with RAII cleanup across errors and cancellation; smaller files or proxies returning 404, 405, or 501 on upload initialization use inline base64 up to 14 MiB raw audio. | Word timings and speaker labels for `*-transcribe` models; text only for non-transcribe models. |
| ElevenLabs | Speech-to-text request with word timings, speaker labels when diarization is on, and the speaker count hint when one is set. Internal retries are off in pipeline mode. | Segments from word timings. With diarization on, speaker labels are `Speaker N`, numbered by first appearance in the chunk. |
| Chat-based transcription | Chat request with the audio as base64 (mp3 or wav). `finish_reason: "length"` fails with `AI_TRUNCATED_RESPONSE` and low-effort retry errors propagate directly. | Text only, no timings. |
| Diarizing model (model name contains `diarize`) | Diarized JSON request when diarization is on (reusing compliant MP3 chunks without re-encoding); whisper-style request when off. | Segments with speaker labels `Speaker N`, re-rendered with mapped recording timestamps in the merge step. |
| Whisper-style (default) | Multipart request (`verbose_json` for most models, `json` for `gpt-4o` models). `verbose_json` filters corroborated silence hallucinations and predominantly repetitive loops while preserving high-confidence speech. | With `verbose_json`: filtered text, language, and segments. With `json`: text only. |

- Errors use the provider's code `AI_PROVIDER_API_ERROR` with these messages: `The provider
  could not be reached.` and `The provider did not answer in time.` (network and timeout),
  `The provider rejected the API key.` (401, 403), `The provider is rate limiting
  requests.` (429), and `The provider answered with HTTP <code>.` (other statuses).
  An empty answer gives `AI_EMPTY_RESPONSE`, message `The provider returned an empty
  answer.`.

### 10.4 Chunk responses

Each stored response has:

- `text`: the provider text, trimmed;
- `language`: the language reported by the provider, or null;
- `segments`: a list of `{ start, end, text, speaker }`, with `start` and `end` in seconds
  from the start of the packed chunk, and `speaker` a string or null.

---

## 11. Merging and timestamps

### 11.1 Text and language

- Non-empty chunk texts without genuine leading overlap are joined with a blank line (`\n\n`).
- Only when a chunk has `overlap_prefix_samples > 0` and its sample range genuinely intersects
  the preceding chunk from a hard monologue split is boundary text deduplicated with
  boundary-strict suffix-prefix matching (allowing at most one verifiable clipped non-CJK word
  fragment at the cut edge, preserving unmatched unique words and speaker labels) and joined
  inline (single space for Latin scripts, no space across CJK characters) instead of inserting
  `\n\n`. Non-overlapping chunks separated by silence are never deduplicated.
- For stamped diarized output (`[mm:ss] Speaker N`), once valid absolute timings are merged,
  the text is re-rendered from the merged timeline so timestamps reflect actual recording time
  instead of resetting to `[00:00]` on every chunk.
- The language is chosen by majority vote across chunks that report a non-empty language
  (ignoring silent or `null` chunks when voiced chunks report a language). An even tie with
  comparable text length returns `null`.

### 11.2 Virtual timeline mapping and tolerant clamping

Segments with blank text are dropped first.

- If no segments remain, the chunk is valid only if its text is also blank. Otherwise the
  chunk is invalid (`needs_alignment`).
- Each segment requires finite `start` and `end` values. Minor negative starts or backward
  steps up to 0.5 s clamp monotonically (`monotonic_clamp`); larger backward jumps invalidate
  the chunk.
- End overshoots up to 1.0 s past the packed chunk length clamp to the chunk end
  (`chunk_end_guard`); overshoots above 1.0 s invalidate the chunk.
- Packed segment intervals map back to original recording sample positions through the chunk's
  `SpanEntry` map (snapping silence-buffer spillovers to their owning speech span) and round
  half-to-even to whole milliseconds.
- Zero-length segments receive a 10 ms span (`min_span`) when room remains before the chunk
  end, or are skipped at the exact chunk tail instead of clearing the full timeline.

If any chunk has missing or severely invalid timings, the whole job ends in `needs_alignment`:
the text is saved, the timeline is not, and no timeline is estimated.

### 11.3 Timeline and overlap deduplication

When all chunks have valid timings:

- Adjacent chunks with `overlap_prefix_samples > 0` deduplicate overlapping timeline items
  only when candidate segments actually intersect in `[start_ms, end_ms]` (disjoint utterances
  inside the same overlap window are both preserved) using boundary-strict suffix-prefix
  matching when speakers match. When valid timings exist across overlap chunks, transcript
  text is rendered from the same deduplicated timeline so text and timeline never diverge.
- Items from all chunks are sorted by start, then end.
- Each item has `start_ms`, `end_ms`, `text`, `timestamp_source` (`native`, or `normalized`
  when clamped), `chunk_index`, and optionally `speaker_id` and `timestamp_correction`.
- `timestamp_correction` records `reason` (`chunk_end_guard`, `monotonic_clamp`, or
  `min_span`), original and normalized millisecond values, and `chunk_index`.
- The result's `timestamp_source` is `normalized` if any item was corrected, `native`
  otherwise, and null when there are no items.
- Speaker labels are chunk-local. `Speaker 1` in one chunk and `Speaker 1` in another are
  not matched to each other.

---

## 12. Result, completion and failures

### 12.1 Saving

On a successful merge, the server stores one transcript row:

- source `openaudiohub`, transcription type `server`, the provider's name and the model;
- text and timeline stored encrypted; the timeline is kept only when there is one, with
  its source;
- the previous `openaudiohub` transcript is replaced. If the recording had any earlier
  transcript, its summary is removed;
- the recording's `updated_at` changes;
- then the `transcription.completed` event is emitted and the after-transcript steps run
  (automatic title and summary, as set in the settings; see `ai.md` and `workers.md`).

The job then becomes `needs_alignment` (no timeline) or `completed`, its progress is 1,
and its work folder is deleted. The terminal phase is written in the same database
transaction as the transcript, so a stored transcript and the phase shown to users always
agree (section 13.1).

### 12.2 Terminal failures

A terminal failure stops the job at once. The job becomes `failed` with the error code and
message below, the phase `failed`, and the `transcription.failed` event is emitted. The work
folder is kept, so a retry can reuse it.

| Code | Message | Cause |
|------|---------|-------|
| `RECORDING_NOT_FOUND` | `Recording is missing or deleted` | Recording gone at run time. |
| `FileNotFoundError` | `Audio file is missing` | Source file missing. |
| `STORAGE_ERROR` | storage error text | Other storage failure. |
| `NO_TRANSCRIPTION_PROVIDER` | `No transcription provider is configured` | No provider at run time. |
| `AudioError` | `Unable to determine source audio duration for disk budgeting` | No usable duration. |
| `AudioError` | `ffmpeg decode failed: <stderr>` | Decoder failure. |
| `LimitError` | `Source audio exceeds the 24-hour pipeline limit` | Duration over 24 hours. |
| `LimitError` | `Decoded audio exceeds the 24-hour pipeline limit` | Decoded samples over the limit. |
| `LimitError` | `Chunk exceeds provider duration limit` | Packed chunk exceeds the provider profile duration limit (chunk level). |
| `LimitError` | `Chunk exceeds provider file-size limit` | Encoded chunk exceeds the provider profile file-size limit (chunk level). |
| `ChunkFailed` | message of the first failed chunk, in index order | At least one chunk failed, or the fatal circuit breaker tripped. |
| `ChunkFailed` | `Stored chunk result is unreadable` | A stored response cannot be read. |
| `ChunkFailed` | `Stored chunk plan is missing or unreadable` | The persisted `plan.json` is missing or damaged while completed chunks exist. |
| `INTERNAL_ERROR` | `Pipeline job has no recording` | Job without a recording. |
| `INTERNAL_ERROR` | `Pipeline job payload is unreadable` | Stored job payload JSON cannot be parsed. |
| `INTERNAL_ERROR` | decryption error text | Stored provider credentials cannot be decrypted. |

Chunk-level codes (`AI_PROVIDER_API_ERROR`, `AI_EMPTY_RESPONSE`, `LimitError`) are stored
on the chunk. The job reports them as `ChunkFailed` with the first failed chunk's message.

Errors are stored cut to 1000 characters.

---

## 13. Cancel, retry and restart

### 13.1 Cancel

`POST /api/recordings/{id}/audio-pipeline` with `{ "action": "cancel" }` is allowed when
the status is `queued`, `running` or `paused_disk`.

- A queued job becomes `cancelled` at once, and its work folder is deleted.
- A running or paused job gets phase `cancelled`. The worker notices it at its next check
  and deletes the work folder. Checks happen before each chunk send, between retries,
  after each speech-detection block, and every second while paused.
- A cancel is checked again when the transcript is saved. If it committed before the
  save, nothing is stored, the work folder is deleted, and the status is `cancelled`. If
  the save committed first, the cancel is refused with `409` and the transcript stays.
  The status then reads `running` until the worker records the outcome, and `completed`
  or `needs_alignment` after that (section 4).
- Cancelling a `failed` job is not allowed (`409`).

### 13.2 Retry

`POST ... { "action": "retry" }` is allowed only when the status is `failed`.

- The job becomes `queued` with progress 0, its error fields are cleared, and its claim
  counter is reset to 0 (section 5).
- Chunks that are not completed go back to `queued` with 0 attempts. Completed chunks are
  kept and are not sent again.
- The stored provider and model are kept while that provider still exists (section 3.4).
- Decoded audio, speech probabilities and the chunk plan (`plan.json`) are reused when they exist.

### 13.3 Restart

- Queued jobs, and running jobs whose lease has expired, are claimed again by the worker.
- Paused jobs resume when their disk space check passes.
- A job whose provider call was in progress during a crash is sent again, with its attempt
  count restarting at 1. The provider may therefore receive the same chunk twice, and bill
  for it twice.
- A forced manual run (section 3.1) cancels the superseded job and deletes its work
  folder before the new job is queued. A superseded job whose transcript was already
  saved is recorded as done instead.

---

## 14. Status and actions

### 14.1 GET /api/recordings/{id}/audio-pipeline

Auth: session. Returns `200` with:

```json
{
  "job": {
    "id": "string",
    "status": "queued",
    "phase": "transcribing",
    "progress": 0.7,
    "errorType": null,
    "error": null,
    "updatedAt": "2026-10-17T10:00:00.000Z"
  },
  "timeline": null,
  "timestampSource": null,
  "transcription": null
}
```

- `status` is one of `queued`, `running`, `paused_disk`, `completed`, `needs_alignment`,
  `failed`, `cancelled` (section 4).
- `errorType` is the error code and `error` the message, both null when there is none.
- `job` is null when the recording has no pipeline job.
- `timeline` is the stored timeline (array), or null. It is returned whenever the recording
  has a transcript, whatever the job status.
- `timestampSource` is `native`, `normalized`, or null.
- `transcription` is `{ "text", "language"?, "source": "openaudiohub" }`, or null. It is
  returned only when there is no job or the job's status is `completed` or
  `needs_alignment`. `language` is present only when known.
- A recording that is missing, deleted or belongs to another user gets `200` with all four
  fields null. No `404` is returned.

### 14.2 POST /api/recordings/{id}/audio-pipeline

Auth: session. Body: `{ "action": "retry" | "cancel" }`.

| Result | Status | Body |
|--------|--------|------|
| Retry accepted | `200` | `{ "jobId": "<id>", "status": "queued" }` |
| Cancel accepted | `200` | `{ "jobId": "<id>", "status": "cancelled" }` |
| Action other than `retry` or `cancel`, or body not JSON | `400` | `{ "error": "Invalid action" }` |
| No pipeline job for the recording | `404` | `{ "error": "Audio job not found" }` |
| Status does not allow the action | `409` | `{ "error": "Audio job cannot be changed" }`. A cancel after the transcript was saved is refused the same way. |

These responses have no `code` field. The `error` text is the only detail.

---

## 15. Not covered by tests

- The contract suite covers the status route (no job, sync transcript, other user's
  recording), the action validation, and the not-found cases. Browser tests wait for a
  pipeline job to reach `completed`.
- The pipeline contract run (`contract-tests/run.sh pipeline`) drives the whole path over
  HTTP with the pipeline on: a generated speech recording goes through ffmpeg, the speech
  detection, chunk planning, two or more provider calls, the merge and the save. It checks
  a stored timeline that spans more than one chunk, cancel during a run, a provider that
  fails a few times, a provider that never answers, and a retry after a failed run that
  keeps the chunks that already succeeded. The recording is generated from `espeak-ng` at
  test time, so the repository holds no audio file and no licence applies; a machine
  without it skips these tests with that reason.
- Chunk planning (VAD hysteresis, sub-250 ms noise filtering, bin-packing, monologue overlap
  slicing), virtual timeline merging (span reverse-mapping, LCS overlap deduplication,
  tolerant clamping, diarized timestamp rendering, majority language voting), provider audio
  profiles, Gemini Files API resumable upload and cleanup, AIMD rate control, fatal circuit
  breaking, rate-limit deferral, the checkpoint format and the job queue have unit tests in
  the server code.
- A restart is covered by an ignored unit test that runs with a fixture: it stops a run
  after some chunks were answered, claims the job again, and checks that the saved speech
  detection is reused and the finished chunks are not sent again.
- Cancel and save against the same job, the status table, the speaker settings read by the
  pipeline (including a diarizing model with speaker labels off), the retry claim counter
  and the superseded work folder have unit tests in the server code.
- The lease generation has unit tests: a chunk write from a replaced claim changes nothing, and
  a claim that was replaced cannot renew, write
  progress, record its outcome, change the phase or save a transcript, including after an
  explicit retry reset the retry counter.
- Not tested: disk-budget pauses and resume, cancel during decoding and speech detection,
  and `needs_alignment` results.
