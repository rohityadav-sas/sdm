//! On-disk state: target paths, the `.part.json` resume file, disk space.

use crate::Error;
use crate::probe::{Probe, same_signed_resource};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

/// Sentinel written into SDM-owned `.part.lock` files so SDM never modifies or
/// deletes an unrelated pre-existing file that happens to share the `.part.lock` name.
const LOCK_MAGIC: &[u8] = b"SDM-LOCK-v1\n";

fn has_lock_magic(file: &mut File) -> std::io::Result<bool> {
    file.seek(SeekFrom::Start(0))?;
    let mut buf = [0u8; 32];
    let mut n = 0usize;
    while n < buf.len() {
        let r = file.read(&mut buf[n..])?;
        if r == 0 {
            break;
        }
        n += r;
    }
    Ok(&buf[..n] == LOCK_MAGIC)
}

/// Process-local registry of active `.part.lock` canonical keys so two concurrent
/// tasks in the same process never collide even on filesystems with per-process locks.
static ACTIVE_LOCKS: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

fn lock_registry_key_in(dir: &Path, lock_path: &Path) -> PathBuf {
    let canon_dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    match lock_path.file_name() {
        Some(name) => canon_dir.join(name),
        None => lock_path.to_path_buf(),
    }
}

struct RegistryGuard(PathBuf);

impl Drop for RegistryGuard {
    fn drop(&mut self) {
        ACTIVE_LOCKS.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0);
    }
}

/// Exclusive lock held for the lifetime of an active download (HTTP or HLS).
/// Combines an in-process registry with an OS advisory exclusive file lock
/// (`File::try_lock`), so locks are released automatically on drop, cancel, or crash.
/// Only creates new lockfiles or adopts stale files bearing [`LOCK_MAGIC`].
pub struct ActiveLock {
    key: PathBuf,
    path: PathBuf,
    file: Option<File>,
}

impl ActiveLock {
    /// Acquire an exclusive in-process + OS `.part.lock` guard for `dest`.
    /// Returns `Ok(None)` if another task/process already holds the lock or if a
    /// foreign (non-SDM) `.part.lock` exists at that path.
    pub fn try_acquire_path(dest: &Path) -> std::io::Result<Option<Self>> {
        let dir = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        Self::try_acquire(dir, dest)
    }

