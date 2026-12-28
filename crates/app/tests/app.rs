//! End-to-end: real UI + real engine + local HTTP server, headless.
use slint::platform::software_renderer::MinimalSoftwareWindow;
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, Model};
use std::path::Path;
use testkit::{expected, Cfg};
use sdm_app::{store, App, Config, MainWindow, Status};

mod common;
use common::*;

/// Serves `size` bytes at `base/...`, throttled to `bps` bytes/s per connection (0 = no limit).
fn serve(size: u64, bps: u64) -> String {
    testkit::serve(Cfg { bps, ..Cfg::new(size) }).base
}

fn ctrl_v(win: &MinimalSoftwareWindow) {
    win.dispatch_event(WindowEvent::KeyPressed { text: Key::Control.into() });
    win.dispatch_event(WindowEvent::KeyPressed { text: "v".into() });
    win.dispatch_event(WindowEvent::KeyReleased { text: "v".into() });
    win.dispatch_event(WindowEvent::KeyReleased { text: Key::Control.into() });
}

fn files_in(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

#[test]
fn full_flow() {
    let win = setup();
    let data = tmp("app-data");
    let dl = tmp("app-dl");
    let fast = serve(12_000_000, 0);
    let slow = serve(4_000_000, 2_000_000); // 2 MB/s per connection

    // ---------------- first run -------------------------------------------
    {
        let ui = MainWindow::new().unwrap();
        let app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
        ui.show().unwrap();
        win.dispatch_event(WindowEvent::WindowActiveChanged(true));
        ui.set_download_folder(dl.to_string_lossy().into_owned().into());
        pump_for(50);

        // Ctrl+V with a link buried in other text captures and downloads it
        CLIP.with(|c| *c.borrow_mut() = Some(format!("look at this\n  {fast}/files/data.bin  \nthanks")));
        ctrl_v(&win);
        pump_until(2, "row to appear", || ui.get_downloads().row_count() == 1);
        assert_eq!(ui.get_downloads().row_data(0).unwrap().name, "data.bin");
        pump_until(30, "download to finish", || status(&ui, 0) == Some(Status::Done));
        assert_eq!(std::fs::read(dl.join("data.bin")).unwrap(), expected(12_000_000));
        assert_eq!(ui.get_done_count(), 1);
        assert_eq!(files_in(&dl), vec!["data.bin"], "no .part leftovers");

        // clipboard without a link is rejected
        CLIP.with(|c| *c.borrow_mut() = Some("just words".into()));
        ctrl_v(&win);
        pump_for(100);
        assert_eq!(ui.get_downloads().row_count(), 1);

        // same link again does not create a duplicate while it is active;
        // but a finished one can be downloaded again as "data (1).bin"
        CLIP.with(|c| *c.borrow_mut() = Some(format!("{fast}/files/data.bin")));
        ctrl_v(&win);
        pump_until(30, "second copy", || ui.get_downloads().row_count() == 2 && status(&ui, 0) == Some(Status::Done));
        assert_eq!(files_in(&dl), vec!["data (1).bin", "data.bin"]);

        // request_remove opens confirmation dialog: confirm(false) keeps disk file, confirm(true) deletes it
        let copy1_id = ui.get_downloads().row_data(0).unwrap().id;
        ui.invoke_request_remove(copy1_id);
        assert!(ui.get_delete_dialog_open());
        assert!(ui.get_delete_dialog_has_file());
        assert!(!ui.get_delete_dialog_file());
        ui.invoke_confirm_remove(false);
        pump_for(50);
        assert!(!ui.get_delete_dialog_open());
        assert!(dl.join("data (1).bin").exists(), "confirm_remove(false) must keep finished file on disk");

        let copy0_id = ui.get_downloads().row_data(0).unwrap().id;
        ui.invoke_request_remove(copy0_id);
        assert!(ui.get_delete_dialog_open());
        ui.invoke_confirm_remove(true);
        pump_for(50);
        assert!(!ui.get_delete_dialog_open());
        assert!(!dl.join("data.bin").exists(), "confirm_remove(true) must delete finished file from disk");
        let _ = std::fs::remove_file(dl.join("data (1).bin"));
        assert_eq!(ui.get_downloads().row_count(), 0);

        // same link again can still be downloaded cleanly
        CLIP.with(|c| *c.borrow_mut() = Some(format!("{fast}/files/data.bin")));
        ctrl_v(&win);
        pump_until(30, "redownload after delete", || ui.get_downloads().row_count() == 1 && status(&ui, 0) == Some(Status::Done));
        assert_eq!(files_in(&dl), vec!["data.bin"]);

        // copy-link puts the URL on the clipboard
        let id = ui.get_downloads().row_data(0).unwrap().id;
        ui.invoke_copy_link(id);
        assert_eq!(CLIP.with(|c| c.borrow().clone()).unwrap(), format!("{fast}/files/data.bin"));

        // pause / resume on a throttled server (2 connections ≈ 4 MB/s total)
        ui.set_default_conns(2);
        ui.invoke_add_quick(format!("{slow}/files/slow.bin").into());
        pump_until(10, "progress", || progress(&ui, 0) > 0.15);
        let id = ui.get_downloads().row_data(0).unwrap().id;
        ui.invoke_toggle(id);
        pump_until(5, "paused", || status(&ui, 0) == Some(Status::Paused));
        let at_pause = progress(&ui, 0);
        assert!(at_pause > 0.1 && at_pause < 1.0, "paused at {at_pause}");
        pump_for(300);
        assert_eq!(status(&ui, 0), Some(Status::Paused), "stays paused");
        ui.invoke_toggle(id);
        pump_until(20, "resumed download to finish", || status(&ui, 0) == Some(Status::Done));
        assert_eq!(std::fs::read(dl.join("slow.bin")).unwrap(), expected(4_000_000));

        // errors are shown in the row, and retry is available
        ui.invoke_add_quick(format!("{fast}/missing/nope.zip").into());
        pump_until(10, "error row", || status(&ui, 0) == Some(Status::Error));
        assert!(ui.get_downloads().row_data(0).unwrap().detail.contains("404"), "{}", ui.get_downloads().row_data(0).unwrap().detail);

        // removing a paused/unfinished download cleans its partial files
        ui.set_default_conns(2);
        ui.invoke_add_quick(format!("{slow}/files/partial.bin").into());
        pump_until(10, "progress", || progress(&ui, 0) > 0.1);
        let id = ui.get_downloads().row_data(0).unwrap().id;
        ui.invoke_remove(id);
        pump_for(1200);
        assert!(!files_in(&dl).iter().any(|f| f.starts_with("partial")), "{:?}", files_in(&dl));

        // queue: with one slot, the second download waits and starts by itself
        ui.set_max_active(1);
        ui.set_default_conns(2);
        ui.invoke_add_quick(format!("{slow}/files/q1.bin").into());
        ui.invoke_add_quick(format!("{slow}/files/q2.bin").into());
        pump_until(5, "q2 queued while q1 runs", || status(&ui, 0) == Some(Status::Queued) && status(&ui, 1) == Some(Status::Downloading));
        pump_until(40, "queue to drain", || status(&ui, 0) == Some(Status::Done) && status(&ui, 1) == Some(Status::Done));
        assert_eq!(std::fs::read(dl.join("q1.bin")).unwrap(), expected(4_000_000));
        assert_eq!(std::fs::read(dl.join("q2.bin")).unwrap(), expected(4_000_000));

        // speed limit from the UI applies immediately, and can be lifted again
        ui.set_max_active(4);
        ui.set_default_conns(8);
        ui.set_speed_limit(1); // 512 KB/s
        pump_for(100);
        ui.invoke_add_quick(format!("{fast}/files/limited.bin").into());
        pump_for(2000);
        let p = progress(&ui, 0);
        assert!(p > 0.0 && p < 0.25, "limited download progressed to {p}");
        ui.set_speed_limit(0);
        pump_until(30, "limit lifted, download finishes", || status(&ui, 0) == Some(Status::Done));
        assert_eq!(std::fs::read(dl.join("limited.bin")).unwrap(), expected(12_000_000));

        // pasting a video link opens VideoDialog instead of immediately starting
        let rows_before = ui.get_downloads().row_count();
        CLIP.with(|c| *c.borrow_mut() = Some("https://youtu.be/O7cwFYAQvEU".into()));
        ctrl_v(&win);
        pump_for(80);
        assert!(ui.get_video_dialog_open(), "Ctrl+V on YouTube link must open VideoDialog");
        assert_eq!(ui.get_video_dialog_url(), "https://youtu.be/O7cwFYAQvEU");
        assert_eq!(ui.get_downloads().row_count(), rows_before);
        ui.invoke_cancel_video_dialog();
        pump_for(40);
        assert!(!ui.get_video_dialog_open());

        // pasting a video link into the top Link bar also opens VideoDialog cleanly
        ui.set_link_text("https://youtu.be/dQw4w9WgXcQ".into());
        pump_for(80);
        assert!(ui.get_video_dialog_open(), "pasting YouTube link in Link bar must open VideoDialog");
        assert_eq!(ui.get_video_dialog_url(), "https://youtu.be/dQw4w9WgXcQ");
        assert!(ui.get_link_text().is_empty());
        ui.invoke_cancel_video_dialog();
        pump_for(40);
        assert!(!ui.get_video_dialog_open());

        // settings persist
        ui.set_max_active(3);
        ui.set_default_conns(7);
        ui.set_clipboard_capture(false);
        ui.global::<sdm_app::Theme>().set_mode(1);
        ui.invoke_show_toast("x".into());
        // settings-changed is raised by the UI toggle/handlers; call it like they do
        ui.set_notifications(false);
        pump_until(5, "changed preferences to be saved", || {
            store::try_load_settings(&data).is_some_and(|s| {
                s.connections == 7 && s.max_active == 3 && !s.clipboard && !s.notifications && s.theme == 1
            })
        });

        drop(app);
        ui.hide().unwrap();
        pump_for(700);
    }

    // ---------------- second run: history is restored ------------------------
    {
        let hist = store::load_history(&data);
        assert!(hist.iter().any(|h| h.name == "data.bin" && h.complete));
        let ui = MainWindow::new().unwrap();
        let _app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
        ui.show().unwrap();
        let names: Vec<String> = ui.get_downloads().iter().map(|d| d.name.to_string()).collect();
        assert!(names.contains(&"data.bin".to_string()), "{names:?}");
        assert!(names.contains(&"slow.bin".to_string()));
        assert_eq!(ui.get_default_conns(), 7);
        assert_eq!(ui.get_max_active(), 3);
        assert!(!ui.get_clipboard_capture());
        assert_eq!(ui.global::<sdm_app::Theme>().get_mode(), 1);
        let first = ui.get_downloads().row_data(0).unwrap();
        assert!(matches!(first.status, Status::Done | Status::Paused));
        assert_eq!(ui.get_tools().row_count(), 3);
        drop(_app);
        ui.hide().unwrap();
        pump_for(300);
    }

    // ---------------- first-install setup dialog prompt ----------------------
    {
        let fresh = tmp("app-tools-prompt");
        let ui = MainWindow::new().unwrap();
        let app = App::install(&ui, Config { data_dir: fresh.to_path_buf(), ipc: true }).unwrap();
        ui.show().unwrap();
        pump_for(100);
        assert!(ui.get_tools_dialog_open(), "missing tools on first run should prompt setup dialog");
        assert!(ui.get_tools_any_missing());

        ui.invoke_dismiss_tools_dialog();
        assert!(!ui.get_tools_dialog_open());
        // Dismissal closes the dialog immediately, then the background writer saves the flag.
        pump_until(5, "setup dialog dismissal to be saved", || {
            store::try_load_settings(&fresh).is_some_and(|s| s.tools_prompted)
        });

        drop(app);
        ui.hide().unwrap();
        pump_for(500);

        let ui2 = MainWindow::new().unwrap();
        let _app2 = App::install(&ui2, Config { data_dir: fresh.to_path_buf(), ipc: true }).unwrap();
        ui2.show().unwrap();
        pump_for(100);
        assert!(!ui2.get_tools_dialog_open(), "dismissed setup dialog must not reopen on next start");
        drop(_app2);
        ui2.hide().unwrap();
        pump_for(300);
    }

    // ---------------- post-restart update dialog -----------------------------
    {
        let upd_data = tmp("app-updated-dialog");
        std::fs::create_dir_all(&upd_data).unwrap();
        sdm_app::update::record_updated_release(
            &upd_data,
            "2.0.0",
            sdm_app::update::CURRENT,
            "Highlights\n• Silent auto-update",
        );

        // Background launch defers showing the changelog dialog until the main window opens.
        {
            let ui = MainWindow::new().unwrap();
            let app = App::install(&ui, Config { data_dir: upd_data.to_path_buf(), ipc: false }).unwrap();
            app.set_background(true);
            pump_for(100);
            assert!(!ui.get_update_dialog_open());
            drop(app);
            pump_for(200);
        }

        // Normal launch displays "Updated to vX.Y.Z" and changelog once, then clears the marker.
        sdm_app::update::record_updated_release(
            &upd_data,
            "2.0.0",
            sdm_app::update::CURRENT,
            "Highlights\n• Silent auto-update",
        );
        {
            let ui = MainWindow::new().unwrap();
            let app = App::install(&ui, Config { data_dir: upd_data.to_path_buf(), ipc: false }).unwrap();
            ui.show().unwrap();
            pump_for(100);
            assert!(ui.get_update_dialog_open());
            assert_eq!(ui.get_update_dialog_version().as_str(), format!("v{}", sdm_app::update::CURRENT));
            assert_eq!(ui.get_update_dialog_changelog().as_str(), "Highlights\n• Silent auto-update");
            drop(app);
            ui.hide().unwrap();
            pump_for(200);
        }

        // Second start should not show the dialog again.
        {
            let ui = MainWindow::new().unwrap();
            let _app = App::install(&ui, Config { data_dir: upd_data.to_path_buf(), ipc: false }).unwrap();
            ui.show().unwrap();
            pump_for(100);
            assert!(!ui.get_update_dialog_open());
        }
    }
}
