//! Comprehensive release benchmark suite for Batch 7 comparing Cargo `opt-level`
//! configurations (`"z"`, `"s"`, `2`, `3`) with identical LTO / codegen-units / strip settings.
//!
//! Measures:
//! 1. Startup & first-render latency (1,000-item history, median of 5 runs).
//! 2. UI responsiveness: grouped scroll rendering, collapse/expand cycles, and active ticks.
//! 3. Localhost download throughput (128 MiB, 8 connections) + process CPU time (`getrusage`).
//! 4. Thumbnail PNG decode (200x batch) & 1080p->144x80 resize+PNG encode (20x).
//! 5. Metadata JSON parsing (`ytdlp::parse_inspection`, 500x) & 1,000-item history JSON round-trip.
//! 6. Process memory usage (`VmRSS` / `VmHWM`).
use engine::{CancellationToken, RateLimiter, Stats, Target};
use sdm_app::{store, ytdlp, App, Config, MainWindow};
use slint::platform::software_renderer::Rgb565Pixel;
use slint::platform::WindowEvent;
use slint::{ComponentHandle, LogicalPosition};
use std::sync::Arc;
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

mod common;
use common::*;

fn build_history(n: usize, dl_dir: &std::path::Path) -> Vec<store::Saved> {
    let exts = ["mp4", "m4a", "zip", "pdf", "png", "AppImage", "bin"];
    let base_ts = 1_750_000_000u64;
    (0..n)
        .map(|i| {
            let ext = exts[i % exts.len()];
            let name = format!("download_item_{i:04}.{ext}");
            let path = dl_dir.join(&name);
            store::Saved {
                id: (n - i) as i32,
                url: format!("https://example.com/files/{name}"),
                name,
                dir: dl_dir.to_string_lossy().into_owned(),
                path: Some(path.to_string_lossy().into_owned()),
                total: 25_000_000 + (i as u64) * 4096,
                done: 25_000_000 + (i as u64) * 4096,
                complete: true,
                connections: 8,
                finished: Some(base_ts.saturating_sub((i as u64) * 1800)),
                headers: Vec::new(),
                video_quality: (ext == "mp4").then_some(1),
                video_format: (ext == "mp4").then(|| "1080p".into()),
                video_prefs: None,
                duration: (ext == "mp4").then(|| "12:34".into()),
                quality: (ext == "mp4").then(|| "1080p".into()),
                temp_tracks: None,
            }
        })
        .collect()
}

fn render_frame(win: &slint::platform::software_renderer::MinimalSoftwareWindow, buf: &mut [Rgb565Pixel]) {
    win.draw_if_needed(|renderer| {
        renderer.render(buf, 1040);
    });
}

fn median(vals: &mut [f64]) -> f64 {
    vals.sort_by(|a, b| a.total_cmp(b));
    vals[vals.len() / 2]
}

#[cfg(unix)]
fn process_cpu_ms() -> f64 {
    // Read user + system ticks from /proc/self/stat (fields 14 & 15, 100 Hz on Linux).
    // Also parse /proc/self/schedstat or /proc/thread-self? /proc/self/stat is process-wide!
    let Ok(s) = std::fs::read_to_string("/proc/self/stat") else {
        return 0.0;
    };
    let Some(rparen) = s.rfind(')') else {
        return 0.0;
    };
    let rest: Vec<&str> = s[rparen + 2..].split_whitespace().collect();
    if rest.len() < 13 {
        return 0.0;
    }
    let utime: f64 = rest[11].parse().unwrap_or(0.0);
    let stime: f64 = rest[12].parse().unwrap_or(0.0);
    // Standard Linux USER_HZ = 100 (10 ms per tick).
    (utime + stime) * 10.0
}

#[cfg(not(unix))]
fn process_cpu_ms() -> f64 {
    0.0
}

fn proc_memory_mib() -> (f64, f64) {
    let Ok(s) = std::fs::read_to_string("/proc/self/status") else {
        return (0.0, 0.0);
    };
    let mut rss = 0.0;
    let mut hwm = 0.0;
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            if let Some(kb) = rest.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()) {
                rss = kb / 1024.0;
            }
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            if let Some(kb) = rest.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()) {
                hwm = kb / 1024.0;
            }
        }
    }
    (rss, hwm)
}

