//! Check the rendered row across a one-physical-pixel resize.
use sdm_app::{DownloadItem, FileKind, GroupedSection, MainWindow, Status, Theme};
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
}
