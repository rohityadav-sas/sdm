//! Multi-connection engine: up to 32 parallel HTTP/1.1 range connections with
//! IDM-style dynamic splitting (an idle worker takes half of the largest
//! remaining segment), retry with backoff, and resumable on-disk state.
//!
//! All scheduling state lives behind one mutex (`Sched`), so handing a segment
//! back and deciding to exit can never race: a segment always has an owner or
//! is visible to a worker that will still look for work.

use crate::probe::{ContentRange, Probe, is_url_expired, now_unix_secs, parse_content_range, parse_url_expiry};
use crate::state::{Meta, Paths, check_space, finish, preallocate, save_meta, validate_segments};
use crate::{ConnGuard, Error, Outcome, RateLimiter, Request, Result, Stats};
use reqwest::header::{CONTENT_RANGE, ETAG, HeaderMap, IF_RANGE, LAST_MODIFIED, RANGE, RETRY_AFTER};
use reqwest::{Client, Response, StatusCode};
use std::fs::{File, OpenOptions};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

const BUF: usize = 512 * 1024; // per-connection write buffer
const FLUSH_EVERY: Duration = Duration::from_millis(250); // keeps progress smooth on slow links
const SYNC_EVERY: Duration = Duration::from_secs(5);
const RAMP_EVERY: Duration = Duration::from_secs(5);
const HEADER_STALL: Duration = Duration::from_secs(8); // connect + response headers
const EXPIRING_HEADER_STALL: Duration = Duration::from_secs(12); // slightly more headroom on congested signed-URL connects
const TAIL_HEADER_STALL: Duration = Duration::from_secs(4); // faster connect retry when down to 1-2 connections
const BODY_STALL: Duration = Duration::from_secs(10); // silence mid-body while several sockets run
const EXPIRING_BODY_STALL: Duration = Duration::from_secs(45); // patience for live streams on expiring signed links
const MAX_ADOPT_GAP: u64 = 2 * 1024 * 1024; // cap already-written bytes an open-ended stream will re-read to bridge a dropped neighbor
const TAIL_STALL: Duration = Duration::from_secs(3); // shorter silence threshold in the final 5% tail
const IMMINENT_EXPIRY_SECS: u64 = 3; // too late to open new parallel connections; stick to probe connection 0
const SHORT_EXPIRY_SECS: u64 = 120; // presigned URLs expiring within 2 min: open upfront, no late splits
const MEDIUM_EXPIRY_SECS: u64 = 600; // signed links expiring within 10 min use open-ended ranges for failover
const EXPIRY_SPLIT_MARGIN: Duration = Duration::from_secs(15);
const TAIL_TRICKLE_WINDOW: Duration = Duration::from_millis(1500);
const MAX_TRICKLE_RETRIES: u32 = 3;
const MIN_INIT_SEG: u64 = 1 << 20; // don't start segments smaller than 1 MiB
const MIN_SPLIT: u64 = 256 * 1024; // remaining bytes required to split a segment
const MAX_RETRIES: u32 = 12;

/// A byte range [written, end) owned by at most one worker.
struct Seg {
    /// Initial byte offset when this segment was created (used to detect untouched split segments).
    orig_start: u64,
    /// Contiguous prefix already on disk (absolute offset).
    written: u64,
    /// Received so far, buffered or not (>= written). Splits happen after it.
    pos: u64,
    /// Shrinks when another worker takes the second half.
    end: u64,
    /// Exclusive upper byte bound the server's currently open HTTP response streams through.
    http_end: u64,
    /// Non-zero lease token identifying the current owning worker (0 when idle).
    owner: u64,
    /// True after a worker loses its live HTTP stream and is backing off / reconnecting.
    disconnected: bool,
    /// True once this segment hit 403/401/410 and is waiting for an active upstream stream to adopt it.
    auth_failed: bool,
    active: bool,
}

impl Seg {
    fn new(start: u64, end: u64) -> Self {
        Self { orig_start: start, written: start, pos: start, end, http_end: 0, owner: 0, disconnected: false, auth_failed: false, active: false }
    }
}

struct Sched {
    segs: Vec<Seg>,
    next_owner: u64,
    /// Workers still running; shrinks when the server limits connections.
    live: usize,
    /// Target worker count to recover toward after transient 429/503 pushback clears.
    target: usize,
    last_busy: Option<Instant>,
    /// Last time any worker made forward progress writing bytes to disk.
    last_progress: Instant,
    /// Last time any worker encountered a retry/busy/trickle failure.
    last_failure: Option<Instant>,
    /// True once a signed URL is known/observed to be expiring (no further splitting or ramping).
    link_expiring: bool,
    /// Known local deadline when a signed URL stops accepting new Range requests.
    expires_at: Option<Instant>,
}

impl Sched {
    fn alloc_owner(&mut self) -> u64 {
        self.next_owner += 1;
        self.next_owner
    }

    fn splitting_allowed(&self) -> bool {
        if self.link_expiring {
            return false;
        }
        self.expires_at.is_none_or(|t| Instant::now() + EXPIRY_SPLIT_MARGIN < t)
    }

    fn has_auth_failed(&self) -> bool {
        self.segs.iter().any(|s| s.auth_failed && s.written < s.end)
    }

