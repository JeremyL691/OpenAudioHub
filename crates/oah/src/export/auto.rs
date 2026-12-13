//! Desktop-only auto export of new recordings and its 30 second check.
//! Rules are in spec/export.md.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use serde_json::{Map, Value};

use crate::AppState;
use crate::db::now_ms;
use crate::error::ApiResult;
use crate::ids;
use crate::routes::recordings::media;
use crate::routes::settings::effective;

const TICK: Duration = Duration::from_secs(30);
/// Exponential backoff schedule in seconds for transient auto-export failures:
/// 30s -> 2m -> 10m -> 1h (capped).
const BACKOFF_SECS: [u64; 4] = [30, 120, 600, 3600];

type BackoffKey = (PathBuf, String, String);

/// Per-recording next retry timestamp (epoch ms), keyed by `(storage_root, user_id, recording_id)`.
static RETRY_AFTER: LazyLock<Mutex<HashMap<BackoffKey, i64>>> = LazyLock::new(Default::default);

#[derive(sqlx::FromRow)]
struct ExportedRow {
    id: String,
    start_time: i64,
    auto_export_path: String,
    auto_export_sha256: Option<String>,
    filename: String,
    title_source: String,
    storage_type: String,
    storage_path: String,
}

#[cfg(test)]
type BeforeReexportStageHook = Box<dyn FnOnce(&Path) + Send>;

#[cfg(test)]
static BEFORE_REEXPORT_STAGE_HOOK: LazyLock<Mutex<HashMap<PathBuf, BeforeReexportStageHook>>> =
    LazyLock::new(Default::default);

/// Filesystem identity of a regular file, used to detect hardlinks and path aliasing across
/// rows even if the file's contents are modified in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct FileIdentity {
    #[cfg(unix)]
    pub(crate) dev: u64,
    #[cfg(unix)]
    pub(crate) ino: u64,
    #[cfg(not(unix))]
    pub(crate) len: u64,
    #[cfg(not(unix))]
    pub(crate) modified: Option<std::time::SystemTime>,
}

/// Stable metadata proof of a verified regular file, combining inode identity with byte length
/// and high-precision modification/status timestamps so in-place edits after verification are
/// detected before any destructive overwrite or unlink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileSnapshot {
    pub(crate) identity: FileIdentity,
    pub(crate) len: u64,
    #[cfg(unix)]
    pub(crate) mtime_sec: i64,
    #[cfg(unix)]
    pub(crate) mtime_nsec: i64,
    #[cfg(unix)]
    pub(crate) ctime_sec: i64,
    #[cfg(unix)]
    pub(crate) ctime_nsec: i64,
    #[cfg(not(unix))]
    pub(crate) modified: Option<std::time::SystemTime>,
}

/// Normalized target keys and live regular-file identities claimed by other rows across
/// `recordings` (`auto_export_path`, `auto_export_target`, local audio paths) and `zip_imports`.
#[derive(Default)]
pub(crate) struct ClaimedPaths {
    pub(crate) keys: HashSet<String>,
    pub(crate) identities: HashSet<FileIdentity>,
}

impl ClaimedPaths {
    fn insert_path(&mut self, path: &Path) {
        self.keys.insert(canonical_target_key(path));
        if let Some(id) = file_identity_nofollow(path) {
            self.identities.insert(id);
        }
    }

    pub(crate) fn contains_identity(&self, path: &Path, id: FileIdentity) -> bool {
        self.keys.contains(&canonical_target_key(path)) || self.identities.contains(&id)
    }
}

/// Removes a local staging file on drop unless disarmed.
struct LocalTempGuard(Option<PathBuf>);

impl LocalTempGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn path(&self) -> &Path {
        self.0.as_deref().expect("local temp used after disarm")
    }
}

impl Drop for LocalTempGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

enum StagedLocal {
    Direct(PathBuf),
    Temp(LocalTempGuard),
}

impl StagedLocal {
    fn path(&self) -> &Path {
        match self {
            Self::Direct(p) => p.as_path(),
            Self::Temp(t) => t.path(),
        }
    }
}

fn backoff_duration(attempts: i64) -> Duration {
    let idx = attempts
        .saturating_sub(1)
        .clamp(0, (BACKOFF_SECS.len() - 1) as i64) as usize;
    Duration::from_secs(BACKOFF_SECS[idx])
}

fn is_in_backoff(state: &AppState, user_id: &str, id: &str, now: i64) -> bool {
    let map = RETRY_AFTER.lock().unwrap_or_else(|e| e.into_inner());
    map.get(&(
        state.config.storage_root.clone(),
        user_id.to_owned(),
        id.to_owned(),
    ))
    .is_some_and(|&until| now < until)
}

fn schedule_backoff(state: &AppState, user_id: &str, id: &str, attempts: i64, now: i64) -> u64 {
    let delay = backoff_duration(attempts);
    let until = now.saturating_add(delay.as_millis() as i64);
    RETRY_AFTER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            (
                state.config.storage_root.clone(),
                user_id.to_owned(),
                id.to_owned(),
            ),
            until,
        );
    delay.as_secs()
}

fn clear_backoff(state: &AppState, user_id: &str, id: &str) {
    RETRY_AFTER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&(
            state.config.storage_root.clone(),
            user_id.to_owned(),
            id.to_owned(),
        ));
}

fn clear_user_backoffs(state: &AppState, user_id: &str) {
    let root = &state.config.storage_root;
    RETRY_AFTER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(r, u, _), _| !(r == root && u == user_id));
}

/// Drops expired cooldown entries and entries for deleted recordings belonging to `user_id`.
async fn prune_user_backoffs(state: &AppState, user_id: &str, now: i64) {
    let root = state.config.storage_root.clone();
    let candidate_ids: Vec<String> = {
        let mut map = RETRY_AFTER.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|(r, u, _), until| !(r == &root && u == user_id && *until <= now));
        map.keys()
            .filter(|(r, u, _)| r == &root && u == user_id)
            .map(|(_, _, id)| id.clone())
            .collect()
    };
    if candidate_ids.is_empty() {
        return;
    }
    let Ok(live_ids) = sqlx::query_scalar::<_, String>(
        "SELECT id FROM recordings WHERE user_id = ? AND deleted_at IS NULL",
    )
    .bind(user_id)
    .fetch_all(&state.db)
    .await
    else {
        return;
    };
    let live: HashSet<String> = live_ids.into_iter().collect();
    RETRY_AFTER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(r, u, id), _| !(r == &root && u == user_id && !live.contains(id)));
}

fn file_snapshot_from_meta(meta: &std::fs::Metadata) -> FileSnapshot {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        FileSnapshot {
            identity: FileIdentity {
                dev: meta.dev(),
                ino: meta.ino(),
            },
            len: meta.len(),
            mtime_sec: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime_sec: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }
    #[cfg(not(unix))]
    {
        let modified = meta.modified().ok();
        FileSnapshot {
            identity: FileIdentity {
                len: meta.len(),
                modified,
            },
            len: meta.len(),
            modified,
        }
    }
}

/// Reads the current metadata snapshot of an already-opened regular file descriptor.
pub(crate) fn file_snapshot_fd(file: &std::fs::File) -> std::io::Result<FileSnapshot> {
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file_snapshot_from_meta(&meta))
}

/// Opens `path` read-only without following symlinks or blocking on FIFOs, verifying that the
/// opened descriptor refers to a regular file and returning its metadata snapshot.
pub(crate) fn open_regular_nofollow(path: &Path) -> std::io::Result<(std::fs::File, FileSnapshot)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let snap = file_snapshot_fd(&file)?;
        Ok((file, snap))
    }
    #[cfg(not(unix))]
    {
        let sym = std::fs::symlink_metadata(path)?;
        if sym.file_type().is_symlink() || !sym.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        let file = std::fs::File::open(path)?;
        let snap = file_snapshot_fd(&file)?;
        Ok((file, snap))
    }
}

/// Returns the filesystem identity of a regular file at `path` without following symlinks.
pub(crate) fn file_identity_nofollow(path: &Path) -> Option<FileIdentity> {
    open_regular_nofollow(path)
        .ok()
        .map(|(_, snap)| snap.identity)
}

/// Returns the metadata snapshot of a regular file at `path` without following symlinks.
pub(crate) fn file_snapshot_nofollow(path: &Path) -> Option<FileSnapshot> {
    open_regular_nofollow(path).ok().map(|(_, snap)| snap)
}

/// True when the open regular file descriptor and the current directory entry at `path` both still
/// match `expected` (same inode/identity, byte length, and high-precision `mtime`/`ctime`).
pub(crate) fn verified_file_unchanged(
    path: &Path,
    open_file: &std::fs::File,
    expected: FileSnapshot,
) -> bool {
    file_snapshot_fd(open_file).ok() == Some(expected)
        && file_snapshot_nofollow(path) == Some(expected)
}

/// True when two paths resolve to the same target key or to the same underlying regular file.
pub(crate) fn same_file_identity_or_key(a: &Path, b: &Path) -> bool {
    if canonical_target_key(a) == canonical_target_key(b) {
        return true;
    }
    matches!(
        (file_identity_nofollow(a), file_identity_nofollow(b)),
        (Some(ia), Some(ib)) if ia == ib
    )
}

/// Clears macOS `UF_HIDDEN` (`0x8000`) on an already-opened regular file descriptor without
/// following symlinks.
pub(crate) fn clear_hidden_flag_fd(file: &std::fs::File) {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;

        let fd = file.as_raw_fd();
        // SAFETY: `fd` is an open file descriptor owned by `file` and `st` is initialized by `fstat`.
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(fd, &mut st) == 0
                && (st.st_mode & libc::S_IFMT) == libc::S_IFREG
                && (st.st_flags & libc::UF_HIDDEN) != 0
            {
                let _ = libc::fchflags(fd, st.st_flags & !libc::UF_HIDDEN);
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = file;
    }
}

/// Clears macOS `UF_HIDDEN` (`0x8000`) when set on a regular file at `path` without following
/// symlinks.
pub(crate) fn clear_hidden_flag(path: &Path) {
    if let Ok((file, _)) = open_regular_nofollow(path) {
        clear_hidden_flag_fd(&file);
    }
}

/// Computes the lowercase hex SHA-256 of an already-opened file from offset 0.
pub(crate) fn hash_open_file(file: &mut std::fs::File) -> std::io::Result<String> {
    use sha2::Digest;
    use std::io::{Read, Seek, SeekFrom};

    file.seek(SeekFrom::Start(0))?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Compares bytes of an already-opened file against a regular file at `reference`.
pub(crate) fn same_bytes_open_file(file: &mut std::fs::File, reference: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};

    let Ok(ma) = file.metadata() else {
        return false;
    };
    let Ok((mut fb, _)) = open_regular_nofollow(reference) else {
        return false;
    };
    let Ok(mb) = fb.metadata() else {
        return false;
    };
    if ma.len() != mb.len() || file.seek(SeekFrom::Start(0)).is_err() {
        return false;
    }
    let mut ba = vec![0u8; 64 * 1024];
    let mut bb = vec![0u8; 64 * 1024];
    loop {
        let Ok(na) = file.read(&mut ba) else {
            return false;
        };
        let Ok(nb) = fb.read(&mut bb) else {
            return false;
        };
        if na != nb || ba[..na] != bb[..nb] {
            return false;
        }
        if na == 0 {
            return true;
        }
    }
}

/// Copies `src` to `dst` in 64 KiB chunks while streaming a SHA-256 digest of the written bytes.
/// Removes `dst` if writing or flushing fails.
pub(crate) async fn copy_and_sha256(src: &Path, dst: &Path) -> std::io::Result<String> {
    let src = src.to_path_buf();
    let dst = dst.to_path_buf();
    tokio::task::spawn_blocking(move || {
        use sha2::Digest;
        use std::io::{Read, Write};

        let (mut reader, _) = open_regular_nofollow(&src)?;
        let mut writer = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dst)?;
        let mut hasher = sha2::Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        let res: std::io::Result<()> = (|| {
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                writer.write_all(&buf[..n])?;
                hasher.update(&buf[..n]);
            }
            writer.flush()?;
            Ok(())
        })();
        if let Err(e) = res {
            drop(writer);
            let _ = std::fs::remove_file(&dst);
            return Err(e);
        }
        Ok(hex::encode(hasher.finalize()))
    })
    .await
    .map_err(|e| std::io::Error::other(e.to_string()))?
}

/// Atomically publishes `tmp` to `dest` without overwriting any existing file or symlink at `dest`.
/// Returns `ErrorKind::AlreadyExists` if `dest` already exists.
pub(crate) async fn publish_no_overwrite(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    let tmp = tmp.to_path_buf();
    let dest = dest.to_path_buf();
    tokio::task::spawn_blocking(move || publish_no_overwrite_blocking(&tmp, &dest))
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))?
}

