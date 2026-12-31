use engine::{CancellationToken, Error, Outcome, RateLimiter, Request, Stats, Target, download, header_map};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;
use std::time::{Duration, Instant};
use testkit::{Cfg, Server, expected, serve};

/// A server whose answers name the file "test file.bin".
fn named(size: u64) -> Cfg {
    Cfg { filename: Some("test file.bin".into()), ..Cfg::new(size) }
}

/// Per-connection speed that sends one 64 KiB piece every `ms` milliseconds.
fn every_ms(ms: u64) -> u64 {
    65536 * 1000 / ms
}

struct TempDir(PathBuf);

impl std::ops::Deref for TempDir {
    type Target = Path;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tmp(name: &str) -> TempDir {
    let d = std::env::temp_dir().join(format!("sdm-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    TempDir(d)
}

fn req(srv: &Server, dir: &Path, conns: usize) -> Request {
    Request { connections: conns, ..Request::new(srv.url("x"), Target::Dir(dir.into())) }
}

async fn run(r: &Request) -> Result<(Outcome, Arc<Stats>), Error> {
    let stats = Arc::new(Stats::default());
    let out = download(&engine::client().unwrap(), r, &stats, &CancellationToken::new()).await?;
    Ok((out, stats))
}

async fn fetch_req(r: &Request) -> Result<PathBuf, Error> {
    match run(r).await?.0 {
        Outcome::Done(p) => Ok(p),
        Outcome::Paused => panic!("unexpected pause"),
    }
}

async fn fetch(srv: &Server, dir: &Path, conns: usize) -> PathBuf {
    fetch_req(&req(srv, dir, conns)).await.unwrap()
}

/// Run until `stop(downloaded, total)` says so, then pause.
async fn pause_when(r: &Request, stop: impl Fn(u64, u64) -> bool + Send + 'static) -> Outcome {
    let (stats, token) = (Arc::new(Stats::default()), CancellationToken::new());
    let (s, t) = (stats.clone(), token.clone());
    tokio::spawn(async move {
        loop {
            if s.total().is_some_and(|total| stop(s.downloaded(), total)) {
                t.cancel();
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    download(&engine::client().unwrap(), r, &stats, &token).await.unwrap()
}

fn no_partials(dir: &Path) -> bool {
    std::fs::read_dir(dir).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().ends_with(".part"))
}

#[tokio::test]
async fn single_connection_download() {
    let srv = serve(named(3_000_000));
    let dir = tmp("single");
    let out = fetch(&srv, &dir, 1).await;
    assert_eq!(out.file_name().unwrap(), "test file.bin");
    assert_eq!(std::fs::read(&out).unwrap(), expected(3_000_000));
    assert!(!dir.join("test file.bin.part").exists());
    assert!(!dir.join("test file.bin.part.json").exists());
    assert_eq!(srv.hits(), 1, "the probe's own response carries the whole file");
}

#[tokio::test]
async fn multi_connection_download_is_byte_exact() {
    let srv = serve(named(20_000_000));
    let dir = tmp("multi");
    let out = fetch(&srv, &dir, 8).await;
    assert_eq!(std::fs::read(&out).unwrap(), expected(20_000_000));
    assert!(srv.hits() >= 8, "should use several connections");
    assert!(!dir.join("test file.bin.part.json").exists());
}

#[tokio::test]
async fn thirty_two_connections() {
    let srv = serve(named(40_000_000));
    let dir = tmp("c32");
    let out = fetch(&srv, &dir, 32).await;
    assert_eq!(std::fs::read(&out).unwrap(), expected(40_000_000));
    assert!(srv.hits() >= 32);
}

#[tokio::test]
async fn connections_above_32_are_clamped() {
    let srv = serve(named(40_000_000));
    let dir = tmp("c99");
    let out = fetch(&srv, &dir, 99).await;
    assert_eq!(std::fs::read(&out).unwrap(), expected(40_000_000));
    assert!(srv.hits() <= 32 + 40, "no more than 32 at a time");
}

#[tokio::test]
async fn idle_workers_steal_from_slow_segment() {
    let srv = serve(Cfg { bps: every_ms(30), slow_first_only: true, ..named(8_000_000) });
    let dir = tmp("steal");
    let out = fetch(&srv, &dir, 4).await;
    assert_eq!(std::fs::read(&out).unwrap(), expected(8_000_000));
    // 4 initial segments + at least 2 steals from the slow one
    assert!(srv.hits() >= 6, "hits = {}", srv.hits());
}

#[tokio::test]
async fn pause_then_resume_multi() {
    let srv = serve(Cfg { bps: every_ms(20), ..named(8_000_000) });
    let dir = tmp("pause");
    let r = req(&srv, &dir, 4);
    let out = pause_when(&r, |done, total| done * 4 >= total).await;
    assert!(matches!(out, Outcome::Paused));
    assert!(dir.join("test file.bin.part.json").exists());
    assert!(!dir.join("test file.bin").exists());

    let before = srv.sent();
    let path = fetch_req(&r).await.unwrap();
    assert!(srv.sent() - before < 8_000_000 * 9 / 10, "must resume, not restart");
    assert_eq!(std::fs::read(&path).unwrap(), expected(8_000_000));
}

#[tokio::test]
async fn pause_then_resume_one_connection() {
    let srv = serve(Cfg { bps: 2_000_000, ..named(3_000_000) });
    let dir = tmp("resume1");
    let r = req(&srv, &dir, 1);
    assert!(matches!(pause_when(&r, |done, total| done * 3 >= total).await, Outcome::Paused));
    let before = srv.sent();
    let path = fetch_req(&r).await.unwrap();
    assert!(srv.sent() - before < 3_000_000 * 9 / 10, "must resume, not restart");
    assert_eq!(std::fs::read(&path).unwrap(), expected(3_000_000));
}

#[tokio::test]
async fn survives_dropped_connections() {
    let srv = serve(Cfg { drop_every: 3, ..named(10_000_000) });
    let dir = tmp("flaky");
    let out = fetch(&srv, &dir, 4).await;
    assert_eq!(std::fs::read(&out).unwrap(), expected(10_000_000));
}

#[tokio::test]
async fn small_files_retry_too() {
    // Every response bigger than 200 KB is cut halfway: a small file must keep resuming.
    let srv = serve(Cfg { drop_every: 1, ..named(500_000) });
    let dir = tmp("small-retry");
    let out = fetch(&srv, &dir, 8).await;
    assert_eq!(std::fs::read(&out).unwrap(), expected(500_000));
    assert!(srv.hits() >= 3, "retried {} times", srv.hits());
}

#[tokio::test]
async fn no_range_support_falls_back_to_one_connection() {
    let srv = serve(Cfg { ranges: false, ..named(5_000_000) });
    let dir = tmp("norange");
    let out = fetch(&srv, &dir, 16).await;
    assert_eq!(std::fs::read(&out).unwrap(), expected(5_000_000));
    assert_eq!(srv.hits(), 1, "streams the probe's response instead of asking twice");
}

#[tokio::test]
async fn existing_file_gets_numbered_name() {
    let srv = serve(named(10_000));
    let dir = tmp("dup");
    std::fs::write(dir.join("test file.bin"), b"old").unwrap();
    let out = fetch(&srv, &dir, 8).await;
    assert_eq!(out.file_name().unwrap(), "test file (1).bin");
    assert_eq!(std::fs::read(dir.join("test file.bin")).unwrap(), b"old");
}

#[tokio::test]
async fn explicit_target_file() {
    let srv = serve(named(100_000));
    let dir = tmp("target");
    let r = Request::new(srv.url("x"), Target::File(dir.join("sub/chosen.dat")));
    let out = fetch_req(&r).await.unwrap();
    assert_eq!(out, dir.join("sub/chosen.dat"));
    assert_eq!(std::fs::read(&out).unwrap(), expected(100_000));
}

#[tokio::test]
async fn pause_is_instant_while_server_is_slow_to_answer() {
    let srv = serve(Cfg { header_delay_ms: 10_000, ..named(8_000_000) });
    let dir = tmp("slowhdr");
    let r = req(&srv, &dir, 8);
    let token = CancellationToken::new();
    let t = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        t.cancel();
    });
    let started = Instant::now();
    let out = download(&engine::client().unwrap(), &r, &Arc::new(Stats::default()), &token).await.unwrap();
    assert!(matches!(out, Outcome::Paused));
    assert!(started.elapsed() < Duration::from_secs(3), "pause took {:?}", started.elapsed());
}

#[tokio::test]
async fn backs_off_when_server_limits_connections() {
    let srv = serve(Cfg { bps: every_ms(20), max_active: 3, retry_after: 1, ..named(8_000_000) });
    let started = Instant::now();
    let dir = tmp("busy");
    let out = fetch(&srv, &dir, 12).await;
    assert_eq!(std::fs::read(&out).unwrap(), expected(8_000_000));
    assert!(srv.stats.rejected.load(SeqCst) > 0, "the server should have pushed back");
    assert!(srv.stats.peak.load(SeqCst) <= 3);
    assert!(started.elapsed() < Duration::from_secs(40), "took {:?}", started.elapsed());
}

#[tokio::test]
async fn speed_limit_is_respected() {
    let srv = serve(named(6_000_000));
    let dir = tmp("limit");
    let r = Request { limiter: Some(RateLimiter::new(2_000_000)), ..req(&srv, &dir, 8) };
    let started = Instant::now();
    let out = fetch_req(&r).await.unwrap();
    let took = started.elapsed();
    assert_eq!(std::fs::read(&out).unwrap(), expected(6_000_000));
    assert!(took >= Duration::from_millis(2300), "finished too fast for a 2 MB/s limit: {took:?}");
    assert!(took < Duration::from_secs(10), "too slow: {took:?}");
}

#[tokio::test]
async fn speed_limit_can_be_lifted_while_running() {
    let srv = serve(named(4_000_000));
    let lim = RateLimiter::new(400_000); // would take ~10 s
    let dir = tmp("lift");
    let r = Request { limiter: Some(lim.clone()), ..req(&srv, &dir, 4) };
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(600)).await;
        lim.set_rate(0);
    });
    let started = Instant::now();
    let out = fetch_req(&r).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), expected(4_000_000));
    assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
}