    /// Next unit of work: an idle segment, else half of the largest active one.
    /// When `priority` is `Some(cursor)` (active preview playback), biases idle
    /// selection and active splitting toward the playback cursor / read-ahead window
    /// without stalling parallel workers.
    fn next_with_priority(&mut self, priority: Option<u64>) -> Option<(usize, u64)> {
        if let Some(cursor) = priority {
            const READAHEAD: u64 = 16 * 1024 * 1024;
            const MIN_CURSOR_TAIL: u64 = 256 * 1024;
            // 1. Idle segment directly covering `cursor`.
            if let Some(i) = self.segs.iter().position(|s| {
                !s.active
                    && s.written < s.end
                    && !(s.auth_failed && self.link_expiring)
                    && s.written <= cursor
                    && cursor < s.end
            }) {
                let owner = self.alloc_owner();
                let seg = &mut self.segs[i];
                seg.active = true;
                seg.owner = owner;
                seg.disconnected = false;
                return Some((i, owner));
            }
            // 2. If `cursor` falls well inside an active segment (e.g. seek or MP4 trailing `moov`),
            //    split right at `cursor` before picking a farther read-ahead segment.
            if self.splitting_allowed()
                && let Some(i) = self.segs.iter().position(|s| {
                    s.active
                        && !s.disconnected
                        && s.pos < cursor
                        && cursor < s.end
                        && cursor.saturating_sub(s.pos) >= MIN_SPLIT
                        && s.end.saturating_sub(cursor) >= MIN_CURSOR_TAIL
                })
            {
                let owner = self.alloc_owner();
                let victim = &mut self.segs[i];
                let end = std::mem::replace(&mut victim.end, cursor);
                self.segs.push(Seg { active: true, owner, ..Seg::new(cursor, end) });
                return Some((self.segs.len() - 1, owner));
            }
            // 3. Earliest idle segment in the read-ahead window.
            if let Some(i) = self
                .segs
                .iter()
                .enumerate()
                .filter(|(_, s)| {
                    !s.active
                        && s.written < s.end
                        && !(s.auth_failed && self.link_expiring)
                        && s.written >= cursor
                        && s.written < cursor.saturating_add(READAHEAD)
                })
                .min_by_key(|(_, s)| s.written)
                .map(|(i, _)| i)
            {
                let owner = self.alloc_owner();
                let seg = &mut self.segs[i];
                seg.active = true;
                seg.owner = owner;
                seg.disconnected = false;
                return Some((i, owner));
            }
            // 4. Otherwise accelerate the earliest active segment near the playback frontier.
            if self.splitting_allowed()
                && let Some((i, rem)) = self
                    .segs
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| {
                        s.active
                            && !s.disconnected
                            && s.end > cursor
                            && s.pos < cursor.saturating_add(READAHEAD / 2)
                            && s.end.saturating_sub(s.pos) >= MIN_SPLIT
                    })
                    .min_by_key(|(_, s)| s.pos)
                    .map(|(i, s)| (i, s.end.saturating_sub(s.pos)))
            {
                let owner = self.alloc_owner();
                let victim = &mut self.segs[i];
                let mid = victim.pos + rem / 2;
                let end = std::mem::replace(&mut victim.end, mid);
                self.segs.push(Seg { active: true, owner, ..Seg::new(mid, end) });
                return Some((self.segs.len() - 1, owner));
            }
        }
        if let Some(i) = self
            .segs
            .iter()
            .position(|s| !s.active && s.written < s.end && !(s.auth_failed && self.link_expiring))
        {
            let owner = self.alloc_owner();
            let seg = &mut self.segs[i];
            seg.active = true;
            seg.owner = owner;
            seg.disconnected = false;
            return Some((i, owner));
        }
        if !self.splitting_allowed() {
            return None;
        }
        let (i, rem) = self
            .segs
            .iter()
            .enumerate()
            .filter(|(_, s)| s.active && !s.disconnected)
            .map(|(i, s)| (i, s.end.saturating_sub(s.pos)))
            .max_by_key(|&(_, rem)| rem)?;
        if rem < MIN_SPLIT {
            return None;
        }
        let owner = self.alloc_owner();
        let victim = &mut self.segs[i];
        let mid = victim.pos + rem / 2;
        let end = std::mem::replace(&mut victim.end, mid);
        self.segs.push(Seg { active: true, owner, ..Seg::new(mid, end) });
        Some((self.segs.len() - 1, owner))
    }

    fn remaining(&self) -> Vec<[u64; 2]> {
        self.segs.iter().filter(|s| s.written < s.end).map(|s| [s.written, s.end]).collect()
    }

    fn can_add_worker(&self) -> bool {
        if self.live == 0 || self.live >= self.target || self.link_expiring {
            return false;
        }
        if self.last_busy.is_some_and(|t| t.elapsed() < RAMP_EVERY) {
            return false;
        }
        // Never ramp fresh workers back onto a server that is actively failing or stalled at 0 B/s;
        // otherwise fresh workers with `fails = 0` livelock forever instead of surfacing the error.
        if self.last_failure.is_some_and(|t| t.elapsed() < RAMP_EVERY) {
            return false;
        }
        if self.last_progress.elapsed() >= RAMP_EVERY {
            return false;
        }
        self.segs.iter().any(|s| !s.active && s.written < s.end)
            || (self.splitting_allowed() && self.segs.iter().filter(|s| s.active).any(|s| s.end.saturating_sub(s.pos) >= MIN_SPLIT))
    }
}

struct Ctx {
    client: Client,
    url: String,
    headers: HeaderMap,
    total: u64,
    /// Valid RFC 9110 strong quoted ETag or Last-Modified sent via `If-Range` to detect mid-download replacement.
    if_range: Option<String>,
    /// Probed validators checked on `206` responses when servers use non-standard/unquoted ETags.
    etag: Option<String>,
    last_modified: Option<String>,
    limiter: Option<Arc<RateLimiter>>,
    file: Arc<File>,
    sched: Mutex<Sched>,
    stop: CancellationToken,
    stats: Arc<Stats>,
    started: Instant,
    /// The probe response (streaming from byte 0), for whoever starts at 0.
    first: Mutex<Option<Response>>,
    /// Send open-ended `Range: bytes=<pos>-` so every live connection can seamlessly
    /// absorb failed downstream neighbors after a short-lived signed URL expires.
    open_range: bool,
    /// Wakes workers sleeping in retry backoff immediately if an upstream stream takes over their segment.
    wake: tokio::sync::Notify,
}