fn publish_no_overwrite_blocking(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let c_src = CString::new(tmp.as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL byte in source path")
        })?;
        let c_dst = CString::new(dest.as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL byte in dest path")
        })?;
        // SAFETY: `c_src` and `c_dst` are valid NUL-terminated paths.
        let rc = unsafe {
            libc::renameatx_np(
                libc::AT_FDCWD,
                c_src.as_ptr(),
                libc::AT_FDCWD,
                c_dst.as_ptr(),
                libc::RENAME_EXCL,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if !matches!(err.raw_os_error(), Some(libc::ENOTSUP | libc::ENOSYS)) {
            return Err(err);
        }
    }
    match std::fs::hard_link(tmp, dest) {
        Ok(()) => {
            let _ = std::fs::remove_file(tmp);
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Restores a rollback backup to `dest` without overwriting any concurrent arrival at `dest`.
/// If `dest` is already occupied or exclusive publish is unsupported, `backup` is left on disk
/// so neither file is lost and the error is returned to the caller.
pub(crate) async fn restore_backup_no_overwrite(backup: &Path, dest: &Path) -> std::io::Result<()> {
    publish_no_overwrite(backup, dest).await
}

/// Publishes `tmp` to a non-clashing destination in `folder` without overwriting any concurrent
/// arrival or iCloud placeholder, retrying with incremented clash suffixes on `AlreadyExists`.
pub(crate) async fn publish_unique_no_overwrite(
    tmp: &Path,
    folder: &Path,
    stem: &str,
    ext: &str,
    preferred: Option<&Path>,
    reserved: &HashSet<String>,
) -> std::io::Result<PathBuf> {
    let mut avoid = reserved.clone();
    let empty = HashSet::new();
    for attempt in 0..128usize {
        let candidate = if attempt == 0
            && let Some(pref) = preferred
            && !avoid.contains(&canonical_target_key(pref))
            && !path_exists_or_icloud(pref).await
        {
            pref.to_path_buf()
        } else {
            unique_path_avoiding(folder, stem, ext, &avoid, &empty).await
        };
        match publish_no_overwrite(tmp, &candidate).await {
            Ok(()) => {
                clear_hidden_flag(&candidate);
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                avoid.insert(canonical_target_key(&candidate));
            }
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate a unique export filename",
    ))
}

/// Returns a stable comparison key for a target export path, canonicalizing its parent directory
/// even before the file exists on disk.
pub(crate) fn canonical_target_key(path: &Path) -> String {
    let normalized = match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => std::fs::canonicalize(parent)
            .map(|p| p.join(name))
            .unwrap_or_else(|_| path.to_path_buf()),
        _ => std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()),
    };
    let s = normalized.to_string_lossy().into_owned();
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        s.to_lowercase()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        s
    }
}

/// True when an iCloud eviction placeholder (`.<filename>.icloud`) exists beside `path`.
pub(crate) async fn icloud_placeholder_exists(path: &Path) -> bool {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return false;
    };
    let placeholder = parent.join(format!(".{name}.icloud"));
    tokio::fs::symlink_metadata(&placeholder).await.is_ok()
}

/// True when `path` exists on disk (including broken symlinks) or has an iCloud eviction stub.
pub(crate) async fn path_exists_or_icloud(path: &Path) -> bool {
    tokio::fs::symlink_metadata(path).await.is_ok() || icloud_placeholder_exists(path).await
}

/// Collects all paths and live file identities claimed by other rows across `recordings`
/// (`auto_export_path`, `auto_export_target`, and local audio paths) and `zip_imports`
/// (`export_path`). Fails closed on any database or decryption error so destructive moves/deletes
/// never proceed with an incomplete claim set.
pub(crate) async fn claimed_paths_except_in(
    conn: &mut sqlx::SqliteConnection,
    state: &AppState,
    user_id: &str,
    excluded_recording_ids: &HashSet<&str>,
    excluded_zip_sha: Option<&str>,
) -> Result<ClaimedPaths, String> {
    #[derive(sqlx::FromRow)]
    struct RecClaimRow {
        id: String,
        storage_type: String,
        storage_path: String,
        auto_export_path: Option<String>,
        auto_export_target: Option<String>,
    }

    let rows: Vec<RecClaimRow> = sqlx::query_as(
        "SELECT id, storage_type, storage_path, auto_export_path, auto_export_target \
         FROM recordings WHERE user_id = ? AND deleted_at IS NULL",
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| format!("failed to query claimed recording paths: {e}"))?;

    let zip_rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT zip_sha256, export_path FROM zip_imports \
         WHERE user_id = ? AND export_path IS NOT NULL",
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await
    .map_err(|e| format!("failed to query claimed zip export paths: {e}"))?;

    let mut out = ClaimedPaths::default();
    for row in rows {
        if excluded_recording_ids.contains(row.id.as_str()) {
            continue;
        }
        if row.storage_type == "local_folder" && !row.storage_path.trim().is_empty() {
            out.insert_path(Path::new(&row.storage_path));
        }
        if let Ok(Some(local)) = state
            .storage
            .local_path(&row.storage_type, &row.storage_path)
        {
            out.insert_path(&local);
        }
        for enc in [row.auto_export_path, row.auto_export_target]
            .into_iter()
            .flatten()
        {
            let plain = state
                .config
                .field_key
                .decrypt(&enc)
                .map_err(|e| format!("failed to decrypt claimed export path: {e}"))?;
            if !plain.trim().is_empty() {
                out.insert_path(Path::new(&plain));
            }
        }
    }

    for (zip_sha, enc) in zip_rows {
        if excluded_zip_sha == Some(zip_sha.as_str()) {
            continue;
        }
        let plain = state
            .config
            .field_key
            .decrypt(&enc)
            .map_err(|e| format!("failed to decrypt claimed zip export path: {e}"))?;
        if !plain.trim().is_empty() {
            out.insert_path(Path::new(&plain));
        }
    }

    Ok(out)
}

/// Pool wrapper around `claimed_paths_except_in`.
pub(crate) async fn claimed_paths_except(
    pool: &sqlx::SqlitePool,
    state: &AppState,
    user_id: &str,
    excluded_recording_ids: &HashSet<&str>,
    excluded_zip_sha: Option<&str>,
) -> Result<ClaimedPaths, String> {
    let mut conn = pool
        .acquire()
        .await
        .map_err(|e| format!("failed to acquire db connection for path claims: {e}"))?;
    claimed_paths_except_in(
        &mut conn,
        state,
        user_id,
        excluded_recording_ids,
        excluded_zip_sha,
    )
    .await
}

/// Picks `stem.ext`, or `stem (2).ext` and so on, avoiding existing files, iCloud eviction
/// placeholders, and paths reserved by other recordings. Paths in `reclaimable` are eligible for
/// atomic replacement.
pub(crate) async fn unique_path_avoiding(
    folder: &Path,
    stem: &str,
    ext: &str,
    reserved: &HashSet<String>,
    reclaimable: &HashSet<String>,
) -> PathBuf {
    let mut n = 1usize;
    loop {
        let name = if n == 1 {
            format!("{stem}.{ext}")
        } else {
            format!("{stem} ({n}).{ext}")
        };
        let path = folder.join(name);
        let key = canonical_target_key(&path);
        if reclaimable.contains(&key) {
            return path;
        }
        if !reserved.contains(&key) && !path_exists_or_icloud(&path).await {
            return path;
        }
        n += 1;
    }
}

/// Ensures and returns the app-local temporary staging directory outside any synced export folder.
pub(crate) async fn local_temp_dir(state: &AppState) -> std::io::Result<PathBuf> {
    let dir = state.config.storage_root.join(".export-tmp");
    tokio::fs::create_dir_all(&dir).await?;
    Ok(dir)
}

/// Strips a trailing ` (N)` collision suffix (for ASCII digits `N`) when present.
pub(crate) fn strip_clash_number_suffix(stem: &str) -> &str {
    let Some(without_paren) = stem.strip_suffix(')') else {
        return stem;
    };
    let Some((base, num)) = without_paren.rsplit_once(" (") else {
        return stem;
    };
    if !base.is_empty() && !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
        base
    } else {
        stem
    }
}

/// Starts the auto export check. Other builds have nothing to do.
pub(crate) fn spawn(state: &AppState) {
    if state.config.desktop.is_none() {
        return;
    }
    let state = state.clone();
    tokio::spawn(async move {
        loop {
            if let Err(e) = auto_export(&state).await {
                tracing::warn!(error = %e.message, "auto export check failed");
            }
            tokio::time::sleep(TICK).await;
        }
    });
}

/// The export format a user's settings ask for, or `mp3` when the value is not one of them.
fn format_of(settings: &Map<String, Value>) -> &'static str {
    match settings.get("autoExportFormat").and_then(Value::as_str) {
        Some("ogg") => "ogg",
        Some("original") => "original",
        _ => "mp3",
    }
}

/// Whether a recording added right now should be auto exported. Read when a row is first added,
/// so a recording that arrives while auto export is on is exported once, and one that arrived
/// before it was on is never exported.
pub(crate) async fn auto_export_eligible(state: &AppState, user_id: &str) -> bool {
    if state.config.desktop.is_none() {
        return false;
    }
    let settings = match effective(state, user_id).await {
        Ok(settings) => settings,
        Err(_) => return false,
    };
    settings.get("autoExport") == Some(&Value::Bool(true))
        && settings
            .get("autoExportFolder")
            .and_then(Value::as_str)
            .is_some_and(|folder| !folder.is_empty())
}

/// The extension a recording is exported with, for a given format.
///
/// An Opus file is an Ogg container, so `original` saves it with the `.ogg` extension the user
/// expects while the bytes stay untouched.
fn export_ext(format: &str, stored_ext: &str) -> String {
    match format {
        "original" if stored_ext == "opus" => "ogg".to_owned(),
        "original" if !stored_ext.is_empty() => stored_ext.to_owned(),
        "original" => "mp3".to_owned(),
        "ogg" => "ogg".to_owned(),
        _ => "mp3".to_owned(),
    }
}

/// Whether a stored file already is what the format asks for, so a copy is enough.
fn matches_format(format: &str, stored_ext: &str) -> bool {
    match format {
        "original" => true,
        "ogg" => matches!(stored_ext, "ogg" | "opus"),
        _ => stored_ext == "mp3",
    }
}

/// Stages audio in the local non-synced directory (or returns the local storage file directly on a
/// lossless copy).
async fn stage_audio_locally(
    state: &AppState,
    format: &str,
    storage_type: &str,
    storage_path: &str,
    stored_ext: &str,
) -> Option<StagedLocal> {
    if matches_format(format, stored_ext)
        && let Ok(Some(local_src)) = state.storage.local_path(storage_type, storage_path)
        && open_regular_nofollow(&local_src).is_ok()
    {
        return Some(StagedLocal::Direct(local_src));
    }

    let tmp_dir = local_temp_dir(state).await.ok()?;
    let tmp = LocalTempGuard::new(tmp_dir.join(format!("export-{}.partial", ids::new_id())));
    let ok = if matches_format(format, stored_ext) {
        state
            .storage
            .get_file(storage_type, storage_path, tmp.path())
            .await
            .is_ok()
    } else if let Ok(source) = state.storage.materialize(storage_type, storage_path).await {
        match format {
            "ogg" => media::to_ogg_opus(&state.config.ffmpeg, source.path(), tmp.path()).await,
            _ => media::to_mp3(&state.config.ffmpeg, source.path(), tmp.path()).await,
        }
    } else {
        false
    };
    if !ok {
        return None;
    }
    Some(StagedLocal::Temp(tmp))
}

/// Verifies outside the folder lock that `path` is a regular file (without following symlinks)
/// whose bytes match either the recorded `expected_sha256` or the recording's stored source audio.
/// Keeps the opened file handle alive so its identity cannot be recycled before the lock check.
async fn verify_owned_export_file(
    state: &AppState,
    path: &Path,
    expected_sha256: Option<&str>,
    storage_type: &str,
    storage_path: &str,
) -> Option<(std::fs::File, FileSnapshot)> {
    let path_owned = path.to_path_buf();
    let expected = expected_sha256
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(expected_sha) = expected {
        return tokio::task::spawn_blocking(move || {
            let (mut file, before) = open_regular_nofollow(&path_owned).ok()?;
            let actual = hash_open_file(&mut file).ok()?;
            let stable = file_snapshot_fd(&file).ok()? == before;
            (actual == expected_sha && stable).then_some((file, before))
        })
        .await
        .ok()
        .flatten();
    }

    let source = state
        .storage
        .materialize(storage_type, storage_path)
        .await
        .ok()?;
    let source_path = source.path().to_path_buf();
    let verified = tokio::task::spawn_blocking(move || {
        let (mut file, before) = open_regular_nofollow(&path_owned).ok()?;
        let matched = same_bytes_open_file(&mut file, &source_path);
        let stable = file_snapshot_fd(&file).ok()? == before;
        (matched && stable).then_some((file, before))
    })
    .await
    .ok()
    .flatten();
    drop(source);
    verified
}

/// Runs auto export for every user that has it on and a folder set.
async fn auto_export(state: &AppState) -> ApiResult<()> {
    auto_export_at(state, now_ms()).await
}

