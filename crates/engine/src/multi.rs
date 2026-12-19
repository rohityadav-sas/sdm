//! Multi-connection engine: up to 32 parallel HTTP/1.1 range connections with
//! IDM-style dynamic splitting (an idle worker takes half of the largest
//! remaining segment), retry with backoff, and resumable on-disk state.
//!
//! All scheduling state lives behind one mutex (`Sched`), so handing a segment
//! back and deciding to exit can never race: a segment always has an owner or
//! is visible to a worker that will still look for work.

use crate::probe::{ContentRange, Probe, parse_content_range};
use crate::state::{Meta, Paths, check_space, finish, preallocate, save_meta, validate_segments};
use crate::{ConnGuard, Error, Outcome, RateLimiter, Request, Result, Stats};
use reqwest::header::{CONTENT_RANGE, HeaderMap, IF_RANGE, RANGE, RETRY_AFTER};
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
const TAIL_HEADER_STALL: Duration = Duration::from_secs(4); // faster connect retry when down to 1-2 connections
const BODY_STALL: Duration = Duration::from_secs(10); // silence mid-body while several sockets run
const TAIL_STALL: Duration = Duration::from_secs(3); // shorter silence threshold when down to 1-2 connections
const TAIL_TRICKLE_WINDOW: Duration = Duration::from_millis(1500);
const MAX_TRICKLE_RETRIES: u32 = 3;
const MIN_INIT_SEG: u64 = 1 << 20; // don't start segments smaller than 1 MiB
const MIN_SPLIT: u64 = 256 * 1024; // remaining bytes required to split a segment
const MAX_RETRIES: u32 = 12;

/// A byte range [written, end) owned by at most one worker.
struct Seg {
    /// Contiguous prefix already on disk (absolute offset).
    written: u64,
    /// Received so far, buffered or not (>= written). Splits happen after it.
    pos: u64,
    /// Shrinks when another worker takes the second half.
    end: u64,
    active: bool,
}

impl Seg {
    fn new(start: u64, end: u64) -> Self {
        Self { written: start, pos: start, end, active: false }
    }
}

struct Sched {
    segs: Vec<Seg>,
    /// Workers still running; shrinks when the server limits connections.
    live: usize,
    /// Target worker count to recover toward after transient 429/503 pushback clears.
    target: usize,
    last_busy: Option<Instant>,
}

impl Sched {
    /// Next unit of work: an idle segment, else half of the largest active one.
    fn next(&mut self) -> Option<usize> {
        if let Some(i) = self.segs.iter().position(|s| !s.active && s.written < s.end) {
            self.segs[i].active = true;
            return Some(i);
        }
        let (i, rem) = self
            .segs
            .iter()
            .enumerate()
            .filter(|(_, s)| s.active)
            .map(|(i, s)| (i, s.end.saturating_sub(s.pos)))
            .max_by_key(|&(_, rem)| rem)?;
        if rem < MIN_SPLIT {
            return None;
        }
        let victim = &mut self.segs[i];
        let mid = victim.pos + rem / 2;
        let end = std::mem::replace(&mut victim.end, mid);
        self.segs.push(Seg { active: true, ..Seg::new(mid, end) });
        Some(self.segs.len() - 1)
    }

    fn remaining(&self) -> Vec<[u64; 2]> {
        self.segs.iter().filter(|s| s.written < s.end).map(|s| [s.written, s.end]).collect()
    }

    fn can_add_worker(&self) -> bool {
        if self.live == 0 || self.live >= self.target {
            return false;
        }
        if self.last_busy.is_some_and(|t| t.elapsed() < RAMP_EVERY) {
            return false;
        }
        self.segs.iter().any(|s| !s.active && s.written < s.end)
            || self.segs.iter().filter(|s| s.active).any(|s| s.end.saturating_sub(s.pos) >= MIN_SPLIT)
    }
}

struct Ctx {
    client: Client,
    url: String,
    headers: HeaderMap,
    total: u64,
    /// Strong ETag or Last-Modified sent via `If-Range` to detect mid-download replacement.
    if_range: Option<String>,
    limiter: Option<Arc<RateLimiter>>,
    file: Arc<File>,
    sched: Mutex<Sched>,
    stop: CancellationToken,
    stats: Arc<Stats>,
    started: Instant,
    /// The probe response (streaming from byte 0), for whoever starts at 0.
    first: Mutex<Option<Response>>,
}

