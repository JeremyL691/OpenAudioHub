# Changelog

All notable changes to this project are documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Fetch the latest transcription and enhancement models when adding or editing a provider, without re-entering a saved API key or updating OpenAudioHub.
- Automatic lossless merging of consecutive 5-hour Plaud split recordings (`mergePlaudSplitRecordings`, enabled by default in **Settings > Sync**) and optional daily chronological merging of all same-day Plaud recordings (`mergePlaudByDay`). Background syncs hold fresh 5-hour parts for a short settle window before merging, manual syncs flush immediately, and out-of-order or late-arriving parts (late append, late prepend, late bridge, interleaved middle-insert, and already-synced recordings) consolidate in chronological order into one recording. Absorbed secondary database rows are removed cleanly inside the merge transaction, verified desktop auto-exports consolidate without duplicates, and all constituent parts are tracked for deduplication and deletion tombstones.
- Rotating embedded server logs (`server.log` and `server.log.1`, mode 0600 enforced via `fchmod` on `O_NOFOLLOW | O_NONBLOCK`-verified regular files, 5 MiB cap with fail-closed rotation and redacted upstream HTTP error categories) in the Mac desktop app data folder.
- Adaptive VAD speech bin-packing with virtual timeline mapping (`plan.json`, lease-guarded and SHA-verified on resume) packs discrete speech runs with 400 ms zero-sample buffers up to provider target lengths, cutting HTTP request counts by over 95% on fragmented multi-hour recordings while preserving exact original timestamps. Continuous monologues exceeding the chunk limit split with a 2.0 s overlap and merge with boundary-strict suffix-prefix deduplication that preserves unmatched words and speaker labels without inserting artificial paragraph breaks.
- Declarative per-provider audio profiles route chunk durations, concurrency, RPM limits, and compressed uploads (mono Ogg/Opus or MP3 via `ffmpeg`, keeping 16 kHz mono WAV for Ollama and avoiding redundant MP3 re-encoding for diarized models) across Google Gemini, ElevenLabs, OpenAI, Groq, SiliconFlow, Together AI, Mistral Voxtral, OpenRouter, and Custom providers. Google Gemini disables automatic redirects, rejects invalid explicit base URLs without falling back to Google, sets `store: false` on Interactions requests, streams chunks larger than 4 MiB via the Resumable Upload Files API with guaranteed RAII cleanup on failure or cancellation, and caps inline base64 fallbacks at 14 MiB raw audio.
- Shared per-provider outbound AIMD rate control with token-bucket RPM pacing, global cooldowns parsed from `Retry-After` and `x-ratelimit-reset-*` headers, synchronous fatal circuit breaking (HTTP 401, 402, 403, 404, and invalid provider URLs cancel remaining unsent chunks immediately before releasing slots or awaiting DB writes), and automatic delayed queue resume (`RATE_LIMITED`) on sustained rate limits while preserving completed chunks and the original provider and model.
- Token-budgeted hierarchical summarization and Ask AI note reduction (accounting for CJK character weight against model context windows, with bounded multi-round reduction and token-budgeted chat history pruning), plus partial-timeline gap preservation (`timestamp_source: "partial"` with marked untimed gap rows skipped by SRT/VTT exports and chunk-scoped speaker labels on multi-chunk transcripts).

### Fixed

