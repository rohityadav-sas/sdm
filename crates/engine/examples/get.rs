//! The engine from a terminal (benchmarking, debugging):
//!   cargo run --release -p engine --example get -- [-d DIR] [-c N] [--limit MB/s] [-H 'Name: value'] [--discard] URL

use engine::{CancellationToken, Outcome, RateLimiter, Request, Stats, Target};
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn size(b: u64) -> String {
    match b {
        0..1024 => format!("{b} B"),
        _ if b < 1 << 20 => format!("{:.1} KB", b as f64 / 1024.0),
        _ if b < 1 << 30 => format!("{:.1} MB", b as f64 / 1048576.0),
        _ => format!("{:.1} GB", b as f64 / 1073741824.0),
    }
}

fn usage() -> ! {
    eprintln!("usage: get [-d DIR] [-c CONNECTIONS] [--limit MB/s] [-H 'Name: value'] [--discard] URL");
    std::process::exit(2)
}

#[tokio::main]
async fn main() {
    let (mut url, mut dir, mut conns, mut limit, mut discard, mut headers) = (None, None, 8, 0.0, false, Vec::new());
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        let mut val = || it.next().unwrap_or_else(|| usage());
        match a.as_str() {
            "-d" | "--dir" => dir = Some(val()),
            "-c" | "--connections" => conns = val().parse().unwrap_or_else(|_| usage()),
            "--limit" => limit = val().parse().unwrap_or_else(|_| usage()),
            "-H" | "--header" => headers.push(val()),
            "--discard" => discard = true,
            s if !s.starts_with('-') && url.is_none() => url = Some(s.to_string()),
            _ => usage(),
        }
    }
    let dir = dir.map(Into::into).or_else(|| std::env::current_dir().ok()).unwrap();
    let req = Request {
        connections: conns,
        headers: engine::header_map(headers.iter().filter_map(|h| h.split_once(':')).map(|(k, v)| (k.trim(), v.trim()))),
        limiter: (limit > 0.0).then(|| RateLimiter::new((limit * 1048576.0) as u64)),
        ..Request::new(url.unwrap_or_else(|| usage()), Target::Dir(dir))
    };

    let (stats, token) = (Arc::new(Stats::default()), CancellationToken::new());
    let t = token.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        t.cancel();
        let _ = tokio::signal::ctrl_c().await; // second Ctrl+C: force quit
        std::process::exit(130);
    });
    // Speed counts from this run's first byte, so resumed data doesn't inflate it.
    let s = stats.clone();
    let start = Instant::now();
    let ticker = tokio::spawn(async move {
        let base = loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if s.info().is_some() {
                break s.downloaded();
            }
        };
        loop {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let d = s.downloaded();
            let speed = (d - base) as f64 / start.elapsed().as_secs_f64();
            let pct = s.total().map(|t| format!("{:5.1}%", d as f64 * 100.0 / t.max(1) as f64)).unwrap_or_default();
            print!("\r{pct}  {}  {}/s  [{} conn]   ", size(d), size(speed as u64), s.connections());
            let _ = std::io::stdout().flush();
        }
    });

    let res = engine::download(&engine::client().unwrap(), &req, &stats, &token).await;
    ticker.abort();
    match res {
        Ok(Outcome::Done(path)) => {
            let secs = start.elapsed().as_secs_f64();
            let n = stats.downloaded();
            println!("\nDone: {} ({} in {secs:.1}s, avg {}/s)", path.display(), size(n), size((n as f64 / secs) as u64));
            if discard {
                let _ = std::fs::remove_file(&path);
            }
        }
        Ok(Outcome::Paused) => println!("\nPaused. Run the same command again to resume."),
        Err(e) => {
            let mut msg = e.to_string();
            let mut src = std::error::Error::source(&e);
            while let Some(s) = src {
                msg += &format!(": {s}");
                src = s.source();
            }
            eprintln!("\nError: {msg}");
            std::process::exit(1);
        }
    }
}