    fn try_acquire(dir: &Path, dest: &Path) -> std::io::Result<Option<Self>> {
        let path = with_suffix(dest, ".part.lock");
        let key = lock_registry_key_in(dir, &path);
        {
            let mut active = ACTIVE_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
            if !active.insert(key.clone()) {
                return Ok(None);
            }
        }
        let open_and_lock = || -> std::io::Result<Option<File>> {
            for _ in 0..4 {
                match OpenOptions::new().create_new(true).read(true).write(true).open(&path) {
                    Ok(mut f) => match f.try_lock() {
                        Ok(()) => {
                            if let Err(e) = f.write_all(LOCK_MAGIC).and_then(|()| f.flush()) {
                                #[cfg(unix)]
                                {
                                    let _ = std::fs::remove_file(&path);
                                    drop(f);
                                }
                                #[cfg(not(unix))]
                                {
                                    drop(f);
                                    let _ = std::fs::remove_file(&path);
                                }
                                return Err(e);
                            }
                            return Ok(Some(f));
                        }
                        Err(TryLockError::WouldBlock) => return Ok(None),
                        Err(TryLockError::Error(e)) => return Err(e),
                    },
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                        // Probe read-only first so unrelated/read-only files are never touched.
                        match File::open(&path) {
                            Ok(mut ro) => {
                                if !has_lock_magic(&mut ro).unwrap_or(false) {
                                    return Ok(None);
                                }
                            }
                            Err(e) if e.kind() == ErrorKind::NotFound => continue,
                            Err(_) => return Ok(None),
                        }
                        let mut f = match OpenOptions::new().read(true).write(true).open(&path) {
                            Ok(f) => f,
                            Err(e) if e.kind() == ErrorKind::NotFound => continue,
                            Err(_) => return Ok(None),
                        };
                        match f.try_lock() {
                            Ok(()) => {
                                if has_lock_magic(&mut f)? {
                                    return Ok(Some(f));
                                }
                                // Content is no longer an SDM lockfile: leave it untouched.
                                return Ok(None);
                            }
                            Err(TryLockError::WouldBlock) => return Ok(None),
                            Err(TryLockError::Error(e)) => return Err(e),
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(None)
        };
        match open_and_lock() {
            Ok(Some(file)) => Ok(Some(Self { key, path, file: Some(file) })),
            Ok(None) => {
                ACTIVE_LOCKS.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
                Ok(None)
            }
            Err(e) => {
                ACTIVE_LOCKS.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
                Err(e)
            }
        }
    }
}

impl Drop for ActiveLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // Remove only if `self.path` still refers to the exact same inode we hold
            // locked, so an externally renamed/replaced file at `self.path` is never deleted.
            if let Some(ref f) = self.file
                && let (Ok(fm), Ok(pm)) = (f.metadata(), std::fs::symlink_metadata(&self.path))
                && fm.dev() == pm.dev()
                && fm.ino() == pm.ino()
            {
                let _ = std::fs::remove_file(&self.path);
            }
            drop(self.file.take());
        }
        #[cfg(not(unix))]
        {
            drop(self.file.take());
            if let Ok(mut f) = OpenOptions::new().read(true).write(true).open(&self.path)
                && f.try_lock().is_ok()
                && has_lock_magic(&mut f).unwrap_or(false)
            {
                drop(f);
                let _ = std::fs::remove_file(&self.path);
            }
        }
        ACTIVE_LOCKS.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub(crate) struct Meta {
    pub url: String,
    pub total: Option<u64>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// Multi-connection mode: remaining work as [start, end) ranges.
    pub segments: Option<Vec<[u64; 2]>>,
}

impl Meta {
    pub fn new(url: &str, p: &Probe, segments: Option<Vec<[u64; 2]>>) -> Self {
        Self { url: url.into(), total: p.total, etag: p.etag.clone(), last_modified: p.last_modified.clone(), segments }
    }
    /// Does the server still serve the exact file this state belongs to?
    pub fn matches(&self, url: &str, p: &Probe) -> bool {
        if self.total != p.total {
            return false;
        }
        if self.url == url {
            return self.etag == p.etag && self.last_modified == p.last_modified;
        }
        // Rotating presigned URL (S3, GCS, CloudFront, Azure SAS, Akamai): require
        // matching canonical resource, known size, and at least one server validator.
        let validator_matches = (self.etag.is_some() && self.etag == p.etag)
            || (self.last_modified.is_some() && self.last_modified == p.last_modified);
        self.total.is_some() && validator_matches && same_signed_resource(&self.url, url)
    }
}

pub(crate) struct Paths {
    pub dest: PathBuf,
    pub part: PathBuf,
    pub meta: PathBuf,
    /// The resume file found at `meta`, if any.
    pub saved: Option<Meta>,
    /// Exclusive lock held for the lifetime of this active download.
    _lock: Option<ActiveLock>,
}

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

fn read_meta(path: &Path) -> Option<Meta> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

impl Paths {
    pub fn at(dest: PathBuf) -> Self {
        let (part, meta) = (with_suffix(&dest, ".part"), with_suffix(&dest, ".part.json"));
        let saved = read_meta(&meta);
        Self { dest, part, meta, saved, _lock: None }
    }
}

/// Validate remaining `[start, end)` resume segments against `total`.
/// Dynamic segment splitting can leave segments out of order, so we sort them
/// before checking bounds, overlaps, and aggregate remaining size.
pub(crate) fn validate_segments(segs: &[[u64; 2]], total: u64) -> Option<Vec<[u64; 2]>> {
    if total == 0 && !segs.is_empty() {
        return None;
    }
    let mut sorted = segs.to_vec();
    for &[s, e] in &sorted {
        if s >= e || e > total {
            return None;
        }
    }
    sorted.sort_unstable_by_key(|s| (s[0], s[1]));
    for w in sorted.windows(2) {
        if w[0][1] > w[1][0] {
            return None;
        }
    }
    let mut sum = 0u64;
    for &[s, e] in &sorted {
        sum = sum.checked_add(e - s)?;
    }
    if sum > total {
        return None;
    }
    Some(sorted)
}

/// The file `url` downloads into: the name it already owns (resume), else the
/// first free "name (N).ext". Holds an exclusive lock for the lifetime of the
/// returned [`Paths`], preventing concurrent downloads of the same URL from
/// colliding on the same `.part` file.
pub(crate) fn claim(dir: &Path, url: &str, filename: &str) -> std::io::Result<Paths> {
    let (stem, ext) = match filename.rfind('.') {
        Some(i) if i > 0 => (&filename[..i], &filename[i..]),
        _ => (filename, ""),
    };
    for n in 0u32.. {
        let dest = dir.join(if n == 0 { filename.to_string() } else { format!("{stem} ({n}){ext}") });
        let meta_path = with_suffix(&dest, ".part.json");
        let part_path = with_suffix(&dest, ".part");
        // Fast skip for already-finished or foreign partial files without creating a lockfile.
        if !meta_path.exists() && (dest.exists() || part_path.exists()) {
            continue;
        }
        let Some(lock) = ActiveLock::try_acquire(dir, &dest)? else {
            continue;
        };
        let mut p = Paths::at(dest);
        p._lock = Some(lock);
        if p.saved.as_ref().is_some_and(|m| m.url == url || same_signed_resource(&m.url, url)) {
            return Ok(p);
        }
        if p.dest.exists() || p.part.exists() {
            continue;
        }
        match File::create_new(&p.meta) {
            Ok(mut f) => {
                let meta = Meta { url: url.into(), total: None, etag: None, last_modified: None, segments: None };
                f.write_all(&serde_json::to_vec(&meta).expect("serializable"))?;
                return Ok(p);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    unreachable!("some name is free")
}

pub(crate) async fn save_meta(path: &Path, meta: &Meta) -> Result<(), Error> {
    let tmp = with_suffix(path, ".tmp");
    let data = serde_json::to_vec(meta).expect("serializable");
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(&data)?;
        f.sync_all()?;
        std::fs::rename(tmp, path)
    })
    .await
    .expect("meta writer")?;
    Ok(())
}

fn numbered_candidate(dest: &Path, n: u32) -> PathBuf {
    if n == 0 {
        return dest.to_path_buf();
    }
    let dir = dest.parent().unwrap_or_else(|| Path::new("."));
    let fname = dest.file_name().and_then(|s| s.to_str()).unwrap_or("download");
    let (stem, ext) = match fname.rfind('.') {
        Some(i) if i > 0 => (&fname[..i], &fname[i..]),
        _ => (fname, ""),
    };
    dir.join(format!("{stem} ({n}){ext}"))
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn rename_noreplace(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    const AT_FDCWD: i32 = -100;
    const RENAME_NOREPLACE: u32 = 1;
    unsafe extern "C" {
        fn renameat2(
            olddirfd: i32,
            oldpath: *const std::ffi::c_char,
            newdirfd: i32,
            newpath: *const std::ffi::c_char,
            flags: u32,
        ) -> i32;
    }
    let src_c = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(ErrorKind::InvalidInput, "interior NUL in source path"))?;
    let dst_c = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(ErrorKind::InvalidInput, "interior NUL in destination path"))?;
    // SAFETY: `src_c` and `dst_c` are valid NUL-terminated strings alive for the duration of the syscall.
    if unsafe { renameat2(AT_FDCWD, src_c.as_ptr(), AT_FDCWD, dst_c.as_ptr(), RENAME_NOREPLACE) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
fn rename_noreplace(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    const RENAME_EXCL: u32 = 0x0000_0004;
    unsafe extern "C" {
        fn renamex_np(from: *const std::ffi::c_char, to: *const std::ffi::c_char, flags: u32) -> i32;
    }
    let src_c = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(ErrorKind::InvalidInput, "interior NUL in source path"))?;
    let dst_c = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(ErrorKind::InvalidInput, "interior NUL in destination path"))?;
    // SAFETY: `src_c` and `dst_c` are valid NUL-terminated strings alive for the duration of the call.
    if unsafe { renamex_np(src_c.as_ptr(), dst_c.as_ptr(), RENAME_EXCL) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn rename_noreplace(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    let src_w: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
    let dst_w: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: `src_w` and `dst_w` are NUL-terminated UTF-16 strings alive for the call.
    // flags = 0 omits MOVEFILE_REPLACE_EXISTING so existing files fail atomically with AlreadyExists.
    if unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), 0) } != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(any(all(target_os = "linux", target_env = "gnu"), target_os = "macos", windows)))]
