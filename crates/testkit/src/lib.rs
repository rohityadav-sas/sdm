//! The one test HTTP server used by the engine tests, the app tests, the
//! screenshot tool and `bench.sh`. Serves a deterministic byte pattern, so
//! any size works without holding the body in memory.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

pub fn pattern(i: u64) -> u8 {
    ((i * 31) % 251) as u8
}

pub fn expected(total: u64) -> Vec<u8> {
    (0..total).map(pattern).collect()
}

#[derive(Clone, Default)]
pub struct Cfg {
    pub size: u64,
    /// Answer `Range` requests with 206.
    pub ranges: bool,
    /// Per-connection speed cap in bytes/s (0 = unlimited).
    pub bps: u64,
    /// Only throttle requests that start at byte 0.
    pub slow_first_only: bool,
    /// Cut every Nth connection halfway through its body (0 = never).
    pub drop_every: usize,
    /// Delay before the response headers.
    pub header_delay_ms: u64,
    /// Reject (503 + Retry-After) transfers beyond this many at once (0 = no limit).
    pub max_active: usize,
    pub retry_after: u64,
    /// Answer 403 unless the request carries this header (`name`, `value`).
    pub require: Option<(String, String)>,
    /// Pretend the file has this many bytes (Content-Range only).
    pub fake_total: u64,
    /// Chunked encoding, no Content-Length, Range ignored.
    pub chunked: bool,
    /// Sent as `Content-Disposition: attachment; filename="…"`.
    pub filename: Option<String>,
}

impl Cfg {
    pub fn new(size: u64) -> Self {
        Self { size, ranges: true, ..Default::default() }
    }
}

#[derive(Default)]
pub struct Counters {
    pub hits: AtomicUsize,
    pub active: AtomicUsize,
    pub peak: AtomicUsize,
    pub rejected: AtomicUsize,
    /// Body bytes written.
    pub sent: AtomicU64,
}

pub struct Server {
    /// `http://127.0.0.1:port`
    pub base: String,
    pub stats: Arc<Counters>,
}

impl Server {
    pub fn url(&self, path: &str) -> String {
        format!("{}/{}", self.base, path.trim_start_matches('/'))
    }
    pub fn hits(&self) -> usize {
        self.stats.hits.load(SeqCst)
    }
    pub fn sent(&self) -> u64 {
        self.stats.sent.load(SeqCst)
    }
}

/// Serve on a random local port. Paths containing "missing" answer 404.
pub fn serve(cfg: Cfg) -> Server {
    serve_on("127.0.0.1:0", cfg).expect("bind test server")
}

pub fn serve_on(addr: impl ToSocketAddrs, cfg: Cfg) -> std::io::Result<Server> {
    let l = TcpListener::bind(addr)?;
    let base = format!("http://{}", l.local_addr()?);
    let stats = Arc::new(Counters::default());
    let (cfg, st) = (Arc::new(cfg), stats.clone());
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let (cfg, st) = (cfg.clone(), st.clone());
            std::thread::spawn(move || {
                let _ = handle(s, &cfg, &st);
            });
        }
    });
    Ok(Server { base, stats })
}

struct Slot<'a>(&'a AtomicUsize);
impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

fn handle(mut s: TcpStream, cfg: &Cfg, st: &Counters) -> std::io::Result<()> {
    let mut buf = [0u8; 8192];
    let mut n = 0;
    while !buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
        let r = s.read(&mut buf[n..])?;
        if r == 0 || n + r == buf.len() {
            return Ok(());
        }
        n += r;
    }
    let hit = st.hits.fetch_add(1, SeqCst) + 1;
    let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
    let reply = |s: &mut TcpStream, status: &str, extra: &str| {
        s.write_all(format!("HTTP/1.1 {status}\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n").as_bytes())
    };
    if let Some((k, v)) = &cfg.require {
        let want = format!("{}: {}", k.to_ascii_lowercase(), v.to_ascii_lowercase());
        if !req.lines().any(|l| l.trim() == want) {
            return reply(&mut s, "403 Forbidden", "");
        }
    }
    if req.split_whitespace().nth(1).is_some_and(|p| p.contains("missing")) {
        return reply(&mut s, "404 Not Found", "");
    }
    let disposition = cfg.filename.as_ref().map(|f| format!("Content-Disposition: attachment; filename=\"{f}\"\r\n")).unwrap_or_default();
    let total = cfg.size;

    if cfg.chunked {
        s.write_all(format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n{disposition}\r\n").as_bytes())?;
        let mut pos = 0;
        while pos < total {
            let len = 50_000.min(total - pos);
            s.write_all(format!("{len:x}\r\n").as_bytes())?;
            s.write_all(&(pos..pos + len).map(pattern).collect::<Vec<_>>())?;
            s.write_all(b"\r\n")?;
            st.sent.fetch_add(len, SeqCst);
            pos += len;
        }
        return s.write_all(b"0\r\n\r\n");
    }

    let range = req.lines().find_map(|l| l.strip_prefix("range: bytes=")).filter(|_| cfg.ranges);
    if total == 0 && range.is_some() {
        return reply(&mut s, "416 Range Not Satisfiable", "Content-Range: bytes */0\r\n");
    }
    let range = range.and_then(|r| {
        let (a, b) = r.trim().split_once('-')?;
        let b = if b.is_empty() { total - 1 } else { b.parse::<u64>().ok()?.min(total - 1) };
        Some((a.parse::<u64>().ok()?, b))
    });
    let (a, end, head) = match range {
        Some((a, b)) => {
            let shown = if cfg.fake_total > 0 { cfg.fake_total } else { total };
            (a, b + 1, format!("206 Partial Content\r\nContent-Range: bytes {a}-{b}/{shown}\r\nContent-Length: {}", b + 1 - a))
        }
        None => (0, total, format!("200 OK\r\nContent-Length: {total}")),
    };

    let big = end - a > 1000;
    let _slot = if big && cfg.max_active > 0 {
        let now = st.active.fetch_add(1, SeqCst) + 1;
        let slot = Slot(&st.active);
        if now > cfg.max_active {
            st.rejected.fetch_add(1, SeqCst);
            return reply(&mut s, "503 Service Unavailable", &format!("Retry-After: {}\r\n", cfg.retry_after));
        }
        st.peak.fetch_max(now, SeqCst);
        Some(slot)
    } else {
        None
    };
    if big && cfg.header_delay_ms > 0 {
        std::thread::sleep(Duration::from_millis(cfg.header_delay_ms));
    }
    s.write_all(format!("HTTP/1.1 {head}\r\nAccept-Ranges: bytes\r\nETag: \"t1\"\r\n{disposition}Connection: close\r\n\r\n").as_bytes())?;

    let cut = cfg.drop_every > 0 && hit % cfg.drop_every == 0 && end - a > 200_000;
    let end = if cut { a + (end - a) / 2 } else { end };
    let throttle = cfg.bps > 0 && big && (!cfg.slow_first_only || a == 0);
    let mut chunk = vec![0u8; 65536];
    let mut pos = a;
    while pos < end {
        let len = (chunk.len() as u64).min(end - pos) as usize;
        for (i, c) in chunk[..len].iter_mut().enumerate() {
            *c = pattern(pos + i as u64);
        }
        s.write_all(&chunk[..len])?;
        st.sent.fetch_add(len as u64, SeqCst);
        pos += len as u64;
        if throttle {
            std::thread::sleep(Duration::from_nanos(len as u64 * 1_000_000_000 / cfg.bps));
        }
    }
    Ok(())
}