- Desktop auto-export now stages transcoding outside synced folders, streams SHA-256 digests while copying to disk, publishes new files atomically without overwriting concurrent arrivals, clears macOS `UF_HIDDEN` flags via `fchflags` without following symlinks, checks claimed paths fail-closed across `recordings` and `zip_imports` before touching existing files, avoids iCloud eviction placeholders (`.<name>.icloud`), uses keyset pagination and per-user backoff isolation so repeated failures cannot starve later recordings, and keeps auto-export eligibility on manual merges when `localStorageFolder` and `autoExportFolder` are distinct directories.
- ZIP archive `replace` mode now stages and validates the merged audio before switching database rows inside a single transaction and only reclaims exclusively owned old objects after commit, preserving prior recordings, transcripts, summaries, and shared files on any failure.
- Plaud consolidation now matches export targets by filesystem identity (`dev`, `ino`), stages recoverable backups before replacing verified exports prior to commit, recomputes canonical desktop auto-export filenames when a late prepend or merge changes the recording date, title, extension, or collision suffix, clears stale export paths if a consolidation export is skipped so background export recovers cleanly, aligns Plaud 4.0 single-segment raw Opus selection when merge modes are enabled, guards active sync runs with RAII cleanup, and prevents deleted Plaud exports or manual merges in a shared local storage folder from re-importing duplicates.
- Ask AI now returns the resolved default enhancement provider id before a chat preference is explicitly saved, aligns frontend default provider selection and serializes preference updates before sending or retrying, overrides the provider's saved `enhancementModel` on both ask and retry requests, and displays `enhancementModel` before falling back to `defaultModel`.
- OpenAI reasoning and GPT-5 models (`o1`, `o3`, `o4-*`, `gpt-5*`, including vendor-prefixed ids) now omit `temperature` and send `max_completion_tokens` across chat, summaries, titles, and connection tests.
- Chat and summary output token budgets are now clamped to per-provider and per-model limits, verified context windows and effort support are populated across OpenAI, Google Gemini, Groq, Together AI, SiliconFlow, and OpenRouter without sending `reasoning_effort` to `deepseek-chat`, `<think>` blocks are stripped from summaries and titles, and OpenAI array-of-parts `content` replies are parsed.
- OpenRouter audio transcription and connection tests now both send `/chat/completions` with `input_audio`, preserve the requested audio model id directly, fail truncated `finish_reason == "length"` responses with `AI_TRUNCATED_RESPONSE`, and propagate retry errors without treating them as silent completion; retired or incompatible model presets are removed across Google Gemini, ElevenLabs, Groq, OpenRouter, and LM Studio; Together AI uses `https://api.together.ai/v1` with bare-array `/models` support; Custom providers require an explicit valid base URL without falling back to OpenAI, clear keys on provider switch, and refuse cross-origin stored-key probes; keyless localhost access is restricted to desktop and single-user deployments and validated uniformly across create, update, probe, models, and runtime; and OpenCode Go sets `deepseek-v4.1-flash` as its default chat model with per-session `x-opencode-session` headers.
- Settings now accept structured `{ selectedPrompt, customPrompts }` values alongside legacy string ids for `titleGenerationPrompt`, and title generation applies selected custom templates.
- Google Gemini calls now strictly validate custom base URLs (rejecting malformed, slash-only, query/fragment, `OPENAI_BASE`, and multi-user non-public URLs instead of falling back to Google, with DNS resolution pinning in multi-user mode), disable HTTP redirects across all Gemini and ElevenLabs requests so API key headers cannot leak cross-origin, set `"store": false` on Interactions requests, return `AI_AUTH_FAILED` on HTTP 401 and 403 for fast abort, filter `thought` response parts, probe the real configured endpoint without false-positive fallbacks, honor the configured transcription timeout, distinguish Gemini 2.5 `thinkingBudget` from Gemini 3 and 4 `thinkingLevel`, handle `MAX_TOKENS` in streaming chat, and render speaker labels with normalized `language_codes` for Interactions transcripts.
- Transcription and streaming error handling now pass `chunking_strategy=auto` for long `gpt-4o-transcribe-diarize` runs even with diarization off, use safe local temp filenames in diarized splitting, strip region subtags for ElevenLabs `language_code` and map `FILE_TOO_LARGE` to HTTP 413, strictly guarantee WAV (`audio/wav`) audio for Ollama without falling back to MP3 or OGG on conversion failure or oversize, support Mistral Voxtral (`response_format=json`), strip SenseVoice `<|...|>` metadata tags, fail cleanly on mid-stream SSE error frames, surface secret-scrubbed HTTP 400 and 422 error details without logging raw upstream bodies to `server.log`, and normalize browser ASR language codes with MP3 fallback decoding on Safari and WKWebView.
- Silero VAD hysteresis now clears pending silence timers when frame probabilities fall in the `[89, 127]` band and drops transient noise blips shorter than 256 ms.
- Pipeline timestamp merging clamps end overshoots up to 1.0 s, minor backward overlaps up to 0.5 s, and zero-duration segments instead of discarding the entire recording timeline, renders stamped diarized turns at their mapped recording timestamps instead of resetting to `[00:00]` per chunk, uses majority language voting across non-empty chunks, and filters corroborated Whisper `verbose_json` silence hallucinations and predominantly repetitive loops without dropping high-confidence speech.
- Removed internal Gemini multi-model 429 fallback cascades and nested ElevenLabs pipeline retries, kept the original `providerId` and `model` on pipeline retries unless the provider is confirmed deleted (failing or retrying on payload, database, or decryption errors instead of switching providers), and propagated OpenRouter `finish_reason: "length"` truncation and retry errors explicitly.