#[tokio::test]
async fn refuses_files_bigger_than_free_disk_space() {
    let srv = serve(Cfg { fake_total: 1 << 50, ..named(2_000_000) });
    let dir = tmp("space");
    let e = fetch_req(&req(&srv, &dir, 8)).await.unwrap_err();
    assert!(matches!(e, Error::DiskFull { .. }), "{e}");
    assert!(e.to_string().contains("Not enough disk space"), "{e}");
    assert!(no_partials(&dir), "must not leave a giant partial file behind");
}

#[tokio::test]
async fn sends_custom_headers() {
    let srv = serve(Cfg { require: Some(("X-SDM-Test".into(), "yes".into())), ..named(3_000_000) });
    let dir_no = tmp("hdr-no");
    let e = fetch_req(&req(&srv, &dir_no, 8)).await.unwrap_err();
    assert!(matches!(e, Error::Http(s) if s.as_u16() == 403), "{e}");

    let dir_yes = tmp("hdr-yes");
    let r = Request { headers: header_map([("X-SDM-Test", "yes"), ("bad header", "x")]), ..req(&srv, &dir_yes, 4) };
    let out = fetch_req(&r).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), expected(3_000_000));
}

#[tokio::test]
async fn empty_file_downloads_instead_of_failing_on_416() {
    let srv = serve(Cfg::new(0));
    let dir = tmp("empty");
    let out = fetch(&srv, &dir, 8).await;
    assert_eq!(std::fs::metadata(&out).unwrap().len(), 0);
    assert_eq!(out.file_name().unwrap(), "x", "named after the URL: a 416 reply carries no file name");
}

#[tokio::test]
async fn unknown_size_chunked_download_works() {
    let srv = serve(Cfg { chunked: true, filename: Some("stream.bin".into()), ..Cfg::new(2_500_000) });
    let dir = tmp("chunked");
    let (out, stats) = run(&req(&srv, &dir, 8)).await.unwrap();
    let Outcome::Done(path) = out else { panic!() };
    assert_eq!(path.file_name().unwrap(), "stream.bin");
    assert_eq!(std::fs::read(&path).unwrap(), expected(2_500_000));
    assert_eq!((stats.downloaded(), stats.total()), (2_500_000, None));
    assert!(no_partials(&dir));
}

