//! Manual release benchmarks for Batch 5 (UI indexing, grouped virtualization, active ticks,
//! scrolling, group collapse/expand, and background-mode CPU usage).
use sdm_app::{store, App, Config, MainWindow, Status};
use slint::platform::software_renderer::Rgb565Pixel;
use slint::platform::WindowEvent;
use slint::{ComponentHandle, LogicalPosition, Model};
use std::time::Instant;
use testkit::Cfg;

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
                video_quality: None,
                video_format: None,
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

#[test]
#[ignore = "manual benchmark"]
fn bench_batch5_ui_performance() {
    let win = setup();
    let mut fb = vec![Rgb565Pixel(0); 1040 * 720];

    // 1) Large histories: 100, 500, 1,000 items (startup, render, collapse, expand, scroll).
    for &n in &[100usize, 500, 1000] {
        let data = tmp(&format!("bench5-n{n}"));
        let dl = tmp(&format!("bench5-dl-n{n}"));
        let mut settings = store::Settings::default();
        settings.download_folder = dl.to_string_lossy().into_owned();
        settings.group_mode = Some(1); // grouped by category
        store::save_settings(&data, &settings).unwrap();
        store::save_history(&data, &build_history(n, &dl)).unwrap();

        let t_install = Instant::now();
        let ui = MainWindow::new().unwrap();
        let app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
        ui.show().unwrap();
        pump();
        render_frame(&win, &mut fb);
        let dt_install = t_install.elapsed();

        // Measure 10 scroll steps in expanded grouped view.
        let t_scroll = Instant::now();
        for _ in 0..10 {
            win.dispatch_event(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(500.0, 360.0),
                delta_x: 0.0,
                delta_y: -180.0,
            });
            pump();
            render_frame(&win, &mut fb);
        }
        let dt_scroll = t_scroll.elapsed();

        // Collapse Videos section and wait past 240ms animation.
        let t_collapse = Instant::now();
        ui.invoke_toggle_group_section("type:videos".into());
        pump();
        render_frame(&win, &mut fb);
        let dt_collapse_start = t_collapse.elapsed();
        pump_for(300);
        render_frame(&win, &mut fb);

        let collapsed_rows = (0..ui.get_grouped_sections().row_count())
            .filter_map(|i| ui.get_grouped_sections().row_data(i))
            .find(|s| s.key == "type:videos")
            .map(|s| (s.count, s.items.row_count()))
            .unwrap_or((0, 0));

        // Expand Videos section back.
        let t_expand = Instant::now();
        ui.invoke_toggle_group_section("type:videos".into());
        pump();
        render_frame(&win, &mut fb);
        let dt_expand = t_expand.elapsed();

        eprintln!(
            "[BENCH batch5 n={n}] install+render={:.2}ms scroll10={:.2}ms collapse_toggle={:.2}ms collapsed_section=(count={}, visual_rows={}) expand={:.2}ms",
            dt_install.as_secs_f64() * 1000.0,
            dt_scroll.as_secs_f64() * 1000.0,
            dt_collapse_start.as_secs_f64() * 1000.0,
            collapsed_rows.0,
            collapsed_rows.1,
            dt_expand.as_secs_f64() * 1000.0,
        );

        drop(app);
        ui.hide().unwrap();
    }

    // 2) Simultaneous downloads (4 active) over 1,000-item history: foreground vs background ticks.
    let data = tmp("bench5-active");
    let dl = tmp("bench5-active-dl");
    let mut settings = store::Settings::default();
    settings.download_folder = dl.to_string_lossy().into_owned();
    settings.group_mode = Some(1);
    settings.max_active = 4;
    settings.keep_running = true;
    store::save_settings(&data, &settings).unwrap();
    store::save_history(&data, &build_history(1000, &dl)).unwrap();

    let srv = testkit::serve(Cfg { bps: 500_000, ..Cfg::new(6_000_000) });
    let ui = MainWindow::new().unwrap();
    let app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: false }).unwrap();
    ui.show().unwrap();
    ui.set_default_conns(2);
    for k in 0..4 {
        ui.invoke_add_quick(format!("{}/files/active_{k}.bin", srv.base).into());
    }
    pump_until(10, "4 downloads running", || {
        (0..4).all(|i| status(&ui, i) == Some(Status::Downloading))
    });

    // Foreground: pump ~1.2s of active ticks and measure total CPU/pump time spent inside pump().
    let mut fg_work = std::time::Duration::ZERO;
    let mut fg_pumps = 0u32;
    let fg_end = Instant::now() + std::time::Duration::from_millis(1200);
    while Instant::now() < fg_end {
        let t0 = Instant::now();
        pump();
        fg_work += t0.elapsed();
        fg_pumps += 1;
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    // Enter background mode (close window while downloads continue).
    win.dispatch_event(WindowEvent::CloseRequested);
    pump_for(120);
    let mut bg_work = std::time::Duration::ZERO;
    let mut bg_pumps = 0u32;
    let bg_end = Instant::now() + std::time::Duration::from_millis(1200);
    while Instant::now() < bg_end {
        let t0 = Instant::now();
        pump();
        bg_work += t0.elapsed();
        bg_pumps += 1;
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    eprintln!(
        "[BENCH batch5 active4+1000] fg_pump_cpu={:.2}ms ({fg_pumps} pumps) bg_pump_cpu={:.2}ms ({bg_pumps} pumps)",
        fg_work.as_secs_f64() * 1000.0,
        bg_work.as_secs_f64() * 1000.0,
    );

    ui.invoke_pause_all();
    pump_for(200);
    drop(app);
    ui.hide().unwrap();
}