## [1.7.1] - 2026-11-21

### Fixed

- Plaud 4.0 recordings delivered as headerless constant-frame-size raw Opus streams (such as long hardware recordings whose `AUDIO_TRANSCODED` task is absent or still pending) are detected automatically and wrapped losslessly into standard Ogg/Opus `.ogg` containers before storage, so playback, waveform generation, and transcription work without re-encoding.
- Plaud 4.0 audio selection skips unready `AUDIO_TRANSCODED` entries (`task_status` other than `1`) and falls back cleanly to `AUDIO`, while later metadata-only sync updates preserve the wrapped `.ogg` file size and MD5.
- On startup, the server repairs previously synced local `.mp3` recordings that contain headerless raw Opus bytes into `.ogg`, resets failed auto-export attempts, backfills missing waveform peaks, and repairs matching raw Opus desktop auto-export files without creating duplicate library entries.
- Plaud 4.0 sync now remembers a failed workspace token re-mint for the rest of the run instead of repeating it per recording, restarts listing from the first 4.0 page if an account switches to 4.0 mid-run, keeps user-visible display folder names untouched during title push, and always records `filesize` and `file_md5` from the downloaded audio bytes.

## [1.7.0] - 2026-11-20

### Added

- Plaud 4.0 sync support (`/file-app/v4/`). Accounts migrated to Plaud 4.0 are detected automatically on `-1800907` and switch to the v4 listing, detail, audio download, content import, and title push routes without changing settings or reconnecting, while non-migrated accounts keep using the existing routes unchanged.
- Pre-migration recording ids (`of_<id>`) map back to their stored library ids so previously synced recordings and locally deleted tombstones stay matched without duplicates or re-downloads, and new Plaud 4.0 recordings (`f_<id>`) hydrate device serial, file size, and IANA timezone offsets on import.
- Mid-sync workspace token revocations (`-419` and `-420`) re-mint a fresh workspace token once automatically, and connect validation falls back to the v4 listing endpoint if `/device/list` reports a migrated account.

### Fixed

- Syncing a custom local storage folder (`localStorageFolder`) alongside ZIP auto-merge export no longer creates duplicate library recordings when both folders point to the same directory. File writes, renames, and database commits serialize under a shared folder lock, and existing duplicate pairs self-heal while preserving transcripts, summaries, Ask AI chats, and titles.
- ZIP audio merge now detects and repairs unfinalized `.m4a` and `.mp4` segments missing a `moov` atom, and skips empty or unreadable entries when other valid audio segments exist in the archive.
- Manual Plaud sync error toasts no longer repeat the "Sync failed:" prefix when the server error already includes it.
- Failed and stopped Ask AI answers save their final status before notifying clients, so reloading an ended stream cannot leave the answer busy.
- Audio pipeline progress keeps updating after temporary network failures, and interrupted Ask AI answers reconnect without duplicating text.
- Transcript searches refresh after re-transcription, and browser transcription progress and notifications follow the interface language.
- Recordings with multiple transcript sources show every source in the transcript switcher, with the preferred source first. The detail API includes all transcripts while keeping the singular `transcription` field for existing clients.
- Library text search matches every transcript source available for a recording, including older sources, without duplicate results.
- The Dashboard marks Plaud setup as skipped in local-only mode instead of incorrectly showing it as completed.
- Saved playback, date/time and sync-on-return preferences take effect immediately without navigating away from Settings.
- Auto-play next starts the next recording in the current library order and stops at the end. Recording dates now follow the selected relative, absolute or ISO format across library rows, detail and player views.
- Returning to the app tab syncs a connected Plaud account when enabled, with a one-minute throttle to avoid repeated syncs during rapid tab switches.
- A failure to open or lock the Mac app's instance-lock file now shows a startup error instead of silently exiting as if another copy were running.
- Launch at Login keeps its tray check mark in sync after an interface-language change rebuilds the menu.
- Changing the Mac app's locale through desktop preferences no longer hangs while rebuilding the tray menu.
- Native Mac menu labels and dialogs now change language immediately instead of keeping the language selected at startup.
- The Mac app grants its own page permission to save an interface-language choice through the desktop bridge.
- The Mac app builds its bundled ffmpeg, ffprobe and their C dependencies for the app's minimum macOS version, and rejects sidecars that require a newer system.