#[tokio::test]
async fn stale_partial_data_is_discarded_when_the_file_changed_on_the_server() {
    let srv = serve(named(6_000_000));
    let dir = tmp("changed");
    // Leftovers from an older version of the file (different ETag), full of garbage.
    std::fs::write(dir.join("test file.bin.part"), vec![0xFFu8; 6_000_000]).unwrap();
    std::fs::write(
        dir.join("test file.bin.part.json"),
        format!(r#"{{"url":"{}","total":6000000,"etag":"\"old-version\"","last_modified":null,"segments":[[1000000,6000000]]}}"#, srv.url("x")),
    )
    .unwrap();
    let out = fetch(&srv, &dir, 4).await;
    assert_eq!(std::fs::read(&out).unwrap(), expected(6_000_000), "garbage from the old version must not survive");
}

#[tokio::test]
async fn survives_a_corrupt_state_file() {
    let srv = serve(named(3_000_000));
    let dir = tmp("corrupt");
    std::fs::write(dir.join("test file.bin.part"), b"junk").unwrap();
    std::fs::write(dir.join("test file.bin.part.json"), b"{ not json").unwrap();
    let out = fetch(&srv, &dir, 4).await;
    assert_eq!(std::fs::read(&out).unwrap(), expected(3_000_000));
}

#[tokio::test]
async fn discard_removes_leftovers() {
    let srv = serve(Cfg { bps: every_ms(20), ..named(4_000_000) });
    let dir = tmp("discard");
    let r = req(&srv, &dir, 2);
    pause_when(&r, |done, _| done > 0).await;
    assert!(!no_partials(&dir));
    engine::discard(&dir.join("test file.bin"));
    assert!(std::fs::read_dir(&dir).unwrap().next().is_none());
}

#[tokio::test]
async fn recovers_from_stalled_tail_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let total: u64 = 3_000_000;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits_srv = hits.clone();

    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let hits = hits_srv.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let mut n = 0;
                while n < buf.len() {
                    let Ok(r) = s.read(&mut buf[n..]).await else { return };
                    if r == 0 {
                        return;
                    }
                    n += r;
                    if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let hit = hits.fetch_add(1, SeqCst) + 1;
                let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                let (a, b) = req
                    .lines()
                    .find_map(|l| l.strip_prefix("range: bytes="))
                    .and_then(|r| {
                        let (a, b) = r.trim().split_once('-')?;
                        let b = if b.is_empty() { total - 1 } else { b.parse::<u64>().ok()?.min(total - 1) };
                        Some((a.parse::<u64>().ok()?, b))
                    })
                    .unwrap_or((0, total - 1));
                let len = b + 1 - a;
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{b}/{total}\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\nETag: \"s1\"\r\nConnection: close\r\n\r\n"
                );
                if s.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                // Hit #2 stalls silently midway through its body, long past TAIL_STALL (4s).
                let body_end = if hit == 2 && len > 200_000 { a + 100_000 } else { b + 1 };
                let body: Vec<u8> = (a..body_end).map(testkit::pattern).collect();
                let _ = s.write_all(&body).await;
                if hit == 2 {
                    tokio::time::sleep(Duration::from_secs(20)).await;
                }
            });
        }
    });

    let dir = tmp("stall-tail");
    let r = Request {
        connections: 4,
        ..Request::new(format!("http://{addr}/stall.bin"), Target::Dir(dir.to_path_buf()))
    };
    let started = Instant::now();
    let out = fetch_req(&r).await.unwrap();
    let took = started.elapsed();
    assert_eq!(std::fs::read(&out).unwrap(), expected(total));
    assert!(hits.load(SeqCst) >= 5, "expected stall retry on fresh connection");
    assert!(took < Duration::from_secs(10), "tail stall took too long: {took:?}");
}

#[tokio::test]
async fn recovers_from_trickling_tail_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let total: u64 = 3_000_000;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let hits_srv = hits.clone();

    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let hits = hits_srv.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let mut n = 0;
                while n < buf.len() {
                    let Ok(r) = s.read(&mut buf[n..]).await else { return };
                    if r == 0 {
                        return;
                    }
                    n += r;
                    if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let hit = hits.fetch_add(1, SeqCst) + 1;
                let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                let (a, b) = req
                    .lines()
                    .find_map(|l| l.strip_prefix("range: bytes="))
                    .and_then(|r| {
                        let (a, b) = r.trim().split_once('-')?;
                        let b = if b.is_empty() { total - 1 } else { b.parse::<u64>().ok()?.min(total - 1) };
                        Some((a.parse::<u64>().ok()?, b))
                    })
                    .unwrap_or((0, total - 1));
                let len = b + 1 - a;
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{b}/{total}\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\nETag: \"t1\"\r\nConnection: close\r\n\r\n"
                );
                if s.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                // Hit #2 drips ~20 KB/s (chunks every 200ms) so zero-byte TAIL_STALL never fires.
                if hit == 2 && len > 200_000 {
                    let mut cur = a;
                    while cur <= b {
                        let end = (cur + 4096).min(b + 1);
                        let chunk: Vec<u8> = (cur..end).map(testkit::pattern).collect();
                        if s.write_all(&chunk).await.is_err() {
                            return;
                        }
                        cur = end;
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                } else {
                    let body: Vec<u8> = (a..=b).map(testkit::pattern).collect();
                    let _ = s.write_all(&body).await;
                }
            });
        }
    });

    let dir = tmp("trickle-tail");
    let r = Request {
        connections: 4,
        ..Request::new(format!("http://{addr}/trickle.bin"), Target::Dir(dir.to_path_buf()))
    };
    let started = Instant::now();
    let out = fetch_req(&r).await.unwrap();
    let took = started.elapsed();
    assert_eq!(std::fs::read(&out).unwrap(), expected(total));
    assert!(hits.load(SeqCst) >= 5, "expected trickle retry on fresh connection");
    assert!(took < Duration::from_secs(8), "trickling tail took too long: {took:?}");
}

#[tokio::test]
async fn resumes_with_stable_key_across_rotating_urls() {
    let srv = serve(Cfg { bps: every_ms(25), ..named(5_000_000) });
    let dir = tmp("key-resume");
    let first = Request {
        key: Some("ytdlp:vid123:251".into()),
        target: Target::File(dir.join("track.webm")),
        ..req(&srv, &dir, 4)
    };
    let out = pause_when(&first, |done, total| done > total / 3).await;
    assert!(matches!(out, Outcome::Paused));
    let before_hits = srv.hits();

    // Resume using a completely different signed URL path, keeping the same `key`.
    let rotated = Request {
        url: srv.url("rotated-signature-token"),
        key: Some("ytdlp:vid123:251".into()),
        target: Target::File(dir.join("track.webm")),
        ..req(&srv, &dir, 4)
    };
    let done = fetch_req(&rotated).await.unwrap();
    assert_eq!(done, dir.join("track.webm"));
    assert_eq!(std::fs::read(&done).unwrap(), expected(5_000_000));
    assert!(srv.sent() < 5_000_000 * 2, "must resume from partial rather than restarting; sent={} hits_before={before_hits}", srv.sent());
}

