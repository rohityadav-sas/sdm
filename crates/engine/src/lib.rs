//! The download engine: no UI, no globals.
//!
//! `download()` probes the server, picks the target file, then runs either the
//! multi-connection engine (`multi.rs`, whenever the server supports ranges and
//! the size is known) or a plain stream (`single.rs`). Progress is published in
//! a shared [`Stats`]; cancelling the token pauses (state is kept for resuming).

mod error;
mod limiter;
mod multi;
mod probe;
mod ranges;
mod single;
mod state;

pub use error::Error;
pub use limiter::RateLimiter;
pub use probe::{
    ContentRange, UrlExpiry, canonical_signed_url, is_url_expired, name_from_url, parse_content_range, parse_url_expiry,
    same_signed_resource, sanitize,
};
pub use ranges::DownloadedRanges;
pub use reqwest::header::{CONNECTION, HeaderMap, HeaderValue};
pub use reqwest::{Client, Error as HttpError, Response as HttpResponse, StatusCode, Url};
pub use state::{
    ActiveLock, discard, discard_for_url, discard_if, discard_with, is_locked, read_downloaded_ranges,
    read_partial_downloaded_ranges, saved_progress,
};
pub use tokio_util::sync::CancellationToken;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, RwLock};
use std::time::Duration;

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// HTTP/1.1 only on purpose: HTTP/2 multiplexes everything over one TCP
/// connection, which defeats multi-connection downloading.
pub fn client() -> reqwest::Result<Client> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    Client::builder()
        .http1_only()
        .user_agent(format!("Mozilla/5.0 (compatible; SDM/{}; {})", env!("CARGO_PKG_VERSION"), std::env::consts::OS))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(180))
        .tcp_keepalive(Duration::from_secs(10))
        .tcp_nodelay(true)
        .pool_max_idle_per_host(64)
        .build()
}

/// Client that stops on the first HTTP redirect so GitHub `/releases/latest` checks resolve in 1 RTT.
pub fn no_redirect_client() -> reqwest::Result<Client> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(format!("Mozilla/5.0 (compatible; SDM/{}; {})", env!("CARGO_PKG_VERSION"), std::env::consts::OS))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(15))
        .build()
}

/// Where the file goes.
#[derive(Clone, Debug)]
pub enum Target {
    /// Pick the name from the server (`name (1).ext` if taken; resumes a matching partial).
    Dir(PathBuf),
    /// This file (e.g. resuming a known path). If something else has taken the
    /// name in the meantime, a numbered sibling is used instead of overwriting it.
    File(PathBuf),
}

#[derive(Clone)]
pub struct Request {
    pub url: String,
    pub target: Target,
    /// Preferred name for `Target::Dir` (e.g. what the browser would have used).
    pub filename: Option<String>,
    /// 1..=32
    pub connections: usize,
    /// Extra request headers (cookies, referer, ...).
    pub headers: HeaderMap,
    /// Optional shared bandwidth limiter.
    pub limiter: Option<Arc<RateLimiter>>,
    /// Stable identity for resume matching across rotating signed URLs (defaults to `url`).
    pub key: Option<String>,
    /// Reject `text/html` / `application/xhtml+xml` responses before creating any file on disk.
    pub reject_html: bool,
}

impl Request {
    pub fn new(url: impl Into<String>, target: Target) -> Self {
        Self { url: url.into(), target, filename: None, connections: 8, headers: HeaderMap::new(), limiter: None, key: None, reject_html: false }
    }

    pub fn resume_key(&self) -> &str {
        self.key.as_deref().unwrap_or(&self.url)
    }
}

/// Build a header map, silently skipping names or values HTTP doesn't allow.
pub fn header_map<K: AsRef<str>, V: AsRef<str>>(pairs: impl IntoIterator<Item = (K, V)>) -> HeaderMap {
    pairs
        .into_iter()
        .filter_map(|(k, v)| Some((k.as_ref().parse().ok()?, v.as_ref().parse().ok()?)))
        .collect()
}

/// Known once the server has been probed.
#[derive(Clone, Debug)]
pub struct Info {
    /// Final file path (already de-duplicated, e.g. "name (1).zip").
    pub path: PathBuf,
    pub filename: String,
    pub total: Option<u64>,
}

/// Handle to an individual downloaded media track (used for live multi-track preview).
#[derive(Clone, Debug)]
pub struct TrackHandle {
    pub is_video: bool,
    pub is_hls: bool,
    pub path: PathBuf,
    pub ext: String,
    pub lang: Option<String>,
    pub stats: Arc<Stats>,
}

