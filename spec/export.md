# Export

This file covers the quick export (`GET /api/export`) and the automatic export of new recordings on the desktop build.

Related files: [`recordings.md`](recordings.md) for uploads and deletes, [`settings.md`](settings.md) for the settings fields used here, [`errors.md`](errors.md) for the error envelope.

## Shared rules

- Every endpoint here needs a signed-in session. Without one the response is `401` with code `AUTH_SESSION_MISSING`.
- Only the signed-in user's own recordings are visible. Another user's recording is treated as missing.
- Deleted recordings (soft-deleted, `deletedAt` set) are never exported.
- Export content is plaintext. Summaries, transcripts, and filenames are decrypted before they are written, as the user's own data.
- Dates in file names use UTC.

## Export formats

### GET /api/export
Auth: session
Request: query `format` (optional). One of `json`, `txt`, `srt`, `vtt`.
- If `format` is missing or empty, the user's saved `defaultExportFormat` setting is used. If that saved value is not one of the four formats, `json` is used. A new account defaults to `json`.
- An explicit `format` always wins over the saved default.
- Any other value returns `400`.

Response: status `200`, body is the export text, headers:
- `Content-Type`: `application/json` (json), `text/plain` (txt, srt), `text/vtt` (vtt).
- `Content-Disposition: attachment; filename="recordings-YYYY-MM-DD.<ext>"`, where the date is the UTC date of the request.

JSON body: an array, one object per recording, pretty-printed with a 2-space indent. The newest recording comes first.
```json
[
  {
    "id": "rec_123",
    "filename": "Team sync",
    "duration": 3000,
    "startTime": "2026-10-16T08:00:00.000Z",
    "filesize": 48213,
    "transcription": "Hello everyone ...",
    "summary": {
      "summary": "Short summary",
      "actionItems": ["Send notes"],
      "keyPoints": ["Budget approved"]
    }
  }
]
```
- `transcription` is the transcript text, or `null` if there is none.
- `summary` is `null` if there is no AI summary. Otherwise it has `summary`, `actionItems`, and `keyPoints`.
- `duration` is in milliseconds. `filesize` is in bytes.

The `txt`, `srt` and `vtt` bodies list recordings oldest first.

Plain-text body (`txt`): for each recording, a block:
```
<filename>
<startTime as ISO-8601 UTC>
<transcript text, or "No transcription">

---

```
Blocks are concatenated with nothing between them beyond the trailing blank lines shown.

SRT body (`srt`): numbered cues, one per recording that has a transcript. Recordings without a transcript are skipped. Cue times are the recording start, and start plus `duration`, written as `HH:MM:SS,mmm` in UTC. With no transcripts the body is empty.

VTT body (`vtt`): starts with `WEBVTT` and a blank line, then one cue per recording with a transcript, times written as `HH:MM:SS.mmm`. With no transcripts the body is exactly `WEBVTT` followed by a blank line.

Errors:
- `400` `INVALID_INPUT`, `details: { field: "format" }`: unknown format.
- `401` `AUTH_SESSION_MISSING`: no session.

Side effects: none.

## Auto export of recordings (desktop build only)

Auto export runs only in the desktop build, and only while the app is running. Settings are in [`settings.md`](settings.md): `autoExport`, `autoExportFolder`, `autoExportFormat`, and `autoExportTitleMode`.