async fn auto_export_at(state: &AppState, now: i64) -> ApiResult<()> {
    let users: Vec<String> = sqlx::query_scalar(
        "SELECT user_id FROM user_settings WHERE json_extract(data, '$.autoExport') = 1",
    )
    .fetch_all(&state.db)
    .await?;
    for user_id in users {
        let settings = effective(state, &user_id).await?;
        let Some(folder) = settings
            .get("autoExportFolder")
            .and_then(Value::as_str)
            .filter(|f| !f.is_empty())
        else {
            continue;
        };
        if let Err(e) = export_new(state, &user_id, Path::new(folder), &settings, now).await {
            tracing::warn!(error = %e, "auto export failed");
        }
    }
    Ok(())
}

/// Exports each eligible recording once, then applies AI title renames.
///
/// A folder or format change resets the retry count, reservations, and backoff state.
async fn export_new(
    state: &AppState,
    user_id: &str,
    folder: &Path,
    settings: &Map<String, Value>,
    now: i64,
) -> Result<(), String> {
    let mode = settings
        .get("autoExportTitleMode")
        .and_then(Value::as_str)
        .unwrap_or("original");
    let format = format_of(settings);
    tokio::fs::create_dir_all(folder)
        .await
        .map_err(|e| e.to_string())?;
    reset_attempts_on_change(state, user_id, folder, format).await?;
    prune_user_backoffs(state, user_id, now).await;
    if mode == "ai" {
        rename_ai_titles(state, user_id, folder).await?;
    }
    export_pending(state, user_id, folder, mode, format, now).await?;
    if format == "original" {
        normalize_opus_exports(state, user_id, folder, mode, now).await?;
    }
    reexport_outdated(state, user_id, folder, mode, format, now).await
}

struct AutoNameSpec<'a> {
    id: &'a str,
    start: i64,
    encrypted_title: &'a str,
    title_source: &'a str,
    mode: &'a str,
    old_ext: &'a str,
    new_ext: &'a str,
    stem: &'a str,
}

/// Computes the un-numbered canonical destination base stem when `stem` still follows an automatic
/// naming pattern for `mode` under `old_ext`, or `None` if the user renamed the file.
async fn automatic_base_stem(state: &AppState, spec: AutoNameSpec<'_>) -> Option<String> {
    let day = date_stem(spec.start).await;
    let raw_title = safe_name(&title_of(state, spec.encrypted_title), spec.id);
    let old_title = strip_extension(&raw_title, spec.old_ext);
    let new_title = strip_extension(&raw_title, spec.new_ext);
    match spec.mode {
        "date" => is_numbered(spec.stem, &day).then_some(day),
        "ai" => {
            if spec.title_source == "ai" && is_numbered(spec.stem, &old_title) {
                Some(new_title)
            } else if is_numbered(spec.stem, &day) {
                Some(day)
            } else {
                None
            }
        }
        _ => is_numbered(spec.stem, &old_title).then_some(new_title),
    }
}

/// Renames previous automatic exports of an Opus file from `.opus` to `.ogg`, the container's
/// name, without rewriting a byte. Only a file this app wrote, still at the recorded path and
/// still under the automatic name is touched, and only while it is byte-identical to the stored
/// audio. A file the user changed or renamed stays. The new file is in place before the old one
/// goes; a failed pass keeps the old file for the next one.
async fn normalize_opus_exports(
    state: &AppState,
    user_id: &str,
    folder: &Path,
    mode: &str,
    now: i64,
) -> Result<(), String> {
    let exported: Vec<ExportedRow> = sqlx::query_as(
        "SELECT id, start_time, auto_export_path, auto_export_sha256, filename, title_source, \
             storage_type, storage_path FROM recordings \
             WHERE user_id = ? AND deleted_at IS NULL AND auto_export_path IS NOT NULL",
    )
    .bind(user_id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    for ExportedRow {
        id,
        start_time: start,
        auto_export_path: encrypted_path,
        auto_export_sha256: expected_sha256,
        filename: encrypted_title,
        title_source,
        storage_type,
        storage_path,
    } in exported
    {
        if is_in_backoff(state, user_id, &id, now) {
            continue;
        }
        let Some(stored_path) = decrypt_path(state, &encrypted_path) else {
            continue;
        };
        if ext_of(&stored_path) != "opus" {
            continue;
        }
        let path = PathBuf::from(&stored_path);
        if !crate::local_folder::is_in_folder(&path, folder) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()).map(str::to_owned) else {
            continue;
        };
        let Some(base_stem) = automatic_base_stem(
            state,
            AutoNameSpec {
                id: &id,
                start,
                encrypted_title: &encrypted_title,
                title_source: &title_source,
                mode,
                old_ext: "opus",
                new_ext: "ogg",
                stem: &stem,
            },
        )
        .await
        else {
            continue;
        };
        if !matches!(ext_of(&storage_path).as_str(), "opus" | "ogg") {
            continue;
        }
        let Ok(source) = state
            .storage
            .materialize(&storage_type, &storage_path)
            .await
        else {
            continue;
        };
        // Verify outside the folder lock that the old `.opus` export is a regular file (no symlink)
        // matching the stored audio bytes or recorded SHA-256.
        let Some((old_file, old_snap)) = verify_owned_export_file(
            state,
            &path,
            expected_sha256.as_deref(),
            &storage_type,
            &storage_path,
        )
        .await
        else {
            continue;
        };

        let target = folder.join(format!("{base_stem}.ogg"));
        let source_path = source.path().to_path_buf();
        let target_check = target.clone();
        let verified_target = tokio::task::spawn_blocking(move || {
            let (mut file, before) = open_regular_nofollow(&target_check).ok()?;
            if !same_bytes_open_file(&mut file, &source_path) {
                return None;
            }
            let sha = hash_open_file(&mut file).ok()?;
            if file_snapshot_fd(&file).ok()? != before {
                return None;
            }
            Some((file, before, sha))
        })
        .await
        .ok()
        .flatten();

        let staged_in_folder = if verified_target.is_some() {
            None
        } else {
            let tmp = folder.join(format!(".{}.partial", ids::new_id()));
            match copy_and_sha256(source.path(), &tmp).await {
                Ok(sha) => Some((tmp, sha)),
                Err(_) => {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    count_failure(state, user_id, &id, now).await;
                    continue;
                }
            }
        };

        let _folder_guard = crate::local_folder::lock().await;
        let current_row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT auto_export_path, auto_export_sha256 FROM recordings WHERE id = ? AND deleted_at IS NULL",
        )
        .bind(&id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| e.to_string())?;
        let row_matches = current_row.is_some_and(|(cur_path, cur_sha)| {
            cur_path.as_deref() == Some(encrypted_path.as_str()) && cur_sha == expected_sha256
        });
        if !row_matches {
            if let Some((tmp, _)) = staged_in_folder {
                let _ = tokio::fs::remove_file(&tmp).await;
            }
            continue;
        }

        let excluded = HashSet::from([id.as_str()]);
        let claimed = match claimed_paths_except(&state.db, state, user_id, &excluded, None).await {
            Ok(claimed) => claimed,
            Err(e) => {
                if let Some((tmp, _)) = staged_in_folder {
                    let _ = tokio::fs::remove_file(&tmp).await;
                }
                return Err(e);
            }
        };

        let can_unlink_old = !claimed.contains_identity(&path, old_snap.identity)
            && verified_file_unchanged(&path, &old_file, old_snap);

        let (dest, dest_sha) = if let Some((target_file, target_snap, target_sha)) = verified_target
            && !claimed.contains_identity(&target, target_snap.identity)
            && verified_file_unchanged(&target, &target_file, target_snap)
        {
            if let Some((tmp, _)) = staged_in_folder {
                let _ = tokio::fs::remove_file(&tmp).await;
            }
            clear_hidden_flag_fd(&target_file);
            (target, target_sha)
        } else {
            // When `target` had matching bytes outside the lock but turned out to be claimed by
            // another recording (or changed concurrently), stage a fresh copy and publish under
            // the next free numbered `.ogg` name instead of skipping indefinitely.
            let (tmp, written_sha) = match staged_in_folder {
                Some(pair) => pair,
                None => {
                    let tmp = folder.join(format!(".{}.partial", ids::new_id()));
                    match copy_and_sha256(source.path(), &tmp).await {
                        Ok(sha) => (tmp, sha),
                        Err(_) => {
                            let _ = tokio::fs::remove_file(&tmp).await;
                            count_failure(state, user_id, &id, now).await;
                            continue;
                        }
                    }
                }
            };
            match publish_unique_no_overwrite(&tmp, folder, &base_stem, "ogg", None, &claimed.keys)
                .await
            {
                Ok(dest) => (dest, written_sha),
                Err(_) => {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    count_failure(state, user_id, &id, now).await;
                    continue;
                }
            }
        };
        // The row points at the new name first, so a failure between the steps cannot leave an
        // unrecorded file behind.
        finish(state, user_id, &id, &dest, Some(dest_sha)).await?;
        if can_unlink_old
            && !same_file_identity_or_key(&path, &dest)
            && verified_file_unchanged(&path, &old_file, old_snap)
        {
            let _ = tokio::fs::remove_file(&path).await;
        }
        drop(old_file);
    }
    Ok(())
}