### Security

- Update `zip` and `lettre` to fix archive-reading and SMTP security advisories.

## [1.6.0] - 2026-11-06

### Added

- Local-only mode (`plaudEnabled: false` in user settings and in the Plaud Account settings page) lets you use OpenAudioHub without connecting a Plaud account. Turning it on disconnects any active Plaud session and hides Plaud sync controls and status indicators across the dashboard, sidebar, account menu, command palette, and library empty state.
- Custom local storage folder (`localStorageFolder` in Storage settings) syncs existing audio files from a chosen local directory into the library in chronological order (`POST /api/settings/storage/sync` and a 10-second background scanner), stores newly uploaded and merged audio directly in that folder without duplicating files in internal app storage, and keeps file deletions synchronized in both directions.
- AI Providers settings now split Transcription and Enhancement into two side-by-side columns with pre-filled official base URLs and current model catalogs for each preset, live model fetching from upstream `/models` endpoints, and one-click default provider and model selection (`PUT /api/settings/ai/providers/default-transcription` and `PUT /api/settings/ai/providers/default-enhancement`).
- Google Gemini transcription supports `gemini-3.5-transcribe` and Gemini 3 and 4 models through the Interactions API (`/v1beta/interactions`) with automatic diarization and word timestamps, automatic Opus compression for files over 20 MB, and automatic fallback across Gemini model quotas on rate limits.

### Fixed

- Generating a waveform in the recording player or importing recordings now refreshes the middle library list immediately without requiring a page navigation, and multi-hour recordings generate waveforms on the server via subsampled `ffmpeg` extraction (`POST /api/recordings/{id}/peaks` with `{ "generate": true }`) instead of failing in browser memory.
- Long-recording pipeline runs treat silent or ambient-noise chunks as empty completed segments and rotate across Gemini model quotas on rate limits, preventing stalls on short speech fragments.

## [1.5.0] - 2026-11-03

### Added

- ZIP Files in the Mac app unpacks `.zip` archives from a watched folder, orders the audio segments inside by their recording time (`Export-notes.txt` start times, timestamps in the file name, audio `creation_time` tags, entry modification times, or natural file name order), merges them into one `.m4a` file, imports the recording into the library, and writes the merged file to the chosen export folder.
- Merged ZIP recordings can be named by the original recording time span, the recording date, or the AI title (which starts as the date and renames both the library entry and the exported `.m4a` file once transcription finishes), with an option to delete the source `.zip` after merge.
- "Merge now" in the ZIP Files settings scans the watch folder for all `.zip` archives at once, merges any unmerged archives, and asks whether to replace the existing recording, keep both and merge, or keep the existing recording when an archive was already merged before.

### Fixed

- Scrolling up in the library recording list no longer makes the day group headers stick or overlap the rows below them.

## [1.4.0] - 2026-10-28

### Added

- The browser extension keeps the Plaud connection fresh. Plaud sign-ins last about 24 hours, so a connection made through the extension used to stop syncing every day or two. After you connect, the extension sends each newer Plaud sign-in from your browser to OpenAudioHub, at browser start and about every 30 minutes. When the sign-in is about to expire, it opens Plaud in a background tab for up to a minute so Plaud renews it. This needs the browser to be running and signed in to Plaud. Connect once more with the extension to turn it on.
- `POST /api/plaud/auth/refresh` takes a newer Plaud token from the browser extension, authorized by a key the extension registers when it connects. A token for a different Plaud account is refused, and disconnecting removes the keys.

### Fixed

- The extension popup offers Connect on the first click on a connect page. Before, the result of an earlier sign-in took the first click, and Connect only appeared on the second.
## [1.3.2] - 2026-10-22

### Changed

- A self-hosted server now opens straight to the dashboard with one local account, as the Mac app does. There is no landing page, sign-up or sign-in.
- An upgraded server keeps using its earliest account.
- Set `OAH_MULTI_USER=true` to keep separate accounts with sign-in.

### Fixed

- A request that reads and then writes no longer fails with "database is locked" when another request commits in between. Every transaction takes the write lock when it starts, so the request waits for a busy writer, up to the busy timeout, instead of failing at once.
- An Ask AI answer that finishes quickly no longer stays on "Reading the transcript". The answer stream ends only after the turn is saved, and a stream opened just after the answer ended reads the saved turn instead of waiting.