impl Ctx {
    fn sched(&self) -> std::sync::MutexGuard<'_, Sched> {
        self.sched.lock().unwrap()
    }

    fn is_tail(&self) -> bool {
        let s = self.sched();
        if s.live <= 4 {
            return true;
        }
        let rem: u64 = s.segs.iter().map(|seg| seg.end.saturating_sub(seg.pos)).sum();
        self.total > 0 && rem > 0 && rem.saturating_mul(20) <= self.total
    }

    fn header_timeout(&self) -> Duration {
        if self.is_tail() { TAIL_HEADER_STALL } else { HEADER_STALL }
    }

    fn stall_timeout(&self) -> Duration {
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
    fn release(&self, i: usize) -> bool {
        let mut s = self.sched();
        s.last_busy = Some(Instant::now());
        if s.live <= 1 {
            return false;
        }
        s.live -= 1;
        s.segs[i].active = false;
        true
    }
}

enum Fail {
    /// Retrying won't help (bad status, wrong range, disk error).
    Fatal(Error),
    /// The server pushed back on this connection count (429/503).
    Busy(Option<Duration>, Error),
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
    ctx.sched().segs[i].written += n;
    ctx.stats.downloaded.fetch_add(n, Relaxed);
    Ok(())
}

async fn connect(ctx: &Ctx, pos: u64, end: u64) -> Result<Option<Response>, Fail> {
    if pos == 0
        && let Some(r) = ctx.first.lock().unwrap().take()
    {
        return Ok(Some(r));
    }
    let mut req = ctx.client.get(&ctx.url).headers(ctx.headers.clone()).header(RANGE, format!("bytes={pos}-{}", end - 1));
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

async fn attempt(ctx: &Ctx, i: usize, check_trickle: bool) -> Result<(), Fail> {
    // Restart from what is safely on disk; unflushed bytes are fetched again.
    let (pos, end) = {
        let mut s = ctx.sched();
        let g = &mut s.segs[i];
        g.pos = g.written;
        (g.pos, g.end)
    };
    if pos >= end {
        return Ok(());
    }
    let Some(mut resp) = connect(ctx, pos, end).await? else { return Ok(()) };
    let status = resp.status();
    match status {
        StatusCode::PARTIAL_CONTENT => {}
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
            let after = resp.headers().get(RETRY_AFTER).and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok());
            return Err(Fail::Busy(after.map(|n| Duration::from_secs(n.min(30))), Error::Http(status)));
        }
        StatusCode::OK => return Err(Fail::Fatal(if ctx.if_range.is_some() { Error::FileChanged } else { Error::RangeIgnored })),
        StatusCode::PRECONDITION_FAILED => return Err(Fail::Fatal(Error::FileChanged)),
        StatusCode::FORBIDDEN if ctx.stats.received() > 0 && ctx.sched().live > 1 => {
            return Err(Fail::Busy(Some(Duration::from_millis(100)), Error::Http(status)));
        }
        s if s.is_client_error() && s != StatusCode::REQUEST_TIMEOUT => return Err(Fail::Fatal(Error::Http(s))),
        s => return Err(Fail::Retry(Error::Http(s))),
    }
    let Some(ContentRange::Satisfied { start, total: cr_total, .. }) =
        resp.headers().get(CONTENT_RANGE).and_then(|v| v.to_str().ok()).and_then(parse_content_range)
    else {
        return Err(Fail::Fatal(Error::WrongRange));
    };
    if cr_total.is_some_and(|t| t != ctx.total) {
        return Err(Fail::Fatal(Error::FileChanged));
    }
    if start != pos {
        return Err(Fail::Fatal(Error::WrongRange));
    }

    let mut buf = Vec::with_capacity(BUF + 64 * 1024);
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
            return match item {
                Ok(Ok(None)) => {
                    let s = ctx.sched();
                    if s.segs[i].pos >= s.segs[i].end { Ok(()) } else { Err(Fail::Retry(Error::ClosedEarly)) }
                }
                Ok(Err(e)) => Err(Fail::Retry(e.into())),
                Err(_) => Err(Fail::Retry(Error::Stalled)),
                Ok(Ok(Some(_))) => unreachable!(),
            };
        };
        let mut total_taken = 0u64;
        let mut chunk_off = 0usize;
        let mut finished = false;
        while chunk_off < chunk.len() {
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
            total_taken += take as u64;
            ctx.stats.received.fetch_add(take as u64, Relaxed);
            buf.extend_from_slice(&part[..take]);
            if seg_done || buf.len() >= BUF || last_flush.elapsed() >= FLUSH_EVERY {
                flush(ctx, i, &mut buf, &mut off).await?;
                last_flush = Instant::now();
            }
            if seg_done {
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

async fn run_segment(ctx: &Ctx, i: usize) -> Result<Flow> {
    run_segment_with(ctx, i, MAX_RETRIES, Duration::from_millis(250)).await
}

async fn run_segment_with(ctx: &Ctx, i: usize, max_retries: u32, backoff_base: Duration) -> Result<Flow> {
    let mut fails = 0u32;
    let mut trickles = 0u32;
    loop {
        let before = ctx.sched().segs[i].written;
        let (wait, err) = match attempt(ctx, i, trickles < MAX_TRICKLE_RETRIES).await {
            Ok(()) => return Ok(Flow::Done),
            Err(Fail::Fatal(e)) => return Err(e),
            Err(Fail::Trickle) => {
                trickles += 1;
                tokio::select! {
                    _ = ctx.stop.cancelled() => return Ok(Flow::Done),
                    _ = tokio::time::sleep(Duration::from_millis(50)) => continue,
                }
            }
            Err(Fail::Retry(e)) => (None, e),
            Err(Fail::Busy(after, e)) => {
                // The server refuses this many connections: hand the segment back
                // and run with fewer workers instead of hammering it.
                if fails >= 1 && ctx.release(i) {
                    return Ok(Flow::Released);
                }
                (after, e)
            }
        };
        fails = if ctx.sched().segs[i].written > before { 1 } else { fails + 1 };
        if fails > max_retries {
            // Other workers may still be fine (e.g. a server that limits connections
            // by silently dropping extra sockets): drop this worker, not the download.
            if ctx.release(i) {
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
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

async fn worker(ctx: Arc<Ctx>) -> Result<()> {
    loop {
        let i = {
            let mut s = ctx.sched();
            match if ctx.stop.is_cancelled() { None } else { s.next() } {
                Some(i) => i,
                None => {
                    s.live -= 1;
                    return Ok(());
                }
            }
        };
        let _conn = ConnGuard::new(&ctx.stats.connections);
        match run_segment(&ctx, i).await? {
            Flow::Done => ctx.sched().segs[i].active = false,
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
    let conns = req.connections.clamp(1, 32);
    let (part, dir) = (paths.part.clone(), paths.dest.parent().map(|d| d.to_path_buf()).unwrap_or_default());
    let (file, segs) = tokio::task::spawn_blocking(move || -> Result<(File, Vec<Seg>)> {
        if let Some(r) = resumed {
            return Ok((OpenOptions::new().write(true).open(&part)?, r.iter().map(|s| Seg::new(s[0], s[1])).collect()));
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
    // Only useful if some remaining range starts at 0; otherwise close it now.
    let first = p.body.take().filter(|_| segs.iter().any(|s| s.written == 0));
    let workers = conns.min(segs.len().max((left / MIN_INIT_SEG) as usize)).max(1);
    let if_range = p
        .etag
        .as_deref()
        .filter(|e| !e.trim_start().starts_with("W/"))
        .or(p.last_modified.as_deref())
        .map(str::to_owned);
    let meta = |ctx: &Ctx| Meta::new(req.resume_key(), &p, Some(ctx.sched().remaining()));
    let ctx = Arc::new(Ctx {
        client: client.clone(),
        url: p.final_url.clone(),
        headers: p.headers.clone(),
        total,
        if_range,
        limiter: req.limiter.clone(),
        file: Arc::new(file),
        sched: Mutex::new(Sched { segs, live: workers, target: workers, last_busy: None }),
        stop: cancel.child_token(),
        stats: stats.clone(),
        started: Instant::now(),
        first: Mutex::new(first),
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
        return finish(paths).await;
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
    match err {
        Some(e) => Err(e),
        None if cancel.is_cancelled() => Ok(Outcome::Paused),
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
            limiter: None,
            file,
            sched: Mutex::new(Sched {
                segs: vec![Seg { active: true, ..Seg::new(0, 1_000_000) }, Seg { active: true, ..Seg::new(1_000_000, 2_000_000) }],
                live: 2,
                target: 2,
                last_busy: None,
            }),
            stop: CancellationToken::new(),
            stats: Arc::new(Stats::default()),
            started: Instant::now(),
            first: Mutex::new(None),
        };

        let r2 = run_segment_with(&ctx, 1, 2, Duration::from_millis(5)).await.unwrap();
        assert!(matches!(r2, Flow::Released), "excess worker should yield instead of failing download");
        assert_eq!(ctx.sched().live, 1);

        let r1 = run_segment_with(&ctx, 0, 2, Duration::from_millis(5)).await;
        assert!(r1.is_err(), "last remaining worker exhausting retries must fail cleanly");
        let _ = std::fs::remove_file(&tmp);
    }
}
