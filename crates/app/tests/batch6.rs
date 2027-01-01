//! Integration tests for Batch 6:
//! - Headless UI `confirm_clear_all` (completed-only and include-incomplete) deletes files
//!   asynchronously in a single background batch while binding deletions to file identity
//!   so replacement files and unrelated HTTP partials survive untouched.
//! - Startup orphan thumbnail cleanup removes unreferenced `<id>.png` files on valid history,
//!   and skips sweeping when `downloads.json` is corrupted (preserving `.json.bad` thumbnails).
use sdm_app::{store, App, Config, MainWindow};
use slint::{ComponentHandle, Model};

mod common;
use common::*;

fn mk_saved(dl: &std::path::Path, id: i32, name: &str, url: &str, complete: bool) -> store::Saved {
    store::Saved {
        id,
        url: url.into(),
        name: name.into(),
        dir: dl.to_string_lossy().into_owned(),
        path: Some(dl.join(name).to_string_lossy().into_owned()),
        total: 100,
        done: if complete { 100 } else { 5 },
        complete,
        connections: 4,
        finished: complete.then_some(1_750_000_000),
        headers: Vec::new(),
        video_quality: None,
        video_format: None,
        video_prefs: None,
        duration: None,
        quality: None,
        temp_tracks: Vec::new(),
    }
}