## [1.3.0] - 2026-10-21

### Added

- Ask AI: a recording with a transcript can be asked about. The conversation is kept encrypted for that recording, answers stream into a panel beside the recording, and each answer cites the transcript rows it used. Selecting a citation marks exactly those rows and plays from the first one; a transcript without timings marks the cited line. The panel chooses a saved provider, a model from a searchable list and a thinking level, so a question can use a different model from summaries without changing the summary default.
- Ask AI answers from the transcript shown in the recording, follows up on the recent questions in the same conversation, and offers suggested questions in an empty chat.
- A thinking level follows the order minimal, low, medium, high, xhigh and max. A level the model does not declare is never sent: the choice rounds up to the closest declared level, takes the highest one when it is above them all, and sends nothing at all when the model's levels are unknown.
- A long recording is answered from the parts a question needs, and a question about the whole recording reads every part before answering. The answer says which of the two it did, so a partial read never reads as a complete one.
- A question, its answer and its citations survive a restart and a replaced transcript. An answer is only saved while the run that started it still holds it, so stopping, clearing or re-transcribing a recording cannot be overwritten by an older run.
- `docs/providers.md` and `spec/recording-chat.md` describe the behaviour, including the provider requests and the bounds one question works within.

### Changed

- The workspace states Rust 1.94.1 as its minimum, and the toolchain pin, the CI images, the container build and the documentation all name that same patch release. The container image is built by a fixed compiler now instead of whatever the floating `rust:1` tag points at.
- `tools/check/rust-version.sh` compares every place the Rust version is declared and fails on a difference. CI runs it, so a drift fails a pull request instead of a contributor's build.
- The development and contribution guides install and check the extension as well, and their commands no longer assume the shell stayed in the directory of a previous step.
- The security policy states that fixes go into the newest release, instead of listing version lines that were already out of date.
- One check, `Quality gate`, now covers the whole pull request suite: the server, the minimum Rust version, the web app, the extension, the Mac app, the long-recording pipeline, the contract tests and the dependency scans. A skipped or cancelled check fails it, so a check that never ran cannot read as a pass.
- The dependency scan covers the development dependencies of the web app, the extension and the contract tests, not only their production packages. The extension keeps all of its tooling in `devDependencies`, so an audit of production packages alone never looked at it.
- `vitest` in the extension is at the release that fixes the reported advisories, with `tinypool` pinned above the affected versions.
- The library search asks the server once for the whole library instead of fetching every transcribed recording's detail and matching in memory. `GET /api/recordings/search?q=` returns the ids whose name or newest transcript text matches; the transcript text itself is never returned, and nothing is indexed in plain text. The search box waits for a short pause in typing, and a request that is still running or that failed shows its own state rather than reading as "nothing matches".

### Fixed

- Saving a transcript and the work that follows it now commit together. `transcription.completed`, the automatic title and the automatic summary used to be called after the transcript was committed, so a process that stopped in between left a transcript with no event and no automatic summary, and a failed summary enqueue was only logged. A queue job that names the transcript is written in the same transaction, and a follow-up for a transcript that was since deleted or replaced ends without touching the newer text. A retried save does not queue the same follow-up twice. The guarantee is at least once: a provider call that answered but was not committed is made again.
- A worker that lost a long-transcription job can no longer write that job's chunk state. Marking a chunk as sending, storing its result and recording its failure now apply only while the job runs under the generation the worker claimed, so a response that arrives after a takeover cannot overwrite what the new run stored or is about to read. Chunk results stored before a takeover stay reusable.
- The library specification said the recordings page is rendered on the server. The server answers the path with the app shell and the page renders in the browser, as the pages specification says.
- The Mac app build reports a failed source download as a download, with retries and a deadline, instead of calling the missing file a checksum mismatch. A cached archive that no longer matches its pinned checksum is downloaded again.
- The contract suites stop the server and the fake services they started, including when a run ends early. A port held by a process the run did not start is reported instead of killed.

## [1.2.5] - 2026-10-20

### Security