impl Ctx {
    fn sched(&self) -> std::sync::MutexGuard<'_, Sched> {
        self.sched.lock().unwrap()
    }

    fn use_open_range(&self) -> bool {
        self.open_range || self.sched().link_expiring
    }

    fn is_tail(&self) -> bool {
        let s = self.sched();
        if s.link_expiring || s.expires_at.is_some() || s.last_busy.is_some() {
            return false;
        }
        if s.live <= 4 {
            return true;
        }
        let rem: u64 = s.segs.iter().map(|seg| seg.end.saturating_sub(seg.pos)).sum();
        self.total > 0 && rem > 0 && rem.saturating_mul(20) <= self.total
    }

    fn header_timeout(&self) -> Duration {
        let expiring = {
            let s = self.sched();
            s.link_expiring || s.expires_at.is_some()
        };
        if expiring {
            return EXPIRING_HEADER_STALL;
        }
        if self.is_tail() { TAIL_HEADER_STALL } else { HEADER_STALL }
    }

    fn stall_timeout(&self) -> Duration {
        let expiring = {
            let s = self.sched();
            s.link_expiring || s.expires_at.is_some()
        };
        if expiring {
            return EXPIRING_BODY_STALL;
        }
        if self.is_tail() { TAIL_STALL } else { BODY_STALL }
    }

    /// Minimum acceptable throughput for a tail socket once the download has proven fast.
    fn tail_min_bps(&self) -> Option<u64> {
        if !self.is_tail() {
            return None;
        }
        if let Some(lim) = &self.limiter {
            let cap = lim.rate();
            if cap > 0 && cap < 256 * 1024 {
                return None;
            }
        }
        let elapsed = self.started.elapsed().as_secs_f64();
        let received = self.stats.received();
        if elapsed < 0.25 || received < 512 * 1024 {
            return None;
        }
        let avg_bps = (received as f64 / elapsed) as u64;
        if avg_bps < 256 * 1024 {
            return None;
        }
        let mut min_bps = (avg_bps / 8).clamp(64 * 1024, 512 * 1024);
        if let Some(lim) = &self.limiter {
            let cap = lim.rate();
            if cap > 0 {
                min_bps = min_bps.min((cap / 4).max(32 * 1024));
            }
        }
        Some(min_bps)
    }

    /// Give segment `i` back and stop this worker (never the last one).
    fn release(&self, i: usize, owner: u64) -> bool {
        let mut s = self.sched();
        if s.segs[i].owner != owner {
            s.live = s.live.saturating_sub(1);
            return true;
        }
        s.last_busy = Some(Instant::now());
        if s.live <= 1 {
            return false;
        }
        s.live -= 1;
        s.segs[i].active = false;
        s.segs[i].owner = 0;
        s.segs[i].http_end = 0;
        s.segs[i].disconnected = false;
        true
    }

    /// Handle an auth/expiry rejection (403/401/410) after data has already flowed
    /// (or while other authenticated connections are already running).
    /// Freezes future splits and ramping. If an active upstream segment already has
    /// an open HTTP response covering `i`, merges untouched `i` right into it or leaves
    /// `i` flagged for seamless upstream stream adoption.
    fn release_on_auth_error(&self, i: usize, owner: u64) -> bool {
        let mut s = self.sched();
        if s.segs[i].owner != owner {
            s.live = s.live.saturating_sub(1);
            return true;
        }
        s.link_expiring = true;
        s.last_busy = Some(Instant::now());
        let (orig_start, written, end) = {
            let g = &s.segs[i];
            (g.orig_start, g.written, g.end)
        };
        // Fast path: untouched segment immediately after an active upstream stream that
        // already streams through `end` -> extend the upstream segment seamlessly.
        if written == orig_start
            && written < end
            && let Some(p) = s
                .segs
                .iter()
                .enumerate()
                .position(|(idx, seg)| idx != i && seg.active && !seg.disconnected && seg.end == written && seg.http_end >= end)
        {
            s.segs[p].end = end;
            s.segs[i].written = end;
            s.segs[i].pos = end;
            s.segs[i].active = false;
            s.segs[i].owner = 0;
            s.segs[i].http_end = 0;
            s.segs[i].disconnected = false;
            s.live = s.live.saturating_sub(1);
            return true;
        }
        // Leave `i` parked as auth-failed so an adjacent upstream open-ended stream
        // within `MAX_ADOPT_GAP` can adopt it, while letting all other live workers
        // finish downloading every reachable byte before reporting `LinkExpired`.
        if s.live > 1 {
            s.live -= 1;
            s.segs[i].active = false;
            s.segs[i].owner = 0;
            s.segs[i].http_end = 0;
            s.segs[i].disconnected = false;
            s.segs[i].auth_failed = true;
            return true;
        }
        false
    }

    /// When segment `i` finishes while holding a live HTTP response positioned at
    /// `stream_pos` (valid through `http_end`), try to continue directly onto an idle
    /// (or disconnected/backing-off on an expiring link) downstream segment within
    /// `MAX_ADOPT_GAP` without opening a new HTTP request.
    fn adopt_next_on_stream(&self, i: usize, owner: u64, stream_pos: u64, http_end: u64) -> Option<(usize, u64, u64)> {
        if stream_pos >= http_end {
            return None;
        }
        let mut s = self.sched();
        if s.segs[i].owner != owner {
            return None;
        }
        let allow_gap = s.link_expiring || !s.splitting_allowed();
        let next_i = s
            .segs
            .iter()
            .enumerate()
            .filter(|&(idx, seg)| {
                if idx == i || seg.written >= seg.end || seg.written < stream_pos || seg.written >= http_end {
                    return false;
                }
                let takeable = !seg.active || (allow_gap && seg.disconnected && seg.http_end == 0);
                if !takeable {
                    return false;
                }
                let gap = seg.written - stream_pos;
                if gap == 0 {
                    return true;
                }
                if !allow_gap || gap > MAX_ADOPT_GAP {
                    return false;
                }
                // Don't skip over a closer active healthy upstream stream that will reach `seg` with less overlap.
                !s.segs.iter().enumerate().any(|(k, other)| {
                    k != i
                        && other.active
                        && !other.disconnected
                        && other.pos > stream_pos
                        && other.pos <= seg.written
                        && (other.http_end == 0 || other.http_end > seg.written)
                })
            })
            .min_by_key(|&(_, seg)| seg.written)
            .map(|(idx, _)| idx)?;

        let took_over_disconnected = s.segs[next_i].active;
        let new_owner = s.alloc_owner();
        s.segs[i].active = false;
        s.segs[i].owner = 0;
        s.segs[i].http_end = 0;
        let next = &mut s.segs[next_i];
        next.active = true;
        next.owner = new_owner;
        next.disconnected = false;
        next.pos = next.written;
        next.http_end = http_end;
        next.auth_failed = false;
        let next_written = next.written;
        drop(s);
        if took_over_disconnected {
            self.wake.notify_waiters();
        }
        Some((next_i, new_owner, next_written))
    }
}