fn rename_noreplace(_src: &Path, _dst: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(ErrorKind::Unsupported, "atomic no-overwrite rename unsupported"))
}

fn is_noreplace_unsupported(e: &std::io::Error) -> bool {
    if e.kind() == ErrorKind::Unsupported {
        return true;
    }
    #[cfg(unix)]
    if let Some(code) = e.raw_os_error() {
        // EINVAL (22), ENOSYS (38 on Linux), ENOTSUP/EOPNOTSUPP (45 on macOS, 95 on Linux)
        return matches!(code, 22 | 38 | 45 | 95);
    }
    false
}

/// Atomically place `part` at `dest` or a numbered sibling without overwriting
/// any existing file. Uses the OS's atomic no-overwrite rename (`renameat2` /
/// `renamex_np` / `MoveFileExW`), falling back only to atomic `hard_link` +
/// `remove_file` when the filesystem does not support no-overwrite rename.
/// Never falls back to a racy check-then-rename.
fn move_no_overwrite(part: &Path, dest: &Path) -> std::io::Result<PathBuf> {
    let mut use_hard_link = false;
    for n in 0u32.. {
        let candidate = numbered_candidate(dest, n);
        if !use_hard_link {
            match rename_noreplace(part, &candidate) {
                Ok(()) => return Ok(candidate),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) if is_noreplace_unsupported(&e) => use_hard_link = true,
                Err(e) => return Err(e),
            }
        }
        match std::fs::hard_link(part, &candidate) {
            Ok(()) => {
                let _ = std::fs::remove_file(part);
                return Ok(candidate);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    unreachable!("some numbered path is free")
}

/// Move the finished `.part` into place and drop its resume file.
/// Never overwrites an unrelated file that appeared at `paths.dest` mid-download.
pub(crate) async fn finish(paths: &Paths) -> Result<crate::Outcome, Error> {
    let part = paths.part.clone();
    let dest = paths.dest.clone();
    let final_dest = tokio::task::spawn_blocking(move || move_no_overwrite(&part, &dest))
        .await
        .expect("finish rename")?;
    let _ = tokio::fs::remove_file(&paths.meta).await;
    Ok(crate::Outcome::Done(final_dest))
}

/// Read verified downloaded byte ranges ONLY from partial recovery files
/// (`.part` + `.part.json`). Never treats a bare existing `dest` file without
/// recovery metadata as an owned paused download.
pub fn read_partial_downloaded_ranges(dest: &Path) -> Option<crate::DownloadedRanges> {
    let part = with_suffix(dest, ".part");
    let part_len = std::fs::metadata(&part).ok()?.len();
    let meta = read_meta(&with_suffix(dest, ".part.json"))?;
    match (meta.segments.as_deref(), meta.total) {
        (Some(rem), Some(total)) if part_len == total => {
            let valid = validate_segments(rem, total)?;
            Some(crate::DownloadedRanges::from_remaining(total, &valid))
        }
        (None, total) => {
            let mut r = crate::DownloadedRanges::new(total);
            r.mark(0, part_len);
            Some(r)
        }
        _ => None,
    }
}

/// Read verified downloaded byte ranges for a paused or completed `dest` path
/// directly from disk (`.part` + `.part.json`, or completed `dest`).
/// Never guesses ranges for sparse `.part` files lacking valid `.part.json`.
pub fn read_downloaded_ranges(dest: &Path) -> Option<crate::DownloadedRanges> {
    let part = with_suffix(dest, ".part");
    if dest.is_file() && !part.exists() {
        let len = std::fs::metadata(dest).ok()?.len();
        let mut r = crate::DownloadedRanges::new(Some(len));
        r.mark_complete(len);
        return Some(r);
    }
    read_partial_downloaded_ranges(dest)
}

/// Returns `true` if `dest` currently has an active in-process or OS-level
/// exclusive `.part.lock` (or an unreadable/inaccessible `.part.lock`).
pub fn is_locked(dest: &Path) -> bool {
    let lock_path = with_suffix(dest, ".part.lock");
    let dir = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let key = lock_registry_key_in(dir, &lock_path);
    if ACTIVE_LOCKS.lock().unwrap_or_else(|e| e.into_inner()).contains(&key) {
        return true;
    }
    match OpenOptions::new().read(true).write(true).open(&lock_path) {
        Ok(f) => f.try_lock().is_err(),
        Err(e) if e.kind() == ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

/// Delete the leftovers (`.part`, `.part.json`, and SDM-owned `.part.lock`) of an
/// unfinished download of `dest`, verifying `should_discard` and executing `on_owned`
/// while exclusive lock protection is held.
///
/// Checks exclusive ownership BEFORE invoking `should_discard` or deleting any file:
/// - If another task or process currently holds `.part.lock`, or if a foreign
///   (non-SDM) `.part.lock` exists, leaves all files untouched and returns `false`.
/// - If `should_discard()` returns `false` (for example, recovery metadata belongs to
///   a different download), leaves all files untouched and returns `false`.
/// - Otherwise removes `.part`, `.part.json`, invokes `on_owned()`, and removes the
///   SDM-owned `.part.lock` before releasing the lock.
pub fn discard_if<P: FnOnce() -> bool, F: FnOnce()>(dest: &Path, should_discard: P, on_owned: F) -> bool {
    let lock_path = with_suffix(dest, ".part.lock");
    let dir = dest.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let key = lock_registry_key_in(dir, &lock_path);
    {
        let mut active = ACTIVE_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
        if !active.insert(key.clone()) {
            return false;
        }
    }
    let _guard = RegistryGuard(key);

    // Acquire and hold any existing `.part.lock` exclusively across check + removal so
    // an active download's `.part` / `.part.json` / sidecars can never be deleted underneath it.
    let held_lock: Option<File> = match OpenOptions::new().read(true).write(true).open(&lock_path) {
        Ok(mut f) => match f.try_lock() {
            Ok(()) => {
                if !has_lock_magic(&mut f).unwrap_or(false) {
                    // Foreign `.part.lock`: cannot establish SDM ownership.
                    return false;
                }
                Some(f)
            }
            Err(_) => return false,
        },
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(_) => return false,
    };

    if !should_discard() {
        return false;
    }

    let _ = std::fs::remove_file(with_suffix(dest, ".part"));
    let _ = std::fs::remove_file(with_suffix(dest, ".part.json"));
    on_owned();

    if let Some(f) = held_lock {
        #[cfg(unix)]
        {
            let _ = std::fs::remove_file(&lock_path);
            drop(f);
        }
        #[cfg(not(unix))]
        {
            drop(f);
            let _ = std::fs::remove_file(&lock_path);
        }
    }
    true
}

/// Delete the leftovers (`.part`, `.part.json`, and SDM-owned `.part.lock`) of an
/// unfinished download of `dest`, executing `on_owned` while exclusive lock protection
/// is held.
pub fn discard_with<F: FnOnce()>(dest: &Path, on_owned: F) -> bool {
    discard_if(dest, || true, on_owned)
}

/// Delete the leftovers (`.part`, `.part.json`, and SDM-owned `.part.lock`) of an
/// unfinished ordinary HTTP download ONLY when no active download holds `.part.lock`
/// AND existing `.part.json` recovery metadata matches `expected_url` (or its refreshed
/// signed resource). If `.part.json` is missing, unreadable, or belongs to a different
/// download URL, leaves all files completely untouched and returns `false`.
pub fn discard_for_url(dest: &Path, expected_url: &str) -> bool {
    discard_if(
        dest,
        || {
            let meta_path = with_suffix(dest, ".part.json");
            match read_meta(&meta_path) {
                Some(m) => m.url == expected_url || same_signed_resource(&m.url, expected_url),
                None => false,
            }
        },
        || {},
    )
}

/// Delete the leftovers (`.part`, `.part.json`, and SDM-owned `.part.lock`) of an
/// unfinished download of `dest`.
///
/// Checks exclusive ownership BEFORE removing any file: if another task or process
/// currently holds `.part.lock`, leaves `.part`, `.part.json`, and `.part.lock`
/// completely untouched and returns `false`.
pub fn discard(dest: &Path) -> bool {
    discard_with(dest, || {})
}

/// Downloaded bytes and total size recorded in `<dest>.part.json`, if valid
/// for `<dest>.part`. Used to show accurate progress after an unclean exit.
pub fn saved_progress(dest: &Path) -> Option<(u64, u64)> {
    let paths = Paths::at(dest.to_path_buf());
    let meta = paths.saved?;
    let total = meta.total?;
    let segs = validate_segments(&meta.segments?, total)?;
    if std::fs::metadata(&paths.part).ok()?.len() != total {
        return None;
    }
    let left: u64 = segs.iter().map(|s| s[1] - s[0]).sum();
    Some((total.saturating_sub(left), total))
}

pub(crate) fn check_space(dir: &Path, need: u64) -> Result<(), Error> {
    match fs4::available_space(dir) {
        Ok(free) if free < need => Err(Error::DiskFull { need, free }),
        _ => Ok(()),
    }
}

/// Reserve the whole file on disk up front: no fragmentation, and "disk full"
/// shows up now rather than halfway through. Filesystems without real
/// preallocation get a (sparse) `set_len`.
pub(crate) fn preallocate(f: &File, len: u64, dir: &Path) -> Result<(), Error> {
    use fs4::FileExt;
    match f.allocate(len) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::StorageFull => {
            Err(Error::DiskFull { need: len, free: fs4::available_space(dir).unwrap_or(0) })
        }
        Err(_) => Ok(f.set_len(len)?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_no_overwrite_never_clobbers_existing_files_or_dirs() {
        let dir = std::env::temp_dir().join(format!("sdm-move-noreplace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let dest = dir.join("clip.bin");
        let part = dir.join("clip.bin.part");
        std::fs::write(&dest, b"existing-file").unwrap();
        std::fs::create_dir(dir.join("clip (1).bin")).unwrap();
        std::fs::write(&part, b"new-download").unwrap();

        let placed = move_no_overwrite(&part, &dest).unwrap();
        assert_eq!(placed, dir.join("clip (2).bin"));
        assert_eq!(std::fs::read(&dest).unwrap(), b"existing-file");
        assert!(dir.join("clip (1).bin").is_dir());
        assert_eq!(std::fs::read(&placed).unwrap(), b"new-download");
        assert!(!part.exists());

        // Missing source must propagate NotFound rather than falling back.
        let err = move_no_overwrite(&dir.join("missing.part"), &dest).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn active_lock_does_not_delete_externally_replaced_lock_file() {
        let dir = std::env::temp_dir().join(format!("sdm-lock-replace-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let dest = dir.join("clip.bin");
        let lock_path = with_suffix(&dest, ".part.lock");
        let moved_path = dir.join("clip.bin.part.lock.old");

        let lock = ActiveLock::try_acquire(&dir, &dest).unwrap().expect("should acquire lock");
        assert!(lock_path.exists());

        // Externally rename the active lockfile and place an unrelated file at the same path.
        std::fs::rename(&lock_path, &moved_path).unwrap();
        std::fs::write(&lock_path, b"replacement user file").unwrap();

        drop(lock);
        assert_eq!(
            std::fs::read(&lock_path).unwrap(),
            b"replacement user file",
            "ActiveLock::drop must not delete a replacement file with a different inode"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discard_preserves_all_files_when_lock_is_actively_held() {
        let dir = std::env::temp_dir().join(format!("sdm-discard-locked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let dest = dir.join("active.bin");
        let part = with_suffix(&dest, ".part");
        let meta = with_suffix(&dest, ".part.json");
        let lock_path = with_suffix(&dest, ".part.lock");
        std::fs::write(&part, b"in-flight-data").unwrap();
        std::fs::write(&meta, b"{\"url\":\"https://example.com/a\"}").unwrap();

        // Case 1: ActiveLock held in-process.
        let lock = ActiveLock::try_acquire(&dir, &dest).unwrap().expect("acquire active lock");
        assert!(is_locked(&dest));
        assert!(!discard(&dest), "discard must fail when ActiveLock is held");
        assert!(part.exists(), ".part must be preserved while locked");
        assert!(meta.exists(), ".part.json must be preserved while locked");
        assert!(lock_path.exists(), ".part.lock must be preserved while locked");
        drop(lock);

        // Case 2: Raw OS exclusive flock held on `.part.lock` (simulating another process).
        let mut ext_lock = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        ext_lock.write_all(LOCK_MAGIC).unwrap();
        ext_lock.flush().unwrap();
        ext_lock.try_lock().unwrap();

        assert!(is_locked(&dest));
        assert!(!discard(&dest), "discard must fail when OS lock is actively held");
        assert!(part.exists(), ".part must be preserved while OS lock is held");
        assert!(meta.exists(), ".part.json must be preserved while OS lock is held");
        assert!(lock_path.exists(), ".part.lock must be preserved while OS lock is held");

        // Once released, discard cleans all three files.
        drop(ext_lock);
        assert!(!is_locked(&dest));
        assert!(discard(&dest), "discard should succeed once lock is released");
        assert!(!part.exists());
        assert!(!meta.exists());
        assert!(!lock_path.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discard_for_url_only_deletes_matching_url_metadata() {
        let dir = std::env::temp_dir().join(format!("sdm-discard-url-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("clip.bin");
        let part = with_suffix(&dest, ".part");
        let meta = with_suffix(&dest, ".part.json");

        // 1) Mismatched URL in `.part.json`: must preserve both `.part` and `.part.json`.
        std::fs::write(&part, b"other-download-bytes").unwrap();
        std::fs::write(&meta, r#"{"url":"https://example.com/other.bin","total":100,"segments":[[20,100]]}"#).unwrap();
        assert!(!discard_for_url(&dest, "https://example.com/mine.bin"));
        assert_eq!(std::fs::read(&part).unwrap(), b"other-download-bytes");
        assert!(meta.exists());

        // 2) Missing `.part.json`: cannot establish ownership -> preserve `.part`.
        std::fs::remove_file(&meta).unwrap();
        assert!(!discard_for_url(&dest, "https://example.com/mine.bin"));
        assert!(part.exists());

        // 3) Matching URL but actively locked -> preserve everything.
        std::fs::write(&meta, r#"{"url":"https://example.com/mine.bin","total":100,"segments":[[20,100]]}"#).unwrap();
        let lock = ActiveLock::try_acquire(&dir, &dest).unwrap().unwrap();
        assert!(!discard_for_url(&dest, "https://example.com/mine.bin"));
        assert!(part.exists() && meta.exists());
        drop(lock);

        // 4) Matching URL and unlocked -> removes `.part` and `.part.json`.
        assert!(discard_for_url(&dest, "https://example.com/mine.bin"));
        assert!(!part.exists() && !meta.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