/// Clears the retry count, stale reservations, and backoff timers when the folder or format differs
/// from the last pass.
async fn reset_attempts_on_change(
    state: &AppState,
    user_id: &str,
    folder: &Path,
    format: &str,
) -> Result<(), String> {
    let signature = format!("{}|{}", folder.to_string_lossy(), format);
    let previous: Option<String> =
        sqlx::query_scalar("SELECT signature FROM auto_export_run WHERE user_id = ?")
            .bind(user_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| e.to_string())?;
    if previous.as_deref() == Some(signature.as_str()) {
        return Ok(());
    }
    sqlx::query(
        "UPDATE recordings SET auto_export_attempts = 0, auto_export_target = NULL \
         WHERE user_id = ? AND auto_export_eligible = 1",
    )
    .bind(user_id)
    .execute(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    sqlx::query(
        "INSERT INTO auto_export_run (user_id, signature) VALUES (?, ?)
         ON CONFLICT (user_id) DO UPDATE SET signature = excluded.signature",
    )
    .bind(user_id)
    .bind(&signature)
    .execute(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    clear_user_backoffs(state, user_id);
    Ok(())
}

/// Writes every eligible recording that has no finished export yet, using keyset pagination so
/// rows cooling down in backoff never starve later healthy recordings.
async fn export_pending(
    state: &AppState,
    user_id: &str,
    folder: &Path,
    mode: &str,
    format: &str,
    now: i64,
) -> Result<(), String> {
    const BATCH_LIMIT: usize = 50;
    let mut processed = 0usize;
    let mut cursor: Option<(i64, String)> = None;

    while processed < BATCH_LIMIT {
        let page: Vec<(String, i64, i64, String, String, String)> = match &cursor {
            None => sqlx::query_as(
                "SELECT id, created_at, start_time, storage_type, storage_path, filename \
                     FROM recordings \
                     WHERE user_id = ? AND deleted_at IS NULL \
                       AND auto_export_eligible = 1 AND auto_export_path IS NULL \
                     ORDER BY created_at, id LIMIT 50",
            )
            .bind(user_id)
            .fetch_all(&state.db)
            .await
            .map_err(|e| e.to_string())?,
            Some((last_created, last_id)) => sqlx::query_as(
                "SELECT id, created_at, start_time, storage_type, storage_path, filename \
                     FROM recordings \
                     WHERE user_id = ? AND deleted_at IS NULL \
                       AND auto_export_eligible = 1 AND auto_export_path IS NULL \
                       AND (created_at > ? OR (created_at = ? AND id > ?)) \
                     ORDER BY created_at, id LIMIT 50",
            )
            .bind(user_id)
            .bind(last_created)
            .bind(last_created)
            .bind(last_id)
            .fetch_all(&state.db)
            .await
            .map_err(|e| e.to_string())?,
        };

        if page.is_empty() {
            break;
        }
        cursor = page
            .last()
            .map(|(id, created_at, _, _, _, _)| (*created_at, id.clone()));

        for (id, _created_at, start, storage_type, storage_path, encrypted_title) in page {
            if processed >= BATCH_LIMIT {
                break;
            }
            if is_in_backoff(state, user_id, &id, now) {
                continue;
            }
            processed += 1;

            let stored_ext = ext_of(&storage_path);
            let ext = export_ext(format, &stored_ext);
            let stem = match mode {
                "date" | "ai" => date_stem(start).await,
                _ => safe_name(&title_of(state, &encrypted_title), &id),
            };
            let stem = strip_extension(&stem, &ext);

            let Some(staged_local) =
                stage_audio_locally(state, format, &storage_type, &storage_path, &stored_ext).await
            else {
                count_failure(state, user_id, &id, now).await;
                tracing::warn!(recording = id, "auto export could not stage the audio");
                continue;
            };

            let reserved_enc: Option<String> =
                sqlx::query_scalar("SELECT auto_export_target FROM recordings WHERE id = ?")
                    .bind(&id)
                    .fetch_optional(&state.db)
                    .await
                    .map_err(|e| e.to_string())?
                    .flatten();
            let reserved_path = reserved_enc
                .as_deref()
                .and_then(|p| decrypt_path(state, p))
                .map(PathBuf::from)
                .filter(|p| {
                    p.parent()
                        .is_some_and(|parent| crate::local_folder::same_dir(parent, folder))
                        && ext_of(&p.to_string_lossy()) == ext
                });

            // Only adopt a pre-existing reserved regular file when its bytes match this recording's
            // staged audio, verified outside `local_folder::lock()` via `O_NOFOLLOW`.
            let verified_adopt = if let Some(ref rp) = reserved_path {
                let rp_owned = rp.clone();
                let staged_path = staged_local.path().to_path_buf();
                tokio::task::spawn_blocking(move || {
                    let (mut file, before) = open_regular_nofollow(&rp_owned).ok()?;
                    if !same_bytes_open_file(&mut file, &staged_path) {
                        return None;
                    }
                    let sha = hash_open_file(&mut file).ok()?;
                    if file_snapshot_fd(&file).ok()? != before {
                        return None;
                    }
                    Some((file, before, sha))
                })
                .await
                .ok()
                .flatten()
            } else {
                None
            };

            if let (Some((rp_file, rp_snap, rp_sha)), Some(rp)) = (verified_adopt, &reserved_path) {
                let _folder_guard = crate::local_folder::lock().await;
                let row_ok: Option<(Option<i64>, Option<String>, String)> = sqlx::query_as(
                    "SELECT deleted_at, auto_export_path, storage_path FROM recordings WHERE id = ?",
                )
                .bind(&id)
                .fetch_optional(&state.db)
                .await
                .map_err(|e| e.to_string())?;
                let Some((None, None, cur_storage_path)) = row_ok else {
                    continue;
                };
                if cur_storage_path != storage_path {
                    continue;
                }
                let excluded = HashSet::from([id.as_str()]);
                let claimed =
                    claimed_paths_except(&state.db, state, user_id, &excluded, None).await?;
                if !claimed.contains_identity(rp, rp_snap.identity)
                    && verified_file_unchanged(rp, &rp_file, rp_snap)
                {
                    clear_hidden_flag_fd(&rp_file);
                    finish(state, user_id, &id, rp, Some(rp_sha)).await?;
                    continue;
                }
            }

            // Copy the locally prepared file into the target folder outside `local_folder::lock()`,
            // computing the SHA-256 of the actual bytes written to disk.
            let tmp = folder.join(format!(".{}.partial", ids::new_id()));
            let written_sha = match copy_and_sha256(staged_local.path(), &tmp).await {
                Ok(sha) => sha,
                Err(e) => {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    count_failure(state, user_id, &id, now).await;
                    tracing::warn!(recording = id, error = %e, "auto export could not write the file");
                    continue;
                }
            };
            drop(staged_local);

            let _folder_guard = crate::local_folder::lock().await;
            let row_ok: Option<(Option<i64>, Option<String>, String)> = sqlx::query_as(
                "SELECT deleted_at, auto_export_path, storage_path FROM recordings WHERE id = ?",
            )
            .bind(&id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| e.to_string())?;
            let Some((None, None, cur_storage_path)) = row_ok else {
                let _ = tokio::fs::remove_file(&tmp).await;
                continue;
            };
            if cur_storage_path != storage_path {
                let _ = tokio::fs::remove_file(&tmp).await;
                continue;
            }

            let excluded = HashSet::from([id.as_str()]);
            let claimed =
                match claimed_paths_except(&state.db, state, user_id, &excluded, None).await {
                    Ok(claimed) => claimed,
                    Err(e) => {
                        let _ = tokio::fs::remove_file(&tmp).await;
                        return Err(e);
                    }
                };
            let mut avoid = claimed.keys;
            let empty = HashSet::new();
            let mut published: Option<PathBuf> = None;
            for attempt in 0..128usize {
                let dest = if attempt == 0
                    && let Some(ref rp) = reserved_path
                    && !avoid.contains(&canonical_target_key(rp))
                    && !path_exists_or_icloud(rp).await
                {
                    rp.clone()
                } else {
                    unique_path_avoiding(folder, &stem, &ext, &avoid, &empty).await
                };

                let dest_enc = state.config.field_key.encrypt(&dest.to_string_lossy());
                if let Err(e) =
                    sqlx::query("UPDATE recordings SET auto_export_target = ? WHERE id = ?")
                        .bind(&dest_enc)
                        .bind(&id)
                        .execute(&state.db)
                        .await
                {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    return Err(e.to_string());
                }

                match publish_no_overwrite(&tmp, &dest).await {
                    Ok(()) => {
                        clear_hidden_flag(&dest);
                        published = Some(dest);
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        avoid.insert(canonical_target_key(&dest));
                    }
                    Err(e) => {
                        let _ = tokio::fs::remove_file(&tmp).await;
                        count_failure(state, user_id, &id, now).await;
                        tracing::warn!(recording = id, error = %e, "auto export could not rename the file");
                        break;
                    }
                }
            }
            if let Some(dest) = published {
                finish(state, user_id, &id, &dest, Some(written_sha)).await?;
            } else if tokio::fs::symlink_metadata(&tmp).await.is_ok() {
                let _ = tokio::fs::remove_file(&tmp).await;
                count_failure(state, user_id, &id, now).await;
            }
        }
    }
    Ok(())
}

/// Counts one failed write and schedules exponential backoff before the next retry.
async fn count_failure(state: &AppState, user_id: &str, id: &str, now: i64) {
    match sqlx::query_scalar::<_, i64>(
        "UPDATE recordings SET auto_export_attempts = auto_export_attempts + 1 \
         WHERE id = ? RETURNING auto_export_attempts",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await
    {
        Ok(Some(attempts)) => {
            let retry_in_secs = schedule_backoff(state, user_id, id, attempts, now);
            tracing::warn!(
                recording = id,
                attempts,
                retry_in_secs,
                "auto export attempt failed; retry scheduled"
            );
        }
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(recording = id, error = %e, "could not count an export failure");
        }
    }
}

/// Streaming lowercase hex SHA-256 of a local regular file without following symlinks.
pub(crate) async fn file_sha256(path: &Path) -> Option<String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let (mut file, _) = open_regular_nofollow(&path).ok()?;
        hash_open_file(&mut file).ok()
    })
    .await
    .ok()
    .flatten()
}

/// Records a finished export: the path, an optional trusted SHA-256 digest of app-written bytes,
/// a cleared reservation and a cleared retry count.
async fn finish(
    state: &AppState,
    user_id: &str,
    id: &str,
    dest: &Path,
    sha256: Option<String>,
) -> Result<(), String> {
    sqlx::query(
        "UPDATE recordings SET auto_export_path = ?, auto_export_sha256 = ?, auto_export_target = NULL, auto_export_attempts = 0 WHERE id = ?",
    )
    .bind(state.config.field_key.encrypt(&dest.to_string_lossy()))
    .bind(sha256)
    .bind(id)
    .execute(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    clear_backoff(state, user_id, id);
    Ok(())
}

/// Re-exports recordings whose saved file no longer matches the chosen format.
///
/// Only files this app wrote, still at the recorded path and still under the automatic name are
/// touched; a file the user renamed is left alone. The old file is removed only after the new one
/// is in place and only when exclusive ownership and content identity are proven.
async fn reexport_outdated(
    state: &AppState,
    user_id: &str,
    folder: &Path,
    mode: &str,
    format: &str,
    now: i64,
) -> Result<(), String> {
    if format == "original" {
        return Ok(());
    }
    let exported: Vec<ExportedRow> = sqlx::query_as(
        "SELECT id, start_time, auto_export_path, auto_export_sha256, filename, title_source, \
             storage_type, storage_path FROM recordings \
             WHERE user_id = ? AND deleted_at IS NULL AND auto_export_path IS NOT NULL",
    )
    .bind(user_id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    for ExportedRow {
        id,
        start_time: start,
        auto_export_path: encrypted_path,
        auto_export_sha256: expected_sha256,
        filename: encrypted_title,
        title_source,
        storage_type,
        storage_path,
    } in exported
    {
        if is_in_backoff(state, user_id, &id, now) {
            continue;
        }
        let Some(stored_path) = decrypt_path(state, &encrypted_path) else {
            continue;
        };
        let path = PathBuf::from(&stored_path);
        let old_ext = ext_of(&stored_path);
        let ext = export_ext(format, &old_ext);
        if old_ext == ext {
            continue;
        }
        if !crate::local_folder::is_in_folder(&path, folder)
            || tokio::fs::symlink_metadata(&path).await.is_err()
        {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()).map(str::to_owned) else {
            continue;
        };
        // Recognize the existing automatic name with the stored export's extension, then derive
        // the destination stem with the new extension (e.g. `Meeting.ogg.mp3` -> `Meeting.ogg`).
        let Some(base_stem) = automatic_base_stem(
            state,
            AutoNameSpec {
                id: &id,
                start,
                encrypted_title: &encrypted_title,
                title_source: &title_source,
                mode,
                old_ext: &old_ext,
                new_ext: &ext,
                stem: &stem,
            },
        )
        .await
        else {
            continue;
        };
        // Prove outside the lock whether the old path is still this recording's regular export file.
        let old_verified = verify_owned_export_file(
            state,
            &path,
            expected_sha256.as_deref(),
            &storage_type,
            &storage_path,
        )
        .await;

        #[cfg(test)]
        if let Some(hook) = BEFORE_REEXPORT_STAGE_HOOK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&path)
        {
            hook(&path);
        }

        let Some(staged_local) = stage_audio_locally(
            state,
            format,
            &storage_type,
            &storage_path,
            &ext_of(&storage_path),
        )
        .await
        else {
            count_failure(state, user_id, &id, now).await;
            continue;
        };
        let tmp = folder.join(format!(".{}.partial", ids::new_id()));
        let written_sha = match copy_and_sha256(staged_local.path(), &tmp).await {
            Ok(sha) => sha,
            Err(_) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                count_failure(state, user_id, &id, now).await;
                continue;
            }
        };
        drop(staged_local);

        let _folder_guard = crate::local_folder::lock().await;
        let current_row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT auto_export_path, auto_export_sha256 FROM recordings WHERE id = ? AND deleted_at IS NULL",
        )
        .bind(&id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| e.to_string())?;
        let row_matches = current_row.is_some_and(|(cur_path, cur_sha)| {
            cur_path.as_deref() == Some(encrypted_path.as_str()) && cur_sha == expected_sha256
        });
        if !row_matches {
            let _ = tokio::fs::remove_file(&tmp).await;
            continue;
        }

        let excluded = HashSet::from([id.as_str()]);
        let claimed = match claimed_paths_except(&state.db, state, user_id, &excluded, None).await {
            Ok(claimed) => claimed,
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(e);
            }
        };
        let dest =
            match publish_unique_no_overwrite(&tmp, folder, &base_stem, &ext, None, &claimed.keys)
                .await
            {
                Ok(dest) => dest,
                Err(_) => {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    count_failure(state, user_id, &id, now).await;
                    continue;
                }
            };
        // The row points at the new file first, so a failed write of the marker cannot leave an
        // unrecorded export behind.
        finish(state, user_id, &id, &dest, Some(written_sha)).await?;
        if let Some((old_file, old_snap)) = old_verified
            && !claimed.contains_identity(&path, old_snap.identity)
            && !same_file_identity_or_key(&path, &dest)
            && verified_file_unchanged(&path, &old_file, old_snap)
        {
            let _ = tokio::fs::remove_file(&path).await;
        }
    }
    Ok(())
}

