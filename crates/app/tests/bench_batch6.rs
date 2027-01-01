//! Manual release benchmarks for Batch 6:
//! 1. Tokio blocking-pool responsiveness under 16 concurrent active HLS writers (`max_blocking_threads(16)`).
//! 2. Preview server localhost streaming throughput (known-total & chunked growing HLS) + chunk-size sweep.
//! 3. Headless UI `confirm_clear_all` (200 completed items with real files on disk) UI-thread latency.
//! 4. Repeated unchanged history persistence baseline.
use engine::{CancellationToken, RateLimiter, Stats, Target};
use sdm_app::{preview, store, ytdlp, App, Config, MainWindow};
use slint::ComponentHandle;
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

mod common;
use common::*;

#[test]
#[ignore = "manual benchmark"]
fn bench_batch6_hls_blocking_pool_and_preview_and_clear_all() {
    // -------------------------------------------------------------------------
    // 1) Tokio blocking-pool responsiveness under 16 concurrent active HLS tracks
    //    (App::install configures `max_blocking_threads(16)` — 8 dual-track videos = 16 writers).
    // -------------------------------------------------------------------------
    {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .max_blocking_threads(16)
            .enable_all()
            .build()
            .unwrap();
        let dir = tmp("bench6-hls-pool");
        rt.block_on(async {
            let release_seg2 = Arc::new(tokio::sync::Notify::new());
            let rel_srv = release_seg2.clone();
            let seg1_served = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let seg1_srv = seg1_served.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut s, _)) = listener.accept().await else { break };
                    let rel = rel_srv.clone();
                    let s1 = seg1_srv.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let n = s.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req.split_whitespace().nth(1).unwrap_or("/");
                        if path.ends_with(".m3u8") {
                            let body = format!(
                                "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nhttp://{addr}/seg0.ts\n#EXTINF:4.0,\nhttp://{addr}/seg1.ts\n#EXT-X-ENDLIST\n"
                            );
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = s.write_all(hdr.as_bytes()).await;
                            let _ = s.write_all(body.as_bytes()).await;
                        } else if path == "/seg0.ts" {
                            let body = vec![0x47u8; 64 * 1024];
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = s.write_all(hdr.as_bytes()).await;
                            let _ = s.write_all(&body).await;
                            s1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        } else {
                            // Hold seg1 open so the HLS writer remains active.
                            rel.notified().await;
                            let body = vec![0x47u8; 64 * 1024];
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = s.write_all(hdr.as_bytes()).await;
                            let _ = s.write_all(&body).await;
                        }
                    });
                }
            });

            let client = engine::client().unwrap();
            let limiter = RateLimiter::new(0);
            let cancel = CancellationToken::new();
            let mut handles = Vec::new();
            let m3u8_url = format!("http://{addr}/live.m3u8");
            for i in 0..16usize {
                let cl = client.clone();
                let lim = limiter.clone();
                let st = Arc::new(Stats::default());
                let tok = cancel.child_token();
                let url = m3u8_url.clone();
                let dest = dir.join(format!("track_{i:02}.ts"));
                let raw_json = format!(
                    r#"{{"id":"bench6hls{i:02}","title":"track_{i:02}","ext":"ts","url":"{url}","protocol":"m3u8_native","formats":[{{"format_id":"hls0","url":"{url}","ext":"ts","protocol":"m3u8_native","vcodec":"avc1","acodec":"mp4a","height":720}}]}}"#
                );
                let insp = ytdlp::parse_inspection(&url, raw_json.as_bytes()).unwrap();
                let pre = insp.qualities.into_iter().next().and_then(|q| q.pre_extract);
                handles.push(tokio::spawn(async move {
                    let opts = ytdlp::VideoDownloadOpts {
                        pre_extract: pre,
                        ..Default::default()
                    };
                    let phase = Arc::new(ytdlp::phase::Phase::new(0));
                    let _ = ytdlp::download(&cl, &url, Target::File(dest), 1, opts, Vec::new(), lim, st, phase, tok).await;
                }));
            }

            // Wait until all 16 HLS tracks have fetched seg0 (meaning all 16 writers are live).
            let deadline = Instant::now() + Duration::from_secs(5);
            while seg1_served.load(std::sync::atomic::Ordering::Relaxed) < 16 && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;

            // Measure spawn_blocking responsiveness while all 16 HLS writers are active.
            let t0 = Instant::now();
            let probe = tokio::time::timeout(
                Duration::from_millis(300),
                tokio::task::spawn_blocking(|| 42usize),
            )
            .await;
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            match probe {
                Ok(Ok(42)) => println!(
                    "BENCH6 hls_16_writers_spawn_blocking: OK in {elapsed_ms:.3} ms (seg0_served={})",
                    seg1_served.load(std::sync::atomic::Ordering::Relaxed)
                ),
                Err(_) => println!(
                    "BENCH6 hls_16_writers_spawn_blocking: STARVED >300 ms ({elapsed_ms:.1} ms, seg0_served={})",
                    seg1_served.load(std::sync::atomic::Ordering::Relaxed)
                ),
                other => println!("BENCH6 hls_16_writers_spawn_blocking: {other:?}"),
            }

            cancel.cancel();
            release_seg2.notify_waiters();
            for h in handles {
                let _ = h.await;
            }
            srv.abort();
        });
    }

    // -------------------------------------------------------------------------
    // 2) Preview server streaming throughput (64 MiB known-total & active chunked HLS)
    //    plus direct chunk-size sweep (64 / 128 / 256 / 512 KiB).
    // -------------------------------------------------------------------------
    {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .max_blocking_threads(16)
            .enable_all()
            .build()
            .unwrap();
        let dir = tmp("bench6-preview");
        let file_size = 64 * 1024 * 1024usize;
        let path = dir.join("sample64m.mp4");
        {
            let mut f = std::fs::File::create(&path).unwrap();
            let block = vec![0x5Au8; 1024 * 1024];
            for _ in 0..64 {
                f.write_all(&block).unwrap();
            }
            f.flush().unwrap();
        }

        // 2a) Known-total paused PreviewServer stream (Case 1)
        rt.block_on(async {
            let part = dir.join("sample64m.mp4.part");
            std::fs::copy(&path, &part).unwrap();
            std::fs::write(
                dir.join("sample64m.mp4.part.json"),
                format!(r#"{{"url":"http://example.invalid/sample64m.mp4","total":{file_size},"segments":[]}}"#),
            )
            .unwrap();
            let tracks = preview::resolve_preview_tracks_owned(&path, &[], None, None, None);
            assert_eq!(tracks.len(), 1);
            let cancel = CancellationToken::new();
            let srv = preview::start_server(tracks, cancel.clone()).await.unwrap();

            let mut best_ms = f64::MAX;
            for run in 0..3 {
                let t0 = Instant::now();
                let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", srv.port)).await.unwrap();
                let req = format!(
                    "GET /{}/v HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
                    srv.token
                );
                stream.write_all(req.as_bytes()).await.unwrap();
                let mut buf = vec![0u8; 256 * 1024];
                let mut total_read = 0usize;
                loop {
                    let n = stream.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    total_read += n;
                }
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                if run > 0 {
                    best_ms = best_ms.min(ms);
                }
                assert!(total_read > file_size);
            }
            let mbps = (file_size as f64 / (1024.0 * 1024.0)) / (best_ms / 1000.0);
            println!("BENCH6 preview_known_total_64MiB: {best_ms:.2} ms ({mbps:.1} MiB/s)");
            cancel.cancel();

            // 2b) Active growing HLS chunked stream (Case 2)
            let stats = Arc::new(Stats::default());
            stats.set_total(file_size as u64);
            stats.mark_range(0, file_size as u64);
            let track_stats = Arc::new(Stats::default());
            track_stats.set_total(file_size as u64);
            track_stats.mark_range(0, file_size as u64);
            stats.set_tracks(vec![engine::TrackHandle {
                is_video: true,
                is_hls: true,
                path: path.clone(),
                ext: "mp4".into(),
                lang: None,
                stats: track_stats.clone(),
            }]);
            let dl_cancel = CancellationToken::new();
            let hls_tracks = preview::resolve_preview_tracks_owned(&path, &[], None, Some(&stats), Some(&dl_cancel));
            assert_eq!(hls_tracks.len(), 1);
            let hls_cancel = CancellationToken::new();
            let hls_srv = preview::start_server(hls_tracks, hls_cancel.clone()).await.unwrap();

            // Mark complete after a tiny delay or keep active? Keep active until client reads 64 MiB then stop.
            let mut best_hls_ms = f64::MAX;
            for run in 0..3 {
                let t0 = Instant::now();
                let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", hls_srv.port)).await.unwrap();
                let req = format!(
                    "GET /{}/v HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=0-{}\r\nConnection: close\r\n\r\n",
                    hls_srv.token,
                    file_size - 1
                );
                stream.write_all(req.as_bytes()).await.unwrap();
                let mut buf = vec![0u8; 256 * 1024];
                let mut total_read = 0usize;
                loop {
                    let n = stream.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    total_read += n;
                }
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                if run > 0 {
                    best_hls_ms = best_hls_ms.min(ms);
                }
                assert!(total_read > file_size);
            }
            let hls_mbps = (file_size as f64 / (1024.0 * 1024.0)) / (best_hls_ms / 1000.0);
            println!("BENCH6 preview_growing_hls_64MiB: {best_hls_ms:.2} ms ({hls_mbps:.1} MiB/s)");
            hls_cancel.cancel();
            dl_cancel.cancel();
        });

        // 2c) Direct chunk-size + buffer-reuse microbenchmark (pread + spawn_blocking over 64 MiB)
        #[cfg(unix)]
        rt.block_on(async {
            use std::os::unix::fs::FileExt;
            let file = Arc::new(std::fs::File::open(&path).unwrap());

            // Baseline: fresh vec![0u8; 64 KiB] per spawn_blocking call
            let t0 = Instant::now();
            let mut off = 0u64;
            let mut sum = 0u64;
            while off < file_size as u64 {
                let f = file.clone();
                let cur = off;
                let buf = tokio::task::spawn_blocking(move || {
                    let mut b = vec![0u8; 64 * 1024];
                    let n = f.read_at(&mut b, cur).unwrap();
                    b.truncate(n);
                    b
                })
                .await
                .unwrap();
                sum += buf.len() as u64;
                off += buf.len() as u64;
            }
            let base_ms = t0.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(sum, file_size as u64);
            println!("BENCH6 pread_sweep fresh_64KiB:  {base_ms:.2} ms");

            for &chunk_kb in &[64usize, 128, 256, 512] {
                let chunk_len = chunk_kb * 1024;
                let t0 = Instant::now();
                let mut off = 0u64;
                let mut sum = 0u64;
                let mut buf = vec![0u8; chunk_len];
                while off < file_size as u64 {
                    let f = file.clone();
                    let cur = off;
                    let want = ((file_size as u64 - cur) as usize).min(chunk_len);
                    let (b, n) = tokio::task::spawn_blocking(move || {
                        let mut b = buf;
                        if b.len() < want {
                            b.resize(want, 0);
                        }
                        let n = f.read_at(&mut b[..want], cur).unwrap();
                        (b, n)
                    })
                    .await
                    .unwrap();
                    buf = b;
                    sum += n as u64;
                    off += n as u64;
                }
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                assert_eq!(sum, file_size as u64);
                println!("BENCH6 pread_sweep reused_{chunk_kb}KiB: {ms:.2} ms");
            }
        });
    }

    // -------------------------------------------------------------------------
    // 3) Headless UI confirm_clear_all (200 completed items with real files on disk)
    // -------------------------------------------------------------------------
    {
        let _win = setup();
        let data = tmp("bench6-clear-data");
        let dl = tmp("bench6-clear-dl");
        let mut settings = store::Settings::default();
        settings.download_folder = dl.to_string_lossy().into_owned();
        store::save_settings(&data, &settings).unwrap();

        let mut saved = Vec::with_capacity(200);
        for i in 1..=200i32 {
            let name = format!("item_{i:04}.bin");
            let p = dl.join(&name);
            std::fs::write(&p, vec![0xAAu8; 4096]).unwrap();
            saved.push(store::Saved {
                id: i,
                url: format!("https://example.invalid/{name}"),
                name,
                dir: dl.to_string_lossy().into_owned(),
                path: Some(p.to_string_lossy().into_owned()),
                total: 4096,
                done: 4096,
                complete: true,
                connections: 4,
                finished: Some(1_750_000_000),
                headers: Vec::new(),
                video_quality: None,
                video_format: None,
                video_prefs: None,
                duration: None,
                quality: None,
                temp_tracks: Vec::new(),
            });
        }
        store::save_history(&data, &saved).unwrap();

        let ui = MainWindow::new().unwrap();
        let app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
        ui.show().unwrap();
        pump_for(30);

        let t0 = Instant::now();
        ui.invoke_confirm_clear_all(true, true);
        let ui_ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!("BENCH6 confirm_clear_all_200_files_ui_thread: {ui_ms:.3} ms");

        // Wait up to 2s for background deletion to finish (if async).
        pump_until(2, "200 files deleted", || {
            std::fs::read_dir(&dl).map(|d| d.count()).unwrap_or(1) == 0
        });
        drop(app);
        ui.hide().unwrap();
    }

    // -------------------------------------------------------------------------
    // 4) Unchanged history save baseline (500 items x 20 repeated saves)
    // -------------------------------------------------------------------------
    {
        let data = tmp("bench6-persist");
        let dl = tmp("bench6-persist-dl");
        let saved: Vec<store::Saved> = (1..=500i32)
            .map(|i| {
                let name = format!("video_{i:04}.mp4");
                store::Saved {
                    id: i,
                    url: format!("https://example.invalid/watch?v={i:011}"),
                    name: name.clone(),
                    dir: dl.to_string_lossy().into_owned(),
                    path: Some(dl.join(&name).to_string_lossy().into_owned()),
                    total: 100_000_000,
                    done: 100_000_000,
                    complete: true,
                    connections: 8,
                    finished: Some(1_750_000_000),
                    headers: Vec::new(),
                    video_quality: Some(1),
                    video_format: Some("1080p".into()),
                    video_prefs: None,
                    duration: Some("10:00".into()),
                    quality: Some("1080p".into()),
                    temp_tracks: Vec::new(),
                }
            })
            .collect();
        let t0 = Instant::now();
        for _ in 0..20 {
            store::save_history(&data, &saved).unwrap();
        }
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        println!("BENCH6 save_history_500x20_raw_disk_writes: {ms:.2} ms ({:.2} ms/write)", ms / 20.0);
    }
}