#[tokio::test]
async fn finish_numbers_if_dest_appeared_mid_download() {
    let total = 1_000_000u64;
    let srv = serve(Cfg { bps: 200_000, ..named(total) });
    let dir = tmp("finish-no-clobber");
    let target = dir.join("clash.bin");
    let stats = Arc::new(Stats::default());
    let cancel = CancellationToken::new();
    let r = Request {
        target: Target::File(target.clone()),
        ..req(&srv, &dir, 1)
    };
    let h = tokio::spawn({
        let s = stats.clone();
        let c = cancel.clone();
        async move { download(&engine::client().unwrap(), &r, &s, &c).await }
    });
    let part = dir.join("clash.bin.part");
    while !part.exists() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Simulate a file appearing at `target` while `.part` is still downloading.
    std::fs::write(&target, b"existing-user-file").unwrap();
    let Outcome::Done(out) = h.await.unwrap().unwrap() else { panic!("expected Done") };
    assert_eq!(std::fs::read(&target).unwrap(), b"existing-user-file", "original file must not be overwritten");
    assert_ne!(out, target);
    assert_eq!(out, dir.join("clash (1).bin"));
    assert_eq!(std::fs::read(&out).unwrap(), expected(total));
}

#[tokio::test]
async fn probe_retries_transient_503() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let body = expected(1024);
    let body_srv = body.clone();
    tokio::spawn({
        let hits = hits.clone();
        async move {
            loop {
                let Ok((mut s, _)) = l.accept().await else { break };
                let n = hits.fetch_add(1, SeqCst);
                let b = body_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let _ = s.read(&mut buf).await;
                    if n == 0 {
                        let _ = s.write_all(b"HTTP/1.1 503 Busy\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    } else {
                        let head = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-1023/1024\r\nContent-Length: 1024\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
                        );
                        let _ = s.write_all(head.as_bytes()).await;
                        let _ = s.write_all(&b).await;
                    }
                });
            }
        }
    });

    let dir = tmp("probe-503");
    let out = fetch_req(&Request::new(format!("http://{addr}/item.bin"), Target::Dir(dir.to_path_buf()))).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), body);
    assert!(hits.load(SeqCst) >= 2);
}

#[tokio::test]
async fn resume_single_large_segment_uses_multiple_workers() {
    let srv = serve(named(4_000_000));
    let dir = tmp("resume-steal");
    let dest = dir.join("big.bin");
    // Simulate a 4 MiB download paused with 1 remaining 4 MiB segment on 8 connections.
    std::fs::File::create(dest.with_extension("bin.part")).unwrap().set_len(4_000_000).unwrap();
    std::fs::write(
        dest.with_extension("bin.part.json"),
        format!(r#"{{"url":"{}","total":4000000,"segments":[[0,4000000]]}}"#, srv.url("big")),
    )
    .unwrap();
    let r = Request {
        target: Target::File(dest),
        ..req(&srv, &dir, 8)
    };
    let out = fetch_req(&r).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), expected(4_000_000));
    assert!(srv.hits() >= 2, "single large remaining segment should split across idle workers (hits={})", srv.hits());
}

fn parse_range_header(req: &str, total: u64) -> (u64, u64) {
    req.lines()
        .find_map(|l| l.strip_prefix("Range: bytes=").or_else(|| l.strip_prefix("range: bytes=")))
        .and_then(|r| {
            let (a, b) = r.trim().split_once('-')?;
            let start = a.parse::<u64>().ok()?;
            let end = if b.is_empty() { total - 1 } else { b.parse::<u64>().ok()?.min(total - 1) };
            Some((start, end))
        })
        .unwrap_or((0, total - 1))
}

#[tokio::test]
async fn transient_connect_errors_preserve_pool() {
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let total: u64 = 8_000_000;
    let body = Arc::new(expected(total));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let active_after_drops = Arc::new(AtomicUsize::new(0));
    let peak_after_drops = Arc::new(AtomicUsize::new(0));

    tokio::spawn({
        let body = body.clone();
        let hits = hits.clone();
        let active = active_after_drops.clone();
        let peak = peak_after_drops.clone();
        async move {
            loop {
                let Ok((mut s, _)) = l.accept().await else { break };
                let n = hits.fetch_add(1, SeqCst);
                let body = body.clone();
                let active = active.clone();
                let peak = peak.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let k = s.read(&mut buf).await.unwrap_or(0);
                    let req_txt = String::from_utf8_lossy(&buf[..k]);
                    // Probe (n == 0) answers with headers + 64 KiB then closes early so all workers reconnect;
                    // requests 1..=8 drop immediately so workers hit transient send errors >= 2x.
                    if (1..=8).contains(&n) {
                        return;
                    }
                    let (start, end) = parse_range_header(&req_txt, total);
                    let count = n > 8;
                    if count {
                        let cur = active.fetch_add(1, SeqCst) + 1;
                        peak.fetch_max(cur, SeqCst);
                    }
                    let len = end - start + 1;
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
                    );
                    if s.write_all(head.as_bytes()).await.is_ok() {
                        if n == 0 {
                            let _ = s.write_all(&body[start as usize..(start as usize + 65536).min(end as usize + 1)]).await;
                        } else {
                            // Paced writes keep healthy connections overlapping so we measure live concurrency.
                            let slice = &body[start as usize..=end as usize];
                            for chunk in slice.chunks(32 * 1024) {
                                if s.write_all(chunk).await.is_err() {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(2)).await;
                            }
                        }
                    }
                    if count {
                        active.fetch_sub(1, SeqCst);
                    }
                });
            }
        }
    });

    let dir = tmp("transient-drop");
    let r = Request { connections: 4, ..Request::new(format!("http://{addr}/file.bin"), Target::Dir(dir.to_path_buf())) };
    let out = fetch_req(&r).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), *body);
    assert!(
        peak_after_drops.load(SeqCst) >= 3,
        "pool should stay parallel after transient send drops (peak={})",
        peak_after_drops.load(SeqCst)
    );
}

#[tokio::test]
async fn mid_download_file_changed_preserves_partial_for_resume() {
    use std::sync::atomic::AtomicBool;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let total: u64 = 4_000_000;
    let body = Arc::new(expected(total));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let spoof_200 = Arc::new(AtomicBool::new(true));

    tokio::spawn({
        let body = body.clone();
        let spoof_200 = spoof_200.clone();
        async move {
            loop {
                let Ok((mut s, _)) = l.accept().await else { break };
                let body = body.clone();
                let spoof_200 = spoof_200.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let k = s.read(&mut buf).await.unwrap_or(0);
                    let req_txt = String::from_utf8_lossy(&buf[..k]);
                    let has_if_range = req_txt.to_ascii_lowercase().contains("if-range:");
                    // Simulate one edge node erroneously answering 200 OK to an If-Range range request.
                    if has_if_range && spoof_200.swap(false, SeqCst) {
                        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        return;
                    }
                    let (start, end) = parse_range_header(&req_txt, total);
                    let len = end - start + 1;
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nETag: \"v1\"\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
                    );
                    if s.write_all(head.as_bytes()).await.is_ok() {
                        let _ = s.write_all(&body[start as usize..=end as usize]).await;
                    }
                });
            }
        }
    });

    let dir = tmp("ifrange-keep");
    let r = Request { connections: 2, ..Request::new(format!("http://{addr}/clip.bin"), Target::Dir(dir.to_path_buf())) };
    let err = fetch_req(&r).await.unwrap_err();
    assert!(matches!(err, Error::FileChanged), "expected FileChanged, got {err}");
    assert!(!no_partials(&dir), "partial .part and .part.json must survive for re-validation");

    // Retrying against the healthy edge node completes using the saved progress.
    let out = fetch_req(&r).await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), *body);
    assert!(no_partials(&dir));
}

