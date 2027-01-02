//! Verify dynamic text updates repaint immediately under `RepaintBufferType::ReusedBuffer`
//! (the partial-rendering mode used by Slint's Windows software renderer via `softbuffer`),
//! even after `TextLayoutCache::sweep()` evicts idle `Text` entries.
use sdm_app::{DownloadItem, FileKind, GroupedSection, MainWindow, Status, Theme};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, ModelRc, PhysicalSize, VecModel};
use std::rc::Rc;

struct ReusedPlatform(Rc<MinimalSoftwareWindow>);
impl Platform for ReusedPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

fn render_into(win: &MinimalSoftwareWindow, buf: &mut [slint::Rgb8Pixel], w: usize) {
    win.draw_if_needed(|r| {
        let _ = r.render(buf, w);
    });
}

fn region_bytes(buf: &[slint::Rgb8Pixel], w: usize, x0: usize, y0: usize, x1: usize, y1: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity((x1 - x0) * (y1 - y0) * 3);
    for y in y0..y1 {
        for x in x0..x1 {
            let p = buf[y * w + x];
            out.extend_from_slice(&[p.r, p.g, p.b]);
        }
    }
    out
}

fn set_grouped_round(ui: &MainWindow, round: i32, count: i32) {
    let rows: Vec<DownloadItem> = (0..count)
        .map(|i| DownloadItem {
            id: round * 1000 + i,
            name: format!("video_{round}_{i}.mp4").into(),
            ext: "MP4".into(),
            detail: format!("{i} MB · Just now").into(),
            kind: FileKind::Video,
            status: Status::Done,
            ..Default::default()
        })
        .collect();
    ui.set_downloads(ModelRc::new(VecModel::from(rows.clone())));
    let sec = GroupedSection {
        key: format!("sec_{round}").into(),
        label: format!("Today {round}").into(),
        count,
        collapsed: false,
        kind: FileKind::Video,
        is_date: true,
        items: ModelRc::new(VecModel::from(rows)),
    };
    ui.set_grouped_sections(ModelRc::new(VecModel::from(vec![sec])));
}

#[test]
fn header_title_and_sidebar_badges_repaint_under_reused_buffer() {
    let win = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
    slint::platform::set_platform(Box::new(ReusedPlatform(win.clone()))).unwrap();
    let (w, h) = (1100usize, 720usize);
    win.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
    win.set_size(PhysicalSize::new(w as u32, h as u32));

    let ui = MainWindow::new().unwrap();
    ui.global::<Theme>().set_mode(1);
    ui.set_custom_frame(true);
    ui.set_count_all(15);
    ui.set_count_video(8);
    ui.set_count_archive(6);
    ui.set_page(0);
    ui.set_group_mode(2);
    ui.show().unwrap();

    let mut buf = vec![slint::Rgb8Pixel::new(0, 0, 0); w * h];
    set_grouped_round(&ui, 0, 10);
    render_into(&win, &mut buf, w);

    let header_all = region_bytes(&buf, w, 540, 10, 760, 48);
    let badge_all_15_before = region_bytes(&buf, w, 185, 68, 218, 104);

    // Populate >1024 text layout cache entries via non-virtualized grouped sections so
    // Slint 1.18.1's `TextLayoutCache::sweep()` evicts untouched entries (HeaderBar, SidebarItem).
    for round in 1..40 {
        set_grouped_round(&ui, round, 15);
        render_into(&win, &mut buf, w);
    }

    // 1) Update sidebar counter 15 -> 22 (same width) after TextLayoutCache::sweep().
    ui.set_count_all(22);
    render_into(&win, &mut buf, w);
    let badge_all_22 = region_bytes(&buf, w, 185, 68, 218, 104);
    assert_ne!(
        badge_all_15_before, badge_all_22,
        "All Downloads sidebar badge stayed stale at 15 after TextLayoutCache::sweep()"
    );

    // 2) Switch page 0 ("All Downloads") -> 1 ("Videos") -> 3 ("Compressed") after sweep.
    ui.set_page(1);
    render_into(&win, &mut buf, w);
    let header_videos = region_bytes(&buf, w, 540, 10, 760, 48);
    assert_ne!(
        header_all, header_videos,
        "HeaderBar title stayed stale at 'All Downloads' after TextLayoutCache::sweep()"
    );

    ui.set_page(3);
    render_into(&win, &mut buf, w);
    let header_compressed = region_bytes(&buf, w, 540, 10, 760, 48);
    assert_ne!(
        header_videos, header_compressed,
        "HeaderBar title stayed stale at 'Videos' after TextLayoutCache::sweep()"
    );

    // 3) Windows custom-frame caption buttons render cleanly and Escape closes
    // modal dialogs (even immediately after Ctrl+N while the open animation starts).
    ui.set_show_min_max(true);
    ui.set_squared(false);
    render_into(&win, &mut buf, w);

    let send_key = |win: &MinimalSoftwareWindow, text: slint::SharedString| {
        win.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        win.dispatch_event(WindowEvent::KeyReleased { text });
    };

    // Open AddDialog via Ctrl+N (sets dialog_open = true while p is still 0.0).
    let ctrl: slint::SharedString = slint::platform::Key::Control.into();
    win.dispatch_event(WindowEvent::KeyPressed { text: ctrl.clone() });
    send_key(&win, "n".into());
    win.dispatch_event(WindowEvent::KeyReleased { text: ctrl.clone() });
    assert!(ui.get_dialog_open(), "Ctrl+N should open New Download dialog");
    render_into(&win, &mut buf, w);

    // Pressing Escape must close AddDialog immediately and restore focus to MainWindow.
    let esc: slint::SharedString = slint::platform::Key::Escape.into();
    send_key(&win, esc.clone());
    assert!(!ui.get_dialog_open(), "Escape should close New Download dialog");

    // Verify MainWindow regained focus so Ctrl+N works again without clicking.
    win.dispatch_event(WindowEvent::KeyPressed { text: ctrl.clone() });
    send_key(&win, "n".into());
    win.dispatch_event(WindowEvent::KeyReleased { text: ctrl });
    assert!(ui.get_dialog_open(), "Ctrl+N should work again after closing dialog with Escape");
    send_key(&win, esc.clone());
    assert!(!ui.get_dialog_open(), "Escape should close New Download dialog on second open");

    // Non-entry modal dialog (DeleteDialog) should also close on Escape.
    ui.set_delete_dialog_open(true);
    render_into(&win, &mut buf, w);
    send_key(&win, esc);
    assert!(!ui.get_delete_dialog_open(), "Escape should close DeleteDialog");
}