/// Whether `stem` is `base` or `base (2)` and so on, the automatic names a clash adds.
pub(crate) fn is_numbered(stem: &str, base: &str) -> bool {
    if stem == base {
        return true;
    }
    let Some(rest) = stem.strip_prefix(base) else {
        return false;
    };
    rest.strip_prefix(" (")
        .and_then(|r| r.strip_suffix(')'))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// With AI titles on, an export still named by its date gets renamed once the title comes from AI,
/// only when exclusive ownership and file content match this recording.
async fn rename_ai_titles(state: &AppState, user_id: &str, folder: &Path) -> Result<(), String> {
    let exported: Vec<ExportedRow> = sqlx::query_as(
        "SELECT id, start_time, auto_export_path, auto_export_sha256, filename, title_source, \
             storage_type, storage_path FROM recordings WHERE user_id = ? AND deleted_at IS NULL \
             AND auto_export_path IS NOT NULL",
    )
    .bind(user_id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| e.to_string())?;
    for ExportedRow {
        id,
        start_time: start,
        auto_export_path: encrypted_path,
        auto_export_sha256: expected_sha256,
        filename: encrypted_title,
        title_source,
        storage_type,
        storage_path,
    } in exported
    {
        // A title the user typed, kept from the upload, or still waiting for the AI keeps the date name.
        if title_source != "ai" {
            continue;
        }
        // The stored path is encrypted; a plain value passes through.
        let Some(stored_path) = decrypt_path(state, &encrypted_path) else {
            continue;
        };
        let path = PathBuf::from(stored_path);
        if !crate::local_folder::is_in_folder(&path, folder) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()).map(str::to_owned) else {
            continue;
        };
        // Only a file still named by its date is renamed; a user's own rename stays.
        // A "date (2)" file is still the automatic name.
        let day = date_stem(start).await;
        if !is_numbered(&stem, &day) {
            continue;
        }
        let ext = ext_of(&path.to_string_lossy());
        let ext = if ext.is_empty() {
            "mp3".to_owned()
        } else {
            ext
        };
        let desired = strip_extension(&safe_name(&title_of(state, &encrypted_title), &id), &ext);
        if desired.to_lowercase() == stem.to_lowercase() {
            continue;
        }

        // Prove outside the lock that `path` is a regular file matching this recording's export.
        let Some((old_file, old_snap)) = verify_owned_export_file(
            state,
            &path,
            expected_sha256.as_deref(),
            &storage_type,
            &storage_path,
        )
        .await
        else {
            continue;
        };

        let _folder_guard = crate::local_folder::lock().await;
        let current_row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT auto_export_path, auto_export_sha256 FROM recordings WHERE id = ? AND deleted_at IS NULL",
        )
        .bind(&id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| e.to_string())?;
        let row_matches = current_row.is_some_and(|(cur_path, cur_sha)| {
            cur_path.as_deref() == Some(encrypted_path.as_str()) && cur_sha == expected_sha256
        });
        if !row_matches {
            continue;
        }
        let excluded = HashSet::from([id.as_str()]);
        let claimed = claimed_paths_except(&state.db, state, user_id, &excluded, None).await?;
        if claimed.contains_identity(&path, old_snap.identity)
            || !verified_file_unchanged(&path, &old_file, old_snap)
        {
            continue;
        }
        let Ok(dest) =
            publish_unique_no_overwrite(&path, folder, &desired, &ext, None, &claimed.keys).await
        else {
            continue;
        };
        if let Err(e) = sqlx::query("UPDATE recordings SET auto_export_path = ? WHERE id = ?")
            .bind(state.config.field_key.encrypt(&dest.to_string_lossy()))
            .bind(&id)
            .execute(&state.db)
            .await
        {
            let _ = restore_backup_no_overwrite(&dest, &path).await;
            return Err(e.to_string());
        }
    }
    Ok(())
}

/// The stored export path, decrypted. Ciphertext that cannot be opened is skipped.
fn decrypt_path(state: &AppState, stored: &str) -> Option<String> {
    match state.config.field_key.decrypt(stored) {
        Ok(path) if !path.is_empty() => Some(path),
        _ => None,
    }
}

fn title_of(state: &AppState, encrypted: &str) -> String {
    state
        .config
        .field_key
        .decrypt(encrypted)
        .unwrap_or_default()
}