- Sign-in, sign-up and password-reset limits are counted per connection address again. Without `RATE_LIMIT_TRUST_PROXY_HEADERS` the server used to have no client address at all and skipped the per-address checks, so an unauthenticated client could try passwords without limit. Forwarding headers are still ignored unless the setting is on, so a client cannot pick its own bucket.
- A server refuses webhook targets that use plain `http` or resolve to a private address, which stops an ordinary user from making the server reach machines on its own network. The Mac app keeps allowing local targets because it is single-user. The policy also refuses the private IPv4 address inside a NAT64 or 6to4 address, and the delivery no longer goes through an `HTTPS_PROXY` from the environment.
- A worker that lost a long-transcription job can no longer write its progress, phase, error or transcript over the run that replaced it. The retry counter is reset by an explicit retry, so it repeats; each claim now carries a generation that does not.

### Changed

- `WEBHOOKS_REQUIRE_PUBLIC_TARGETS` now defaults to `true` on a server and `false` in the Mac app, and an unset or empty value follows the default of the mode. A self-hosted server that delivers to a machine on its own network, such as a home automation tool at a `192.168` address, must set `WEBHOOKS_REQUIRE_PUBLIC_TARGETS=false`; the server logs a warning at startup naming how many stored targets the rule refuses. An invalid value now stops startup instead of failing webhook requests.
- The Compose file sets `RATE_LIMIT_TRUST_PROXY_HEADERS` to `true` by default, because it publishes the port on loopback only and expects a reverse proxy in front of it. Turn it off when the server is reached directly.
- The public API rate limit is counted per connection address instead of one shared bucket when the proxy setting is off.
- A release tag is checked before anything is built: the tagged commit must be on `main`, the four version files must match the tag, `CHANGELOG.md` must have a section for it, and the whole suite runs again on that commit. A tag pushed at an unreviewed commit no longer publishes downloads.
- The pull request checks now format-check the Rust code, lint and test the Mac app crate, and run the long-recording suite. They used to cover the server, the web app and the extension only.
- A security workflow runs `cargo-deny` and the npm audits, on lock-file changes, on `main`, and weekly.

### Added

- The long-recording pipeline is covered end to end over HTTP. A separate contract run drives a generated speech recording through ffmpeg, speech detection, chunk planning, several provider calls and the merge, and checks cancel, provider failures, a timeout, and a retry that keeps the chunks that already succeeded. A restart after a crash is covered too: the saved speech detection is reused and finished chunks are not sent again.
- `docs/performance.md` records how long the pipeline takes on a reference machine, what it uses in memory and disk, and how to measure the same numbers with `tools/bench/pipeline.sh`.

## [1.2.0] - 2026-10-19

### Added

- The interface speaks English, Simplified Chinese, Japanese and Korean. The language is chosen from the account menu and from the signed-out and public pages, is remembered, and follows the browser language until a choice is made. The Mac app's menu-bar item and its own dialogs follow the same choice.
- Every new interface string must be added in all four languages. The web build checks the catalogs, so a missing translation fails the build.

### Changed

- Auto export in the original format saves an Opus file as `.ogg`, the name of its container, without re-encoding it. A previous automatic export of the same recording is renamed from `.opus` to `.ogg` when it still matches the stored audio and still carries an automatic name.

## [1.1.2] - 2026-10-19

### Fixed

- A long recording sends the speaker settings the user chose, so speaker labels can be turned off and a speaker count can be passed to the provider. A diarizing model also stops labelling speakers when they are turned off.
- A cancel that arrives after the last chunk no longer stores a transcript. A cancelled job stays cancelled, and a run whose transcript was already saved keeps its result instead of being marked cancelled.
- A forced transcription run deletes the work folder of the job it replaces, and always starts the new run.
- A manual retry of a failed long recording gets its three attempts again instead of failing at once on the next transient error.
- The status of a long recording follows the same table in the documentation, so a run that has not recorded its outcome yet reads as running.

## [1.1.1] - 2026-10-18

### Fixed

- Audio downloads in the Mac app open the macOS save dialog and save the file. Selecting several recordings saves one zip file. Downloads no longer replace the window or leave the app unresponsive.
- Auto export renames a date-named file to the AI title only when the title came from the AI. Original, date and hand-edited titles keep the date name.
- Recording names in date mode use the plain date, and a later Plaud rename no longer replaces a date, generated or hand-edited title.
- Auto export writes the format chosen in settings. OGG output is an Ogg container with Opus audio, and the original format keeps the real file extension.
- Auto export only saves recordings that arrive while it is on, once each, and changing the format re-saves earlier exports in the new format.
- A Plaud metadata change updates the recording without downloading its audio again.
- An automatic summary appears in the recording as soon as it finishes, and a failed or empty run no longer leaves the recording marked as summarized.