enum Fail {
    /// Retrying won't help (bad status, wrong range, disk error).
    Fatal(Error),
    /// The server pushed back on this connection count (429/503).
    Busy(Option<Duration>, Error),
    /// Mid-download 403/401/410 (likely expired presigned URL or connection cap).
    AuthRejected(StatusCode),
    /// An active upstream open-ended stream already took over this disconnected segment.
    Superseded,
    /// A tail connection slowed to a crawl while the rest of the download was fast.
    Trickle,
    Retry(Error),
}

enum Flow {
    Done,
    /// This worker gave its segment back and should exit.
    Released,
}

fn initial_split(total: u64, conns: usize) -> Vec<Seg> {
    let n = (conns as u64).min((total / MIN_INIT_SEG).max(1));
    let size = total.div_ceil(n);
    (0..n).map(|i| Seg::new(i * size, ((i + 1) * size).min(total))).filter(|s| s.written < s.end).collect()
}

/// Pre-split resumed gaps across `conns` upfront so short-expiry signed URLs launch
/// full parallelism immediately while the signature is still valid.
fn split_resumed(gaps: &[[u64; 2]], conns: usize) -> Vec<Seg> {
    let mut segs: Vec<Seg> = gaps.iter().map(|s| Seg::new(s[0], s[1])).collect();
    while segs.len() < conns {
        let Some((idx, rem)) = segs
            .iter()
            .enumerate()
            .map(|(i, s)| (i, s.end.saturating_sub(s.written)))
            .max_by_key(|&(_, rem)| rem)
        else {
            break;
        };
        if rem < MIN_INIT_SEG * 2 {
            break;
        }
        let mid = segs[idx].written + rem / 2;
        let end = std::mem::replace(&mut segs[idx].end, mid);
        segs.push(Seg::new(mid, end));
    }
    segs.sort_by_key(|s| s.written);
    segs
}

#[cfg(unix)]
fn write_all_at(f: &File, buf: &[u8], off: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    f.write_all_at(buf, off)
}
#[cfg(windows)]
fn write_all_at(f: &File, mut buf: &[u8], mut off: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_write(buf, off)?;
        buf = &buf[n..];
        off += n as u64;
    }
    Ok(())
}

async fn flush(ctx: &Ctx, i: usize, buf: &mut Vec<u8>, off: &mut u64) -> Result<(), Fail> {
    if buf.is_empty() {
        return Ok(());
    }
    let (data, file, at) = (std::mem::take(buf), ctx.file.clone(), *off);
    let data = tokio::task::spawn_blocking(move || write_all_at(&file, &data, at).map(|_| data))
        .await
        .expect("disk writer")
        .map_err(|e| Fail::Fatal(e.into()))?;
    let n = data.len() as u64;
    *buf = data;
    buf.clear();
    *off += n;
    {
        let mut s = ctx.sched();
        s.segs[i].written += n;
        s.last_progress = Instant::now();
    }
    ctx.stats.downloaded.fetch_add(n, Relaxed);
    ctx.stats.mark_range(at, at + n);
    Ok(())
}

/// Return a valid RFC 9110 `If-Range` validator: only a strong *quoted* ETag
/// (`"..."`) or a non-empty `Last-Modified` HTTP-date. Sending a non-standard
/// unquoted ETag (e.g. Google Takeout Drive zip downloads) causes strict
/// servers/proxies to treat `If-Range` as a mismatch and answer `200 OK`.
fn valid_if_range(etag: Option<&str>, last_modified: Option<&str>) -> Option<String> {
    if let Some(raw) = etag {
        let t = raw.trim();
        if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
            return Some(t.to_owned());
        }
    }
    last_modified.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn header_text(resp: &Response, name: reqwest::header::HeaderName) -> Option<&str> {
    resp.headers().get(name).and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty())
}

/// Verify any validator headers echoed on a `206` response still match what we probed.
/// Missing headers on `206` are allowed so servers that omit them keep working.
fn validators_match(resp: &Response, want_etag: Option<&str>, want_lm: Option<&str>) -> bool {
    if let (Some(want), Some(got)) = (want_etag, header_text(resp, ETAG))
        && got != want.trim()
    {
        return false;
    }
    if let (Some(want), Some(got)) = (want_lm, header_text(resp, LAST_MODIFIED))
        && got != want.trim()
    {
        return false;
    }
    true
}

/// On `200 OK` in reply to `Range` + `If-Range`, distinguish a server that
/// ignored `Range` while still serving the exact same file from an actual
/// file replacement.
fn ok_matches_probed(resp: &Response, ctx: &Ctx) -> bool {
    if resp.content_length() != Some(ctx.total) {
        return false;
    }
    let got_etag = header_text(resp, ETAG);
    let got_lm = header_text(resp, LAST_MODIFIED);
    let etag_ok = match (ctx.etag.as_deref(), got_etag) {
        (Some(w), Some(g)) => w.trim() == g,
        (Some(_), None) => false,
        (None, _) => true,
    };
    let lm_ok = match (ctx.last_modified.as_deref(), got_lm) {
        (Some(w), Some(g)) => w.trim() == g,
        (Some(_), None) => false,
        (None, _) => true,
    };
    (got_etag.is_some() || got_lm.is_some()) && etag_ok && lm_ok
}

async fn connect(ctx: &Ctx, pos: u64, end: u64) -> Result<Option<Response>, Fail> {
    if pos == 0
        && let Some(r) = ctx.first.lock().unwrap().take()
    {
        return Ok(Some(r));
    }
    let range_val = if ctx.use_open_range() { format!("bytes={pos}-") } else { format!("bytes={pos}-{}", end - 1) };
    let mut req = ctx.client.get(&ctx.url).headers(ctx.headers.clone()).header(RANGE, range_val);
    if let Some(val) = &ctx.if_range {
        req = req.header(IF_RANGE, val);
    }
    let req = tokio::time::timeout(ctx.header_timeout(), req.send());
    // Pausing must work even while still connecting / waiting for headers.
    tokio::select! {
        biased;
        _ = ctx.stop.cancelled() => Ok(None),
        r = req => match r {
            Ok(Ok(r)) => Ok(Some(r)),
            Ok(Err(e)) => Err(Fail::Retry(e.into())),
            Err(_) => Err(Fail::Retry(Error::Stalled)),
        },
    }
}

