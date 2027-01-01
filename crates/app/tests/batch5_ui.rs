//! Headless UI behavioral regression tests for Batch 5 review fixes:
//! 1. Date-grouped category-filtered view stays in sync when `Content-Disposition` changes file kind.
//! 2. Expanding a collapsed date group after items cross the 24-hour age boundary reconciles all sections.
//! 3. Dynamic viewport/collapse reprioritization of queued thumbnails on scroll and group collapse.
//! 4. Deduplication of queued & in-flight thumbnail fetches across collapse/expand toggles.

use sdm_app::{store, App, Config, MainWindow, Status};
use slint::platform::software_renderer::Rgb565Pixel;
use slint::platform::WindowEvent;
use slint::{ComponentHandle, LogicalPosition, Model};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod common;
use common::*;

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn tiny_png() -> Vec<u8> {
    let mut out = Vec::new();
    let img = image::RgbaImage::from_pixel(16, 16, image::Rgba([40, 140, 220, 255]));
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .unwrap();
    out
}

/// Start a tiny blocking HTTP server returning a valid PNG after `delay` per `/thumb/<id>.png`,
/// recording the exact request order and per-ID request counts.
fn start_thumb_server(
    delay: Duration,
) -> (
    String,
    Arc<Mutex<Vec<i32>>>,
    Arc<Mutex<HashMap<i32, usize>>>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let order = Arc::new(Mutex::new(Vec::<i32>::new()));
    let counts = Arc::new(Mutex::new(HashMap::<i32, usize>::new()));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let png = Arc::new(tiny_png());

    let ord_bg = Arc::clone(&order);
    let cnt_bg = Arc::clone(&counts);
    let stop_bg = Arc::clone(&stop);
    std::thread::spawn(move || {
        while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let ord = Arc::clone(&ord_bg);
                    let cnt = Arc::clone(&cnt_bg);
                    let png = Arc::clone(&png);
                    std::thread::spawn(move || {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 1024];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req.split_whitespace().nth(1).unwrap_or("/");
                        if let Some(id_str) = path.strip_prefix("/thumb/").and_then(|s| s.strip_suffix(".png"))
                            && let Ok(id) = id_str.parse::<i32>()
                        {
                            ord.lock().unwrap().push(id);
                            *cnt.lock().unwrap().entry(id).or_insert(0) += 1;
                        }
                        if !delay.is_zero() {
                            std::thread::sleep(delay);
                        }
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            png.len()
                        );
                        let _ = stream.write_all(hdr.as_bytes());
                        let _ = stream.write_all(&png);
                        let _ = stream.flush();
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (format!("http://{addr}"), order, counts, stop)
}

/// Start a tiny HTTP server serving `/files/download.bin` with `Content-Disposition: filename="resolved.mp4"`.
fn start_cd_server() -> (String, Arc<std::sync::atomic::AtomicBool>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let body = Arc::new(vec![0x42u8; 256 * 1024]);
    std::thread::spawn(move || {
        while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let body = Arc::clone(&body);
                    std::thread::spawn(move || {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 2048];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let is_head = req.starts_with("HEAD ");
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Disposition: attachment; filename=\"resolved.mp4\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(hdr.as_bytes());
                        if !is_head {
                            for chunk in body.chunks(32 * 1024) {
                                if stream.write_all(chunk).is_err() {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(25));
                            }
                        }
                        let _ = stream.flush();
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (format!("http://{addr}"), stop)
}

/// Start a gated HTTP server that holds every `/thumb/...` request until `gate` is released,
/// then responds with HTTP 200 PNG (if `ok_response`) or HTTP 500.
fn start_gated_thumb_server(
    ok_response: bool,
) -> (
    String,
    Arc<Mutex<Vec<String>>>,
    Arc<(Mutex<bool>, Condvar)>,
    Arc<AtomicBool>,
) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let png = Arc::new(tiny_png());

    let paths_bg = Arc::clone(&paths);
    let gate_bg = Arc::clone(&gate);
    let stop_bg = Arc::clone(&stop);
    std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let paths = Arc::clone(&paths_bg);
                    let gate = Arc::clone(&gate_bg);
                    let png = Arc::clone(&png);
                    std::thread::spawn(move || {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 1024];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                        paths.lock().unwrap().push(path);
                        let (lock, cv) = &*gate;
                        let mut open = lock.lock().unwrap();
                        while !*open {
                            let (g, res) = cv.wait_timeout(open, Duration::from_secs(5)).unwrap();
                            open = g;
                            if res.timed_out() {
                                break;
                            }
                        }
                        if ok_response {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                png.len()
                            );
                            let _ = stream.write_all(hdr.as_bytes());
                            let _ = stream.write_all(&png);
                        } else {
                            let hdr = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(hdr.as_bytes());
                        }
                        let _ = stream.flush();
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (format!("http://{addr}"), paths, gate, stop)
}

/// Start a tiny HTTP server serving fixed `body` bytes at any GET/HEAD path.
fn start_file_server(body: Vec<u8>) -> (String, Arc<AtomicBool>) {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let body = Arc::new(body);
    std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let body = Arc::clone(&body);
                    std::thread::spawn(move || {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 2048];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let is_head = req.starts_with("HEAD ");
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(hdr.as_bytes());
                        if !is_head {
                            let _ = stream.write_all(&body);
                        }
                        let _ = stream.flush();
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (format!("http://{addr}"), stop)
}

#[test]
fn batch5_review_behavioral_regressions() {
    let win = setup();
    let mut fb = vec![Rgb565Pixel(0); 1040 * 720];

    // -------------------------------------------------------------------------
    // 1) Content-Disposition changing kind (`download.bin` -> `resolved.mp4`)
    //    must immediately appear in date-grouped + category-filtered (Videos) view.
    // -------------------------------------------------------------------------
    {
        let (cd_base, cd_stop) = start_cd_server();
        let data = tmp("b5-cd-date");
        let dl = tmp("b5-cd-date-dl");
        let mut settings = store::Settings::default();
        settings.download_folder = dl.to_string_lossy().into_owned();
        settings.group_mode = 2; // Group by Date
        store::save_settings(&data, &settings).unwrap();
        store::save_history(
            &data,
            &[store::Saved {
                id: 1,
                url: "https://example.com/existing.mp4".into(),
                name: "existing.mp4".into(),
                dir: dl.to_string_lossy().into_owned(),
                path: Some(dl.join("existing.mp4").to_string_lossy().into_owned()),
                total: 1024,
                done: 1024,
                complete: true,
                connections: 2,
                finished: Some(now_secs().saturating_sub(60)),
                headers: Vec::new(),
                video_quality: None,
                video_format: None,
                video_prefs: None,
                duration: None,
                quality: None,
                temp_tracks: Vec::new(),
            }],
        )
        .unwrap();

        let ui = MainWindow::new().unwrap();
        let app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
        ui.show().unwrap();
        ui.set_default_conns(1);
        // Filter to Videos page while date grouping is active.
        ui.set_page(1);
        ui.invoke_page_changed(1);
        pump_for(40);
        assert_eq!(ui.get_downloads().row_count(), 1);

        // Start downloading `download.bin` which resolves via Content-Disposition to `resolved.mp4`.
        ui.invoke_add_quick(format!("{cd_base}/files/download.bin").into());
        let grouped_total = || -> usize {
            let gs = ui.get_grouped_sections();
            (0..gs.row_count())
                .filter_map(|i| gs.row_data(i))
                .map(|s| s.items.row_count())
                .sum()
        };
        pump_until(10, "resolved.mp4 appears in date-grouped Videos view", || {
            ui.get_count_video() == 2 && ui.get_downloads().row_count() == 2 && grouped_total() == 2
        });
        assert_eq!(ui.get_count_video(), 2);
        assert_eq!(ui.get_downloads().row_count(), 2);
        assert_eq!(grouped_total(), 2, "resolved video must be visible in date-grouped Videos view without switching pages");

        // Also stays visible after pausing or completing.
        ui.invoke_pause_all();
        pump_for(120);
        assert_eq!(grouped_total(), 2, "resolved video must remain visible in date-grouped Videos view after pause");

        cd_stop.store(true, std::sync::atomic::Ordering::Relaxed);
        drop(app);
        ui.hide().unwrap();
    }

    // -------------------------------------------------------------------------
    // 2) Expanding collapsed `date:today` after items cross the 24-hour boundary
    //    must reconcile sections & counts together (never empty `Today (9)`).
    // -------------------------------------------------------------------------
    {
        let data = tmp("b5-date-boundary");
        let dl = tmp("b5-date-boundary-dl");
        let mut settings = store::Settings::default();
        settings.download_folder = dl.to_string_lossy().into_owned();
        settings.group_mode = 2;
        store::save_settings(&data, &settings).unwrap();

        // Place 9 completed items 2 seconds before the 86,400s Today -> Yesterday boundary.
        let near_boundary = now_secs().saturating_sub(86_398);
        let history: Vec<store::Saved> = (0..9)
            .map(|i| store::Saved {
                id: (9 - i) as i32,
                url: format!("https://example.com/day_{i}.mp4"),
                name: format!("day_{i}.mp4"),
                dir: dl.to_string_lossy().into_owned(),
                path: Some(dl.join(format!("day_{i}.mp4")).to_string_lossy().into_owned()),
                total: 1024,
                done: 1024,
                complete: true,
                connections: 2,
                finished: Some(near_boundary),
                headers: Vec::new(),
                video_quality: None,
                video_format: None,
                video_prefs: None,
                duration: None,
                quality: None,
                temp_tracks: Vec::new(),
            })
            .collect();
        store::save_history(&data, &history).unwrap();

        let ui = MainWindow::new().unwrap();
        let app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
        ui.show().unwrap();
        pump_for(40);

        // Collapse Today and let rows release + let wall clock cross the 24-hour boundary.
        ui.invoke_toggle_group_section("date:today".into());
        pump_for(300);
        // Wait until `now_secs().saturating_sub(near_boundary) >= 86_400`.
        let wait_end = Instant::now() + Duration::from_secs(5);
        while now_secs().saturating_sub(near_boundary) < 86_400 && Instant::now() < wait_end {
            pump_for(100);
        }
        assert!(now_secs().saturating_sub(near_boundary) >= 86_400, "clock must cross 24h boundary");

        // Expand Today: sections and counts must reconcile cleanly into Yesterday (9) with 9 visible rows.
        ui.invoke_toggle_group_section("date:today".into());
        pump_for(50);

        let gs = ui.get_grouped_sections();
        let sections: Vec<(String, i32, bool, usize)> = (0..gs.row_count())
            .filter_map(|i| gs.row_data(i))
            .map(|s| (s.key.to_string(), s.count, s.collapsed, s.items.row_count()))
            .collect();
        assert!(
            !sections.iter().any(|(k, c, _, v)| k == "date:today" && *c > 0 && *v == 0),
            "must never leave stale empty Today section: {sections:?}"
        );
        let yest = sections
            .iter()
            .find(|(k, _, _, _)| k == "date:yesterday")
            .unwrap_or_else(|| panic!("expected date:yesterday section after boundary crossing, got {sections:?}"));
        assert_eq!((yest.1, yest.2, yest.3), (9, false, 9), "all 9 items must be visible in Yesterday");

        drop(app);
        ui.hide().unwrap();
    }

    // -------------------------------------------------------------------------
    // 3) Collapsing & reopening a group while startup thumbnail loading is
    //    underway must deduplicate queued/in-flight jobs (9 videos -> 9 requests, never 18).
    // -------------------------------------------------------------------------
    {
        let (srv, _order, counts, stop) = start_thumb_server(Duration::from_millis(60));
        let data = tmp("b5-thumb-dedupe");
        let dl = tmp("b5-thumb-dedupe-dl");
        let mut settings = store::Settings::default();
        settings.download_folder = dl.to_string_lossy().into_owned();
        settings.group_mode = 1;
        store::save_settings(&data, &settings).unwrap();

        let history: Vec<store::Saved> = (1..=9)
            .rev()
            .map(|id| store::Saved {
                id,
                url: format!("https://example.com/v{id}.mp4"),
                name: format!("video_{id:02}.mp4"),
                dir: dl.to_string_lossy().into_owned(),
                path: Some(dl.join(format!("video_{id:02}.mp4")).to_string_lossy().into_owned()),
                total: 1024,
                done: 1024,
                complete: true,
                connections: 2,
                finished: Some(now_secs().saturating_sub(id as u64 * 60)),
                headers: Vec::new(),
                video_quality: Some(0),
                video_format: None,
                video_prefs: Some(sdm_app::ytdlp::VideoPrefs {
                    subtitles: Vec::new(),
                    embed_subtitles: false,
                    embed_thumbnail: false,
                    thumbnail_url: Some(format!("{srv}/thumb/{id}.png")),
                    embed_chapters: false,
                    chapters: Vec::new(),
                    embed_metadata: None,
                    cookies: None,
                    filename_stem: None,
                    audio_langs: Vec::new(),
                }),
                duration: Some("01:00".into()),
                quality: Some("1080p".into()),
                temp_tracks: Vec::new(),
            })
            .collect();
        store::save_history(&data, &history).unwrap();

        let ui = MainWindow::new().unwrap();
        let app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
        ui.show().unwrap();
        // Collapse -> let release run -> expand while startup fetching is still active!
        pump_for(30);
        ui.invoke_toggle_group_section("type:videos".into());
        pump_for(280);
        ui.invoke_toggle_group_section("type:videos".into());

        pump_until(10, "all 9 video thumbnails loaded", || {
            let m = ui.get_downloads();
            (0..m.row_count()).all(|i| m.row_data(i).is_some_and(|r| r.thumbnail.size().width > 0))
        });
        pump_for(120);

        let cnt_map = counts.lock().unwrap().clone();
        let total_reqs: usize = cnt_map.values().sum();
        assert_eq!(cnt_map.len(), 9, "all 9 unique thumbnails should be fetched");
        assert_eq!(total_reqs, 9, "collapse/re-expand must not duplicate thumbnail requests: {cnt_map:?}");

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        drop(app);
        ui.hide().unwrap();
    }

    // -------------------------------------------------------------------------
    // 4a) Collapsing Videos while queued must immediately reprioritize Audio ahead
    //     of remaining hidden Videos.
    // -------------------------------------------------------------------------
    {
        let (srv, order, counts, stop) = start_thumb_server(Duration::from_millis(80));
        let data = tmp("b5-reprio-collapse");
        let dl = tmp("b5-reprio-collapse-dl");
        let mut settings = store::Settings::default();
        settings.download_folder = dl.to_string_lossy().into_owned();
        settings.group_mode = 1;
        store::save_settings(&data, &settings).unwrap();

        let mut history = Vec::new();
        for id in (101..=112).rev() {
            history.push(store::Saved {
                id,
                url: format!("https://example.com/v{id}.mp4"),
                name: format!("video_{id}.mp4"),
                dir: dl.to_string_lossy().into_owned(),
                path: Some(dl.join(format!("video_{id}.mp4")).to_string_lossy().into_owned()),
                total: 1024,
                done: 1024,
                complete: true,
                connections: 2,
                finished: Some(now_secs().saturating_sub(60)),
                headers: Vec::new(),
                video_quality: Some(0),
                video_format: None,
                video_prefs: Some(sdm_app::ytdlp::VideoPrefs {
                    subtitles: Vec::new(),
                    embed_subtitles: false,
                    embed_thumbnail: false,
                    thumbnail_url: Some(format!("{srv}/thumb/{id}.png")),
                    embed_chapters: false,
                    chapters: Vec::new(),
                    embed_metadata: None,
                    cookies: None,
                    filename_stem: None,
                    audio_langs: Vec::new(),
                }),
                duration: Some("01:00".into()),
                quality: Some("1080p".into()),
                temp_tracks: Vec::new(),
            });
        }
        for id in (201..=206).rev() {
            history.push(store::Saved {
                id,
                url: format!("https://example.com/a{id}.m4a"),
                name: format!("audio_{id}.m4a"),
                dir: dl.to_string_lossy().into_owned(),
                path: Some(dl.join(format!("audio_{id}.m4a")).to_string_lossy().into_owned()),
                total: 1024,
                done: 1024,
                complete: true,
                connections: 2,
                finished: Some(now_secs().saturating_sub(120)),
                headers: Vec::new(),
                video_quality: Some(4),
                video_format: None,
                video_prefs: Some(sdm_app::ytdlp::VideoPrefs {
                    subtitles: Vec::new(),
                    embed_subtitles: false,
                    embed_thumbnail: false,
                    thumbnail_url: Some(format!("{srv}/thumb/{id}.png")),
                    embed_chapters: false,
                    chapters: Vec::new(),
                    embed_metadata: None,
                    cookies: None,
                    filename_stem: None,
                    audio_langs: Vec::new(),
                }),
                duration: Some("03:00".into()),
                quality: None,
                temp_tracks: Vec::new(),
            });
        }
        store::save_history(&data, &history).unwrap();

        let ui = MainWindow::new().unwrap();
        let app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
        ui.show().unwrap();
        // Wait just enough for the initial 3 worker slots to pick top Video items, then collapse Videos!
        pump_until(5, "initial 3 workers busy", || order.lock().unwrap().len() >= 3);
        ui.invoke_toggle_group_section("type:videos".into());

        // Wait until all 6 Audio thumbnails are requested.
        pump_until(10, "all 6 audio thumbnails requested", || {
            let ord = order.lock().unwrap();
            (201..=206).all(|id| ord.contains(&id))
        });

        let ord = order.lock().unwrap().clone();
        // After the initial 3 in-flight Video jobs, the very next batch must serve the 6 Audio items
        // BEFORE finishing the remaining 9 hidden Video items!
        let last_audio_pos = (201..=206).filter_map(|id| ord.iter().position(|&x| x == id)).max().unwrap();
        assert!(
            last_audio_pos < 12,
            "audio items must be promoted ahead of hidden video items (last_audio_pos={last_audio_pos}, order={ord:?})"
        );
        // Wait for all 18 to finish and confirm zero duplicates.
        pump_until(20, "all 18 thumbnails loaded", || {
            let m = ui.get_downloads();
            (0..m.row_count()).all(|i| m.row_data(i).is_some_and(|r| r.thumbnail.size().width > 0))
        });
        let total_reqs: usize = counts.lock().unwrap().values().sum();
        assert_eq!(total_reqs, 18, "must fetch each thumbnail exactly once");

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        drop(app);
        ui.hide().unwrap();
    }

    // -------------------------------------------------------------------------
    // 4b) Scrolling down ~2,200 px via real `PointerScrolled` events in BOTH
    //     grouped view and flat view must update `list-scroll-y` and dynamically
    //     reprioritize newly visible rows ahead of scrolled-past rows.
    // -------------------------------------------------------------------------
    for &group_mode in &[1i32, 0i32] {
        let (srv, order, counts, stop) = start_thumb_server(Duration::from_millis(180));
        let data = tmp(&format!("b5-reprio-scroll-m{group_mode}"));
        let dl = tmp(&format!("b5-reprio-scroll-dl-m{group_mode}"));
        let mut settings = store::Settings::default();
        settings.download_folder = dl.to_string_lossy().into_owned();
        settings.group_mode = group_mode;
        store::save_settings(&data, &settings).unwrap();

        // 40 videos: index 0 has id=40 (y=0), index 25 has id=15 (y≈2200).
        let history: Vec<store::Saved> = (1..=40)
            .rev()
            .map(|id| store::Saved {
                id,
                url: format!("https://example.com/sv{id}.mp4"),
                name: format!("scroll_video_{id:02}.mp4"),
                dir: dl.to_string_lossy().into_owned(),
                path: Some(dl.join(format!("scroll_video_{id:02}.mp4")).to_string_lossy().into_owned()),
                total: 1024,
                done: 1024,
                complete: true,
                connections: 2,
                finished: Some(now_secs().saturating_sub(60)),
                headers: Vec::new(),
                video_quality: Some(0),
                video_format: None,
                video_prefs: Some(sdm_app::ytdlp::VideoPrefs {
                    subtitles: Vec::new(),
                    embed_subtitles: false,
                    embed_thumbnail: false,
                    thumbnail_url: Some(format!("{srv}/thumb/{id}.png")),
                    embed_chapters: false,
                    chapters: Vec::new(),
                    embed_metadata: None,
                    cookies: None,
                    filename_stem: None,
                    audio_langs: Vec::new(),
                }),
                duration: Some("01:00".into()),
                quality: Some("1080p".into()),
                temp_tracks: Vec::new(),
            })
            .collect();
        store::save_history(&data, &history).unwrap();

        let ui = MainWindow::new().unwrap();
        let app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
        ui.show().unwrap();
        pump();
        win.draw_if_needed(|r| {
            r.render(&mut fb, 1040);
        });

        // Wait until the initial 3 workers have started fetching top rows.
        pump_until(5, "initial 3 workers busy", || order.lock().unwrap().len() >= 3);
        // Dispatch real Slint PointerScrolled events to scroll down ~2,200 px!
        for _ in 0..11 {
            win.dispatch_event(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(500.0, 360.0),
                delta_x: 0.0,
                delta_y: -200.0,
            });
        }
        pump();
        win.draw_if_needed(|r| {
            r.render(&mut fb, 1040);
        });
        let scrolled_y = ui.get_list_scroll_y();
        assert!(
            scrolled_y >= 1800.0,
            "mode={group_mode}: real PointerScrolled must update list-scroll-y (got {scrolled_y})"
        );

        // Wait past the 50 ms scroll debounce so reprioritize runs, then check the NEXT batch!
        pump_for(70);
        let mark = order.lock().unwrap().len();
        pump_until(10, "reprioritized viewport requests dispatched", || {
            order.lock().unwrap().len() >= mark + 6
        });

        let after_scroll: Vec<i32> = order.lock().unwrap().iter().skip(mark).take(6).copied().collect();
        let viewport_hits = after_scroll.iter().filter(|&&id| (6..=20).contains(&id)).count();
        assert!(
            viewport_hits >= 4,
            "mode={group_mode}: scrolling to {scrolled_y}px must promote newly visible IDs (6..=20) into next requests, got after_scroll={after_scroll:?}"
        );
        // Confirm no duplicates among requested IDs so far.
        assert!(
            counts.lock().unwrap().values().all(|&c| c == 1),
            "mode={group_mode}: no duplicate requests allowed"
        );

        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        drop(app);
        ui.hide().unwrap();
    }

    // -------------------------------------------------------------------------
    // 5) Slow network thumbnail requests occupying all 3 workers must NOT block
    //    already-cached local PNG thumbnails from displaying immediately.
    // -------------------------------------------------------------------------
    {
        let (srv, reqs, gate, stop) = start_gated_thumb_server(true);
        let data = tmp("b5-cache-unblocked");
        let dl = tmp("b5-cache-unblocked-dl");
        let thumbs_dir = data.join("thumbs");
        std::fs::create_dir_all(&thumbs_dir).unwrap();
        let mut settings = store::Settings::default();
        settings.download_folder = dl.to_string_lossy().into_owned();
        settings.group_mode = 1;
        store::save_settings(&data, &settings).unwrap();

        // Write valid cached 144x80 PNGs for IDs 3, 2, 1.
        let mut cached_png = Vec::new();
        let img = image::RgbaImage::from_pixel(144, 80, image::Rgba([30, 180, 90, 255]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut cached_png), image::ImageFormat::Png)
            .unwrap();
        for cached_id in [3, 2, 1] {
            std::fs::write(thumbs_dir.join(format!("{cached_id}.png")), &cached_png).unwrap();
        }

        // Top 3 rows (IDs 6, 5, 4) have NO cached PNG and hit the blocked slow server;
        // bottom 3 rows (IDs 3, 2, 1) have cached PNGs on disk.
        let history: Vec<store::Saved> = (1..=6)
            .rev()
            .map(|id| store::Saved {
                id,
                url: format!("https://example.com/cu_{id}.mp4"),
                name: format!("video_{id}.mp4"),
                dir: dl.to_string_lossy().into_owned(),
                path: Some(dl.join(format!("video_{id}.mp4")).to_string_lossy().into_owned()),
                total: 1024,
                done: 1024,
                complete: true,
                connections: 2,
                finished: Some(now_secs().saturating_sub(60)),
                headers: Vec::new(),
                video_quality: Some(0),
                video_format: None,
                video_prefs: Some(sdm_app::ytdlp::VideoPrefs {
                    subtitles: Vec::new(),
                    embed_subtitles: false,
                    embed_thumbnail: false,
                    thumbnail_url: Some(format!("{srv}/thumb/{id}.png")),
                    embed_chapters: false,
                    chapters: Vec::new(),
                    embed_metadata: None,
                    cookies: None,
                    filename_stem: None,
                    audio_langs: Vec::new(),
                }),
                duration: Some("01:00".into()),
                quality: Some("1080p".into()),
                temp_tracks: Vec::new(),
            })
            .collect();
        store::save_history(&data, &history).unwrap();

        let ui = MainWindow::new().unwrap();
        let app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
        ui.show().unwrap();

        // Wait until all 3 slow network requests (6, 5, 4) are actively held at the server.
        pump_until(5, "3 slow network requests held in flight", || reqs.lock().unwrap().len() >= 3);

        // WHILE all 3 slow network workers are still blocked, all 3 cached thumbnails (3, 2, 1)
        // must display promptly via the independent cache-loading lane!
        let cached_loaded = || -> usize {
            let m = ui.get_downloads();
            (0..m.row_count())
                .filter_map(|i| m.row_data(i))
                .filter(|r| [1, 2, 3].contains(&r.id) && r.thumbnail.size().width > 0)
                .count()
        };
        pump_until(2, "all 3 cached thumbnails displayed while network requests are blocked", || {
            cached_loaded() == 3
        });
        assert_eq!(cached_loaded(), 3, "cached thumbnails must not block behind slow network fetches");

        // Release the slow network server and verify remaining 3 thumbnails finish cleanly.
        {
            let (lock, cv) = &*gate;
            *lock.lock().unwrap() = true;
            cv.notify_all();
        }
        pump_until(5, "all 6 thumbnails displayed after releasing slow server", || {
            let m = ui.get_downloads();
            (0..m.row_count()).all(|i| m.row_data(i).is_some_and(|r| r.thumbnail.size().width > 0))
        });

        stop.store(true, Ordering::Relaxed);
        drop(app);
        ui.hide().unwrap();
    }

    // -------------------------------------------------------------------------
    // 6) Download completion arriving while a remote thumbnail request is still
    //    in flight must preserve updated completion/metadata requirements for BOTH
    //    succeeding and failing remote thumbnail responses.
    // -------------------------------------------------------------------------
    if let Some(ffmpeg) = sdm_app::preview::find_in_path("ffmpeg") {
        let vid_tmp = tmp("b5-inflight-mp4");
        let sample_mp4 = vid_tmp.join("sample_480p.mp4");
        let ok = std::process::Command::new(&ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=854x480:rate=24:duration=2",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+faststart",
            ])
            .arg(&sample_mp4)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "failed to synthesize 480p MP4");
        let mp4_bytes = std::fs::read(&sample_mp4).unwrap();

        for (case_name, thumb_ok) in [("remote_succeeds_after_done", true), ("remote_fails_after_done", false)] {
            let (thumb_srv, thumb_reqs, gate, thumb_stop) = start_gated_thumb_server(thumb_ok);
            let (file_srv, file_stop) = start_file_server(mp4_bytes.clone());
            let data = tmp(&format!("b5-complete-race-{case_name}"));
            let dl = tmp(&format!("b5-complete-race-dl-{case_name}"));
            let mut settings = store::Settings::default();
            settings.download_folder = dl.to_string_lossy().into_owned();
            settings.group_mode = 1;
            store::save_settings(&data, &settings).unwrap();

            // Pre-save a paused video download with a gated remote thumbnail URL and no duration/quality.
            store::save_history(
                &data,
                &[store::Saved {
                    id: 1,
                    url: format!("{file_srv}/clip.mp4"),
                    name: "clip.mp4".into(),
                    dir: dl.to_string_lossy().into_owned(),
                    path: Some(dl.join("clip.mp4").to_string_lossy().into_owned()),
                    total: mp4_bytes.len() as u64,
                    done: 0,
                    complete: false,
                    connections: 1,
                    finished: None,
                    headers: Vec::new(),
                    video_quality: None,
                    video_format: None,
                    video_prefs: Some(sdm_app::ytdlp::VideoPrefs {
                        subtitles: Vec::new(),
                        embed_subtitles: false,
                        embed_thumbnail: false,
                        thumbnail_url: Some(format!("{thumb_srv}/thumb/clip.png")),
                        embed_chapters: false,
                        chapters: Vec::new(),
                        embed_metadata: None,
                        cookies: None,
                        filename_stem: None,
                        audio_langs: Vec::new(),
                    }),
                    duration: None,
                    quality: None,
                    temp_tracks: Vec::new(),
                }],
            )
            .unwrap();

            let ui = MainWindow::new().unwrap();
            let app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
            ui.show().unwrap();
            ui.set_default_conns(1);

            // Wait until the remote thumbnail fetch is actively in flight and held at the gate.
            pump_until(5, "remote thumbnail in flight", || !thumb_reqs.lock().unwrap().is_empty());

            // Resume and complete the download WHILE its remote thumbnail fetch is STILL in flight!
            ui.invoke_toggle(1);
            pump_until(10, "download finished while thumbnail in flight", || {
                status(&ui, 0) == Some(Status::Done)
            });

            // Now release the gated remote thumbnail response (200 OK or 500 Error).
            {
                let (lock, cv) = &*gate;
                *lock.lock().unwrap() = true;
                cv.notify_all();
            }

            // Both cases MUST end with a valid thumbnail, duration ("0:02"), and quality ("480p")!
            pump_until(10, "thumbnail + duration + quality populated after completion race", || {
                ui.get_downloads().row_data(0).is_some_and(|r| {
                    r.thumbnail.size().width > 0 && !r.duration.is_empty() && !r.quality.is_empty()
                })
            });
            let row = ui.get_downloads().row_data(0).unwrap();
            assert!(row.thumbnail.size().width > 0, "{case_name}: thumbnail missing");
            assert_eq!(row.duration.as_str(), "0:02", "{case_name}: duration mismatch");
            assert_eq!(row.quality.as_str(), "480p", "{case_name}: quality mismatch");
            assert_eq!(
                thumb_reqs.lock().unwrap().len(),
                1,
                "{case_name}: remote thumbnail URL must not be requested twice"
            );

            thumb_stop.store(true, Ordering::Relaxed);
            file_stop.store(true, Ordering::Relaxed);
            drop(app);
            ui.hide().unwrap();
        }
    }

    // -------------------------------------------------------------------------
    // Case 7: Type-grouped categories auto-sort by most recently finished download
    // (Active stays pinned first; completed categories sort by latest `finished` timestamp).
    // -------------------------------------------------------------------------
    {
        let data = tmp("b5-category-autosort");
        let dl = tmp("b5-category-autosort-dl");
        let mut settings = store::Settings::default();
        settings.download_folder = dl.to_string_lossy().into_owned();
        settings.group_mode = 1;
        store::save_settings(&data, &settings).unwrap();

        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let make_done = |id: i32, name: &str, finished: u64| store::Saved {
            id,
            url: format!("http://127.0.0.1:9/{name}"),
            name: name.into(),
            dir: dl.to_string_lossy().into_owned(),
            path: Some(dl.join(name).to_string_lossy().into_owned()),
            total: 1024,
            done: 1024,
            complete: true,
            connections: 1,
            finished: Some(finished),
            headers: Vec::new(),
            video_quality: None,
            video_format: None,
            video_prefs: None,
            duration: None,
            quality: None,
            temp_tracks: Vec::new(),
        };
        store::save_history(
            &data,
            &[
                make_done(1, "movie.mkv", now.saturating_sub(90_000)),        // Yesterday (Videos)
                make_done(2, "installer.rpm", now.saturating_sub(64_800)),    // 18h ago (Programs)
                make_done(3, "win11.iso", now.saturating_sub(3_600)),         // 1h ago (Compressed)
                make_done(4, "older_archive.zip", now.saturating_sub(80_000)),// Older Compressed
            ],
        )
        .unwrap();

        let ui = MainWindow::new().unwrap();
        let app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
        ui.show().unwrap();
        pump_for(120);

        let gs = ui.get_grouped_sections();
        let labels: Vec<String> = (0..gs.row_count())
            .filter_map(|i| gs.row_data(i).map(|s| s.label.to_string()))
            .collect();
        assert_eq!(
            labels,
            vec!["Compressed", "Programs", "Videos"],
            "completed categories must auto-sort by most recently finished download"
        );
        let compressed_sec = gs.row_data(0).unwrap();
        assert_eq!(compressed_sec.items.row_data(0).unwrap().name.as_str(), "win11.iso");
        assert_eq!(compressed_sec.items.row_data(1).unwrap().name.as_str(), "older_archive.zip");

        drop(app);
        ui.hide().unwrap();
    }
}