- Which recordings qualify is decided when a recording is first added: the row is marked eligible only when auto export is on and a folder is set at that moment. Recordings that existed before it was switched on are never exported, and switching it off and on again does not mark them.
- Each eligible recording is written into the folder once. The stored export path (`recordings.auto_export_path`, encrypted at rest) is the marker.
- Format: `mp3` (transcoded), `ogg` (Ogg container with Opus audio), or `original` (the stored audio file as is, keeping its real extension). An existing MP3 or Ogg/Opus file is copied without re-encoding when it already is the chosen format; a conversion failure leaves no file.
- An Opus file is an Ogg container, so `original` saves a stored `.opus` file with the `.ogg` extension. The bytes are copied unchanged; only the name uses the container's extension. Other stored formats keep their own extension, and a stored file without an extension is saved as `.mp3`.
- Name: `original` (the recording's filename), `date` (`YYYY-MM-DD`, the recording's start in local time), or `ai` (starts as the date name and is renamed to the AI title once one exists).
- The AI rename happens only when the title's source is `ai`. A title kept from Plaud or the upload, a date title, and a manually edited title keep the date name.
- Names: control characters are dropped, `/ \ : * ? " < > |` become `-`, whitespace runs collapse to one space, the result is trimmed and capped at 200 characters, and reserved Windows names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`-`COM9`, `LPT1`-`LPT9`) get a `_` prefix. If nothing is left, the recording id is used. A title already ending in the export extension loses it first, so a name never reads `x.mp3.mp3`.
- Name clashes never overwrite: `name.mp3`, `name (2).mp3`, and so on. Target selection avoids existing files, iCloud eviction placeholders (`.<name>.icloud`), and paths claimed across `recordings` (`auto_export_path`, `auto_export_target`, and `local_folder` audio paths) and `zip_imports` (`export_path`). If querying or decrypting claimed paths fails, destructive moves and deletes abort rather than proceeding with an incomplete claim set.
- Audio transcoding is staged in an app-local temporary folder outside the export folder, then streamed into a short-lived temporary file while computing the SHA-256 of the written bytes before atomic non-overwriting publish (retrying with incremented collision suffixes if another file arrives concurrently). The folder lock is held only across final identity verification, publish, and database commit. On macOS, any `UF_HIDDEN` file flag is cleared via `fchflags` on an `O_NOFOLLOW`-verified regular file descriptor.
- A pre-existing file at `recordings.auto_export_target` is adopted on retry only when an `O_NOFOLLOW` regular-file check proves its bytes match the recording's audio and no other row claims it. Changing the export folder or format clears pending targets and retry timers for that user only.
- A failed write is retried with exponential backoff (30 seconds, 2 minutes, 10 minutes, then hourly) rather than permanently abandoned. Pending scans use `(created_at, id)` keyset pagination skipping rows currently in cooldown so repeated failures cannot starve later recordings, and expired or deleted-recording backoff entries are pruned automatically.
- Before any re-export deletion, format replacement, or AI title rename touches an existing export path, the server proves that the path is a regular file (`O_NOFOLLOW`), exclusively owned by this recording across `recordings` and `zip_imports`, and byte-identical to its recorded SHA-256 or stored source audio. Otherwise the existing file stays untouched and any new export is written to a fresh non-clashing filename.
- With the `original` format, an automatic export of an Opus file that a previous version saved as `.opus` is renamed to `.ogg` without rewriting the audio. Only a file still at the recorded path, still under the automatic name, exclusively owned, and byte-identical to the stored audio is removed after the `.ogg` copy is published. A file the user changed, renamed, or shared with another record stays untouched. When the `.ogg` name is taken, the file is written as `name (2).ogg` and no existing file is overwritten. A failed pass keeps the old file for the next one.
- A recording whose file the user moved or deleted stays marked as exported; it is not written again. When `localStorageFolder` shares the same directory as `autoExportFolder`, deleted Plaud exports and duplicates matching an active Plaud recording's MD5 and size are not re-imported as new local-folder recordings.

Test coverage: unit tests in `crates/oah/src/export/auto.rs`. The contract tests do not cover auto export; the folder behavior needs the desktop build and a writable local folder.

## ZIP archive audio auto-merge and export (desktop build only)

ZIP archive auto-merge runs in the desktop build when `zipAutoMerge` is `true` and `zipWatchFolder` names a writable folder, or on demand via `POST /api/zip/merge`. Settings are in [`settings.md`](settings.md): `zipAutoMerge`, `zipWatchFolder`, `zipExportFolder`, `zipTitleMode`, and `zipDeleteAfterMerge`.

- The worker scans `zipWatchFolder` (top level) for `.zip` files whose size and modification time have been stable across two checks (at least 1.5 seconds old).
- Each `.zip` is hashed with SHA-256 and checked against `zip_imports` (`UNIQUE(user_id, zip_sha256)`). Already imported archives are skipped during background auto-merge passes.
- Audio entries (`.m4a`, `.mp3`, `.wav`, `.aac`, `.ogg`, `.opus`, `.flac`, `.webm`) are extracted, ignoring `__MACOSX/` and hidden files. Empty or unreadable audio entries are skipped when the archive holds at least one readable segment; an archive fails only when no readable audio segments remain.
- If an `.m4a` or `.mp4` segment was interrupted before its `moov` index was written, the worker reconstructs the container header from the raw `mdat` audio stream before merging.
- Segments are sorted strictly in true recording chronological order using:
  1. the earliest UTC start timestamp per file from `Export-notes.txt` when present;
  2. the UTC start and end timestamps parsed from the filename (`<Prefix>_YYYY-MM-DD_HH-MM-SS_to_[YYYY-MM-DD_]HH-MM-SS[_UTC±HHMM]` or `YYYY-MM-DD[_T ]HH[-:]MM[-:]SS` / `YYYYMMDD[_-]HHMMSS`);
  3. the audio container's `creation_time` metadata tag via `ffprobe`;
  4. the ZIP entry's `last_modified` timestamp when it is not the default DOS epoch (`1980-01-01 00:00:00`);
  5. natural numeric filename order.
- Segments are merged into a single `.m4a` file (`ffmpeg -f concat` stream copy with `-movflags +faststart`, falling back to AAC re-encoding when segments differ in stream parameters).
- The merged audio is stored in the user's OpenAudioHub library (`device_sn = "local"`, `plaud_file_id = "zip-<sha256>"`) and also written atomically to `zipExportFolder` (or `zipWatchFolder` when `zipExportFolder` is `null`). When the target export folder is the user's `localStorageFolder`, the merged `.m4a` file in that folder backs the Library recording directly (`storage_type = "local_folder"`) instead of storing a second copy, and AI title renames update both the exported file and the recording's storage path.
- Naming (`zipTitleMode`):
  - `original`: derived from the chronological span of the segments (`YYYY-MM-DD_HH-MM-SS_to_HH-MM-SS` on one day, or `YYYY-MM-DD_HH-MM-SS_to_YYYY-MM-DD_HH-MM-SS` across days), or the `.zip` stem when filenames carry no timestamp span.
  - `date`: the earliest segment's recording date in local time (`YYYY-MM-DD`).
  - `ai`: starts with the recording date (`YYYY-MM-DD.m4a`) and renames both the library recording and the exported `.m4a` file once transcription and AI title generation complete.
- When `zipDeleteAfterMerge` is `true`, the source `.zip` file is removed only after both the library recording and the exported `.m4a` file are committed.
- `POST /api/zip/merge` (session auth, desktop build only) scans `zipWatchFolder` for `.zip` archives. Request JSON body (optional): `{ "duplicateAction": "ask" | "skip" | "replace" | "keep_both", "onlyFiles": ["archive.zip"] }`. When `duplicateAction` is `"ask"` (default), unmerged archives are merged at once and already merged archives are returned in `alreadyMerged` without re-merging so the UI can ask whether to replace (`"replace"`), merge and keep both (`"keep_both"`), or skip (`"skip"`). In `"replace"` mode, the new archive is extracted, merged, staged, and validated before switching database rows inside a single transaction; old storage and export files are reclaimed only after `COMMIT` succeeds and only when exclusive ownership and file identity are verified, so any failure preserves the previous recording, transcripts, summaries, and files intact. Response `200`: `{ "merged": <count>, "skipped": <count>, "alreadyMerged": [...], "errors": [...] }`.

## Removed backup routes

The former full backup archives (`/api/backup`, its job routes and downloads) and scheduled backups are gone; those addresses answer `404`. Existing archive files and `export_jobs` rows are left untouched, and the retired `backupFrequency` and `backupFolder` settings are ignored.

## Errors

| HTTP | Code | When |
|---|---|---|
| 400 | `INVALID_INPUT` (`field: "format"`) | Unknown export format. |
| 401 | `AUTH_SESSION_MISSING` | No session. |