/// Live progress, shared between the download and whoever displays it.
#[derive(Default, Debug)]
pub struct Stats {
    downloaded: AtomicU64,
    received: AtomicU64,
    total: AtomicU64,
    total_approx: AtomicBool,
    connections: AtomicUsize,
    info: RwLock<Option<Info>>,
    ranges: RwLock<DownloadedRanges>,
    preview_active: AtomicBool,
    priority_offset: AtomicU64,
    progress_notify: tokio::sync::Notify,
    tracks: RwLock<Vec<TrackHandle>>,
    thumb_url: RwLock<Option<String>>,
}

impl Stats {
    pub fn downloaded(&self) -> u64 {
        self.downloaded.load(Relaxed)
    }
    /// Monotonic bytes received over the network during this run.
    pub fn received(&self) -> u64 {
        self.received.load(Relaxed)
    }
    /// Connections currently transferring.
    pub fn connections(&self) -> usize {
        self.connections.load(Relaxed)
    }
    pub fn info(&self) -> Option<Info> {
        self.info.read().ok().and_then(|g| g.clone())
    }
    pub fn total(&self) -> Option<u64> {
        let t = self.total.load(Relaxed);
        if t > 0 { Some(t) } else { self.info()?.total }
    }
    pub fn is_total_approx(&self) -> bool {
        self.total_approx.load(Relaxed)
    }
    pub fn set_info(&self, info: Info) {
        if let Some(t) = info.total {
            self.total.store(t, Relaxed);
            self.total_approx.store(false, Relaxed);
            if let Ok(mut r) = self.ranges.write() {
                r.total = Some(t);
            }
        }
        if let Ok(mut guard) = self.info.write() {
            *guard = Some(info);
        }
    }
    pub fn set_total(&self, total: u64) {
        self.set_total_approx(total, false);
    }
    pub fn set_total_approx(&self, total: u64, approx: bool) {
        self.total.store(total, Relaxed);
        self.total_approx.store(approx, Relaxed);
        if !approx
            && let Ok(mut r) = self.ranges.write()
        {
            r.total = Some(total);
        }
    }
    pub fn set_downloaded(&self, downloaded: u64) {
        self.downloaded.store(downloaded, Relaxed);
    }
    pub fn add_downloaded(&self, bytes: u64) {
        self.downloaded.fetch_add(bytes, Relaxed);
    }
    pub fn sub_downloaded(&self, bytes: u64) {
        self.downloaded.fetch_sub(bytes, Relaxed);
    }
    pub fn add_received(&self, bytes: u64) {
        self.received.fetch_add(bytes, Relaxed);
    }
    pub fn set_connections(&self, connections: usize) {
        self.connections.store(connections, Relaxed);
    }
    pub fn set_progress(&self, downloaded: u64, received: u64, connections: usize) {
        self.downloaded.store(downloaded, Relaxed);
        self.received.store(received, Relaxed);
        self.connections.store(connections, Relaxed);
    }
    /// Record verified bytes `[start, end)` written to disk.
    pub fn mark_range(&self, start: u64, end: u64) {
        if let Ok(mut r) = self.ranges.write() {
            r.mark(start, end);
        }
        if self.preview_active.load(Relaxed) {
            self.progress_notify.notify_waiters();
        }
    }
    /// Seed verified downloaded ranges from remaining `[start, end)` segments.
    pub fn seed_from_remaining(&self, total: u64, remaining: &[[u64; 2]]) {
        if let Ok(mut r) = self.ranges.write() {
            *r = DownloadedRanges::from_remaining(total, remaining);
        }
        if self.preview_active.load(Relaxed) {
            self.progress_notify.notify_waiters();
        }
    }
    /// Mark the entire file/track as verified complete on disk.
    pub fn mark_complete(&self, total: u64) {
        if let Ok(mut r) = self.ranges.write() {
            r.mark_complete(total);
        }
        self.progress_notify.notify_waiters();
    }
    pub fn notify_progress(&self) {
        self.progress_notify.notify_waiters();
    }
    pub fn wait_for_progress(&self) -> tokio::sync::futures::Notified<'_> {
        self.progress_notify.notified()
    }
    pub fn ranges_snapshot(&self) -> DownloadedRanges {
        self.ranges.read().map(|g| g.clone()).unwrap_or_default()
    }
    pub fn contiguous_end_at(&self, offset: u64) -> Option<u64> {
        self.ranges.read().ok().and_then(|g| g.contiguous_end_at(offset))
    }
    pub fn set_preview_active(&self, active: bool) {
        self.preview_active.store(active, Relaxed);
        self.progress_notify.notify_waiters();
    }
    pub fn is_preview_active(&self) -> bool {
        self.preview_active.load(Relaxed)
    }
    pub fn set_priority_offset(&self, offset: u64) {
        self.priority_offset.store(offset, Relaxed);
    }
    pub fn priority_offset(&self) -> u64 {
        self.priority_offset.load(Relaxed)
    }
    pub fn set_tracks(&self, tracks: Vec<TrackHandle>) {
        if let Ok(mut g) = self.tracks.write() {
            *g = tracks;
        }
    }
    pub fn tracks(&self) -> Vec<TrackHandle> {
        self.tracks.read().map(|g| g.clone()).unwrap_or_default()
    }
    pub fn set_thumb_url(&self, url: String) {
        if let Ok(mut g) = self.thumb_url.write()
            && g.is_none()
        {
            *g = Some(url);
        }
    }
    pub fn thumb_url(&self) -> Option<String> {
        self.thumb_url.read().ok().and_then(|g| g.clone())
    }
}