#[tokio::test]
async fn reject_html_aborts_before_creating_files() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut s, _)) = l.accept().await {
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 13\r\nConnection: close\r\n\r\n<html>1</html>").await;
        }
    });
    let dir = tmp("reject-html");
    let r = Request { reject_html: true, ..Request::new(format!("http://{addr}/view_video.php?viewkey=abc"), Target::Dir(dir.to_path_buf())) };
    let err = fetch_req(&r).await.unwrap_err();
    assert!(matches!(err, Error::HtmlPage), "expected HtmlPage, got {err}");
    assert!(std::fs::read_dir(&dir).unwrap().next().is_none(), "no file or partial should be written to disk");
}

#[tokio::test]
async fn rejects_416_without_explicit_zero_content_range() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (tag, header) in [("missing-cr", ""), ("nonzero-cr", "Content-Range: bytes */100\r\n")] {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let hdr = header.to_string();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = l.accept().await {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let resp = format!("HTTP/1.1 416 Range Not Satisfiable\r\n{hdr}Content-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        let dir = tmp(&format!("416-{tag}"));
        let r = Request::new(format!("http://{addr}/file.bin"), Target::Dir(dir.to_path_buf()));
        let err = fetch_req(&r).await.unwrap_err();
        assert!(
            matches!(err, Error::Http(s) if s == engine::StatusCode::RANGE_NOT_SATISFIABLE),
            "{tag}: expected 416 error, got {err}"
        );
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none(), "{tag}: must not create an empty file");
    }
}

#[tokio::test]
async fn rejects_incomplete_206_with_unknown_total_or_nonzero_start() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    for (tag, cr, body) in [
        ("nonzero-unknown", "bytes 4-6/*", &b"abc"[..]),
        ("zero-unknown", "bytes 0-6/*", &b"abcdefg"[..]),
        ("nonzero-known", "bytes 4-6/10", &b"abc"[..]),
    ] {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let cr = cr.to_string();
        let body = body.to_vec();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = l.accept().await {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: {cr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
                let _ = s.write_all(&body).await;
            }
        });
        let dir = tmp(&format!("bad206-{tag}"));
        let r = Request::new(format!("http://{addr}/slice.bin"), Target::Dir(dir.to_path_buf()));
        let err = fetch_req(&r).await.unwrap_err();
        assert!(matches!(err, Error::WrongRange), "{tag}: expected WrongRange, got {err}");
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none(), "{tag}: must not save incomplete slice");
    }
}

#[tokio::test]
async fn corrupted_overlapping_resume_metadata_restarts_cleanly() {
    let srv = serve(named(1_000_000));
    let dir = tmp("overlap-resume");
    let part = dir.join("test file.bin.part");
    std::fs::write(&part, vec![0xEE; 1_000_000]).unwrap();
    // Overlapping segments: [0, 600_000) overlaps [200_000, 1_000_000).
    std::fs::write(
        dir.join("test file.bin.part.json"),
        format!(
            r#"{{"url":"{}","total":1000000,"etag":"\"t1\"","last_modified":null,"segments":[[0,600000],[200000,1000000]]}}"#,
            srv.url("x")
        ),
    )
    .unwrap();
    assert_eq!(engine::saved_progress(&dir.join("test file.bin")), None, "overlapping segments must be rejected");
    let out = fetch(&srv, &dir, 4).await;
    assert_eq!(std::fs::read(&out).unwrap(), expected(1_000_000), "corrupted resume must restart cleanly");
    assert!(no_partials(&dir));
}

#[tokio::test]
async fn unordered_valid_resume_segments_resume_cleanly() {
    let srv = serve(named(1_000_000));
    let dir = tmp("unordered-resume");
    let exp = expected(1_000_000);
    // Pre-fill the already-downloaded middle region [300_000, 700_000), leaving two
    // out-of-order remaining segments [700_000, 1_000_000) and [0, 300_000).
    let mut part_bytes = vec![0u8; 1_000_000];
    part_bytes[300_000..700_000].copy_from_slice(&exp[300_000..700_000]);
    std::fs::write(dir.join("test file.bin.part"), &part_bytes).unwrap();
    std::fs::write(
        dir.join("test file.bin.part.json"),
        format!(
            r#"{{"url":"{}","total":1000000,"etag":"\"t1\"","last_modified":null,"segments":[[700000,1000000],[0,300000]]}}"#,
            srv.url("x")
        ),
    )
    .unwrap();
    assert_eq!(engine::saved_progress(&dir.join("test file.bin")), Some((400_000, 1_000_000)));
    let (outcome, stats) = run(&req(&srv, &dir, 2)).await.unwrap();
    let Outcome::Done(out) = outcome else { panic!("expected Done") };
    assert_eq!(std::fs::read(&out).unwrap(), exp);
    assert!(stats.received() < 1_000_000, "should resume instead of redownloading full file (received {})", stats.received());
    assert!(no_partials(&dir));
}

#[tokio::test]
async fn concurrent_downloads_of_same_url_do_not_collide() {
    let srv = serve(Cfg { bps: every_ms(5), ..named(2_000_000) });
    let dir = tmp("concurrent-same-url");
    let r1 = req(&srv, &dir, 2);
    let r2 = req(&srv, &dir, 2);
    let (res1, res2) = tokio::join!(fetch_req(&r1), fetch_req(&r2));
    let p1 = res1.expect("first concurrent download should succeed");
    let p2 = res2.expect("second concurrent download should succeed");
    assert_ne!(p1, p2, "concurrent downloads must claim distinct destination files");
    let exp = expected(2_000_000);
    assert_eq!(std::fs::read(&p1).unwrap(), exp);
    assert_eq!(std::fs::read(&p2).unwrap(), exp);
    assert!(no_partials(&dir));
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".part.lock"))
        .collect();
    assert!(leftovers.is_empty(), "lock files must be cleaned up after completion");
}