async fn attempt(ctx: &Ctx, seg_idx: &mut usize, owner: &mut u64, check_trickle: bool) -> Result<(), Fail> {
    let mut i = *seg_idx;
    let mut my_owner = *owner;
    // Restart from what is safely on disk; unflushed bytes are fetched again.
    let (pos, end) = {
        let mut s = ctx.sched();
        let g = &mut s.segs[i];
        if g.owner != my_owner {
            return Err(Fail::Superseded);
        }
        g.pos = g.written;
        (g.pos, g.end)
    };
    if pos >= end {
        return Ok(());
    }
    let Some(mut resp) = connect(ctx, pos, end).await? else { return Ok(()) };
    if ctx.sched().segs[i].owner != my_owner {
        return Err(Fail::Superseded);
    }
    let status = resp.status();
    match status {
        StatusCode::PARTIAL_CONTENT => {}
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
            let after = resp.headers().get(RETRY_AFTER).and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok());
            return Err(Fail::Busy(after.map(|n| Duration::from_secs(n.min(30))), Error::Http(status)));
        }
        StatusCode::OK => {
            let err = if ctx.if_range.is_some() {
                if ok_matches_probed(&resp, ctx) { Error::RangeIgnored } else { Error::FileChanged }
            } else {
                Error::RangeIgnored
            };
            return Err(Fail::Fatal(err));
        }
        StatusCode::PRECONDITION_FAILED => return Err(Fail::Fatal(Error::FileChanged)),
        StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED | StatusCode::GONE
            if ctx.stats.received() > 0 || ctx.sched().live > 1 =>
        {
            return Err(Fail::AuthRejected(status));
        }
        StatusCode::FORBIDDEN if is_url_expired(&ctx.url) => return Err(Fail::Fatal(Error::LinkExpired)),
        s if s.is_client_error() && s != StatusCode::REQUEST_TIMEOUT => return Err(Fail::Fatal(Error::Http(s))),
        s => return Err(Fail::Retry(Error::Http(s))),
    }
    let Some(ContentRange::Satisfied { start, end: cr_end, total: cr_total }) =
        resp.headers().get(CONTENT_RANGE).and_then(|v| v.to_str().ok()).and_then(parse_content_range)
    else {
        return Err(Fail::Fatal(Error::WrongRange));
    };
    if cr_total.is_some_and(|t| t != ctx.total) {
        return Err(Fail::Fatal(Error::FileChanged));
    }
    if !validators_match(&resp, ctx.etag.as_deref(), ctx.last_modified.as_deref()) {
        return Err(Fail::Fatal(Error::FileChanged));
    }
    if start != pos {
        return Err(Fail::Fatal(Error::WrongRange));
    }
    let http_end = cr_end.saturating_add(1);
    {
        let mut s = ctx.sched();
        let g = &mut s.segs[i];
        if g.owner != my_owner {
            return Err(Fail::Superseded);
        }
        g.http_end = http_end;
        g.disconnected = false;
    }

    let mut buf = Vec::with_capacity(BUF + 64 * 1024);
    let mut stream_pos = pos;
    let mut off = pos;
    let mut last_flush = Instant::now();
    let mut tail_win: Option<(Instant, u64)> = None;
    loop {
        let stall = ctx.stall_timeout();
        let item = tokio::select! {
            biased;
            _ = ctx.stop.cancelled() => return flush(ctx, i, &mut buf, &mut off).await,
            c = tokio::time::timeout(stall, resp.chunk()) => c,
        };
        let Ok(Ok(Some(chunk))) = item else {
            flush(ctx, i, &mut buf, &mut off).await?;
            let mut s = ctx.sched();
            let g = &mut s.segs[i];
            if g.owner == my_owner {
                g.http_end = 0;
            }
            return match item {
                Ok(Ok(None)) => {
                    if g.pos >= g.end {
                        Ok(())
                    } else {
                        if g.owner == my_owner {
                            g.disconnected = true;
                        }
                        Err(Fail::Retry(Error::ClosedEarly))
                    }
                }
                Ok(Err(e)) => {
                    if g.owner == my_owner {
                        g.disconnected = true;
                    }
                    Err(Fail::Retry(e.into()))
                }
                Err(_) => {
                    if g.owner == my_owner {
                        g.disconnected = true;
                    }
                    Err(Fail::Retry(Error::Stalled))
                }
                Ok(Ok(Some(_))) => unreachable!(),
            };
        };
        let mut total_taken = 0u64;
        let mut chunk_off = 0usize;
        let mut finished = false;
        while chunk_off < chunk.len() {
            if stream_pos < off {
                // Skip already-written prefix when continuing onto a downstream segment on this live stream.
                let skip = ((off - stream_pos) as usize).min(chunk.len() - chunk_off);
                stream_pos += skip as u64;
                chunk_off += skip;
                continue;
            }
            let step = ctx.limiter.as_ref().map_or(chunk.len() - chunk_off, |l| l.slice_len(chunk.len() - chunk_off));
            let part = &chunk[chunk_off..chunk_off + step];
            chunk_off += step;
            if let Some(l) = &ctx.limiter {
                tokio::select! {
                    biased;
                    _ = ctx.stop.cancelled() => return flush(ctx, i, &mut buf, &mut off).await,
                    _ = l.acquire(part.len()) => {}
                }
            }
            let (take, seg_done) = {
                let mut s = ctx.sched();
                let g = &mut s.segs[i];
                let take = (part.len() as u64).min(g.end.saturating_sub(g.pos));
                g.pos += take;
                (take as usize, g.pos >= g.end)
            };
            stream_pos += take as u64;
            total_taken += take as u64;
            ctx.stats.received.fetch_add(take as u64, Relaxed);
            buf.extend_from_slice(&part[..take]);
            let flush_at = if ctx.stats.is_preview_active() { 64 * 1024 } else { BUF };
            if seg_done || buf.len() >= flush_at || last_flush.elapsed() >= FLUSH_EVERY {
                flush(ctx, i, &mut buf, &mut off).await?;
                last_flush = Instant::now();
            }
            if seg_done {
                if let Some((next_i, next_owner, next_off)) = ctx.adopt_next_on_stream(i, my_owner, stream_pos, http_end) {
                    // Preserve any unconsumed tail of `part` so bytes stay aligned with `stream_pos`.
                    chunk_off -= part.len() - take;
                    i = next_i;
                    my_owner = next_owner;
                    *seg_idx = next_i;
                    *owner = next_owner;
                    off = next_off;
                    tail_win = None;
                    continue;
                }
                finished = true;
                break;
            }
        }
        if finished {
            return Ok(());
        }
        if check_trickle && let Some(min_bps) = ctx.tail_min_bps() {
            let (win_t, win_b) = tail_win.get_or_insert((Instant::now(), 0));
            *win_b += total_taken;
            let elapsed = win_t.elapsed();
            if elapsed >= TAIL_TRICKLE_WINDOW {
                let rate = (*win_b as f64 / elapsed.as_secs_f64()) as u64;
                if rate < min_bps {
                    flush(ctx, i, &mut buf, &mut off).await?;
                    let mut s = ctx.sched();
                    let g = &mut s.segs[i];
                    if g.owner == my_owner {
                        g.http_end = 0;
                        g.disconnected = true;
                    }
                    return Err(Fail::Trickle);
                }
                *win_t = Instant::now();
                *win_b = 0;
            }
        } else {
            tail_win = None;
        }
    }
}

