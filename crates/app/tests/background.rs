//! Closing the window, background downloads, bulk actions and the speed sparkline.
use slint::platform::WindowEvent;
use slint::{ComponentHandle, Model};
use std::sync::atomic::Ordering;
use testkit::{expected, Cfg};
use sdm_app::{store, App, Config, MainWindow, Status};

mod common;
use common::*;

/// Serves `size` bytes at `base/...`, throttled to `bps` bytes/s per connection (0 = no limit).
fn serve(size: u64, bps: u64) -> String {
    testkit::serve(Cfg { bps, ..Cfg::new(size) }).base
}

fn start(data: &std::path::Path, dl: &std::path::Path) -> (MainWindow, App) {
    let ui = MainWindow::new().unwrap();
    let app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
    ui.show().unwrap();
    ui.set_download_folder(dl.to_string_lossy().into_owned().into());
    ui.set_default_conns(2);
    (ui, app)
}

#[test]
fn background_downloads_bulk_actions_and_sparkline() {
    let win = setup();
    let data = tmp("bg-data");
    let dl = tmp("bg-dl");
    let slow = serve(4_000_000, 2_000_000); // 2 conns x 2 MB/s ~ 1 s per file
    let slower = serve(4_000_000, 1_000_000); // ~2 s per file

    // 1) Closing the window while downloading keeps the app alive; it quits by itself when done.
    {
        let (ui, app) = start(&data, &dl);
        ui.set_background_mode(true);
        ui.invoke_add_quick(format!("{slower}/files/a.bin").into());
        pump_until(10, "progress", || progress(&ui, 0) > 0.1);
        QUIT.store(false, Ordering::SeqCst);
        win.dispatch_event(WindowEvent::CloseRequested);
        pump_for(150);
        assert!(!QUIT.load(Ordering::SeqCst), "must keep running in the background");
        assert_eq!(status(&ui, 0), Some(Status::Downloading));
        pump_until(5, "speed sparkline", || !ui.get_speed_path().is_empty());
        assert!(ui.get_speed_fill().to_string().ends_with('Z'));
        pump_until(20, "app quits once the download is finished", || QUIT.load(Ordering::SeqCst));
        assert_eq!(std::fs::read(dl.join("a.bin")).unwrap(), expected(4_000_000));
        let s = store::load_settings(&data);
        assert_eq!((s.window_width, s.window_height), (1040, 720), "window size remembered");
        drop(app);
        ui.hide().unwrap();
    }

    // 2) Nothing running: closing the window quits right away. History is restored.
    {
        QUIT.store(false, Ordering::SeqCst);
        let (ui, app) = start(&data, &dl);
        assert_eq!(ui.get_downloads().row_count(), 1);
        assert_eq!(status(&ui, 0), Some(Status::Done));
        win.dispatch_event(WindowEvent::CloseRequested);
        pump_for(100);
        assert!(QUIT.load(Ordering::SeqCst));
        let h = store::load_history(&data);
        let a = h.iter().find(|x| x.name == "a.bin").expect("a.bin saved");
        assert!(a.complete, "quitting must not turn finished downloads into paused ones");
        drop(app);
        ui.hide().unwrap();
    }

    // 3) Background mode off: closing pauses the download and quits immediately.
    {
        QUIT.store(false, Ordering::SeqCst);
        let (ui, app) = start(&data, &dl);
        assert_eq!(status(&ui, 0), Some(Status::Done), "finished download restored as finished");
        ui.set_background_mode(false);
        ui.invoke_add_quick(format!("{slow}/files/b.bin").into());
        pump_until(10, "progress", || progress(&ui, 0) > 0.1);
        win.dispatch_event(WindowEvent::CloseRequested);
        pump_for(100);
        assert!(QUIT.load(Ordering::SeqCst));
        let h = store::load_history(&data);
        let b = h.iter().find(|x| x.name == "b.bin").expect("b.bin saved");
        assert!(!b.complete && b.done > 0, "paused with progress kept");
        drop(app);
        ui.hide().unwrap();
    }

    // 4) Bulk actions: pause all, resume all (restores the paused b.bin too), clear completed.
    {
        QUIT.store(false, Ordering::SeqCst);
        let (ui, _app) = start(&data, &dl);
        ui.set_max_active(4);

        // Sidebar filters are views on the same list (restored: a.bin done, b.bin paused).
        let rows = |page: i32| {
            ui.set_page(page);
            pump_for(60);
            (0..ui.get_downloads().row_count()).map(|i| status(&ui, i)).collect::<Vec<_>>()
        };
        assert_eq!(rows(0).len(), 2);
        assert_eq!(rows(7).len(), 2);
        assert!(rows(1).is_empty());
        assert_eq!((ui.get_count_all(), ui.get_done_count(), ui.get_count_other(), ui.get_count_video()), (2, 1, 2, 0));
        assert_eq!(rows(0).len(), 2);

        for n in ["c", "d", "e"] {
            ui.invoke_add_quick(format!("{slow}/files/{n}.bin").into());
        }
        pump_until(10, "all three running", || (0..3).all(|i| progress(&ui, i) > 0.05));
        ui.invoke_pause_all();
        pump_until(10, "all paused", || (0..3).all(|i| status(&ui, i) == Some(Status::Paused)));
        ui.invoke_resume_all();
        pump_until(40, "everything finished", || (0..ui.get_downloads().row_count()).all(|i| status(&ui, i) == Some(Status::Done)));
        for n in ["a", "b", "c", "d", "e"] {
            assert_eq!(std::fs::read(dl.join(format!("{n}.bin"))).unwrap(), expected(4_000_000), "{n}.bin");
        }
        pump_until(5, "sparkline cleared when idle", || ui.get_speed_path().is_empty());
        ui.invoke_clear_done();
        assert_eq!(ui.get_downloads().row_count(), 0);
        assert!(dl.join("a.bin").exists(), "clearing the list keeps the files");
    }

    // 5) Damaged state files never stop the app from starting.
    {
        let data2 = tmp("bg-corrupt");
        std::fs::write(data2.join("downloads.json"), b"[{\"id\": 1, \"url\": ").unwrap();
        std::fs::write(data2.join("settings.json"), b"\x00\x01 not json").unwrap();
        let ui = MainWindow::new().unwrap();
        let _app = App::install(&ui, Config { data_dir: data2.to_path_buf(), ipc: false }).unwrap();
        assert_eq!(ui.get_downloads().row_count(), 0);
        assert_eq!(ui.get_default_conns(), 16, "falls back to defaults");
        // and a newly added download works normally afterwards
        ui.show().unwrap();
        ui.set_download_folder(dl.to_string_lossy().into_owned().into());
        ui.invoke_add_quick(format!("{slow}/files/after-corruption.bin").into());
        pump_until(20, "download after corrupt state", || status(&ui, 0) == Some(Status::Done));
    }

    // 6) Startup multi-track video restore survives immediate Resume All -> Pause All.
    {
        let data3 = tmp("bg-reconcile");
        let dl3 = tmp("bg-reconcile-dl");
        let mut settings = store::Settings::default();
        settings.max_active = 1;
        settings.download_folder = dl3.to_string_lossy().into_owned();
        store::save_settings(&data3, &settings).unwrap();

        // Item 1 (HTTP): occupies slot 1 when Resume All runs.
        let p1 = dl3.join("slot1.bin");
        std::fs::File::create(dl3.join("slot1.bin.part")).unwrap().set_len(1_000_000).unwrap();
        std::fs::write(
            dl3.join("slot1.bin.part.json"),
            format!(
                "{{\"url\":\"{slow}/files/slot1.bin\",\"total\":1000000,\"segments\":[[100000,1000000]]}}"
            ),
        )
        .unwrap();

        // Item 2 (multi-track YouTube video): queued behind slot 1 on Resume All, then paused before starting.
        let p2 = dl3.join("yt_resume.mp4");
        std::fs::File::create(dl3.join("yt_resume.mp4.sdm-v.312.mp4.part"))
            .unwrap()
            .set_len(512 * 1024)
            .unwrap();
        std::fs::write(
            dl3.join("yt_resume.mp4.sdm-v.312.mp4.part.json"),
            r#"{"url":"ytdlp:123456789ab:312:v","total":524288,"segments":[[65536,524288]]}"#,
        )
        .unwrap();
        std::fs::File::create(dl3.join("yt_resume.mp4.sdm-a.234.m4a.part"))
            .unwrap()
            .set_len(128 * 1024)
            .unwrap();
        std::fs::write(
            dl3.join("yt_resume.mp4.sdm-a.234.m4a.part.json"),
            r#"{"url":"ytdlp:123456789ab:234:a","total":131072,"segments":[[65536,131072]]}"#,
        )
        .unwrap();

        let history = vec![
            store::Saved {
                id: 1,
                url: format!("{slow}/files/slot1.bin"),
                name: "slot1.bin".into(),
                dir: dl3.to_string_lossy().into_owned(),
                path: Some(p1.to_string_lossy().into_owned()),
                total: 1_000_000,
                done: 0,
                complete: false,
                connections: 2,
                finished: None,
                headers: Vec::new(),
                video_quality: None,
                video_format: None,
                video_prefs: None,
                duration: None,
                quality: None,
                temp_tracks: Vec::new(),
            },
            store::Saved {
                id: 2,
                url: "https://www.youtube.com/watch?v=123456789ab".into(),
                name: "yt_resume.mp4".into(),
                dir: dl3.to_string_lossy().into_owned(),
                path: Some(p2.to_string_lossy().into_owned()),
                total: 0,
                done: 0,
                complete: false,
                connections: 2,
                finished: None,
                headers: Vec::new(),
                video_quality: Some(0),
                video_format: Some("312+234".into()),
                video_prefs: None,
                duration: None,
                quality: Some("1080p".into()),
                temp_tracks: vec![
                    "yt_resume.mp4.sdm-v.312.mp4".into(),
                    "yt_resume.mp4.sdm-a.234.m4a".into(),
                ],
            },
        ];
        store::save_history(&data3, &history).unwrap();

        let ui = MainWindow::new().unwrap();
        let _app = App::install(&ui, Config { data_dir: data3.to_path_buf(), ipc: false }).unwrap();
        ui.show().unwrap();
        // Immediately Resume All -> Pause All BEFORE initial async startup reconcile completes.
        ui.invoke_resume_all();
        ui.invoke_pause_all();

        let yt_row = || {
            let m = ui.get_downloads();
            (0..m.row_count()).find_map(|i| {
                let r = m.row_data(i)?;
                (r.id == 2).then_some(r)
            })
        };
        pump_until(5, "multi-track video progress and preview restored after Resume All -> Pause All", || {
            yt_row().is_some_and(|r| {
                r.status == Status::Paused && (r.progress - 0.2).abs() < 0.01 && r.can_preview
            })
        });
        let r = yt_row().unwrap();
        assert!((r.progress - 0.2).abs() < 0.01, "expected 20% combined progress, got {}", r.progress);
        assert!(r.can_preview, "expected preview available for paused multi-track video");
        ui.hide().unwrap();
    }

    // 7) Immediate Resume All -> Pause All with stale nonzero saved history (5% and 20% vs 10% on disk)
    // must reconcile back to authoritative 10% on disk and persist 10% (never mistaking seeded history for live progress).
    for stale_done in [50_000u64, 200_000u64] {
        let data4 = tmp(&format!("bg-stale-seed-{stale_done}"));
        let dl4 = tmp(&format!("bg-stale-seed-dl-{stale_done}"));
        let mut settings = store::Settings::default();
        settings.max_active = 2;
        settings.download_folder = dl4.to_string_lossy().into_owned();
        store::save_settings(&data4, &settings).unwrap();

        let p = dl4.join("reconcile.bin");
        std::fs::File::create(dl4.join("reconcile.bin.part")).unwrap().set_len(1_000_000).unwrap();
        // Actual verified disk progress = 100_000 / 1_000_000 (10%).
        std::fs::write(
            dl4.join("reconcile.bin.part.json"),
            format!(
                "{{\"url\":\"{slower}/files/reconcile.bin\",\"total\":1000000,\"segments\":[[100000,1000000]]}}"
            ),
        )
        .unwrap();

        store::save_history(
            &data4,
            &[store::Saved {
                id: 1,
                url: format!("{slower}/files/reconcile.bin"),
                name: "reconcile.bin".into(),
                dir: dl4.to_string_lossy().into_owned(),
                path: Some(p.to_string_lossy().into_owned()),
                total: 1_000_000,
                done: stale_done,
                complete: false,
                connections: 2,
                finished: None,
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
        let app = App::install(&ui, Config { data_dir: data4.to_path_buf(), ipc: false }).unwrap();
        ui.show().unwrap();
        // Immediately Resume All -> Pause All before initial reconcile or engine transfer establishes progress.
        ui.invoke_resume_all();
        ui.invoke_pause_all();

        pump_until(5, "authoritative 10% restored despite stale seeded history", || {
            status(&ui, 0) == Some(Status::Paused) && (progress(&ui, 0) - 0.1).abs() < 0.01
        });
        QUIT.store(false, Ordering::SeqCst);
        win.dispatch_event(WindowEvent::CloseRequested);
        pump_for(100);
        drop(app);
        ui.hide().unwrap();

        let persisted = store::load_history(&data4);
        assert_eq!(persisted.len(), 1);
        assert_eq!(
            persisted[0].done, 100_000,
            "persisted history must record authoritative 10% (100_000), not stale {stale_done}"
        );
    }

    // 8) Invalid explicit `temp_tracks` persists across save -> restart -> remove without
    // falling back to legacy discovery or deleting unowned recovery files.
    {
        let data5 = tmp("bg-invalid-explicit");
        let dl5 = tmp("bg-invalid-explicit-dl");
        let mut settings = store::Settings::default();
        settings.download_folder = dl5.to_string_lossy().into_owned();
        store::save_settings(&data5, &settings).unwrap();

        let dest = dl5.join("clip.mp4");
        let v_part = dl5.join("clip.mp4.sdm-v.312.mp4.part");
        let v_json = dl5.join("clip.mp4.sdm-v.312.mp4.part.json");
        let a_part = dl5.join("clip.mp4.sdm-a.234.m4a.part");
        let a_json = dl5.join("clip.mp4.sdm-a.234.m4a.part.json");
        std::fs::File::create(&v_part).unwrap().set_len(512 * 1024).unwrap();
        std::fs::write(
            &v_json,
            r#"{"url":"ytdlp:123456789ab:312:v","total":524288,"segments":[[65536,524288]]}"#,
        )
        .unwrap();
        std::fs::File::create(&a_part).unwrap().set_len(128 * 1024).unwrap();
        std::fs::write(
            &a_json,
            r#"{"url":"ytdlp:123456789ab:234:a","total":131072,"segments":[[65536,131072]]}"#,
        )
        .unwrap();

        store::save_history(
            &data5,
            &[store::Saved {
                id: 1,
                url: "https://www.youtube.com/watch?v=123456789ab".into(),
                name: "clip.mp4".into(),
                dir: dl5.to_string_lossy().into_owned(),
                path: Some(dest.to_string_lossy().into_owned()),
                total: 640 * 1024,
                done: 0,
                complete: false,
                connections: 2,
                finished: None,
                headers: Vec::new(),
                video_quality: Some(0),
                video_format: Some("299+140".into()),
                video_prefs: None,
                duration: None,
                quality: Some("1080p".into()),
                temp_tracks: vec!["../outside.mp4".into(), "clip.mp4".into()],
            }],
        )
        .unwrap();

        // First startup -> save -> close.
        {
            let ui = MainWindow::new().unwrap();
            let app = App::install(&ui, Config { data_dir: data5.to_path_buf(), ipc: false }).unwrap();
            ui.show().unwrap();
            pump_for(150);
            let row = ui.get_downloads().row_data(0).unwrap();
            assert_eq!(row.progress, 0.0, "first startup must keep 0% for invalid explicit temp_tracks");
            assert!(!row.can_preview, "first startup must disable preview");
            QUIT.store(false, Ordering::SeqCst);
            win.dispatch_event(WindowEvent::CloseRequested);
            pump_for(100);
            drop(app);
            ui.hide().unwrap();
        }

        // Restart -> verify 0% + no preview -> remove download -> verify all 4 unowned files survive!
        {
            let ui = MainWindow::new().unwrap();
            let app = App::install(&ui, Config { data_dir: data5.to_path_buf(), ipc: false }).unwrap();
            ui.show().unwrap();
            pump_for(150);
            let row = ui.get_downloads().row_data(0).unwrap();
            assert_eq!(row.progress, 0.0, "restarted app must still keep 0%");
            assert!(!row.can_preview, "restarted app must still disable preview");
            ui.invoke_remove(1);
            pump_for(150);
            assert_eq!(ui.get_downloads().row_count(), 0);
            drop(app);
            ui.hide().unwrap();
        }

        assert!(v_part.exists(), "unowned video .part must survive post-restart removal");
        assert!(v_json.exists(), "unowned video .part.json must survive post-restart removal");
        assert!(a_part.exists(), "unowned audio .part must survive post-restart removal");
        assert!(a_json.exists(), "unowned audio .part.json must survive post-restart removal");
    }

    // 9) Removing a download while thumbnail extraction is in flight must never recreate
    // `<id>.png` or bleed its thumbnail onto a later download reusing that ID after restart;
    // paused videos whose `dest` file exists with foreign metadata must also never bypass
    // ownership validation to extract a thumbnail.
    if let Some(ffmpeg) = sdm_app::preview::find_in_path("ffmpeg") {
        let data6 = tmp("bg-thumb-race");
        let dl6 = tmp("bg-thumb-race-dl");
        let mut settings = store::Settings::default();
        settings.download_folder = dl6.to_string_lossy().into_owned();
        store::save_settings(&data6, &settings).unwrap();

        let vid_path = dl6.join("clip51.mp4");
        let ok = std::process::Command::new(&ffmpeg)
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=640x360:rate=24:duration=1",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+faststart",
            ])
            .arg(&vid_path)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "failed to synthesize test video");

        // Paused video whose `dest` exists on disk with foreign recovery metadata.
        let foreign_dest = dl6.join("foreign_paused.mp4");
        std::fs::copy(&vid_path, &foreign_dest).unwrap();
        let flen = std::fs::metadata(&foreign_dest).unwrap().len();
        std::fs::copy(&vid_path, dl6.join("foreign_paused.mp4.part")).unwrap();
        std::fs::write(
            dl6.join("foreign_paused.mp4.part.json"),
            format!(r#"{{"url":"ytdlp:othervid999:312:v","total":{flen},"segments":[]}}"#),
        )
        .unwrap();

        // Bare foreign `dest` files with NO recovery metadata at all:
        // - ID 48: rejected temporary track
        // - ID 47: explicitly empty ownership (`Some([])`)
        let bare_rejected_dest = dl6.join("bare_rejected.mp4");
        let bare_empty_dest = dl6.join("bare_empty.mp4");
        std::fs::copy(&vid_path, &bare_rejected_dest).unwrap();
        std::fs::copy(&vid_path, &bare_empty_dest).unwrap();

        let history = vec![
            store::Saved {
                id: 50,
                url: format!("{slow}/files/anchor.bin"),
                name: "anchor.bin".into(),
                dir: dl6.to_string_lossy().into_owned(),
                path: Some(dl6.join("anchor.bin").to_string_lossy().into_owned()),
                total: 1024,
                done: 1024,
                complete: true,
                connections: 2,
                finished: Some(1_700_000_000),
                headers: Vec::new(),
                video_quality: None,
                video_format: None,
                video_prefs: None,
                duration: None,
                quality: None,
                temp_tracks: Vec::new(),
            },
            store::Saved {
                id: 51,
                url: "https://example.com/clip51.mp4".into(),
                name: "clip51.mp4".into(),
                dir: dl6.to_string_lossy().into_owned(),
                path: Some(vid_path.to_string_lossy().into_owned()),
                total: flen,
                done: flen,
                complete: true,
                connections: 2,
                finished: Some(1_700_000_001),
                headers: Vec::new(),
                video_quality: None,
                video_format: None,
                video_prefs: None,
                duration: None,
                quality: None,
                temp_tracks: Vec::new(),
            },
            store::Saved {
                id: 49,
                url: "https://www.youtube.com/watch?v=expected777".into(),
                name: "foreign_paused.mp4".into(),
                dir: dl6.to_string_lossy().into_owned(),
                path: Some(foreign_dest.to_string_lossy().into_owned()),
                total: flen,
                done: 0,
                complete: false,
                connections: 2,
                finished: None,
                headers: Vec::new(),
                video_quality: Some(0),
                video_format: Some("312+234".into()),
                video_prefs: None,
                duration: None,
                quality: None,
                temp_tracks: Vec::new(),
            },
            store::Saved {
                id: 48,
                url: "https://www.youtube.com/watch?v=expected888".into(),
                name: "bare_rejected.mp4".into(),
                dir: dl6.to_string_lossy().into_owned(),
                path: Some(bare_rejected_dest.to_string_lossy().into_owned()),
                total: flen,
                done: 0,
                complete: false,
                connections: 2,
                finished: None,
                headers: Vec::new(),
                video_quality: Some(0),
                video_format: Some("312+234".into()),
                video_prefs: None,
                duration: None,
                quality: None,
                temp_tracks: vec!["../escape.mp4".into(), "bare_rejected.mp4.sdm-v.999.mp4".into()],
            },
            store::Saved {
                id: 47,
                url: "https://www.youtube.com/watch?v=expected999".into(),
                name: "bare_empty.mp4".into(),
                dir: dl6.to_string_lossy().into_owned(),
                path: Some(bare_empty_dest.to_string_lossy().into_owned()),
                total: flen,
                done: 0,
                complete: false,
                connections: 2,
                finished: None,
                headers: Vec::new(),
                video_quality: Some(0),
                video_format: Some("312+234".into()),
                video_prefs: None,
                duration: None,
                quality: None,
                temp_tracks: Vec::new(),
            },
        ];
        store::save_history(&data6, &history).unwrap();

        let thumb51 = data6.join("thumbs").join("51.png");
        let thumb49 = data6.join("thumbs").join("49.png");
        let thumb48 = data6.join("thumbs").join("48.png");
        let thumb47 = data6.join("thumbs").join("47.png");

        // Startup starts FFmpeg for ID 51; remove ID 51 immediately while FFmpeg is in flight.
        {
            let ui = MainWindow::new().unwrap();
            let app = App::install(&ui, Config { data_dir: data6.to_path_buf(), ipc: false }).unwrap();
            ui.show().unwrap();
            ui.invoke_remove(51);
            // Wait long enough for any uncanceled FFmpeg process to finish if it hadn't been guarded.
            pump_for(400);
            assert!(!thumb51.exists(), "removed download 51 must never recreate 51.png");
            assert!(!thumb49.exists(), "paused download 49 with foreign dest/metadata must never create 49.png");
            assert!(!thumb48.exists(), "paused download 48 with bare dest + rejected track must never create 48.png");
            assert!(!thumb47.exists(), "paused download 47 with bare dest + empty ownership must never create 47.png");
            for (check_id, label) in [
                (49, "foreign metadata"),
                (48, "bare dest + rejected track"),
                (47, "bare dest + empty ownership"),
            ] {
                let row = (0..ui.get_downloads().row_count())
                    .filter_map(|i| ui.get_downloads().row_data(i))
                    .find(|r| r.id == check_id)
                    .unwrap();
                assert!(!row.can_preview, "paused download {check_id} ({label}) must not enable preview");
                assert_eq!(row.thumbnail.size().width, 0, "paused download {check_id} ({label}) must not extract thumbnail");
            }

            QUIT.store(false, Ordering::SeqCst);
            win.dispatch_event(WindowEvent::CloseRequested);
            pump_for(100);
            drop(app);
            ui.hide().unwrap();
        }

        // Even if an orphaned `51.png` exists on disk before restart, adding a new download
        // reusing ID 51 must clear the orphan and never display the old thumbnail; and bare-dest
        // paused downloads (48 & 47) must stay rejected after restart as well.
        std::fs::create_dir_all(thumb51.parent().unwrap()).unwrap();
        let mut stale_png = Vec::new();
        let img = image::RgbaImage::from_pixel(144, 80, image::Rgba([255, 0, 0, 255]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut stale_png), image::ImageFormat::Png)
            .unwrap();
        std::fs::write(&thumb51, &stale_png).unwrap();

        {
            let ui = MainWindow::new().unwrap();
            let app = App::install(&ui, Config { data_dir: data6.to_path_buf(), ipc: false }).unwrap();
            ui.show().unwrap();
            // Add an unrelated file; max saved ID is 50, so this reuses ID 51.
            ui.invoke_add_quick(format!("{slow}/files/new_unrelated.mp4").into());
            pump_for(300);
            let row51 = (0..ui.get_downloads().row_count())
                .filter_map(|i| ui.get_downloads().row_data(i))
                .find(|r| r.id == 51)
                .expect("new download should reuse ID 51");
            assert_eq!(row51.thumbnail.size().width, 0, "new download reusing ID 51 must not display stale thumbnail");
            assert!(!thumb51.exists(), "orphaned 51.png must be deleted when ID 51 is reused");
            for (check_id, label) in [(48, "bare dest + rejected track"), (47, "bare dest + empty ownership")] {
                let row = (0..ui.get_downloads().row_count())
                    .filter_map(|i| ui.get_downloads().row_data(i))
                    .find(|r| r.id == check_id)
                    .unwrap();
                assert!(!row.can_preview, "after restart, paused download {check_id} ({label}) must not enable preview");
                assert_eq!(
                    row.thumbnail.size().width,
                    0,
                    "after restart, paused download {check_id} ({label}) must not extract thumbnail"
                );
            }
            assert!(!thumb48.exists(), "after restart, 48.png must not exist");
            assert!(!thumb47.exists(), "after restart, 47.png must not exist");
            drop(app);
            ui.hide().unwrap();
        }
    }

    // 10) Option A grouped collapse virtualization: keep rows intact during the 240 ms
    // closing animation, release them after animation completes while keeping header counts
    // accurate, restore rows immediately on expand, and invalidate pending release timers
    // on rapid collapse -> re-expand toggles.
    {
        let data7 = tmp("bg-group-virt");
        let dl7 = tmp("bg-group-virt-dl");
        let mut settings = store::Settings::default();
        settings.download_folder = dl7.to_string_lossy().into_owned();
        settings.group_mode = 1;
        store::save_settings(&data7, &settings).unwrap();

        let history: Vec<store::Saved> = (0..12)
            .map(|i| store::Saved {
                id: (12 - i) as i32,
                url: format!("https://example.com/v{i}.mp4"),
                name: format!("video_{i:02}.mp4"),
                dir: dl7.to_string_lossy().into_owned(),
                path: Some(dl7.join(format!("video_{i:02}.mp4")).to_string_lossy().into_owned()),
                total: 1_000_000,
                done: 1_000_000,
                complete: true,
                connections: 4,
                finished: Some(1_750_000_000 - i as u64 * 60),
                headers: Vec::new(),
                video_quality: None,
                video_format: None,
                video_prefs: None,
                duration: Some("01:00".into()),
                quality: Some("1080p".into()),
                temp_tracks: Vec::new(),
            })
            .collect();
        store::save_history(&data7, &history).unwrap();

        let ui = MainWindow::new().unwrap();
        let app = App::install(&ui, Config { data_dir: data7.to_path_buf(), ipc: false }).unwrap();
        ui.show().unwrap();
        pump_for(40);

        let videos_sec = || {
            (0..ui.get_grouped_sections().row_count())
                .filter_map(|i| ui.get_grouped_sections().row_data(i))
                .find(|s| s.key == "type:videos")
                .expect("videos section present")
        };

        let s0 = videos_sec();
        assert!(!s0.collapsed);
        assert_eq!((s0.count, s0.items.row_count()), (12, 12));

        // Collapse: rows stay intact immediately so the 240 ms close animation plays smoothly.
        ui.invoke_toggle_group_section("type:videos".into());
        pump_for(40);
        let s1 = videos_sec();
        assert!(s1.collapsed);
        assert_eq!((s1.count, s1.items.row_count()), (12, 12), "rows must stay intact during 240 ms animation");

        // After the 240 ms animation settles, visual rows are released while count remains 12.
        pump_for(280);
        let s2 = videos_sec();
        assert!(s2.collapsed);
        assert_eq!((s2.count, s2.items.row_count()), (12, 0), "collapsed section must release visual rows after animation");

        // Removing an item while collapsed keeps header count accurate with 0 visual rows.
        ui.invoke_remove(12);
        pump_for(40);
        let s3 = videos_sec();
        assert!(s3.collapsed);
        assert_eq!((s3.count, s3.items.row_count()), (11, 0), "collapsed header count must update while rows stay released");

        // Expanding restores rows immediately before the opening animation starts.
        ui.invoke_toggle_group_section("type:videos".into());
        pump_for(30);
        let s4 = videos_sec();
        assert!(!s4.collapsed);
        assert_eq!((s4.count, s4.items.row_count()), (11, 11), "expanded section must restore all rows immediately");

        // Rapid toggle (collapse -> re-expand within 60 ms): pending 260 ms release timer MUST be invalidated!
        ui.invoke_toggle_group_section("type:videos".into());
        pump_for(60);
        ui.invoke_toggle_group_section("type:videos".into());
        pump_for(300);
        let s5 = videos_sec();
        assert!(!s5.collapsed);
        assert_eq!(
            (s5.count, s5.items.row_count()),
            (11, 11),
            "rapid collapse -> expand must invalidate pending row-release timer"
        );

        drop(app);
        ui.hide().unwrap();
    }
}
