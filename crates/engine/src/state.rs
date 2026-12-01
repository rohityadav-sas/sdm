//! On-disk state: target paths, the `.part.json` resume file, disk space.

use crate::Error;
use crate::probe::Probe;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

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
        self.url == url && self.total == p.total && self.etag == p.etag && self.last_modified == p.last_modified
    }
}

pub(crate) struct Paths {
    pub dest: PathBuf,
    pub part: PathBuf,
    pub meta: PathBuf,
    /// The resume file found at `meta`, if any.
    pub saved: Option<Meta>,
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
        Self { dest, part, meta, saved }
    }
}

/// The file `url` downloads into: the name it already owns (resume), else the
/// first free "name (N).ext". A new name is reserved by creating its resume file
/// atomically, so two downloads never write to the same file.
pub(crate) fn claim(dir: &Path, url: &str, filename: &str) -> std::io::Result<Paths> {
    let (stem, ext) = match filename.rfind('.') {
        Some(i) if i > 0 => (&filename[..i], &filename[i..]),
        _ => (filename, ""),
    };
    for n in 0u32.. {
        let p = Paths::at(dir.join(if n == 0 { filename.to_string() } else { format!("{stem} ({n}){ext}") }));
        if p.saved.as_ref().is_some_and(|m| m.url == url) {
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

fn next_free_dest(dest: &Path) -> PathBuf {
    if !dest.exists() {
        return dest.to_path_buf();
    }
    let dir = dest.parent().unwrap_or_else(|| Path::new("."));
    let fname = dest.file_name().and_then(|s| s.to_str()).unwrap_or("download");
    let (stem, ext) = match fname.rfind('.') {
        Some(i) if i > 0 => (&fname[..i], &fname[i..]),
        _ => (fname, ""),
    };
    for n in 1u32.. {
        let candidate = dir.join(format!("{stem} ({n}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("some numbered path is free")
}

/// Move the finished `.part` into place and drop its resume file.
/// Never overwrites an unrelated file that appeared at `paths.dest` mid-download.
pub(crate) async fn finish(paths: &Paths) -> Result<crate::Outcome, Error> {
    let part = paths.part.clone();
    let dest = paths.dest.clone();
    let final_dest = tokio::task::spawn_blocking(move || -> std::io::Result<PathBuf> {
        let target = next_free_dest(&dest);
        std::fs::rename(&part, &target)?;
        Ok(target)
    })
    .await
    .expect("finish rename")?;
    let _ = tokio::fs::remove_file(&paths.meta).await;
    Ok(crate::Outcome::Done(final_dest))
}

/// Delete the leftovers (`.part`, `.part.json`) of an unfinished download of `dest`.
pub fn discard(dest: &Path) {
    let _ = std::fs::remove_file(with_suffix(dest, ".part"));
    let _ = std::fs::remove_file(with_suffix(dest, ".part.json"));
}

/// Downloaded bytes and total size recorded in `<dest>.part.json`, if valid
/// for `<dest>.part`. Used to show accurate progress after an unclean exit.
pub fn saved_progress(dest: &Path) -> Option<(u64, u64)> {
    let paths = Paths::at(dest.to_path_buf());
    let meta = paths.saved?;
    let total = meta.total?;
    let segs = meta.segments?;
    if std::fs::metadata(&paths.part).ok()?.len() != total {
        return None;
    }
    if !segs.iter().all(|s| s[0] < s[1] && s[1] <= total) {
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