#[tokio::test]
async fn does_not_delete_or_modify_unrelated_part_lock_file() {
    let srv = serve(named(200_000));
    let dir = tmp("unrelated-lock");
    let foreign_lock = dir.join("test file.bin.part.lock");
    std::fs::write(&foreign_lock, b"unrelated user data").unwrap();

    let out = fetch(&srv, &dir, 2).await;
    assert_eq!(out, dir.join("test file (1).bin"), "should skip candidate whose .part.lock is foreign");
    assert_eq!(std::fs::read(&out).unwrap(), expected(200_000));
    assert_eq!(
        std::fs::read(&foreign_lock).unwrap(),
        b"unrelated user data",
        "SDM must never delete or alter an unrelated .part.lock file"
    );

    // Calling discard() on the original name must also leave the foreign file untouched.
    engine::discard(&dir.join("test file.bin"));
    assert_eq!(std::fs::read(&foreign_lock).unwrap(), b"unrelated user data");
}

#[tokio::test]
async fn adopts_and_cleans_stale_sdm_lock_after_crash() {
    let srv = serve(named(200_000));
    let dir = tmp("stale-sdm-lock");
    let stale_lock = dir.join("test file.bin.part.lock");
    std::fs::write(&stale_lock, b"SDM-LOCK-v1\n").unwrap();

    let out = fetch(&srv, &dir, 2).await;
    assert_eq!(out, dir.join("test file.bin"), "stale SDM lock should be adopted after a crash");
    assert_eq!(std::fs::read(&out).unwrap(), expected(200_000));
    assert!(!stale_lock.exists(), "adopted SDM lock should be removed after completion");
}

#[tokio::test]
async fn short_expiry_presigned_url_opens_parallel_and_absorbs_post_expiry_403() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let total = 4 * 1024 * 1024u64;
    let data = expected(total);
    let reqs = Arc::new(AtomicUsize::new(0));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let reqs_srv = reqs.clone();
    let data_srv = data.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let n = reqs_srv.fetch_add(1, Ordering::SeqCst) + 1;
            let body = data_srv.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let got = s.read(&mut buf).await.unwrap_or(0);
                let req_text = String::from_utf8_lossy(&buf[..got]);
                // First 2 parallel connections connect before the 30s signature expires;
                // requests 3+ arrive after expiry and receive 403 Forbidden.
                if n > 2 {
                    let _ = s.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    return;
                }
                let (start, end) = parse_range_header(&req_text, total);
                assert_eq!(end, total - 1, "short-expiry workers should request open-ended ranges");
                let slice = &body[start as usize..=end as usize];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nETag: \"s3-1\"\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                if s.write_all(hdr.as_bytes()).await.is_ok() {
                    for chunk in slice.chunks(64 * 1024) {
                        if s.write_all(chunk).await.is_err() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                }
            });
        }
    });

    let dir = tmp("short-expiry-s3-parallel");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let url = format!("http://{addr}/CiscoPacketTracer.deb?X-Amz-Expires=30&Expires={}&X-Amz-Signature=abc", now + 30);
    let mut r = Request::new(url, Target::Dir(dir.to_path_buf()));
    r.connections = 4;
    let out = fetch_req(&r).await.expect("live open-ended streams should absorb post-expiry 403 segments");
    assert_eq!(std::fs::read(&out).unwrap(), data);
    assert!(reqs.load(Ordering::SeqCst) >= 3, "should attempt parallel connections upfront before expiry");
    assert!(no_partials(&dir));
}

#[tokio::test]
async fn short_expiry_dropped_worker_after_expiry_adopted_by_upstream_stream() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let total = 4 * 1024 * 1024u64;
    let data = expected(total);
    let reqs = Arc::new(AtomicUsize::new(0));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let reqs_srv = reqs.clone();
    let data_srv = data.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let n = reqs_srv.fetch_add(1, Ordering::SeqCst) + 1;
            let body = data_srv.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let got = s.read(&mut buf).await.unwrap_or(0);
                let req_text = String::from_utf8_lossy(&buf[..got]);
                // Any reconnect after the initial 2 sockets hits 403 (expired signature).
                if n > 2 {
                    let _ = s.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    return;
                }
                let (start, end) = parse_range_header(&req_text, total);
                let slice = &body[start as usize..=end as usize];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nETag: \"s3-drop\"\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                if s.write_all(hdr.as_bytes()).await.is_err() {
                    return;
                }
                if n == 2 {
                    // Worker 2 writes 512 KiB of its range, then drops mid-transfer!
                    let _ = s.write_all(&slice[..512 * 1024]).await;
                    return;
                }
                // Worker 1 streams slowly so worker 2 drops & 403s before worker 1 reaches 2 MiB.
                for chunk in slice.chunks(64 * 1024) {
                    if s.write_all(chunk).await.is_err() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(6)).await;
                }
            });
        }
    });

    let dir = tmp("short-expiry-mid-drop");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let url = format!("http://{addr}/CiscoPacketTracer.deb?X-Amz-Expires=30&Expires={}&X-Amz-Signature=abc", now + 30);
    let mut r = Request::new(url, Target::Dir(dir.to_path_buf()));
    r.connections = 2;
    let out = fetch_req(&r).await.expect("upstream open stream should adopt dropped worker's remaining bytes");
    assert_eq!(std::fs::read(&out).unwrap(), data);
    assert!(reqs.load(Ordering::SeqCst) >= 2, "both initial parallel connections should have opened");
    assert!(no_partials(&dir));
}

#[tokio::test]
async fn imminent_expiry_presigned_url_stays_single_connection() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let data = expected(3 * 1024 * 1024);
    let reqs = Arc::new(AtomicUsize::new(0));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let reqs_srv = reqs.clone();
    let data_srv = data.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let n = reqs_srv.fetch_add(1, Ordering::SeqCst) + 1;
            let body = data_srv.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                if n > 1 {
                    let _ = s.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    return;
                }
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{}\r\nContent-Length: {}\r\nETag: \"s3-imm\"\r\nConnection: close\r\n\r\n",
                    body.len() - 1,
                    body.len(),
                    body.len()
                );
                let _ = s.write_all(hdr.as_bytes()).await;
                let _ = s.write_all(&body).await;
            });
        }
    });

    let dir = tmp("imminent-expiry-s3");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let url = format!("http://{addr}/CiscoPacketTracer.deb?X-Amz-Expires=2&Expires={}&X-Amz-Signature=abc", now + 2);
    let mut r = Request::new(url, Target::Dir(dir.to_path_buf()));
    r.connections = 16;
    let out = fetch_req(&r).await.expect("imminent-expiry presigned URL should complete on connection 0");
    assert_eq!(std::fs::read(&out).unwrap(), data);
    assert_eq!(reqs.load(Ordering::SeqCst), 1, "must reuse probe stream without opening doomed extra requests");
    assert!(no_partials(&dir));
}

