//! One plain stream, for servers without range support or without a known
//! size. Such downloads can't resume: pausing keeps the name, not the bytes.

use crate::probe::Probe;
use crate::state::{Meta, Paths, check_space, finish, save_meta};
use crate::{ConnGuard, Error, Outcome, Request, Result, Stats};
use reqwest::{Client, StatusCode};
use std::sync::atomic::Ordering::Relaxed;
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio_util::sync::CancellationToken;

pub(crate) async fn run(
    client: &Client,
    req: &Request,
    p: Probe,
    paths: &Paths,
    stats: &Stats,
    cancel: &CancellationToken,
) -> Result<Outcome> {
    // Written so the next attempt finds the same file name again.
    save_meta(&paths.meta, &Meta::new(req.resume_key(), &p, None)).await?;
    if let Some(t) = p.total
        && let Some(dir) = paths.dest.parent()
    {
        check_space(dir, t)?;
    }
    let resp = match p.body {
        Some(r) => Some(r),
        None if p.total == Some(0) => None, // empty file: nothing to fetch
        None => {
            let r = client.get(&p.final_url).headers(p.headers.clone()).send().await?;
            if r.status() == StatusCode::PARTIAL_CONTENT {
                return Err(Error::WrongRange);
            }
            if !r.status().is_success() {
                return Err(Error::Http(r.status()));
            }
            Some(r)
        }
    };

    let mut w = BufWriter::with_capacity(256 * 1024, tokio::fs::File::create(&paths.part).await?);
    stats.downloaded.store(0, Relaxed);
    if let Some(mut resp) = resp {
        let _conn = ConnGuard::new(&stats.connections);
        loop {
            let chunk = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(Outcome::Paused),
                c = resp.chunk() => match c? {
                    Some(c) => c,
                    None => break,
                },
            };
            let mut off = 0;
            while off < chunk.len() {
                let step = req.limiter.as_ref().map_or(chunk.len() - off, |l| l.slice_len(chunk.len() - off));
                let part = &chunk[off..off + step];
                if let Some(l) = &req.limiter {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Ok(Outcome::Paused),
                        _ = l.acquire(part.len()) => {}
                    }
                }
                w.write_all(part).await?;
                let n = part.len() as u64;
                let prev = stats.downloaded.fetch_add(n, Relaxed);
                let end = prev + n;
                stats.received.fetch_add(n, Relaxed);
                if stats.is_preview_active() || end / (256 * 1024) > prev / (256 * 1024) {
                    w.flush().await?;
                    // Single-stream writes strictly sequentially from byte 0, so flushing
                    // makes the entire `[0, end)` prefix verified on disk without gaps.
                    stats.mark_range(0, end);
                }
                off += step;
            }
        }
    }
    w.flush().await?;
    w.get_ref().sync_data().await?;
    drop(w);

    let got = stats.downloaded();
    if let Some(total) = p.total
        && got != total
    {
        stats.notify_progress();
        return Err(Error::Incomplete { got, total });
    }
    let out = finish(paths).await?;
    stats.mark_complete(got);
    Ok(out)
}