#[test]
#[ignore = "manual benchmark"]
fn bench_batch7_compiler_profile() {
    let label = std::env::var("BENCH7_LABEL").unwrap_or_else(|_| "unknown".into());
    let win = setup();
    let mut fb = vec![Rgb565Pixel(0); 1040 * 720];

    // -------------------------------------------------------------------------
    // 1) Startup + first-render latency (1,000 history items, 5 runs -> median)
    // -------------------------------------------------------------------------
    let data = tmp("bench7-ui-data");
    let dl = tmp("bench7-ui-dl");
    let mut settings = store::Settings::default();
    settings.download_folder = dl.to_string_lossy().into_owned();
    settings.group_mode = Some(1);
    store::save_settings(&data, &settings).unwrap();
    let hist = build_history(1000, &dl);
    store::save_history(&data, &hist).unwrap();

    let mut startup_ms = Vec::with_capacity(5);
    for _ in 0..5 {
        let t0 = Instant::now();
        let ui = MainWindow::new().unwrap();
        let app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
        ui.show().unwrap();
        render_frame(&win, &mut fb);
        startup_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        drop(app);
        ui.hide().unwrap();
    }
    let startup_med = median(&mut startup_ms);

    // -------------------------------------------------------------------------
    // 2) UI responsiveness: scrolling & collapse/expand on 1,000 grouped items
    // -------------------------------------------------------------------------
    let mut scroll_ms = Vec::with_capacity(5);
    let mut toggle_ms = Vec::with_capacity(5);
    {
        let ui = MainWindow::new().unwrap();
        let app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
        ui.show().unwrap();
        render_frame(&win, &mut fb);

        for _ in 0..5 {
            let t0 = Instant::now();
            for step in 0..60 {
                let delta = if step < 30 { -160.0 } else { 160.0 };
                win.dispatch_event(WindowEvent::PointerScrolled {
                    position: LogicalPosition::new(500.0, 360.0),
                    delta_x: 0.0,
                    delta_y: delta,
                });
                render_frame(&win, &mut fb);
            }
            scroll_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        }

        for _ in 0..5 {
            let t0 = Instant::now();
            for _ in 0..10 {
                ui.invoke_toggle_group_section("type:videos".into());
                render_frame(&win, &mut fb);
                ui.invoke_toggle_group_section("type:videos".into());
                render_frame(&win, &mut fb);
            }
            toggle_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        }

        drop(app);
        ui.hide().unwrap();
    }
    let scroll_med = median(&mut scroll_ms);
    let toggle_med = median(&mut toggle_ms);

    // -------------------------------------------------------------------------
    // 3) Thumbnail generation (1080p -> 144x80 resize + PNG encode) & PNG decode
    // -------------------------------------------------------------------------
    let mut src_1080p = image::RgbImage::new(1920, 1080);
    for (x, y, px) in src_1080p.enumerate_pixels_mut() {
        *px = image::Rgb([
            ((x * 7 + y * 3) & 0xFF) as u8,
            ((x * 3 ^ y * 11) & 0xFF) as u8,
            ((x + y * 5) & 0xFF) as u8,
        ]);
    }
    let dyn_1080p = image::DynamicImage::ImageRgb8(src_1080p);

    // Build 8 realistic 144x80 PNG thumbnails for decode benchmark.
    let mut sample_pngs: Vec<Vec<u8>> = Vec::with_capacity(8);
    for variant in 0..8u32 {
        let mut img = image::RgbaImage::new(144, 80);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgba([
                ((x.wrapping_mul(5 + variant) + y * 3) & 0xFF) as u8,
                ((x * 2 ^ y.wrapping_mul(7 + variant)) & 0xFF) as u8,
                ((x + y + variant * 29) & 0xFF) as u8,
                255,
            ]);
        }
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();
        sample_pngs.push(png_bytes);
    }

    // Warm-up + 5 rounds of 200x decode (1,600 PNG decodes per round).
    let mut decode_ms = Vec::with_capacity(5);
    let mut decode_checksum = 0u64;
    for round in 0..6 {
        let t0 = Instant::now();
        for _ in 0..200 {
            for bytes in &sample_pngs {
                let rgba = image::load_from_memory(bytes).unwrap().to_rgba8();
                decode_checksum = decode_checksum.wrapping_add(rgba.as_raw()[0] as u64);
            }
        }
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        if round > 0 {
            decode_ms.push(dt);
        }
    }
    let decode_med = median(&mut decode_ms);

    // Warm-up + 5 rounds of 10x 1080p -> 144x80 Triangle resize + PNG encode.
    let mut encode_ms = Vec::with_capacity(5);
    let mut encode_bytes = 0usize;
    for round in 0..6 {
        let t0 = Instant::now();
        for _ in 0..10 {
            let resized = dyn_1080p.resize_to_fill(144, 80, image::imageops::FilterType::Triangle);
            let mut out = Vec::new();
            resized
                .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
                .unwrap();
            encode_bytes = encode_bytes.wrapping_add(out.len());
        }
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        if round > 0 {
            encode_ms.push(dt);
        }
    }
    let encode_med = median(&mut encode_ms);

    // -------------------------------------------------------------------------
    // 4) Metadata JSON parsing (`ytdlp::parse_inspection`, 500x) & history JSON
    // -------------------------------------------------------------------------
    let mut formats = Vec::new();
    for i in 0..50usize {
        let is_video = i < 35;
        formats.push(serde_json::json!({
            "format_id": format!("{i}"),
            "url": format!("https://rr{}.googlevideo.com/videoplayback?itag={i}&clen=12345678", i % 5),
            "ext": if is_video { "mp4" } else { "m4a" },
            "protocol": if i % 2 == 0 { "https" } else { "m3u8_native" },
            "filesize": 12_345_678u64 + (i as u64) * 100_000,
            "vcodec": if is_video { "avc1.640028" } else { "none" },
            "acodec": if is_video { "none" } else { "mp4a.40.2" },
            "width": if is_video { 1920 } else { 0 },
            "height": if is_video { [360, 480, 720, 1080, 1440, 2160][i % 6] } else { 0 },
            "fps": if is_video { 60.0 } else { 0.0 },
            "tbr": 2500.0 + (i as f64) * 100.0,
            "abr": if is_video { 0.0 } else { 128.0 },
            "language": if is_video { serde_json::Value::Null } else { serde_json::Value::String(["en", "es", "fr"][i % 3].into()) },
            "format_note": if is_video { "1080p60" } else { "English original" },
        }));
    }
    let raw_meta = serde_json::to_vec(&serde_json::json!({
        "id": "benchVid1234",
        "title": "Benchmark Video With Many Formats And Chapters",
        "uploader": "Benchmark Channel",
        "duration": 3600.0,
        "ext": "mp4",
        "thumbnail": "https://i.ytimg.com/vi/benchVid1234/hqdefault.jpg",
        "formats": formats,
        "chapters": [
            {"start_time": 0.0, "end_time": 600.0, "title": "Intro"},
            {"start_time": 600.0, "end_time": 1800.0, "title": "Deep Dive"},
            {"start_time": 1800.0, "end_time": 3600.0, "title": "Wrap Up"}
        ]
    }))
    .unwrap();

    let mut parse_ms = Vec::with_capacity(5);
    let mut parse_count = 0usize;
    for round in 0..6 {
        let t0 = Instant::now();
        for _ in 0..300 {
            let insp = ytdlp::parse_inspection("https://www.youtube.com/watch?v=benchVid1234", &raw_meta).unwrap();
            parse_count += insp.qualities.len();
        }
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        if round > 0 {
            parse_ms.push(dt);
        }
    }
    let parse_med = median(&mut parse_ms);

    let mut hist_json_ms = Vec::with_capacity(5);
    for round in 0..6 {
        let t0 = Instant::now();
        for _ in 0..20 {
            let bytes = serde_json::to_vec(&hist).unwrap();
            let parsed: Vec<store::Saved> = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(parsed.len(), 1000);
        }
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        if round > 0 {
            hist_json_ms.push(dt);
        }
    }
    let hist_json_med = median(&mut hist_json_ms);

    // -------------------------------------------------------------------------
    // 5) Localhost multi-connection download throughput (128 MiB, 8 conns) + CPU
    // -------------------------------------------------------------------------
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .max_blocking_threads(16)
        .enable_all()
        .build()
        .unwrap();
    let dl_dir = tmp("bench7-engine-dl");
    let file_size = 128 * 1024 * 1024usize;
    let payload_chunk = Arc::new(vec![0x5Au8; 256 * 1024]);

    let (dl_wall_med, dl_mbps, dl_cpu_med) = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let chunk_srv = payload_chunk.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let ch = chunk_srv.clone();
                tokio::spawn(async move {
                    loop {
                        let mut buf = [0u8; 2048];
                        let n = match s.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let mut start = 0usize;
                        let mut end = file_size - 1;
                        let mut is_range = false;
                        for line in req.lines() {
                            if let Some(rest) = line
                                .strip_prefix("range: bytes=")
                                .or_else(|| line.strip_prefix("Range: bytes="))
                            {
                                if let Some((a, b)) = rest.trim().split_once('-') {
                                    start = a.parse().unwrap_or(0);
                                    end = if b.is_empty() {
                                        file_size - 1
                                    } else {
                                        b.parse().unwrap_or(file_size - 1).min(file_size - 1)
                                    };
                                    is_range = true;
                                }
                            }
                        }
                        let len = end.saturating_sub(start) + 1;
                        let hdr = if is_range {
                            format!(
                                "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{file_size}\r\nContent-Length: {len}\r\nETag: \"bench7\"\r\nConnection: keep-alive\r\n\r\n"
                            )
                        } else {
                            format!(
                                "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {file_size}\r\nETag: \"bench7\"\r\nConnection: keep-alive\r\n\r\n"
                            )
                        };
                        if s.write_all(hdr.as_bytes()).await.is_err() {
                            break;
                        }
                        let mut rem = len;
                        while rem > 0 {
                            let w = rem.min(ch.len());
                            if s.write_all(&ch[..w]).await.is_err() {
                                return;
                            }
                            rem -= w;
                        }
                    }
                });
            }
        });

        let client = engine::client().unwrap();
        let limiter = RateLimiter::new(0);
        let url = format!("http://{addr}/payload.bin");
        let mut wall_ms = Vec::with_capacity(5);
        let mut cpu_ms = Vec::with_capacity(5);

        for run in 0..6 {
            let dest = dl_dir.join(format!("run_{run}.bin"));
            let _ = std::fs::remove_file(&dest);
            let req = engine::Request {
                connections: 8,
                limiter: Some(limiter.clone()),
                ..engine::Request::new(&url, Target::File(dest.clone()))
            };
            let stats = Arc::new(Stats::default());
            let cancel = CancellationToken::new();
            let c0 = process_cpu_ms();
            let t0 = Instant::now();
            let out = engine::download(&client, &req, &stats, &cancel).await.unwrap();
            let dt = t0.elapsed().as_secs_f64() * 1000.0;
            let dc = process_cpu_ms() - c0;
            assert!(matches!(out, engine::Outcome::Done(_)));
            assert_eq!(std::fs::metadata(&dest).unwrap().len(), file_size as u64);
            let _ = std::fs::remove_file(&dest);
            if run > 0 {
                wall_ms.push(dt);
                cpu_ms.push(dc);
            }
        }
        srv.abort();
        let w = median(&mut wall_ms);
        let c = median(&mut cpu_ms);
        let mbps = (file_size as f64 / (1024.0 * 1024.0)) / (w / 1000.0);
        (w, mbps, c)
    });

    let (rss_mib, hwm_mib) = proc_memory_mib();
    println!(
        "BENCH7[{label}] startup_1000={startup_med:.2}ms scroll_60f={scroll_med:.2}ms toggle_20={toggle_med:.2}ms \
         png_decode_1600={decode_med:.2}ms thumb_1080p_10x={encode_med:.2}ms meta_parse_300x={parse_med:.2}ms \
         hist_json_20x={hist_json_med:.2}ms dl_128MiB={dl_wall_med:.2}ms ({dl_mbps:.1} MiB/s, cpu={dl_cpu_med:.0}ms) \
         rss={rss_mib:.1}MiB hwm={hwm_mib:.1}MiB (chk={decode_checksum},{encode_bytes},{parse_count})"
    );
}