#[tokio::test]
async fn opaque_expiring_link_rolls_back_split_and_completes() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let total = 3 * 1024 * 1024u64;
    let data = expected(total);
    let reqs = Arc::new(AtomicUsize::new(0));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let reqs_srv = reqs.clone();
    let data_srv = data.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let n = reqs_srv.fetch_add(1, Ordering::SeqCst) + 1;
            let body = data_srv.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let got = s.read(&mut buf).await.unwrap_or(0);
                let req_text = String::from_utf8_lossy(&buf[..got]);
                // First 2 requests succeed (probe bytes=0- and worker 2's initial range).
                // Any subsequent request (dynamic split after worker 2 finishes) gets 403!
                if n > 2 {
                    let _ = s.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    return;
                }
                let (start, end) = req_text
                    .lines()
                    .find_map(|line| {
                        let rest = line.strip_prefix("range: bytes=").or_else(|| line.strip_prefix("Range: bytes="))?;
                        let (a, b) = rest.trim().split_once('-')?;
                        let s: usize = a.parse().ok()?;
                        let e: usize = if b.is_empty() { body.len() - 1 } else { b.parse().ok()? };
                        Some((s, e.min(body.len() - 1)))
                    })
                    .unwrap_or((0, body.len() - 1));
                let slice = &body[start..=end];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nETag: \"op1\"\r\nConnection: close\r\n\r\n",
                    body.len(),
                    slice.len()
                );
                if s.write_all(hdr.as_bytes()).await.is_err() {
                    return;
                }
                if n == 1 {
                    // Slow down worker 1 slightly so worker 2 finishes first and attempts a dynamic split!
                    for chunk in slice.chunks(64 * 1024) {
                        if s.write_all(chunk).await.is_err() {
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(8)).await;
                    }
                } else {
                    let _ = s.write_all(slice).await;
                }
            });
        }
    });

    let dir = tmp("opaque-split-rollback");
    let mut r = Request::new(format!("http://{addr}/opaque.bin?token=secret"), Target::Dir(dir.to_path_buf()));
    r.connections = 2;
    let out = fetch_req(&r).await.expect("split rollback on 403 should allow worker 1 to finish seamlessly");
    assert_eq!(std::fs::read(&out).unwrap(), data);
    assert!(reqs.load(Ordering::SeqCst) >= 3, "expected worker 2 to attempt a dynamic split and hit 403");
    assert!(no_partials(&dir));
}

#[tokio::test]
async fn already_expired_presigned_url_reports_link_expired() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut s, _)) = l.accept().await {
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        }
    });
    let dir = tmp("expired-403");
    let url = format!("http://{addr}/old.deb?X-Amz-Date=20200101T000000Z&X-Amz-Expires=30&X-Amz-Signature=dead");
    let r = Request::new(url, Target::Dir(dir.to_path_buf()));
    let err = fetch_req(&r).await.unwrap_err();
    assert!(matches!(err, Error::LinkExpired), "expected LinkExpired, got {err:?}");
}

#[tokio::test]
async fn refreshed_presigned_url_resumes_partial_download_without_restarting() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let total = 8 * 1024 * 1024u64;
    let data = expected(total);
    let reqs = Arc::new(AtomicUsize::new(0));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let reqs_srv = reqs.clone();
    let data_srv = data.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let n = reqs_srv.fetch_add(1, Ordering::SeqCst) + 1;
            let body = data_srv.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let got = s.read(&mut buf).await.unwrap_or(0);
                let req_text = String::from_utf8_lossy(&buf[..got]);
                // Old signature ("sig=old") drops worker 2 after 3 MiB (> MAX_ADOPT_GAP = 2 MiB)
                // and rejects any reconnect with 403. New signature ("sig=fresh") serves normally.
                let is_old = req_text.contains("X-Amz-Signature=old");
                if is_old && n > 2 {
                    let _ = s.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    return;
                }
                let (start, end) = parse_range_header(&req_text, total);
                let slice = &body[start as usize..=end as usize];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nETag: \"pt-920\"\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                if s.write_all(hdr.as_bytes()).await.is_err() {
                    return;
                }
                if is_old && n == 2 {
                    // Write 3 MiB of the 4 MiB second half (leaving 1 MiB past the 2 MiB gap cap), then drop.
                    let _ = s.write_all(&slice[..3 * 1024 * 1024]).await;
                    return;
                }
                let _ = s.write_all(slice).await;
            });
        }
    });

    let dir = tmp("presigned-refresh-resume");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let old_url = format!("http://{addr}/PacketTracer.deb?X-Amz-Expires=30&Expires={}&X-Amz-Signature=old", now + 30);
    let mut r1 = Request::new(old_url, Target::Dir(dir.to_path_buf()));
    r1.connections = 2;
    let err = fetch_req(&r1).await.unwrap_err();
    assert!(matches!(err, Error::LinkExpired), "unreached gap > MAX_ADOPT_GAP must surface LinkExpired, got {err:?}");
    let (done, tot) = engine::saved_progress(&dir.join("PacketTracer.deb")).expect("partial progress must be saved");
    assert_eq!(tot, total);
    assert!(done >= 6 * 1024 * 1024, "healthy worker progress should be preserved (got {done})");

    // Re-adding with a fresh rotated signature resumes the exact same .part file!
    let fresh_url = format!("http://{addr}/PacketTracer.deb?X-Amz-Expires=30&Expires={}&X-Amz-Signature=fresh", now + 30);
    let mut r2 = Request::new(fresh_url, Target::Dir(dir.to_path_buf()));
    r2.connections = 2;
    let (outcome, stats) = run(&r2).await.expect("refreshed presigned URL should resume and complete");
    let Outcome::Done(out) = outcome else { panic!("expected Done") };
    assert_eq!(out, dir.join("PacketTracer.deb"), "must resume existing partial instead of creating a numbered copy");
    assert_eq!(std::fs::read(&out).unwrap(), data);
    assert!(stats.received() < total / 2, "must only download remaining bytes (received {})", stats.received());
    assert!(no_partials(&dir));
}