fn ext_of(path: &str) -> String {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// `YYYY-MM-DD` of the recording's own instant in local time.
async fn date_stem(start: i64) -> String {
    let offset = crate::routes::recordings::local_offset_at(start).await;
    crate::time::local_date(start, offset)
}

/// A title as a file name: control characters are
/// dropped, the listed symbols become `-`, whitespace runs collapse to one space, the result
/// is trimmed and capped at 200 characters, and reserved Windows names get a `_` prefix.
/// Falls back to the id when nothing is left.
pub(crate) fn safe_name(title: &str, fallback: &str) -> String {
    let cleaned = sanitized_title(title).or_else(|| sanitized_title(fallback));
    escape_windows_reserved(&cleaned.unwrap_or_else(|| "recording".to_owned()))
}

fn sanitized_title(value: &str) -> Option<String> {
    let mut out = String::new();
    let mut space = false;
    for c in value.chars() {
        let code = c as u32;
        if code < 32 || code == 127 {
            continue;
        }
        if c.is_whitespace() {
            if !space {
                space = true;
                out.push(' ');
            }
            continue;
        }
        space = false;
        out.push(if "/\\:*?\"<>|".contains(c) { '-' } else { c });
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        return None;
    }
    let capped: String = trimmed.chars().take(200).collect();
    let capped = capped.trim().to_owned();
    (!capped.is_empty()).then_some(capped)
}

/// `CON`, `PRN`, `AUX`, `NUL`, `COM1`-`COM9`, `LPT1`-`LPT9`, alone or with one extension,
/// are invalid file names on Windows, so they are prefixed with `_`.
fn escape_windows_reserved(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    let (base, rest) = match lower.split_once('.') {
        Some((base, rest)) => (base, Some(rest)),
        None => (lower.as_str(), None),
    };
    let fixed = matches!(base, "con" | "prn" | "aux" | "nul");
    let numbered = base.len() == 4
        && (base.starts_with("com") || base.starts_with("lpt"))
        && matches!(base.as_bytes()[3], b'1'..=b'9');
    let one_extension = rest.is_none_or(|r| !r.is_empty() && !r.contains('.'));
    if (fixed || numbered) && one_extension {
        format!("_{name}")
    } else {
        name.to_owned()
    }
}

/// A title that already ends with the extension loses it first, so the export is not named
/// `x.mp3.mp3`. An Opus file exported as `.ogg` drops either name, since both describe it.
pub(crate) fn strip_extension(stem: &str, ext: &str) -> String {
    let mut suffixes = vec![format!(".{}", ext.to_lowercase())];
    if ext.eq_ignore_ascii_case("ogg") {
        suffixes.push(".opus".to_owned());
    }
    let lower = stem.to_lowercase();
    for suffix in suffixes {
        if lower.ends_with(&suffix) {
            return stem[..stem.len() - suffix.len()].to_owned();
        }
    }
    stem.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::now_ms;
    use serde_json::json;

    #[test]
    fn names_are_sanitised_like_1x() {
        assert_eq!(safe_name("a/b: c", "id"), "a-b- c");
        assert_eq!(safe_name("  ", "rec_1"), "rec_1");
        assert_eq!(safe_name("a\nb\t c", "id"), "ab c");
        assert_eq!(safe_name("CON", "id"), "_CON");
        assert_eq!(safe_name("lpt3.txt", "id"), "_lpt3.txt");
        assert_eq!(safe_name("con.foo.bar", "id"), "con.foo.bar");
        assert_eq!(safe_name(&"x".repeat(250), "id").chars().count(), 200);
    }

    #[test]
    fn export_extensions_follow_the_format() {
        assert_eq!(export_ext("mp3", "opus"), "mp3");
        assert_eq!(export_ext("ogg", "mp3"), "ogg");
        assert_eq!(export_ext("ogg", "opus"), "ogg");
        // An Opus file is an Ogg container, so its export carries the container's name.
        assert_eq!(export_ext("original", "opus"), "ogg");
        assert_eq!(export_ext("original", "wav"), "wav");
        assert_eq!(export_ext("original", "ogg"), "ogg");
        assert_eq!(export_ext("original", "mp3"), "mp3");
        assert_eq!(export_ext("original", ""), "mp3");
    }

    #[test]
    fn an_opus_title_does_not_keep_its_extension() {
        assert_eq!(strip_extension("Meeting.opus", "ogg"), "Meeting");
        assert_eq!(strip_extension("Meeting.OPUS", "ogg"), "Meeting");
        assert_eq!(strip_extension("Meeting.ogg", "ogg"), "Meeting");
        assert_eq!(strip_extension("Meeting.opus", "wav"), "Meeting.opus");
    }

    #[test]
    fn a_stored_file_is_reused_only_when_it_already_matches() {
        assert!(matches_format("mp3", "mp3"));
        assert!(!matches_format("mp3", "opus"));
        assert!(matches_format("ogg", "opus"));
        assert!(matches_format("ogg", "ogg"));
        assert!(!matches_format("ogg", "mp3"));
        assert!(matches_format("original", "wav"));
    }

    #[test]
    fn the_format_setting_falls_back_to_mp3() {
        let mut settings = Map::new();
        assert_eq!(format_of(&settings), "mp3");
        settings.insert("autoExportFormat".into(), json!("ogg"));
        assert_eq!(format_of(&settings), "ogg");
        settings.insert("autoExportFormat".into(), json!("original"));
        assert_eq!(format_of(&settings), "original");
        settings.insert("autoExportFormat".into(), json!("flac"));
        assert_eq!(format_of(&settings), "mp3");
    }

    #[test]
    fn a_numbered_automatic_name_is_recognised() {
        let day = "2026-10-18";
        assert!(is_numbered(day, day));
        assert!(is_numbered("2026-10-18 (2)", day));
        assert!(!is_numbered("2026-10-18 (x)", day));
        assert!(!is_numbered("2026-10-18 notes", day));
        assert!(!is_numbered("Team sync", day));
        assert!(is_numbered("Team sync (3)", "Team sync"));
    }

    /// A desktop test server with one user and the given settings.
    async fn desktop_state(settings: serde_json::Value) -> (crate::AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::Config::for_tests(dir.path());
        config.desktop = Some(crate::config::Desktop {
            launch_secret: "0123456789abcdef0123456789abcdef-launch".into(),
            user_id: None,
        });
        let state = crate::AppState::new(config, crate::db::open_memory().await.unwrap());
        sqlx::query("INSERT INTO users (id, email, created_at, updated_at) VALUES ('u', 'u@example.test', 0, 0)")
            .execute(&state.db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO user_settings (user_id, data, updated_at) VALUES ('u', ?, 0)")
            .bind(settings.to_string())
            .execute(&state.db)
            .await
            .unwrap();
        (state, dir)
    }

    /// Writes a stored recording row. Returns its id.
    async fn add_recording(state: &crate::AppState, id: &str, storage_path: &str, eligible: bool) {
        let key = &state.config.field_key;
        sqlx::query(
            "INSERT INTO recordings (id, user_id, device_sn, plaud_file_id, filename, duration, start_time, end_time, \
             filesize, file_md5, storage_type, storage_path, downloaded_at, plaud_version, is_trash, created_at, \
             updated_at, title_source, auto_export_eligible) \
             VALUES (?, 'u', 'SN-1', ?, ?, 3000, 1_792_305_000_000, 1_792_305_003_000, 10, '', 'local', ?, 0, '1', 0, ?, ?, 'original', ?)",
        )
        .bind(id)
        .bind(id)
        .bind(key.encrypt("Team sync"))
        .bind(storage_path)
        .bind(now_ms())
        .bind(now_ms())
        .bind(eligible)
        .execute(&state.db)
        .await
        .unwrap();
    }

    /// Copies a real audio file into storage so export has something to write.
    async fn store_audio(state: &crate::AppState, key: &str, source: &Path) {
        let dest = state.config.storage_root.join(key);
        tokio::fs::create_dir_all(dest.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::copy(source, &dest).await.unwrap();
    }

    /// An audio file the tests can export: the fixture the contract suite already ships.
    fn fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contract-tests/fixtures/tone-3s.mp3")
    }

    #[tokio::test]
    async fn eligibility_requires_the_desktop_build_a_folder_and_the_switch() {
        let (state, dir) = desktop_state(json!({})).await;
        assert!(!auto_export_eligible(&state, "u").await);
        let folder = dir.path().join("out");
        tokio::fs::create_dir_all(&folder).await.unwrap();
        let on = json!({ "autoExport": true, "autoExportFolder": folder.to_string_lossy() });
        sqlx::query("UPDATE user_settings SET data = ? WHERE user_id = 'u'")
            .bind(on.to_string())
            .execute(&state.db)
            .await
            .unwrap();
        assert!(auto_export_eligible(&state, "u").await);
        // The web server never writes to a folder, even with the settings set.
        let mut web = crate::Config::for_tests(dir.path());
        web.desktop = None;
        let web = crate::AppState::new(web, state.db.clone());
        assert!(!auto_export_eligible(&web, "u").await);
    }

    #[tokio::test]
    async fn only_eligible_recordings_are_exported_once() {
        let (state, dir) = desktop_state(json!({})).await;
        let folder = dir.path().join("out");
        let settings = json!({
            "autoExport": true,
            "autoExportFolder": folder.to_string_lossy(),
            "autoExportFormat": "mp3",
            "autoExportTitleMode": "original",
        });
        sqlx::query("UPDATE user_settings SET data = ? WHERE user_id = 'u'")
            .bind(settings.to_string())
            .execute(&state.db)
            .await
            .unwrap();
        store_audio(&state, "u/new.mp3", &fixture()).await;
        store_audio(&state, "u/old.mp3", &fixture()).await;
        add_recording(&state, "new", "u/new.mp3", true).await;
        add_recording(&state, "old", "u/old.mp3", false).await;

        auto_export(&state).await.unwrap();
        let mut names: Vec<String> = std::fs::read_dir(&folder)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["Team sync.mp3"]);

        // A second pass writes nothing more, and the pre-existing recording stays untouched.
        auto_export(&state).await.unwrap();
        let again: Vec<String> = std::fs::read_dir(&folder)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(again.len(), 1);
        let exported: Option<String> =
            sqlx::query_scalar("SELECT auto_export_path FROM recordings WHERE id = 'old'")
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert!(exported.is_none());
    }

    #[tokio::test]
    async fn ogg_output_is_an_ogg_container_and_mp3_output_is_mp3() {
        let (state, dir) = desktop_state(json!({})).await;
        let folder = dir.path().join("out");
        store_audio(&state, "u/a.mp3", &fixture()).await;
        add_recording(&state, "a", "u/a.mp3", true).await;

        for (format, ext, marker) in [
            ("ogg", "ogg", b"OggS".as_slice()),
            ("mp3", "mp3", b"ID3".as_slice()),
        ] {
            sqlx::query("UPDATE recordings SET auto_export_path = NULL, auto_export_attempts = 0 WHERE id = 'a'")
                .execute(&state.db)
                .await
                .unwrap();
            let settings = json!({
                "autoExport": true,
                "autoExportFolder": folder.to_string_lossy(),
                "autoExportFormat": format,
                "autoExportTitleMode": "date",
            });
            sqlx::query("UPDATE user_settings SET data = ? WHERE user_id = 'u'")
                .bind(settings.to_string())
                .execute(&state.db)
                .await
                .unwrap();
            auto_export(&state).await.unwrap();
            let file = std::fs::read_dir(&folder)
                .unwrap()
                .map(|e| e.unwrap().path())
                .find(|p| p.extension().is_some_and(|e| e == ext))
                .unwrap_or_else(|| panic!("no .{ext} file"));
            let head = std::fs::read(&file).unwrap();
            assert!(head.starts_with(marker), "{format} output is not {format}");
            std::fs::remove_dir_all(&folder).unwrap();
        }
    }

    #[tokio::test]
    async fn failed_writes_use_exponential_backoff_and_recover() {
        let (state, dir) = desktop_state(json!({})).await;
        let folder = dir.path().join("out");
        let settings = json!({
            "autoExport": true,
            "autoExportFolder": folder.to_string_lossy(),
            "autoExportFormat": "mp3",
            "autoExportTitleMode": "original",
        });
        sqlx::query("UPDATE user_settings SET data = ? WHERE user_id = 'u'")
            .bind(settings.to_string())
            .execute(&state.db)
            .await
            .unwrap();
        // No stored audio yet: every write fails until the audio arrives.
        add_recording(&state, "broken", "u/missing.mp3", true).await;

        let t0 = 1_800_000_000_000i64;
        auto_export_at(&state, t0).await.unwrap();
        let attempts = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT auto_export_attempts FROM recordings WHERE id = 'broken'",
            )
            .fetch_one(&state.db)
            .await
            .unwrap()
        };
        assert_eq!(attempts().await, 1);

        // Within 30s cooldown: skipped.
        auto_export_at(&state, t0 + 10_000).await.unwrap();
        assert_eq!(attempts().await, 1);

        // After 30s: attempt 2 (next cooldown 2m).
        auto_export_at(&state, t0 + 30_000).await.unwrap();
        assert_eq!(attempts().await, 2);
        auto_export_at(&state, t0 + 30_000 + 60_000).await.unwrap();
        assert_eq!(attempts().await, 2);

        // After 2m: attempt 3 (next cooldown 10m).
        auto_export_at(&state, t0 + 30_000 + 120_000).await.unwrap();
        assert_eq!(attempts().await, 3);
        auto_export_at(&state, t0 + 30_000 + 120_000 + 300_000)
            .await
            .unwrap();
        assert_eq!(attempts().await, 3);

        // After 10m: attempt 4 (next cooldown 1h).
        let t4 = t0 + 30_000 + 120_000 + 600_000;
        auto_export_at(&state, t4).await.unwrap();
        assert_eq!(attempts().await, 4);

        // Restore stored audio: after the 1h cooldown expires, reconciliation succeeds and resets attempts.
        store_audio(&state, "u/missing.mp3", &fixture()).await;
        auto_export_at(&state, t4 + 3_600_000).await.unwrap();
        assert_eq!(attempts().await, 0);
        assert!(folder.join("Team sync.mp3").exists());
    }

    #[tokio::test]
    async fn reserved_target_is_never_hijacked_and_other_reservations_and_icloud_stubs_are_avoided()
    {
        let (state, dir) = desktop_state(json!({})).await;
        let folder = dir.path().join("out");
        tokio::fs::create_dir_all(&folder).await.unwrap();
        let settings = json!({
            "autoExport": true,
            "autoExportFolder": folder.to_string_lossy(),
            "autoExportFormat": "mp3",
            "autoExportTitleMode": "original",
        });
        set_settings(&state, settings).await;
        // Prime last-config tracking so subsequent reservations are not cleared as a config change.
        auto_export(&state).await.unwrap();

        store_audio(&state, "u/a.mp3", &fixture()).await;
        store_audio(&state, "u/b.mp3", &fixture()).await;
        add_recording(&state, "a", "u/a.mp3", true).await;
        add_recording(&state, "b", "u/b.mp3", true).await;

        // Place unrelated bytes at `Team sync.mp3` and reserve it on recording `a`.
        let unrelated = folder.join("Team sync.mp3");
        std::fs::write(&unrelated, b"unrelated-user-file").unwrap();
        // Place an iCloud eviction stub at `Team sync (2).mp3`.
        std::fs::write(folder.join(".Team sync (2).mp3.icloud"), b"stub").unwrap();
        // Recording `b` reserves `Team sync (3).mp3`.
        let b_reserved = folder.join("Team sync (3).mp3");
        sqlx::query("UPDATE recordings SET auto_export_target = ? WHERE id = 'a'")
            .bind(state.config.field_key.encrypt(&unrelated.to_string_lossy()))
            .execute(&state.db)
            .await
            .unwrap();
        sqlx::query("UPDATE recordings SET auto_export_target = ? WHERE id = 'b'")
            .bind(
                state
                    .config
                    .field_key
                    .encrypt(&b_reserved.to_string_lossy()),
            )
            .execute(&state.db)
            .await
            .unwrap();

        auto_export(&state).await.unwrap();

        // Recording `a` refused to hijack the unrelated file, skipped the `.icloud` stub and `b`'s reservation.
        assert_eq!(std::fs::read(&unrelated).unwrap(), b"unrelated-user-file");
        assert!(folder.join("Team sync (4).mp3").exists());
        assert!(folder.join("Team sync (3).mp3").exists());
        let a_path: String =
            sqlx::query_scalar("SELECT auto_export_path FROM recordings WHERE id = 'a'")
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(
            state.config.field_key.decrypt(&a_path).unwrap(),
            folder.join("Team sync (4).mp3").to_string_lossy()
        );
    }

    #[tokio::test]
    async fn reexport_outdated_drops_stale_clash_suffix_when_canonical_name_is_free() {
        let (state, dir) = desktop_state(json!({})).await;
        let folder = dir.path().join("out");
        tokio::fs::create_dir_all(&folder).await.unwrap();
        store_audio(&state, "u/a.mp3", &fixture()).await;
        add_recording(&state, "a", "u/a.mp3", true).await;
        let old = folder.join("Team sync (2).mp3");
        std::fs::copy(fixture(), &old).unwrap();
        let settings = json!({
            "autoExport": true,
            "autoExportFolder": folder.to_string_lossy(),
            "autoExportFormat": "ogg",
            "autoExportTitleMode": "original",
        });
        set_settings(&state, settings).await;
        sqlx::query("UPDATE recordings SET auto_export_path = ? WHERE id = 'a'")
            .bind(state.config.field_key.encrypt(&old.to_string_lossy()))
            .execute(&state.db)
            .await
            .unwrap();

        auto_export(&state).await.unwrap();
        assert!(!old.exists());
        assert!(folder.join("Team sync.ogg").exists());
        assert!(!folder.join("Team sync (2).ogg").exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn clear_hidden_flag_clears_uf_hidden_after_rename() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join(".staging.partial");
        let dest = dir.path().join("2026-12-12.ogg");
        std::fs::write(&tmp, b"audio").unwrap();

        let c_tmp = CString::new(tmp.as_os_str().as_bytes()).unwrap();
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            assert_eq!(libc::stat(c_tmp.as_ptr(), &mut st), 0);
            assert_eq!(
                libc::chflags(c_tmp.as_ptr(), st.st_flags | libc::UF_HIDDEN),
                0
            );
        }

        std::fs::rename(&tmp, &dest).unwrap();
        let c_dest = CString::new(dest.as_os_str().as_bytes()).unwrap();
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            assert_eq!(libc::stat(c_dest.as_ptr(), &mut st), 0);
            assert_ne!(
                st.st_flags & libc::UF_HIDDEN,
                0,
                "rename preserves UF_HIDDEN on macOS"
            );
        }

        clear_hidden_flag(&dest);
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            assert_eq!(libc::stat(c_dest.as_ptr(), &mut st), 0);
            assert_eq!(
                st.st_flags & libc::UF_HIDDEN,
                0,
                "clear_hidden_flag must remove UF_HIDDEN"
            );
        }
    }

    #[tokio::test]
    async fn a_file_in_the_old_format_is_reexported_and_the_old_one_goes() {
        let (state, dir) = desktop_state(json!({})).await;
        let folder = dir.path().join("out");
        tokio::fs::create_dir_all(&folder).await.unwrap();
        store_audio(&state, "u/a.mp3", &fixture()).await;
        add_recording(&state, "a", "u/a.mp3", true).await;
        // An export written by an earlier version: the true extension was kept.
        let old = folder.join("Team sync.opus");
        std::fs::copy(fixture(), &old).unwrap();
        let settings = json!({
            "autoExport": true,
            "autoExportFolder": folder.to_string_lossy(),
            "autoExportFormat": "ogg",
            "autoExportTitleMode": "original",
        });
        sqlx::query("UPDATE user_settings SET data = ? WHERE user_id = 'u'")
            .bind(settings.to_string())
            .execute(&state.db)
            .await
            .unwrap();
        sqlx::query("UPDATE recordings SET auto_export_path = ? WHERE id = 'a'")
            .bind(state.config.field_key.encrypt(&old.to_string_lossy()))
            .execute(&state.db)
            .await
            .unwrap();

        auto_export(&state).await.unwrap();
        assert!(
            !old.exists(),
            "the old file goes after the new one is written"
        );
        let written = folder.join("Team sync.ogg");
        assert!(written.exists());
        assert!(std::fs::read(&written).unwrap().starts_with(b"OggS"));
    }

    #[tokio::test]
    async fn a_user_renamed_export_is_not_reexported() {
        let (state, dir) = desktop_state(json!({})).await;
        let folder = dir.path().join("out");
        tokio::fs::create_dir_all(&folder).await.unwrap();
        store_audio(&state, "u/a.mp3", &fixture()).await;
        add_recording(&state, "a", "u/a.mp3", true).await;
        let renamed = folder.join("My own name.opus");
        std::fs::copy(fixture(), &renamed).unwrap();
        let settings = json!({
            "autoExport": true,
            "autoExportFolder": folder.to_string_lossy(),
            "autoExportFormat": "ogg",
            "autoExportTitleMode": "original",
        });
        sqlx::query("UPDATE user_settings SET data = ? WHERE user_id = 'u'")
            .bind(settings.to_string())
            .execute(&state.db)
            .await
            .unwrap();
        sqlx::query("UPDATE recordings SET auto_export_path = ? WHERE id = 'a'")
            .bind(state.config.field_key.encrypt(&renamed.to_string_lossy()))
            .execute(&state.db)
            .await
            .unwrap();

        auto_export(&state).await.unwrap();
        assert!(renamed.exists(), "a name the user chose is left alone");
    }

    #[tokio::test]
    async fn an_original_title_does_not_rename_the_date_file() {
        let (state, dir) = desktop_state(json!({})).await;
        let folder = dir.path().join("out");
        let settings = json!({
            "autoExport": true,
            "autoExportFolder": folder.to_string_lossy(),
            "autoExportFormat": "mp3",
            "autoExportTitleMode": "ai",
        });
        sqlx::query("UPDATE user_settings SET data = ? WHERE user_id = 'u'")
            .bind(settings.to_string())
            .execute(&state.db)
            .await
            .unwrap();
        store_audio(&state, "u/a.mp3", &fixture()).await;
        add_recording(&state, "a", "u/a.mp3", true).await;

        auto_export(&state).await.unwrap();
        auto_export(&state).await.unwrap();
        let day = date_stem(1_792_305_000_000).await;
        assert!(
            folder.join(format!("{day}.mp3")).exists(),
            "the date name stays while the title is not from AI"
        );
        assert!(
            !folder.join("Team sync.mp3").exists(),
            "an original title must not rename the file"
        );
    }

    #[tokio::test]
    async fn an_ai_title_renames_the_date_file() {
        let (state, dir) = desktop_state(json!({})).await;
        let folder = dir.path().join("out");
        let settings = json!({
            "autoExport": true,
            "autoExportFolder": folder.to_string_lossy(),
            "autoExportFormat": "mp3",
            "autoExportTitleMode": "ai",
        });
        sqlx::query("UPDATE user_settings SET data = ? WHERE user_id = 'u'")
            .bind(settings.to_string())
            .execute(&state.db)
            .await
            .unwrap();
        store_audio(&state, "u/a.mp3", &fixture()).await;
        add_recording(&state, "a", "u/a.mp3", true).await;
        auto_export(&state).await.unwrap();
        let day = date_stem(1_792_305_000_000).await;
        assert!(folder.join(format!("{day}.mp3")).exists());

        sqlx::query("UPDATE recordings SET title_source = 'ai' WHERE id = 'a'")
            .execute(&state.db)
            .await
            .unwrap();
        auto_export(&state).await.unwrap();
        assert!(!folder.join(format!("{day}.mp3")).exists());
        assert!(folder.join("Team sync.mp3").exists());
    }

    #[test]
    fn extension_is_not_repeated() {
        assert_eq!(strip_extension("recording.mp3", "mp3"), "recording");
        assert_eq!(strip_extension("recording.MP3", "mp3"), "recording");
        assert_eq!(strip_extension("recording.ogg", "mp3"), "recording.ogg");
    }

    /// Writes an Ogg/Opus file into storage and adds a recording that points at it.
    async fn store_opus(state: &crate::AppState, dir: &std::path::Path, id: &str) -> PathBuf {
        let source = dir.join("source.opus");
        let made = tokio::process::Command::new(&state.config.ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i"])
            .arg("sine=frequency=440:duration=1")
            .args(["-c:a", "libopus", "-f", "ogg"])
            .arg(&source)
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(made, "the test needs ffmpeg to make an Ogg/Opus file");
        let key = format!("u/{id}.opus");
        store_audio(state, &key, &source).await;
        add_recording(state, id, &key, true).await;
        source
    }

    async fn original_settings(folder: &std::path::Path, mode: &str) -> serde_json::Value {
        json!({
            "autoExport": true,
            "autoExportFolder": folder.to_string_lossy(),
            "autoExportFormat": "original",
            "autoExportTitleMode": mode,
        })
    }

    async fn set_settings(state: &crate::AppState, settings: serde_json::Value) {
        sqlx::query("UPDATE user_settings SET data = ? WHERE user_id = 'u'")
            .bind(settings.to_string())
            .execute(&state.db)
            .await
            .unwrap();
    }

    fn names(folder: &std::path::Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(folder)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn original_format_saves_an_opus_file_as_ogg_byte_for_byte() {
        let (state, dir) = desktop_state(json!({})).await;
        let folder = dir.path().join("out");
        let source = store_opus(&state, dir.path(), "a").await;
        set_settings(&state, original_settings(&folder, "original").await).await;

        auto_export(&state).await.unwrap();
        assert_eq!(names(&folder), ["Team sync.ogg"]);
        let written = std::fs::read(folder.join("Team sync.ogg")).unwrap();
        assert!(written.starts_with(b"OggS"));
        assert_eq!(
            written,
            std::fs::read(&source).unwrap(),
            "the bytes are the stored file's, not a re-encode"
        );

        // A second pass is quiet: one file, and no `.opus` beside it.
        auto_export(&state).await.unwrap();
        assert_eq!(names(&folder), ["Team sync.ogg"]);
    }

    #[tokio::test]
    async fn a_previous_opus_export_is_renamed_to_ogg_without_a_copy() {
        let (state, dir) = desktop_state(json!({})).await;
        let folder = dir.path().join("out");
        tokio::fs::create_dir_all(&folder).await.unwrap();
        let source = store_opus(&state, dir.path(), "a").await;
        // An export written by an earlier version: the stored extension was kept.
        let old = folder.join("Team sync.opus");
        std::fs::copy(&source, &old).unwrap();
        set_settings(&state, original_settings(&folder, "original").await).await;
        sqlx::query("UPDATE recordings SET auto_export_path = ? WHERE id = 'a'")
            .bind(state.config.field_key.encrypt(&old.to_string_lossy()))
            .execute(&state.db)
            .await
            .unwrap();

        auto_export(&state).await.unwrap();
        assert_eq!(names(&folder), ["Team sync.ogg"]);
        assert_eq!(
            std::fs::read(folder.join("Team sync.ogg")).unwrap(),
            std::fs::read(&source).unwrap()
        );

        // A repeated pass does not rename again or add a numbered copy.
        auto_export(&state).await.unwrap();
        assert_eq!(names(&folder), ["Team sync.ogg"]);
    }

    #[tokio::test]
    async fn a_changed_previous_opus_export_is_left_alone() {
        let (state, dir) = desktop_state(json!({})).await;
        let folder = dir.path().join("out");
        tokio::fs::create_dir_all(&folder).await.unwrap();
        let source = store_opus(&state, dir.path(), "a").await;
        let old = folder.join("Team sync.opus");
        // The user edited the exported file, so it no longer matches the stored audio.
        let mut edited = std::fs::read(&source).unwrap();
        edited.extend_from_slice(b"edited");
        std::fs::write(&old, &edited).unwrap();
        set_settings(&state, original_settings(&folder, "original").await).await;
        sqlx::query("UPDATE recordings SET auto_export_path = ? WHERE id = 'a'")
            .bind(state.config.field_key.encrypt(&old.to_string_lossy()))
            .execute(&state.db)
            .await
            .unwrap();

        auto_export(&state).await.unwrap();
        assert_eq!(names(&folder), ["Team sync.opus"]);
        assert_eq!(std::fs::read(&old).unwrap(), edited);
    }

    #[tokio::test]
    async fn a_previous_opus_export_under_a_user_name_is_left_alone() {
        let (state, dir) = desktop_state(json!({})).await;
        let folder = dir.path().join("out");
        tokio::fs::create_dir_all(&folder).await.unwrap();
        let source = store_opus(&state, dir.path(), "a").await;
        let renamed = folder.join("My own name.opus");
        std::fs::copy(&source, &renamed).unwrap();
        set_settings(&state, original_settings(&folder, "original").await).await;
        sqlx::query("UPDATE recordings SET auto_export_path = ? WHERE id = 'a'")
            .bind(state.config.field_key.encrypt(&renamed.to_string_lossy()))
            .execute(&state.db)
            .await
            .unwrap();

        auto_export(&state).await.unwrap();
        assert_eq!(names(&folder), ["My own name.opus"]);
    }

    #[tokio::test]
    async fn an_ogg_taken_by_the_user_makes_the_rename_step_aside() {
        let (state, dir) = desktop_state(json!({})).await;
        let folder = dir.path().join("out");
        tokio::fs::create_dir_all(&folder).await.unwrap();
        let source = store_opus(&state, dir.path(), "a").await;
        let old = folder.join("Team sync.opus");
        std::fs::copy(&source, &old).unwrap();
        // Another file already holds the target name.
        let other = folder.join("Team sync.ogg");
        std::fs::write(&other, b"not the recording").unwrap();
        set_settings(&state, original_settings(&folder, "original").await).await;
        sqlx::query("UPDATE recordings SET auto_export_path = ? WHERE id = 'a'")
            .bind(state.config.field_key.encrypt(&old.to_string_lossy()))
            .execute(&state.db)
            .await
            .unwrap();

        auto_export(&state).await.unwrap();
        assert_eq!(names(&folder), ["Team sync (2).ogg", "Team sync.ogg"]);
        assert_eq!(std::fs::read(&other).unwrap(), b"not the recording");
        assert!(!old.exists());
    }

    #[tokio::test]
    async fn shared_or_modified_old_export_is_preserved_and_bad_ciphertext_fails_closed() {
        let (state, dir) = desktop_state(json!({})).await;
        let folder = dir.path().join("out");
        tokio::fs::create_dir_all(&folder).await.unwrap();
        store_audio(&state, "u/a.mp3", &fixture()).await;
        add_recording(&state, "a", "u/a.mp3", true).await;

        // Export recording `a` as mp3 first.
        let mp3_settings = json!({
            "autoExport": true,
            "autoExportFolder": folder.to_string_lossy(),
            "autoExportFormat": "mp3",
            "autoExportTitleMode": "date",
        });
        set_settings(&state, mp3_settings).await;
        auto_export(&state).await.unwrap();
        let day = date_stem(1_792_305_000_000).await;
        let shared = folder.join(format!("{day}.mp3"));
        assert!(shared.exists());

        // Another recording claims the exact same path as a `local_folder` audio file, and a
        // `zip_imports` row also claims it.
        sqlx::query(
            "INSERT INTO recordings (id, user_id, device_sn, plaud_file_id, filename, duration, start_time, end_time, \
             filesize, file_md5, storage_type, storage_path, downloaded_at, plaud_version, is_trash, created_at, \
             updated_at, title_source, auto_export_eligible) \
             VALUES ('b', 'u', 'local', 'local-b', ?, 3000, 1_792_305_000_000, 1_792_305_003_000, 10, '', 'local_folder', ?, 0, '1', 0, 1, 1, 'original', 0)",
        )
        .bind(state.config.field_key.encrypt("Local audio"))
        .bind(shared.to_string_lossy().as_ref())
        .execute(&state.db)
        .await
        .unwrap();

        // AI title rename must refuse to move the shared path.
        sqlx::query("UPDATE recordings SET title_source = 'ai' WHERE id = 'a'")
            .execute(&state.db)
            .await
            .unwrap();
        set_settings(
            &state,
            json!({
                "autoExport": true,
                "autoExportFolder": folder.to_string_lossy(),
                "autoExportFormat": "mp3",
                "autoExportTitleMode": "ai",
            }),
        )
        .await;
        auto_export(&state).await.unwrap();
        assert!(
            shared.exists(),
            "shared local_folder file must never be moved"
        );

        // Format switch to ogg must write a new `.ogg` and leave the shared `.mp3` intact.
        set_settings(
            &state,
            json!({
                "autoExport": true,
                "autoExportFolder": folder.to_string_lossy(),
                "autoExportFormat": "ogg",
                "autoExportTitleMode": "date",
            }),
        )
        .await;
        auto_export(&state).await.unwrap();
        assert!(
            shared.exists(),
            "shared local_folder file must never be deleted"
        );
        assert!(folder.join(format!("{day}.ogg")).exists());

        // Corrupted ciphertext in another row must fail closed instead of returning an empty set.
        sqlx::query("UPDATE recordings SET auto_export_path = 'v1:bad:cipher:text' WHERE id = 'b'")
            .execute(&state.db)
            .await
            .unwrap();
        let excluded = HashSet::from(["a"]);
        assert!(
            claimed_paths_except(&state.db, &state, "u", &excluded, None)
                .await
                .is_err(),
            "corrupted ciphertext must fail closed"
        );
    }

    #[tokio::test]
    async fn backoff_queue_does_not_starve_recording_56_and_isolates_users() {
        let (state, dir) = desktop_state(json!({})).await;
        let folder = dir.path().join("out");
        let folder2 = dir.path().join("out2");
        let settings = json!({
            "autoExport": true,
            "autoExportFolder": folder.to_string_lossy(),
            "autoExportFormat": "mp3",
            "autoExportTitleMode": "original",
        });
        set_settings(&state, settings).await;
        sqlx::query("INSERT INTO users (id, email, created_at, updated_at) VALUES ('u2', 'u2@example.test', 0, 0)")
            .execute(&state.db)
            .await
            .unwrap();
        sqlx::query("INSERT INTO user_settings (user_id, data, updated_at) VALUES ('u2', ?, 0)")
            .bind(
                json!({
                    "autoExport": true,
                    "autoExportFolder": folder2.to_string_lossy(),
                    "autoExportFormat": "mp3",
                    "autoExportTitleMode": "original",
                })
                .to_string(),
            )
            .execute(&state.db)
            .await
            .unwrap();

        let key = &state.config.field_key;
        for i in 0..55i64 {
            let id = format!("fail-{i:02}");
            sqlx::query(
                "INSERT INTO recordings (id, user_id, device_sn, plaud_file_id, filename, duration, start_time, end_time, \
                 filesize, file_md5, storage_type, storage_path, downloaded_at, plaud_version, is_trash, created_at, \
                 updated_at, title_source, auto_export_eligible) \
                 VALUES (?, 'u', 'SN-1', ?, ?, 3000, 1_792_305_000_000, 1_792_305_003_000, 10, '', 'local', ?, 0, '1', 0, ?, ?, 'original', 1)",
            )
            .bind(&id)
            .bind(&id)
            .bind(key.encrypt(&format!("Broken {i}")))
            .bind(format!("u/missing-{i}.mp3"))
            .bind(1_000 + i)
            .bind(1_000 + i)
            .execute(&state.db)
            .await
            .unwrap();
        }
        // Recording #56 has valid audio and a later `created_at` than all 55 failing rows.
        store_audio(&state, "u/healthy-56.mp3", &fixture()).await;
        sqlx::query(
            "INSERT INTO recordings (id, user_id, device_sn, plaud_file_id, filename, duration, start_time, end_time, \
             filesize, file_md5, storage_type, storage_path, downloaded_at, plaud_version, is_trash, created_at, \
             updated_at, title_source, auto_export_eligible) \
             VALUES ('healthy-56', 'u', 'SN-1', 'healthy-56', ?, 3000, 1_792_305_000_000, 1_792_305_003_000, 10, '', 'local', 'u/healthy-56.mp3', 0, '1', 0, 2000, 2000, 'original', 1)",
        )
        .bind(key.encrypt("Healthy 56"))
        .execute(&state.db)
        .await
        .unwrap();

        // Failing row for second user `u2` to verify per-user backoff isolation.
        sqlx::query(
            "INSERT INTO recordings (id, user_id, device_sn, plaud_file_id, filename, duration, start_time, end_time, \
             filesize, file_md5, storage_type, storage_path, downloaded_at, plaud_version, is_trash, created_at, \
             updated_at, title_source, auto_export_eligible) \
             VALUES ('u2-fail', 'u2', 'SN-2', 'u2-fail', ?, 3000, 1_792_305_000_000, 1_792_305_003_000, 10, '', 'local', 'u2/missing.mp3', 0, '1', 0, 1000, 1000, 'original', 1)",
        )
        .bind(key.encrypt("U2 Broken"))
        .execute(&state.db)
        .await
        .unwrap();

        let t0 = 1_850_000_000_000i64;
        auto_export_at(&state, t0).await.unwrap();
        assert!(!folder.join("Healthy 56.mp3").exists());
        assert!(is_in_backoff(&state, "u2", "u2-fail", t0 + 10_000));

        // Second pass while the first 50 rows are still in cooldown must reach and export #56.
        auto_export_at(&state, t0 + 10_000).await.unwrap();
        assert!(
            folder.join("Healthy 56.mp3").exists(),
            "healthy recording after 55 failing rows must not be starved"
        );

        // Changing settings for `u` clears only `u`'s backoffs and leaves `u2` untouched.
        set_settings(
            &state,
            json!({
                "autoExport": true,
                "autoExportFolder": folder.to_string_lossy(),
                "autoExportFormat": "ogg",
                "autoExportTitleMode": "original",
            }),
        )
        .await;
        reset_attempts_on_change(&state, "u", &folder, "ogg")
            .await
            .unwrap();
        assert!(!is_in_backoff(&state, "u", "fail-00", t0 + 10_000));
        assert!(is_in_backoff(&state, "u2", "u2-fail", t0 + 10_000));
    }

    #[tokio::test]
    async fn publish_no_overwrite_refuses_existing_file_and_steps_aside() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("Note.ogg");
        std::fs::write(&existing, b"foreign-bytes").unwrap();
        let tmp = dir.path().join(".staging.partial");
        std::fs::write(&tmp, b"new-export-bytes").unwrap();

        let err = publish_no_overwrite(&tmp, &existing).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&existing).unwrap(), b"foreign-bytes");

        let empty = HashSet::new();
        let published = publish_unique_no_overwrite(&tmp, dir.path(), "Note", "ogg", None, &empty)
            .await
            .unwrap();
        assert_eq!(published, dir.path().join("Note (2).ogg"));
        assert_eq!(std::fs::read(&existing).unwrap(), b"foreign-bytes");
        assert_eq!(std::fs::read(&published).unwrap(), b"new-export-bytes");
    }

    #[tokio::test]
    async fn reexport_preserves_original_file_modified_in_place_after_verification() {
        use std::io::Write;

        let (state, dir) = desktop_state(json!({})).await;
        let folder = dir.path().join("out");
        std::fs::create_dir_all(&folder).unwrap();

        let ogg_src = dir.path().join("tone.ogg");
        assert!(media::to_ogg_opus(&state.config.ffmpeg, &fixture(), &ogg_src).await);
        store_audio(&state, "u/inplace.ogg", &ogg_src).await;

        let orig_export = folder.join("InPlace.ogg");
        let orig_sha = copy_and_sha256(&ogg_src, &orig_export).await.unwrap();
        let orig_enc = state
            .config
            .field_key
            .encrypt(&orig_export.to_string_lossy());
        sqlx::query(
            "INSERT INTO recordings (id, user_id, device_sn, plaud_file_id, filename, duration, start_time, end_time, \
             filesize, file_md5, storage_type, storage_path, downloaded_at, plaud_version, is_trash, created_at, \
             updated_at, title_source, auto_export_eligible, auto_export_path, auto_export_sha256) \
             VALUES ('rec-inplace', 'u', 'SN-1', 'rec-inplace', ?, 3000, 1_792_305_000_000, 1_792_305_003_000, 10, '', \
             'local', 'u/inplace.ogg', 0, '1', 0, 1000, 1000, 'original', 1, ?, ?)",
        )
        .bind(state.config.field_key.encrypt("InPlace"))
        .bind(&orig_enc)
        .bind(&orig_sha)
        .execute(&state.db)
        .await
        .unwrap();

        set_settings(
            &state,
            json!({
                "autoExport": true,
                "autoExportFolder": folder.to_string_lossy(),
                "autoExportFormat": "mp3",
                "autoExportTitleMode": "original",
            }),
        )
        .await;

        // Deterministic pause point: right after verification and before transcoding/cleanup,
        // append bytes in place (same inode) to simulate a concurrent user edit.
        let marker = b"\nuser-edited-in-place";
        BEFORE_REEXPORT_STAGE_HOOK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                orig_export.clone(),
                Box::new(move |p: &Path| {
                    let mut f = std::fs::OpenOptions::new().append(true).open(p).unwrap();
                    f.write_all(marker).unwrap();
                    f.flush().unwrap();
                }),
            );

        auto_export_at(&state, 1_860_000_000_000).await.unwrap();

        assert!(
            orig_export.exists(),
            "in-place modified original file must be preserved instead of deleted"
        );
        let kept = std::fs::read(&orig_export).unwrap();
        assert!(kept.ends_with(marker));
        let new_mp3 = folder.join("InPlace.mp3");
        assert!(new_mp3.exists());
        let saved_enc: String =
            sqlx::query_scalar("SELECT auto_export_path FROM recordings WHERE id = 'rec-inplace'")
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(
            decrypt_path(&state, &saved_enc).as_deref(),
            Some(new_mp3.to_string_lossy().as_ref())
        );
    }

    #[tokio::test]
    async fn normalize_opus_creates_numbered_ogg_when_identical_base_ogg_is_claimed() {
        let (state, dir) = desktop_state(json!({})).await;
        let folder = dir.path().join("out");
        std::fs::create_dir_all(&folder).unwrap();

        let ogg_src = dir.path().join("same.ogg");
        assert!(media::to_ogg_opus(&state.config.ffmpeg, &fixture(), &ogg_src).await);
        store_audio(&state, "u/same-1.opus", &ogg_src).await;
        store_audio(&state, "u/same-2.opus", &ogg_src).await;

        let claimed_ogg = folder.join("SameTitle.ogg");
        let claimed_sha = copy_and_sha256(&ogg_src, &claimed_ogg).await.unwrap();
        let old_opus = folder.join("SameTitle.opus");
        let old_sha = copy_and_sha256(&ogg_src, &old_opus).await.unwrap();

        sqlx::query(
            "INSERT INTO recordings (id, user_id, device_sn, plaud_file_id, filename, duration, start_time, end_time, \
             filesize, file_md5, storage_type, storage_path, downloaded_at, plaud_version, is_trash, created_at, \
             updated_at, title_source, auto_export_eligible, auto_export_path, auto_export_sha256) \
             VALUES ('rec-owner', 'u', 'SN-1', 'rec-owner', ?, 3000, 1_792_305_000_000, 1_792_305_003_000, 10, '', \
             'local', 'u/same-1.opus', 0, '1', 0, 1000, 1000, 'original', 1, ?, ?)",
        )
        .bind(state.config.field_key.encrypt("SameTitle"))
        .bind(state.config.field_key.encrypt(&claimed_ogg.to_string_lossy()))
        .bind(&claimed_sha)
        .execute(&state.db)
        .await
        .unwrap();

        sqlx::query(
            "INSERT INTO recordings (id, user_id, device_sn, plaud_file_id, filename, duration, start_time, end_time, \
             filesize, file_md5, storage_type, storage_path, downloaded_at, plaud_version, is_trash, created_at, \
             updated_at, title_source, auto_export_eligible, auto_export_path, auto_export_sha256) \
             VALUES ('rec-migrate', 'u', 'SN-1', 'rec-migrate', ?, 3000, 1_792_305_000_000, 1_792_305_003_000, 10, '', \
             'local', 'u/same-2.opus', 0, '1', 0, 1001, 1001, 'original', 1, ?, ?)",
        )
        .bind(state.config.field_key.encrypt("SameTitle"))
        .bind(state.config.field_key.encrypt(&old_opus.to_string_lossy()))
        .bind(&old_sha)
        .execute(&state.db)
        .await
        .unwrap();

        set_settings(
            &state,
            json!({
                "autoExport": true,
                "autoExportFolder": folder.to_string_lossy(),
                "autoExportFormat": "original",
                "autoExportTitleMode": "original",
            }),
        )
        .await;

        auto_export_at(&state, 1_860_000_000_000).await.unwrap();

        let expected_second = folder.join("SameTitle (2).ogg");
        assert!(claimed_ogg.exists());
        assert!(
            expected_second.exists(),
            "byte-identical claimed base .ogg must migrate to (2).ogg instead of skipping"
        );
        assert!(!old_opus.exists());
        let migrated_enc: String =
            sqlx::query_scalar("SELECT auto_export_path FROM recordings WHERE id = 'rec-migrate'")
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(
            decrypt_path(&state, &migrated_enc).as_deref(),
            Some(expected_second.to_string_lossy().as_ref())
        );
    }

    #[tokio::test]
    async fn restore_backup_no_overwrite_preserves_concurrent_arrival_and_backup() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("Note.ogg");
        let backup = dir.path().join(".backup.partial");
        std::fs::write(&dest, b"concurrent-arrival").unwrap();
        std::fs::write(&backup, b"original-backup").unwrap();

        let err = restore_backup_no_overwrite(&backup, &dest)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&dest).unwrap(), b"concurrent-arrival");
        assert_eq!(std::fs::read(&backup).unwrap(), b"original-backup");
    }

    #[tokio::test]
    async fn reexport_outdated_recognizes_title_ending_in_target_extension() {
        let (state, dir) = desktop_state(json!({})).await;
        let folder = dir.path().join("out");
        std::fs::create_dir_all(&folder).unwrap();

        let src = fixture();
        store_audio(&state, "u/meeting-ogg.mp3", &src).await;
        let old_mp3 = folder.join("Meeting.ogg.mp3");
        let old_sha = copy_and_sha256(&src, &old_mp3).await.unwrap();

        sqlx::query(
            "INSERT INTO recordings (id, user_id, device_sn, plaud_file_id, filename, duration, start_time, end_time, \
             filesize, file_md5, storage_type, storage_path, downloaded_at, plaud_version, is_trash, created_at, \
             updated_at, title_source, auto_export_eligible, auto_export_path, auto_export_sha256) \
             VALUES ('rec-ext-title', 'u', 'SN-1', 'rec-ext-title', ?, 3000, 1_792_305_000_000, 1_792_305_003_000, 10, '', \
             'local', 'u/meeting-ogg.mp3', 0, '1', 0, 1000, 1000, 'original', 1, ?, ?)",
        )
        .bind(state.config.field_key.encrypt("Meeting.ogg"))
        .bind(state.config.field_key.encrypt(&old_mp3.to_string_lossy()))
        .bind(&old_sha)
        .execute(&state.db)
        .await
        .unwrap();

        set_settings(
            &state,
            json!({
                "autoExport": true,
                "autoExportFolder": folder.to_string_lossy(),
                "autoExportFormat": "ogg",
                "autoExportTitleMode": "original",
            }),
        )
        .await;

        auto_export_at(&state, 1_860_000_000_000).await.unwrap();

        let new_ogg = folder.join("Meeting.ogg");
        assert!(new_ogg.exists());
        assert!(!old_mp3.exists());
        let saved_enc: String = sqlx::query_scalar(
            "SELECT auto_export_path FROM recordings WHERE id = 'rec-ext-title'",
        )
        .fetch_one(&state.db)
        .await
        .unwrap();
        assert_eq!(
            decrypt_path(&state, &saved_enc).as_deref(),
            Some(new_ogg.to_string_lossy().as_ref())
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn clear_hidden_flag_does_not_follow_symlinks() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim.ogg");
        let link = dir.path().join("link.ogg");
        std::fs::write(&victim, b"secret").unwrap();
        symlink(&victim, &link).unwrap();

        let c_victim = CString::new(victim.as_os_str().as_bytes()).unwrap();
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            assert_eq!(libc::stat(c_victim.as_ptr(), &mut st), 0);
            assert_eq!(
                libc::chflags(c_victim.as_ptr(), st.st_flags | libc::UF_HIDDEN),
                0
            );
        }

        clear_hidden_flag(&link);
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            assert_eq!(libc::stat(c_victim.as_ptr(), &mut st), 0);
            assert_ne!(
                st.st_flags & libc::UF_HIDDEN,
                0,
                "clear_hidden_flag must never follow symlinks"
            );
        }
    }
}