/// Counts one active connection while alive.
pub(crate) struct ConnGuard<'a>(&'a AtomicUsize);
impl<'a> ConnGuard<'a> {
    pub(crate) fn new(c: &'a AtomicUsize) -> Self {
        c.fetch_add(1, Relaxed);
        Self(c)
    }
}
impl Drop for ConnGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

#[derive(Debug)]
pub enum Outcome {
    Done(PathBuf),
    Paused,
}

/// Open server probe holding connection 0's response stream so callers can inspect
/// status, filename, or `Content-Type` without spending an extra request.
pub struct Probed(probe::Probe);

impl Probed {
    pub fn content_type(&self) -> Option<&str> {
        self.0.content_type.as_deref()
    }

    pub fn filename(&self) -> &str {
        &self.0.filename
    }

    /// True when the response declares HTML instead of a binary asset.
    pub fn is_html(&self) -> bool {
        self.0.is_html()
    }
}

/// Probe `url` with `Range: bytes=0-` without creating local files yet.
pub async fn probe(client: &Client, url: &str, headers: &HeaderMap) -> Result<Probed> {
    Ok(Probed(probe::probe(client, url, headers).await?))
}

/// Fast single-attempt probe with `Range: bytes=0-` (no retry sleeps).
pub async fn probe_once(client: &Client, url: &str, headers: &HeaderMap) -> Result<Probed> {
    Ok(Probed(probe::probe_once(client, url, headers).await?))
}

async fn download_with_probe(client: &Client, req: &Request, dir: &Path, p: probe::Probe, stats: &Arc<Stats>, cancel: &CancellationToken) -> Result<Outcome> {
    if req.reject_html && p.is_html() {
        return Err(Error::HtmlPage);
    }
    let name = match &req.target {
        Target::Dir(_) => req.filename.as_deref().map(probe::sanitize).filter(|n| !n.is_empty()).unwrap_or_else(|| p.filename.clone()),
        Target::File(f) => f.file_name().ok_or_else(|| std::io::Error::other("not a file path"))?.to_string_lossy().into_owned(),
    };
    let paths = state::claim(dir, req.resume_key(), &name)?;
    let filename = paths.dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    stats.set_info(Info { path: paths.dest.clone(), filename, total: p.total });
    // A plain 200 where ranges used to work is usually an expired link or a login
    // page: keep the partial data. A changed file that still has ranges restarts.
    let partial = paths.saved.as_ref().is_some_and(|m| m.segments.is_some()) && paths.part.exists();
    if partial && !p.accepts_ranges {
        return Err(Error::NoResume);
    }
    match (p.accepts_ranges, p.total) {
        (true, Some(total)) => multi::run(client, req, p, total, &paths, stats, cancel).await,
        _ => single::run(client, req, p, &paths, stats, cancel).await,
    }
}

/// Complete a download starting from an already-opened [`Probed`] response (avoids re-probing).
pub async fn download_probed(client: &Client, req: &Request, probed: Probed, stats: &Arc<Stats>, cancel: &CancellationToken) -> Result<Outcome> {
    let dir = match &req.target {
        Target::Dir(d) => d.as_path(),
        Target::File(f) => f.parent().unwrap_or(Path::new(".")),
    };
    tokio::fs::create_dir_all(dir).await?;
    download_with_probe(client, req, dir, probed.0, stats, cancel).await
}

/// Download `req.url`. Cancel `cancel` to pause (progress is saved and the next
/// call resumes). Any error leaves the partial data so a retry resumes too.
pub async fn download(client: &Client, req: &Request, stats: &Arc<Stats>, cancel: &CancellationToken) -> Result<Outcome> {
    let dir = match &req.target {
        Target::Dir(d) => d.as_path(),
        Target::File(f) => f.parent().unwrap_or(Path::new(".")),
    };
    tokio::fs::create_dir_all(dir).await?;
    let p = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(Outcome::Paused),
        r = probe::probe(client, &req.url, &req.headers) => r?,
    };
    download_with_probe(client, req, dir, p, stats, cancel).await
}