### Added

- Recording names can fix date titles written by earlier versions, after a preview of each change.
- The summary status reports whether a run is queued, running, done or failed.

### Removed

- Full backup archives and scheduled backups, including the `/api/backup` routes and the backup settings. Existing archives and records are left in place.

## [1.1.0] - 2026-10-18

### Added

- Browser extension for Plaud sign-in, built and released with the app. Install it from a release zip and use it for Google, Apple and email sign-in.

### Changed

- The Plaud connect page downloads the browser extension zip from the latest release. The Plaud account settings link to the extension guide.
- Release pages list every download with a short description, and include a `SHA256SUMS.txt` file with the checksums of the Mac app, the browser extension, the installer and the compose file.

## [1.0.0] - 2026-10-18

Initial release.

### Added

- **Plaud sync.** Connect a Plaud account with a browser sign-in, an email code, or a pasted token. Recordings sync by hand or in the background, with a rate limit on manual syncs.
- **Library.** Upload audio files, a dashboard, recording list with search, collections, stars, and merging of recordings. Recording pages include audio playback with a waveform, keyboard shortcuts, and editable titles.
- **Transcription.** Presets for OpenAI, Google Gemini, ElevenLabs, Groq, Together AI, OpenRouter, SiliconFlow, OpenCode Go, LM Studio, Ollama, and any OpenAI-compatible service. Separate choices for transcription and summaries, with encrypted API keys.
- **In-browser transcription.** Transcribe a recording on your own device with a Whisper model, with no provider and no audio sent to a third party.
- **Long recordings.** An audio pipeline detects speech, splits long files into parts, transcribes them, and joins the transcripts. Files that exceed provider limits are compressed first.
- **Summaries and titles.** AI summaries with action items and key points, AI titles, and selectable summary styles and prompt presets.
- **Exports and backups.** Export recordings with transcripts, summaries, and audio. Create full backup archives, schedule backups, and auto export new recordings as MP3 or the original file (Mac app).
- **Notifications.** Email (SMTP) and Bark push notifications when new recordings sync.
- **Automation.** Personal API keys, a read-only public API under `/api/v1`, and signed webhook deliveries with a delivery log and redelivery.
- **Storage.** Audio on local disk or in any S3-compatible bucket.
- **Accounts and security.** Email and password accounts with password reset, sessions, sign-in rate limits, and field encryption at rest for titles, transcripts, summaries and tokens.
- **Self-hosting.** A single container image for linux/amd64 and linux/arm64, a Docker Compose file, a one-line installer, a health endpoint, and a single SQLite data volume.
- **Mac app.** A desktop app for Apple Silicon Macs that runs the server locally, with a menu bar item, launch at login, and a local data folder.

[Unreleased]: https://github.com/JeremyL691/OpenAudioHub/compare/v1.7.1...HEAD
[1.7.1]: https://github.com/JeremyL691/OpenAudioHub/compare/v1.7.0...v1.7.1
[1.7.0]: https://github.com/JeremyL691/OpenAudioHub/compare/v1.6.0...v1.7.0
[1.6.0]: https://github.com/JeremyL691/OpenAudioHub/compare/v1.5.0...v1.6.0
[1.5.0]: https://github.com/JeremyL691/OpenAudioHub/compare/v1.4.0...v1.5.0
[1.4.0]: https://github.com/JeremyL691/OpenAudioHub/compare/v1.3.2...v1.4.0
[1.3.2]: https://github.com/JeremyL691/OpenAudioHub/compare/v1.3.0...v1.3.2
[1.3.0]: https://github.com/JeremyL691/OpenAudioHub/compare/v1.2.5...v1.3.0
[1.2.5]: https://github.com/JeremyL691/OpenAudioHub/compare/v1.2.0...v1.2.5
[1.2.0]: https://github.com/JeremyL691/OpenAudioHub/releases/tag/v1.2.0
[1.1.2]: https://github.com/JeremyL691/OpenAudioHub/releases/tag/v1.1.2
[1.1.1]: https://github.com/JeremyL691/OpenAudioHub/releases/tag/v1.1.1
[1.1.0]: https://github.com/JeremyL691/OpenAudioHub/releases/tag/v1.1.0