#[tokio::test]
async fn unquoted_etag_omits_if_range_and_completes() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let total: u64 = 4_000_000;
    let body = Arc::new(expected(total));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();

    tokio::spawn({
        let body = body.clone();
        async move {
            loop {
                let Ok((mut s, _)) = l.accept().await else { break };
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let k = s.read(&mut buf).await.unwrap_or(0);
                    let req_txt = String::from_utf8_lossy(&buf[..k]);
                    // Strict RFC 9110 server: an unquoted ETag in If-Range never matches -> 200 OK.
                    if req_txt.to_ascii_lowercase().contains("if-range:") {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nETag: 22d15b61-1210-4df3-84ef-102cd3ec7e73-0\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                        );
                        let _ = s.write_all(head.as_bytes()).await;
                        return;
                    }
                    let (start, end) = parse_range_header(&req_txt, total);
                    let len = end - start + 1;
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nETag: 22d15b61-1210-4df3-84ef-102cd3ec7e73-0\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
                    );
                    if s.write_all(head.as_bytes()).await.is_ok() {
                        let _ = s.write_all(&body[start as usize..=end as usize]).await;
                    }
                });
            }
        }
    });

    let dir = tmp("unquoted-etag");
    let r = Request { connections: 4, ..Request::new(format!("http://{addr}/drive.zip"), Target::Dir(dir.to_path_buf())) };
    let out = fetch_req(&r).await.expect("unquoted ETag must not trigger malformed If-Range failure");
    assert_eq!(std::fs::read(&out).unwrap(), *body);
    assert!(no_partials(&dir));
}

#[tokio::test]
async fn unquoted_etag_change_on_206_fails_with_file_changed() {
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let total: u64 = 4_000_000;
    let body = Arc::new(expected(total));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));

    tokio::spawn({
        let body = body.clone();
        let hits = hits.clone();
        async move {
            loop {
                let Ok((mut s, _)) = l.accept().await else { break };
                let body = body.clone();
                let hits = hits.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let k = s.read(&mut buf).await.unwrap_or(0);
                    let req_txt = String::from_utf8_lossy(&buf[..k]);
                    let (start, end) = parse_range_header(&req_txt, total);
                    let len = end - start + 1;
                    let n = hits.fetch_add(1, SeqCst);
                    let etag = if n == 0 { "rev-1" } else { "rev-2" };
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nETag: {etag}\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n"
                    );
                    if s.write_all(head.as_bytes()).await.is_ok() {
                        let _ = s.write_all(&body[start as usize..=end as usize]).await;
                    }
                });
            }
        }
    });

    let dir = tmp("unquoted-etag-change");
    let r = Request { connections: 2, ..Request::new(format!("http://{addr}/drive.zip"), Target::Dir(dir.to_path_buf())) };
    let err = fetch_req(&r).await.unwrap_err();
    assert!(matches!(err, Error::FileChanged), "changed unquoted ETag on 206 must fail with FileChanged, got {err}");
    assert!(!no_partials(&dir));
}

#[tokio::test]
async fn single_stream_preview_activation_mid_transfer_never_creates_range_gap() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let total = 700 * 1024u64;
    let body = Arc::new(expected(total));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let body_srv = body.clone();
    tokio::spawn(async move {
        if let Ok((mut s, _)) = l.accept().await {
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf).await;
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n");
            if s.write_all(head.as_bytes()).await.is_ok() {
                for chunk in body_srv.chunks(32 * 1024) {
                    if s.write_all(chunk).await.is_err() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(8)).await;
                }
            }
        }
    });

    let dir = tmp("single-stream-preview-gap");
    let stats = Arc::new(Stats::default());
    let cancel = CancellationToken::new();
    let stats_watch = stats.clone();
    let watcher = tokio::spawn(async move {
        // Wait until past the first 256 KiB flush + partially into the next unflushed buffer (~300 KiB),
        // then enable preview_active and verify there is NEVER a hole in `[0..downloaded)`.
        loop {
            let d = stats_watch.downloaded();
            if d >= 300 * 1024 && !stats_watch.is_preview_active() {
                stats_watch.set_preview_active(true);
            }
            if stats_watch.is_preview_active() {
                let snap = stats_watch.ranges_snapshot();
                assert!(
                    snap.intervals().len() <= 1,
                    "single-stream ranges must remain one contiguous prefix from 0, got {:?}",
                    snap.intervals()
                );
                if snap.complete {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(4)).await;
        }
    });

    let client = engine::client().unwrap();
    let r = Request::new(format!("http://{addr}/stream.mp4"), Target::Dir(dir.to_path_buf()));
    let Outcome::Done(out) = engine::download(&client, &r, &stats, &cancel).await.unwrap() else {
        panic!("expected Done");
    };
    watcher.await.unwrap();
    assert_eq!(std::fs::read(&out).unwrap(), *body);
}

#[tokio::test]
async fn paused_downloads_do_not_delay_subsequent_rate_limited_download() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let big = Arc::new(expected(2 * 1024 * 1024));
    let tiny = Arc::new(expected(4 * 1024));
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let (big_s, tiny_s) = (big.clone(), tiny.clone());
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else { break };
            let (b, t) = (big_s.clone(), tiny_s.clone());
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req.split_whitespace().nth(1).unwrap_or("/");
                let data = if path.starts_with("/tiny") { &t } else { &b };
                let total = data.len() as u64;
                let (start, end) = parse_range_header(&req, total);
                let slice = &data[start as usize..=end as usize];
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nETag: \"lim\"\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                if s.write_all(head.as_bytes()).await.is_ok() {
                    let _ = s.write_all(slice).await;
                }
            });
        }
    });

    let client = engine::client().unwrap();
    let limiter = engine::RateLimiter::new(512 * 1024); // 512 KiB/s
    let dir = tmp("paused-limiter-reclaim");

    // Start 4 concurrent 8-conn downloads against the shared 512 KiB/s cap, then pause all 4.
    let mut joins = Vec::new();
    let mut cancels = Vec::new();
    for idx in 0..4 {
        let c = CancellationToken::new();
        cancels.push(c.clone());
        let st = Arc::new(Stats::default());
        let mut req = Request::new(format!("http://{addr}/big{idx}.bin"), Target::File(dir.join(format!("big{idx}.bin"))));
        req.connections = 8;
        req.limiter = Some(limiter.clone());
        let cl = client.clone();
        joins.push(tokio::spawn(async move { engine::download(&cl, &req, &st, &c).await }));
    }
    tokio::time::sleep(Duration::from_millis(80)).await;
    for c in cancels {
        c.cancel();
    }
    for j in joins {
        let _ = j.await;
    }

    // Immediately run a 4 KiB download on the same limiter: must finish quickly instead of waiting ~1.95 s!
    let t0 = std::time::Instant::now();
    let st = Arc::new(Stats::default());
    let mut req = Request::new(format!("http://{addr}/tiny.bin"), Target::File(dir.join("tiny.bin")));
    req.connections = 1;
    req.limiter = Some(limiter.clone());
    let Outcome::Done(out) = engine::download(&client, &req, &st, &CancellationToken::new()).await.unwrap() else {
        panic!("expected Done");
    };
    let dt = t0.elapsed();
    assert_eq!(std::fs::read(&out).unwrap(), *tiny);
    assert!(dt < Duration::from_millis(800), "post-pause 4 KiB download took {dt:?} (leaked limiter reservation)");
}