#[test]
fn batch6_async_clear_all_and_startup_orphan_cleanup() {
    let _win = setup();

    // 1) Startup orphan thumbnail sweep + completed-only and full `confirm_clear_all`.
    {
        let data = tmp("batch6-clear-done-data");
        let dl = tmp("batch6-clear-done-dl");
        let thumbs = data.join("thumbs");
        std::fs::create_dir_all(&thumbs).unwrap();

        let mut settings = store::Settings::default();
        settings.download_folder = dl.to_string_lossy().into_owned();
        store::save_settings(&data, &settings).unwrap();

        let done1 = dl.join("done_1.bin");
        let done2 = dl.join("done_2.bin");
        let paused_part = dl.join("paused_3.bin.part");
        let paused_json = dl.join("paused_3.bin.part.json");
        std::fs::write(&done1, b"done1").unwrap();
        std::fs::write(&done2, b"done2").unwrap();
        std::fs::write(&paused_part, b"part3").unwrap();
        std::fs::write(
            &paused_json,
            r#"{"url":"https://example.invalid/paused_3.bin","total":100,"segments":[]}"#,
        )
        .unwrap();

        // Live thumbnails 1, 2, 3 + stale orphan 999 + unrelated file.
        std::fs::write(thumbs.join("1.png"), b"t1").unwrap();
        std::fs::write(thumbs.join("2.png"), b"t2").unwrap();
        std::fs::write(thumbs.join("3.png"), b"t3").unwrap();
        std::fs::write(thumbs.join("999.png"), b"orphan").unwrap();
        std::fs::write(thumbs.join("keep.txt"), b"unrelated").unwrap();

        store::save_history(
            &data,
            &[
                mk_saved(&dl, 1, "done_1.bin", "https://example.invalid/done_1.bin", true),
                mk_saved(&dl, 2, "done_2.bin", "https://example.invalid/done_2.bin", true),
                mk_saved(&dl, 3, "paused_3.bin", "https://example.invalid/paused_3.bin", false),
            ],
        )
        .unwrap();

        let ui = MainWindow::new().unwrap();
        let app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
        ui.show().unwrap();

        // Startup orphan cleanup runs asynchronously and removes only 999.png.
        pump_until(3, "orphan thumbnail removed", || !thumbs.join("999.png").exists());
        assert!(thumbs.join("1.png").exists());
        assert!(thumbs.join("2.png").exists());
        assert!(thumbs.join("3.png").exists());
        assert!(thumbs.join("keep.txt").exists());

        // Clear completed only with delete_files = true: UI clears completed immediately,
        // files delete off UI thread, paused item & its partial files stay untouched.
        ui.invoke_confirm_clear_all(false, true);
        assert_eq!(ui.get_downloads().row_count(), 1);
        pump_until(3, "completed files deleted", || !done1.exists() && !done2.exists());
        assert!(paused_part.exists(), "paused partial must remain when include_incomplete=false");
        assert!(paused_json.exists());

        // Now clear all (include_incomplete = true, delete_files = true): owned paused partial cleans up too.
        ui.invoke_confirm_clear_all(true, true);
        assert_eq!(ui.get_downloads().row_count(), 0);
        pump_until(3, "paused partials cleaned", || !paused_part.exists() && !paused_json.exists());

        drop(app);
        ui.hide().unwrap();
    }

    // 2) Delayed deletion with 1,500 files: replacing awaiting-deletion files MUST NOT delete
    //    replacements in either `confirm_clear_all(false, true)` or `confirm_clear_all(true, true)`,
    //    and replacing a paused HTTP partial's `.part.json` with another URL MUST preserve it!
    for include_incomplete in [false, true] {
        let tag = if include_incomplete { "all" } else { "done" };
        let data = tmp(&format!("batch6-replace-{tag}-data"));
        let dl = tmp(&format!("batch6-replace-{tag}-dl"));
        let mut settings = store::Settings::default();
        settings.download_folder = dl.to_string_lossy().into_owned();
        store::save_settings(&data, &settings).unwrap();

        let count = 1500usize;
        let mut hist = Vec::with_capacity(count + 1);
        for i in 1..=count {
            let name = format!("f_{i:04}.bin");
            std::fs::write(dl.join(&name), b"original-payload").unwrap();
            hist.push(mk_saved(&dl, i as i32, &name, &format!("https://example.invalid/{name}"), true));
        }

        // Add a paused ordinary HTTP item whose `.part` & `.part.json` belong to a DIFFERENT URL.
        let foreign_name = "shared_http.bin";
        let foreign_part = dl.join("shared_http.bin.part");
        let foreign_json = dl.join("shared_http.bin.part.json");
        std::fs::write(&foreign_part, b"unrelated-http-partial").unwrap();
        std::fs::write(
            &foreign_json,
            r#"{"url":"https://other-host.invalid/completely-different.bin","total":500,"segments":[[22,500]]}"#,
        )
        .unwrap();
        hist.push(mk_saved(
            &dl,
            (count + 1) as i32,
            foreign_name,
            "https://example.invalid/original_http.bin",
            false,
        ));
        store::save_history(&data, &hist).unwrap();

        let ui = MainWindow::new().unwrap();
        let app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
        ui.show().unwrap();
        pump_for(30);

        let tail_atomic = dl.join(format!("f_{count:04}.bin"));
        let tail_inplace = dl.join(format!("f_{:04}.bin", count - 1));
        ui.invoke_confirm_clear_all(include_incomplete, true);

        // Immediately replace two tail files awaiting background deletion (atomic rename + in-place write).
        let tmp_repl = dl.join("atomic_replacement.tmp");
        std::fs::write(&tmp_repl, b"atomic-replacement-must-survive").unwrap();
        std::fs::rename(&tmp_repl, &tail_atomic).unwrap();
        std::fs::write(&tail_inplace, b"inplace-replacement-must-survive").unwrap();

        // Wait for background deletion batch to finish (`f_0001.bin` and `f_1498.bin` deleted).
        let probe_mid = dl.join(format!("f_{:04}.bin", count - 2));
        pump_until(10, "background batch completed", || !dl.join("f_0001.bin").exists() && !probe_mid.exists());
        // Drop `App` so Tokio drains every spawned blocking task before final assertions.
        drop(app);
        ui.hide().unwrap();

        assert_eq!(
            std::fs::read(&tail_atomic).unwrap(),
            b"atomic-replacement-must-survive",
            "Clear ({tag}) must never delete an atomically replaced file"
        );
        assert_eq!(
            std::fs::read(&tail_inplace).unwrap(),
            b"inplace-replacement-must-survive",
            "Clear ({tag}) must never delete an in-place overwritten file"
        );
        assert_eq!(
            std::fs::read(&foreign_part).unwrap(),
            b"unrelated-http-partial",
            "Clear ({tag}) must never delete an unrelated URL's HTTP partial"
        );
        assert!(foreign_json.exists(), "Clear ({tag}) must preserve unrelated HTTP .part.json");
    }

    // 3) Individual removal of a paused ordinary HTTP download with foreign `.part.json` preserves it.
    {
        let data = tmp("batch6-single-http-data");
        let dl = tmp("batch6-single-http-dl");
        let mut settings = store::Settings::default();
        settings.download_folder = dl.to_string_lossy().into_owned();
        store::save_settings(&data, &settings).unwrap();

        let p_part = dl.join("single.bin.part");
        let p_json = dl.join("single.bin.part.json");
        std::fs::write(&p_part, b"foreign-single").unwrap();
        std::fs::write(&p_json, r#"{"url":"https://foreign.invalid/single.bin","total":100,"segments":[]}"#).unwrap();
        store::save_history(
            &data,
            &[mk_saved(&dl, 1, "single.bin", "https://mine.invalid/single.bin", false)],
        )
        .unwrap();

        let ui = MainWindow::new().unwrap();
        let app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
        ui.show().unwrap();
        pump_for(30);
        ui.invoke_remove(1);
        pump_for(100);
        drop(app);
        ui.hide().unwrap();

        assert_eq!(std::fs::read(&p_part).unwrap(), b"foreign-single");
        assert!(p_json.exists());
    }

    // 4) Corrupted `downloads.json` is preserved as `downloads.json.bad` and skips orphan thumbnail sweep
    //    across the FULL startup -> normal quit (which writes empty valid `downloads.json`) -> restart lifecycle.
    {
        let data = tmp("batch6-corrupt-hist-data");
        let thumbs = data.join("thumbs");
        std::fs::create_dir_all(&thumbs).unwrap();
        std::fs::write(data.join("downloads.json"), b"{corrupt json!!!").unwrap();
        std::fs::write(thumbs.join("1.png"), b"thumb-1").unwrap();
        std::fs::write(thumbs.join("42.png"), b"thumb-42").unwrap();

        // Startup 1 -> normal quit via `invoke_quit_requested()` saves empty valid `downloads.json`.
        {
            let ui = MainWindow::new().unwrap();
            let app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
            ui.show().unwrap();
            pump_for(120);
            ui.invoke_quit_requested();
            pump_for(60);
            drop(app);
        }

        assert!(data.join("downloads.json.bad").exists(), "corrupt downloads.json must be preserved as .json.bad");
        assert!(data.join("downloads.json").exists(), "normal quit must save valid empty downloads.json");
        assert!(store::try_load_history(&data).is_some_and(|h| h.is_empty()));
        assert_eq!(std::fs::read(thumbs.join("1.png")).unwrap(), b"thumb-1");
        assert_eq!(std::fs::read(thumbs.join("42.png")).unwrap(), b"thumb-42");

        // Startup 2 (valid empty `downloads.json` + existing `downloads.json.bad`) -> thumbnails MUST survive!
        {
            let ui = MainWindow::new().unwrap();
            let app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
            ui.show().unwrap();
            pump_for(200);
            drop(app);
            ui.hide().unwrap();
        }

        assert_eq!(std::fs::read(thumbs.join("1.png")).unwrap(), b"thumb-1");
        assert_eq!(std::fs::read(thumbs.join("42.png")).unwrap(), b"thumb-42");
    }
}

#[test]
fn batch6_multi_track_hls_checkpoint_failures_never_report_paused() {
    if sdm_app::tools::find_tool("yt-dlp").is_none() || sdm_app::tools::find_tool("ffmpeg").is_none() {
        return;
    }
    use engine::{CancellationToken, Error, Outcome, RateLimiter, Stats, Target};
    use sdm_app::ytdlp;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    #[derive(Clone, Copy)]
    enum Scenario {
        NormalPause,
        VideoMetaFail,
        AudioMetaFail,
        VideoPendingFail,
        VideoNetErrPlusAudioMetaFail,
    }

    rt.block_on(async {
        for scenario in [
            Scenario::NormalPause,
            Scenario::VideoMetaFail,
            Scenario::AudioMetaFail,
            Scenario::VideoPendingFail,
            Scenario::VideoNetErrPlusAudioMetaFail,
        ] {
            let dir = tmp("batch6-multi-hls");
            let dest = dir.join("clip.mp4");

            // Block the target recovery sidecar with a non-empty directory so atomic rename fails.
            let v_track = dir.join("clip.mp4.sdm-v.312.mp4");
            let a_track = dir.join("clip.mp4.sdm-a.234.m4a");
            let block_dir = |p: std::path::PathBuf| {
                std::fs::create_dir_all(&p).unwrap();
                std::fs::write(p.join("keep"), b"x").unwrap();
            };
            match scenario {
                Scenario::NormalPause => {}
                Scenario::VideoMetaFail => block_dir(dir.join(format!("{}.hls.json", v_track.file_name().unwrap().to_string_lossy()))),
                Scenario::AudioMetaFail | Scenario::VideoNetErrPlusAudioMetaFail => {
                    block_dir(dir.join(format!("{}.hls.json", a_track.file_name().unwrap().to_string_lossy())))
                }
                Scenario::VideoPendingFail => {
                    block_dir(dir.join(format!("{}.hls.pending", v_track.file_name().unwrap().to_string_lossy())))
                }
            }

            let v_ready = Arc::new(AtomicBool::new(false));
            let a_ready = Arc::new(AtomicBool::new(false));
            let v_err_armed = Arc::new(AtomicBool::new(false));
            let trigger_v_err = Arc::new(tokio::sync::Notify::new());
            let (vr_s, ar_s, va_s, tv_s) = (
                v_ready.clone(),
                a_ready.clone(),
                v_err_armed.clone(),
                trigger_v_err.clone(),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut s, _)) = listener.accept().await else { break };
                    let (vr, ar, va, tv) = (vr_s.clone(), ar_s.clone(), va_s.clone(), tv_s.clone());
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let n = s.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req.split_whitespace().nth(1).unwrap_or("/");
                        if path == "/v.m3u8" {
                            let body = format!(
                                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nhttp://{addr}/v0.ts\n#EXTINF:4.0,\nhttp://{addr}/v1.ts\n#EXT-X-ENDLIST\n"
                            );
                            let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                            let _ = s.write_all(hdr.as_bytes()).await;
                            let _ = s.write_all(body.as_bytes()).await;
                        } else if path == "/a.m3u8" {
                            let body = format!(
                                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nhttp://{addr}/a0.ts\n#EXTINF:4.0,\nhttp://{addr}/a1.ts\n#EXT-X-ENDLIST\n"
                            );
                            let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                            let _ = s.write_all(hdr.as_bytes()).await;
                            let _ = s.write_all(body.as_bytes()).await;
                        } else if path == "/v0.ts" {
                            match scenario {
                                Scenario::VideoPendingFail => {
                                    // Stall v0 so v1 stays buffered in `pending` when paused.
                                    tokio::time::sleep(Duration::from_secs(30)).await;
                                }
                                Scenario::VideoNetErrPlusAudioMetaFail => {
                                    // Wait until audio has written a0, then fail video with HTTP 404
                                    // (causing attempt_cancel to pause audio and hit audio's `.hls.json` failure!).
                                    while !va.load(Ordering::Acquire) {
                                        tv.notified().await;
                                    }
                                    let hdr = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                    let _ = s.write_all(hdr.as_bytes()).await;
                                }
                                _ => {
                                    let body = vec![0x11u8; 32 * 1024];
                                    let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                                    let _ = s.write_all(hdr.as_bytes()).await;
                                    let _ = s.write_all(&body).await;
                                    vr.store(true, Ordering::Release);
                                }
                            }
                        } else if path == "/v1.ts" {
                            if matches!(scenario, Scenario::VideoPendingFail) {
                                let body = vec![0x12u8; 32 * 1024];
                                let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                                let _ = s.write_all(hdr.as_bytes()).await;
                                let _ = s.write_all(&body).await;
                                vr.store(true, Ordering::Release);
                            } else {
                                tokio::time::sleep(Duration::from_secs(30)).await;
                            }
                        } else if path == "/a0.ts" {
                            let body = vec![0x22u8; 16 * 1024];
                            let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                            let _ = s.write_all(hdr.as_bytes()).await;
                            let _ = s.write_all(&body).await;
                            ar.store(true, Ordering::Release);
                        } else {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        }
                    });
                }
            });

            let page_url = "https://www.youtube.com/watch?v=123456789ab";
            let raw_json = format!(
                r#"{{"id":"123456789ab","title":"clip","ext":"mp4","formats":[{{"format_id":"312","url":"http://{addr}/v.m3u8","ext":"mp4","protocol":"m3u8_native","vcodec":"avc1.640028","acodec":"none","height":1080,"fps":60}},{{"format_id":"234","url":"http://{addr}/a.m3u8","ext":"m4a","protocol":"m3u8_native","vcodec":"none","acodec":"mp4a.40.2","abr":128,"language":"en"}}]}}"#
            );
            let insp = ytdlp::parse_inspection(page_url, raw_json.as_bytes()).unwrap();
            let pre = insp.qualities.into_iter().next().and_then(|q| q.pre_extract).unwrap();
            assert_eq!(pre.tracks.len(), 2, "must exercise 2-track 312+234 native HLS path");

            let cancel = CancellationToken::new();
            let cancel_dl = cancel.clone();
            let opts = ytdlp::VideoDownloadOpts {
                format_expr: Some("312+234".into()),
                pre_extract: Some(pre),
                ..Default::default()
            };
            let dl_task = tokio::spawn(async move {
                ytdlp::download(
                    &engine::client().unwrap(),
                    page_url,
                    Target::File(dest),
                    4,
                    opts,
                    Vec::new(),
                    RateLimiter::new(0),
                    Arc::new(Stats::default()),
                    Arc::new(ytdlp::phase::Phase::new(0)),
                    cancel_dl,
                )
                .await
            });

            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            match scenario {
                Scenario::VideoNetErrPlusAudioMetaFail => {
                    while !a_ready.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    assert!(a_ready.load(Ordering::Acquire));
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    v_err_armed.store(true, Ordering::Release);
                    trigger_v_err.notify_waiters();
                }
                _ => {
                    while (!v_ready.load(Ordering::Acquire) || !a_ready.load(Ordering::Acquire))
                        && std::time::Instant::now() < deadline
                    {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    assert!(v_ready.load(Ordering::Acquire) && a_ready.load(Ordering::Acquire));
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    cancel.cancel();
                }
            }

            let res = tokio::time::timeout(Duration::from_secs(10), dl_task)
                .await
                .expect("multi-track download must terminate promptly")
                .unwrap();

            match scenario {
                Scenario::NormalPause => {
                    assert!(matches!(res, Ok(Outcome::Paused)), "normal multi-track pause must return Paused, got {res:?}");
                }
                Scenario::VideoMetaFail => {
                    assert!(matches!(res, Err(Error::Io(_))), "video .hls.json failure must return Err(Io), got {res:?}");
                }
                Scenario::AudioMetaFail => {
                    assert!(matches!(res, Err(Error::Io(_))), "audio .hls.json failure must return Err(Io), got {res:?}");
                }
                Scenario::VideoPendingFail => {
                    assert!(matches!(res, Err(Error::Io(_))), "video .hls.pending failure must return Err(Io), got {res:?}");
                }
                Scenario::VideoNetErrPlusAudioMetaFail => {
                    assert!(
                        matches!(res, Err(Error::Io(_))),
                        "earlier sibling network error must not hide audio checkpoint Err(Io), got {res:?}"
                    );
                }
            }
            srv.abort();
        }
    });
}
