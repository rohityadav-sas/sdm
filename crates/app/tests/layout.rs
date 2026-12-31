//! Check the rendered row across a one-physical-pixel resize and verify playlist dialog layout.
use sdm_app::{DownloadItem, FileKind, GroupedSection, MainWindow, PlaylistVideoItem, Status, Theme, VideoDialogWindow};
use slint::{ComponentHandle, PhysicalSize, VecModel, platform::WindowEvent};
use std::rc::Rc;

mod common;

#[test]
fn odd_spare_pixel_stays_to_the_right_of_the_download_list() {
    let win = common::setup();
    let ui = MainWindow::new().unwrap();
    ui.global::<Theme>().set_mode(1);
    let row = DownloadItem {
        name: "Window width comparison.mp4".into(),
        kind: FileKind::Video,
        status: Status::Done,
        ..Default::default()
    };
    let items = Rc::new(VecModel::from(vec![row]));
    ui.set_downloads(items.clone().into());
    ui.set_grouped_sections(
        Rc::new(VecModel::from(vec![GroupedSection {
            label: "Videos".into(),
            count: 1,
            items: items.into(),
            ..Default::default()
        }]))
        .into(),
    );
    ui.show().unwrap();
    ui.window().take_snapshot().unwrap();
    common::pump_for(300); // let the row fade in

    for scale_factor in [1.0, 1.25, 1.5] {
        win.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
        let px = |v: u32| (v as f32 * scale_factor).round() as usize;
        let title = |width: usize| {
            win.set_size(PhysicalSize::new(width as u32, px(720) as u32));
            let frame = ui.window().take_snapshot().unwrap();
            // Sample the first title, excluding the thumbnail and the card edges.
            (px(168)..px(196))
                .flat_map(|y| &frame.as_slice()[y * width + px(380)..y * width + px(610)])
                .map(|p| p.r)
                .collect::<Vec<_>>()
        };
        let even = title(px(1172));
        let odd = title(px(1172) + 1);
        assert!(
            even.iter().any(|&v| v < 128),
            "missing title at {scale_factor}x"
        );
        assert!(even == odd, "title shifted at {scale_factor}x");
    }
    drop(ui);

    // Also verify the playlist download options header card stays compact and leaves room for entries.
    win.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
    let vw = VideoDialogWindow::new().unwrap();
    vw.global::<Theme>().set_mode(1);
    vw.set_custom_frame(true);
    vw.set_video_dialog_loading(false);
    vw.set_video_dialog_has_playlist_context(true);
    vw.set_video_dialog_playlist_mode(true);
    vw.set_video_dialog_extractor("Youtube".into());
    vw.set_video_dialog_url("https://www.youtube.com/watch?v=abc&list=PLtest".into());
    vw.set_video_dialog_playlist_title("Marvel Timeline".into());
    vw.set_video_dialog_playlist_show_thumbnails(true);
    vw.set_video_dialog_playlist_numbered(true);
    vw.set_video_dialog_playlist_use_subfolder(true);
    vw.set_video_dialog_playlist_selected_count(2);
    vw.set_video_dialog_playlist_entries(
        Rc::new(VecModel::from(vec![
            PlaylistVideoItem { index: 1, title: "Complete Marvel Timeline - Part 1".into(), duration: "34:37".into(), selected: false, ..Default::default() },
            PlaylistVideoItem { index: 2, title: "Complete Marvel Timeline - Part 2".into(), duration: "33:22".into(), selected: true, ..Default::default() },
            PlaylistVideoItem { index: 3, title: "Complete Marvel Timeline - Part 3".into(), duration: "34:25".into(), selected: true, ..Default::default() },
        ]))
        .into(),
    );
    vw.show().unwrap();
    win.set_size(PhysicalSize::new(760, 630));
    common::pump_for(100);
    let frame = vw.window().take_snapshot().unwrap();
    let w = frame.width() as usize;
    let h = frame.height() as usize;
    if let Ok(path) = std::env::var("SDM_TEST_SHOT") {
        let mut raw = Vec::with_capacity(w * h * 4);
        for p in frame.as_slice() {
            raw.extend_from_slice(&[p.r, p.g, p.b, p.a]);
        }
        image::save_buffer(&path, &raw, w as u32, h as u32, image::ColorType::Rgba8).unwrap();
    }
    // With a compact header (~80px), row 2's checked blue checkbox sits well above y=420
    // (when the header card stretched 50/50, row 2 was pushed below y=450).
    let row2_checkbox_above_420 = (320..420.min(h)).any(|y| {
        (24..72.min(w)).any(|x| {
            let p = frame.as_slice()[y * w + x];
            p.b > p.r.saturating_add(50) && p.b > 180
        })
    });
    assert!(row2_checkbox_above_420, "expected row 2 checkbox above y=420 (header card stretched?)");
}