async fn run_segment(ctx: &Ctx, i: &mut usize, owner: &mut u64) -> Result<Flow> {
    run_segment_with(ctx, i, owner, MAX_RETRIES, Duration::from_millis(250)).await
}

async fn run_segment_with(ctx: &Ctx, i: &mut usize, owner: &mut u64, max_retries: u32, backoff_base: Duration) -> Result<Flow> {
    let mut fails = 0u32;
    let mut trickles = 0u32;
    loop {
        let before = {
            let mut s = ctx.sched();
            if s.segs[*i].owner != *owner {
                s.live = s.live.saturating_sub(1);
                return Ok(Flow::Released);
            }
            s.segs[*i].written
        };
        let (wait, err) = match attempt(ctx, i, owner, trickles < MAX_TRICKLE_RETRIES).await {
            Ok(()) => return Ok(Flow::Done),
            Err(Fail::Fatal(e)) => return Err(e),
            Err(Fail::Superseded) => {
                let mut s = ctx.sched();
                s.live = s.live.saturating_sub(1);
                return Ok(Flow::Released);
            }
            Err(Fail::Trickle) => {
                ctx.sched().last_failure = Some(Instant::now());
                trickles += 1;
                tokio::select! {
                    _ = ctx.stop.cancelled() => return Ok(Flow::Done),
                    _ = ctx.wake.notified() => continue,
                    _ = tokio::time::sleep(Duration::from_millis(50)) => continue,
                }
            }
            Err(Fail::Retry(e)) => {
                let mut s = ctx.sched();
                s.last_failure = Some(Instant::now());
                if s.segs[*i].owner == *owner {
                    s.segs[*i].http_end = 0;
                    s.segs[*i].disconnected = true;
                }
                (None, e)
            }
            Err(Fail::AuthRejected(status)) => {
                // Immediately freeze splitting and hand any unreachable/untouched range
                // to an active upstream open-ended stream when possible.
                if ctx.release_on_auth_error(*i, *owner) {
                    return Ok(Flow::Released);
                }
                if status == StatusCode::FORBIDDEN
                    && (is_url_expired(&ctx.url) || (ctx.stats.received() > 0 && ctx.sched().expires_at.is_some()))
                {
                    return Err(Error::LinkExpired);
                }
                return Err(Error::Http(status));
            }
            Err(Fail::Busy(after, e)) => {
                // The server refuses this many connections: hand the segment back
                // and run with fewer workers instead of hammering it.
                ctx.sched().last_failure = Some(Instant::now());
                if fails >= 1 && ctx.release(*i, *owner) {
                    return Ok(Flow::Released);
                }
                (after, e)
            }
        };
        let (written_now, global_stalled) = {
            let mut s = ctx.sched();
            if s.segs[*i].owner != *owner {
                s.live = s.live.saturating_sub(1);
                return Ok(Flow::Released);
            }
            let stalled = s.last_progress.elapsed() >= Duration::from_secs(35)
                && s.last_busy.is_none_or(|t| t.elapsed() >= Duration::from_secs(35));
            (s.segs[*i].written, stalled)
        };
        fails = if written_now > before { 1 } else { fails + 1 };
        if fails > max_retries || (fails >= 5 && global_stalled) {
            // Other workers may still be fine (e.g. a server that limits connections
            // by silently dropping extra sockets): drop this worker, not the download.
            if ctx.release(*i, *owner) {
                return Ok(Flow::Released);
            }
            return Err(err);
        }
        let fast_tail = fails == 1 && matches!(err, Error::Stalled) && ctx.is_tail();
        let wait = wait.unwrap_or_else(|| {
            if fast_tail {
                Duration::from_millis(50)
            } else {
                let mult = 1u32 << (fails - 1).min(6);
                backoff_base.saturating_mul(mult).min(Duration::from_secs(15))
            }
        });
        tokio::select! {
            _ = ctx.stop.cancelled() => return Ok(Flow::Done),
            _ = ctx.wake.notified() => {}
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

async fn worker(ctx: Arc<Ctx>) -> Result<()> {
    loop {
        let (mut i, mut owner) = {
            let mut s = ctx.sched();
            let priority = ctx.stats.is_preview_active().then(|| ctx.stats.priority_offset());
            match if ctx.stop.is_cancelled() { None } else { s.next_with_priority(priority) } {
                Some(pair) => pair,
                None => {
                    s.live -= 1;
                    return Ok(());
                }
            }
        };
        let _conn = ConnGuard::new(&ctx.stats.connections);
        match run_segment(&ctx, &mut i, &mut owner).await? {
            Flow::Done => {
                let mut s = ctx.sched();
                if s.segs[i].owner == owner {
                    s.segs[i].active = false;
                    s.segs[i].owner = 0;
                    s.segs[i].http_end = 0;
                    s.segs[i].disconnected = false;
                }
            }
            Flow::Released => return Ok(()),
        }
    }
}

pub(crate) async fn run(
    client: &Client,
    req: &Request,
    mut p: Probe,
    total: u64,
    paths: &Paths,
    stats: &Arc<Stats>,
    cancel: &CancellationToken,
) -> Result<Outcome> {
    let part_len = std::fs::metadata(&paths.part).map(|m| m.len()).ok();
    let resumed = paths
        .saved
        .as_ref()
        .filter(|m| m.matches(req.resume_key(), &p) && part_len == Some(total))
        .and_then(|m| m.segments.as_deref())
        .and_then(|segs| validate_segments(segs, total));
    let now_epoch = now_unix_secs();
    let url_expiry = parse_url_expiry(&p.final_url, now_epoch).or_else(|| parse_url_expiry(&req.url, now_epoch));
    let rem_secs = url_expiry.map(|e| e.effective_remaining_secs(now_epoch));
    let imminent_expiry = rem_secs.is_some_and(|s| s <= IMMINENT_EXPIRY_SECS);
    let short_expiry = rem_secs.is_some_and(|s| s <= SHORT_EXPIRY_SECS);
    let open_range = rem_secs.is_some_and(|s| s <= MEDIUM_EXPIRY_SECS);
    let expires_at = rem_secs.map(|s| Instant::now() + Duration::from_secs(s));
    // Open all configured connections upfront while the signed URL is still valid
    // (using open-ended `Range: bytes=<pos>-` so every live connection can seamlessly
    // absorb any downstream worker that arrives after expiry or drops mid-transfer).
    // Only stay on connection 0 if the signature is already within <=3s of expiring.
    let base_conns = req.connections.clamp(1, 32);
    let conns = if imminent_expiry && resumed.is_none() && p.body.is_some() { 1 } else { base_conns };
    let (part, dir) = (paths.part.clone(), paths.dest.parent().map(|d| d.to_path_buf()).unwrap_or_default());
    let (file, segs) = tokio::task::spawn_blocking(move || -> Result<(File, Vec<Seg>)> {
        if let Some(r) = resumed {
            let segs = if short_expiry && !imminent_expiry {
                split_resumed(&r, conns)
            } else {
                r.iter().map(|s| Seg::new(s[0], s[1])).collect()
            };
            return Ok((OpenOptions::new().write(true).open(&part)?, segs));
        }
        check_space(&dir, total)?;
        let f = File::create(&part)?;
        if let Err(e) = preallocate(&f, total, &dir) {
            drop(f);
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
        Ok((f, initial_split(total, conns)))
    })
    .await
    .expect("file setup")?;

    let left: u64 = segs.iter().map(|s| s.end - s.written).sum();
    stats.downloaded.store(total - left, Relaxed);
    let init_remaining: Vec<[u64; 2]> = segs.iter().filter(|s| s.written < s.end).map(|s| [s.written, s.end]).collect();
    stats.seed_from_remaining(total, &init_remaining);
    // Only useful if some remaining range starts at 0; otherwise close it now.
    let first = p.body.take().filter(|_| segs.iter().any(|s| s.written == 0));
    let workers = conns.min(segs.len().max((left / MIN_INIT_SEG) as usize)).max(1);
    let if_range = valid_if_range(p.etag.as_deref(), p.last_modified.as_deref());
    let meta = |ctx: &Ctx| Meta::new(req.resume_key(), &p, Some(ctx.sched().remaining()));
    let ctx = Arc::new(Ctx {
        client: client.clone(),
        url: p.final_url.clone(),
        headers: p.headers.clone(),
        total,
        if_range,
        etag: p.etag.clone(),
        last_modified: p.last_modified.clone(),
        limiter: req.limiter.clone(),
        file: Arc::new(file),
        sched: Mutex::new(Sched {
            segs,
            next_owner: 0,
            live: workers,
            target: workers,
            last_busy: None,
            last_progress: Instant::now(),
            last_failure: None,
            link_expiring: short_expiry,
            expires_at,
        }),
        stop: cancel.child_token(),
        stats: stats.clone(),
        started: Instant::now(),
        first: Mutex::new(first),
        open_range,
        wake: tokio::sync::Notify::new(),
    });
    save_meta(&paths.meta, &meta(&ctx)).await?;

    let mut set = JoinSet::new();
    for _ in 0..workers {
        set.spawn(worker(ctx.clone()));
    }
    let mut save = tokio::time::interval(SYNC_EVERY);
    save.tick().await;
    let mut ramp = tokio::time::interval(RAMP_EVERY);
    ramp.tick().await;
    let mut err = None;
    loop {
        tokio::select! {
            _ = save.tick() => {
                let snapshot = meta(&ctx);
                let file = ctx.file.clone();
                if matches!(tokio::task::spawn_blocking(move || file.sync_data()).await, Ok(Ok(()))) {
                    let _ = save_meta(&paths.meta, &snapshot).await;
                }
            }
            _ = ramp.tick() => {
                if err.is_none() && !cancel.is_cancelled() {
                    let mut s = ctx.sched();
                    if s.can_add_worker() {
                        s.live += 1;
                        drop(s);
                        set.spawn(worker(ctx.clone()));
                    }
                }
            }
            r = set.join_next() => match r {
                None => break,
                Some(r) => if let Err(e) = r.expect("download worker") {
                    err.get_or_insert(e);
                    ctx.stop.cancel();
                },
            },
        }
    }

    if err.is_none() && !cancel.is_cancelled() && ctx.sched().remaining().is_empty() {
        let file = ctx.file.clone();
        tokio::task::spawn_blocking(move || file.sync_data())
            .await
            .expect("disk sync")?;
        drop(ctx); // close the file before renaming (required on Windows)
        let out = finish(paths).await?;
        stats.mark_complete(total);
        return Ok(out);
    }
    // Keep partial data and state even on FileChanged; the next probe discards it
    // only if the server's validators confirm the file really changed.
    // Stopping: make the data durable before the state that describes it.
    // Never save resume metadata if syncing the partial file failed.
    let file = ctx.file.clone();
    match tokio::task::spawn_blocking(move || file.sync_data()).await {
        Ok(Ok(())) => {
            if let Err(e) = save_meta(&paths.meta, &meta(&ctx)).await {
                err.get_or_insert(e);
            }
        }
        Ok(Err(e)) => {
            err.get_or_insert(e.into());
        }
        Err(_) => {}
    }
    let expired_unreached = {
        let s = ctx.sched();
        s.has_auth_failed() && (s.link_expiring || is_url_expired(&ctx.url))
    };
    stats.notify_progress();
    match err {
        Some(e) => Err(e),
        None if cancel.is_cancelled() => Ok(Outcome::Paused),
        None if expired_unreached => Err(Error::LinkExpired),
        None => Err(Error::Incomplete { got: stats.downloaded(), total }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn worker_releases_on_retry_exhaustion_when_others_live() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((s, _)) = l.accept().await {
                drop(s);
            }
        });

        let tmp = std::env::temp_dir().join(format!("sdm-multi-release-{}", std::process::id()));
        let file = Arc::new(File::create(&tmp).unwrap());
        let ctx = Ctx {
            client: crate::client().unwrap(),
            url: format!("http://{addr}/f.bin"),
            headers: HeaderMap::new(),
            total: 2_000_000,
            if_range: None,
            etag: None,
            last_modified: None,
            limiter: None,
            file,
            sched: Mutex::new(Sched {
                segs: vec![
                    Seg { active: true, owner: 1, ..Seg::new(0, 1_000_000) },
                    Seg { active: true, owner: 2, ..Seg::new(1_000_000, 2_000_000) },
                ],
                next_owner: 2,
                live: 2,
                target: 2,
                last_busy: None,
                last_progress: Instant::now(),
                last_failure: None,
                link_expiring: false,
                expires_at: None,
            }),
            stop: CancellationToken::new(),
            stats: Arc::new(Stats::default()),
            started: Instant::now(),
            first: Mutex::new(None),
            open_range: false,
            wake: tokio::sync::Notify::new(),
        };

        let (mut seg1, mut own1) = (1usize, 2u64);
        let r2 = run_segment_with(&ctx, &mut seg1, &mut own1, 2, Duration::from_millis(5)).await.unwrap();
        assert!(matches!(r2, Flow::Released), "excess worker should yield instead of failing download");
        assert_eq!(ctx.sched().live, 1);

        let (mut seg0, mut own0) = (0usize, 1u64);
        let r1 = run_segment_with(&ctx, &mut seg0, &mut own0, 2, Duration::from_millis(5)).await;
        assert!(r1.is_err(), "last remaining worker exhausting retries must fail cleanly");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn can_add_worker_refuses_to_ramp_while_stalled_or_failing() {
        let mut sched = Sched {
            segs: vec![
                Seg { active: true, owner: 1, ..Seg::new(0, 1_000_000) },
                Seg::new(1_000_000, 2_000_000),
            ],
            next_owner: 1,
            live: 1,
            target: 4,
            last_busy: None,
            last_progress: Instant::now(),
            last_failure: None,
            link_expiring: false,
            expires_at: None,
        };
        assert!(sched.can_add_worker(), "healthy idle segment should allow ramping");

        sched.last_failure = Some(Instant::now());
        assert!(!sched.can_add_worker(), "must not ramp fresh workers during recent failures");

        sched.last_failure = None;
        sched.last_progress = Instant::now() - RAMP_EVERY - Duration::from_secs(1);
        assert!(!sched.can_add_worker(), "must not ramp fresh workers when download made no recent progress");
    }

    #[test]
    fn priority_scheduler_targets_cursor_and_splits_trailing_seek() {
        let mut sched = Sched {
            segs: vec![
                Seg { active: true, owner: 1, pos: 0, written: 0, orig_start: 0, end: 20 * 1024 * 1024, http_end: 0, disconnected: false, auth_failed: false },
                Seg::new(20 * 1024 * 1024, 40 * 1024 * 1024),
                Seg::new(40 * 1024 * 1024, 60 * 1024 * 1024),
            ],
            next_owner: 1,
            live: 2,
            target: 4,
            last_busy: None,
            last_progress: Instant::now(),
            last_failure: None,
            link_expiring: false,
            expires_at: None,
        };
        // Seeking into idle segment [40MB..60MB) assigns that exact segment ahead of [20MB..40MB).
        let (idx, _) = sched.next_with_priority(Some(45 * 1024 * 1024)).unwrap();
        assert_eq!(idx, 2);

        // Seeking into active segment 0 at 15MB (e.g. trailing MP4 moov or forward seek) splits right at 15MB.
        let (split_idx, _) = sched.next_with_priority(Some(15 * 1024 * 1024)).unwrap();
        assert_eq!(sched.segs[split_idx].orig_start, 15 * 1024 * 1024);
        assert_eq!(sched.segs[split_idx].end, 20 * 1024 * 1024);
        assert_eq!(sched.segs[0].end, 15 * 1024 * 1024);
    }

    #[test]
    fn valid_if_range_rejects_unquoted_and_weak_etags() {
        // Google Takeout Drive style unquoted ETag must not be sent in If-Range.
        assert_eq!(valid_if_range(Some("22d15b61-1210-4df3-84ef-102cd3ec7e73-752667072968-0"), None), None);
        // Falls back to Last-Modified when ETag is unquoted or weak.
        assert_eq!(
            valid_if_range(Some("unquoted-etag"), Some("Wed, 21 Oct 2015 07:28:00 GMT")),
            Some("Wed, 21 Oct 2015 07:28:00 GMT".into())
        );
        assert_eq!(valid_if_range(Some("W/\"abc\""), Some("Wed, 21 Oct 2015 07:28:00 GMT")), Some("Wed, 21 Oct 2015 07:28:00 GMT".into()));
        assert_eq!(valid_if_range(Some("W/\"abc\""), None), None);
        // Valid quoted strong ETag passes through unchanged.
        assert_eq!(valid_if_range(Some(" \"abc123\" "), None), Some("\"abc123\"".into()));
        assert_eq!(valid_if_range(Some("\"\""), None), Some("\"\"".into()));
        // Single quote character is not a valid quoted ETag.
        assert_eq!(valid_if_range(Some("\""), None), None);
    }
}
