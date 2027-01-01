//! Headless screenshot tool: runs the real app (engine + local server) with the
//! software renderer and writes PNGs.  Usage: shot <outdir>
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use slint::{ComponentHandle, ModelRc, PhysicalSize, Rgb8Pixel, VecModel};
use std::rc::Rc;
use std::time::{Duration, Instant};
use testkit::{Cfg, serve};
use sdm_app::store::{save_history, Saved};
use sdm_app::{App, Config, MainWindow, Theme, VideoAudioItem, VideoQualityOption, VideoSubtitleItem};

thread_local! { static START: Instant = Instant::now(); }

struct P(Rc<MinimalSoftwareWindow>);
impl Platform for P {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
    fn duration_since_start(&self) -> Duration {
        START.with(|s| s.elapsed())
    }
}

fn advance(ms: u64) {
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn save(win: &MinimalSoftwareWindow, w: u32, h: u32, path: &str) {
    let mut buf = vec![Rgb8Pixel { r: 0x77, g: 0x77, b: 0x77 }; (w * h) as usize];
    win.request_redraw();
    win.draw_if_needed(|r| {
        r.render(&mut buf, w as usize);
    });
    let mut bytes = Vec::with_capacity(buf.len() * 3);
    for p in &buf {
        bytes.extend_from_slice(&[p.r, p.g, p.b]);
    }
    let f = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let mut enc = png::Encoder::new(f, w, h);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().unwrap().write_image_data(&bytes).unwrap();
}

fn saved(id: i32, name: &str, total_mb: u64, done_mb: u64, complete: bool, ago: u64) -> Saved {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    Saved {
        id, url: format!("https://downloads.example.com/{name}"), name: name.into(), dir: "/tmp".into(),
        path: Some(format!("/tmp/{name}")), total: total_mb << 20, done: done_mb << 20, complete,
        connections: 8, finished: complete.then(|| now - ago), headers: Vec::new(), video_quality: None, video_format: None, video_prefs: None, duration: None, quality: None, temp_tracks: Vec::new(),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cws = args.iter().any(|a| a == "--cws");
    let out = args.iter().find(|a| !a.starts_with('-')).cloned().unwrap_or_else(|| "/tmp/shots".into());
    std::fs::create_dir_all(&out).unwrap();
    let (w, h) = if cws { (1280u32, 800u32) } else { (1040u32, 720u32) };
    let win = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(P(win.clone()))).unwrap();
    win.set_size(PhysicalSize::new(w, h));

    let data = std::env::temp_dir().join(format!("sdm-shot-data-{}", std::process::id()));
    let dl = std::env::temp_dir().join(format!("sdm-shot-dl-{}", std::process::id()));
    std::fs::create_dir_all(&dl).unwrap();
    save_history(&data, &[
        saved(3, "Ambient Focus Mix 2026.flac", 312, 168, false, 0),
        saved(2, "design-assets-pack.zip", 86, 86, true, 240),
        saved(1, "Annual Report 2025.pdf", 14, 14, true, 3700),
    ])
    .unwrap();

    let ui = MainWindow::new().unwrap();
    let app = App::install(&ui, Config { data_dir: data.clone(), ipc: false }).unwrap();
    ui.set_download_folder(dl.to_string_lossy().into_owned().into());
    ui.show().unwrap();

    let big = serve(Cfg { bps: 8_000_000, ..Cfg::new(3_000_000_000) });
    let mid = serve(Cfg { bps: 1_800_000, ..Cfg::new(1_480_000_000) });
    ui.set_max_active(2);
    ui.set_default_conns(8);
    app.add_url(&format!("{}/Blender-Demo-Render-4K.mp4", big.base));
    ui.set_default_conns(16);
    if !cws {
        app.add_url("http://127.0.0.1:9/wallpaper-aurora-4k.png");
    }
    app.add_url(&format!("{}/ubuntu-24.04.3-desktop-amd64.iso", big.base));
    ui.set_default_conns(4);
    if !cws {
        app.add_url(&format!("{}/conference-keynote-2026.mkv", mid.base));
    }
    advance(2500);
    ui.global::<Theme>().set_mode(1);
    advance(400);

    if cws {
        save(&win, w, h, &format!("{out}/screenshot-1-downloads-light.png"));

        ui.global::<Theme>().set_mode(2);
        advance(400);
        save(&win, w, h, &format!("{out}/screenshot-2-downloads-dark.png"));

        ui.global::<Theme>().set_mode(1);
        ui.set_video_dialog_open(true);
        ui.set_video_dialog_loading(false);
        ui.set_video_dialog_url("https://www.youtube.com/watch?v=aqz-KE-bpKQ".into());
        ui.set_video_dialog_title("Big Buck Bunny 60fps 4K — Official Blender Open Movie".into());
        ui.set_video_dialog_extractor("YouTube".into());
        ui.set_video_dialog_duration("10:34".into());
        ui.set_video_dialog_qualities(ModelRc::new(VecModel::from(vec![
            VideoQualityOption { label: "2160p (4K)".into(), detail: "MP4 · 60fps".into(), size: "1.42 GB".into() },
            VideoQualityOption { label: "1440p (2K)".into(), detail: "MP4 · 60fps".into(), size: "742.50 MB".into() },
            VideoQualityOption { label: "1080p Full HD".into(), detail: "MP4 · 60fps".into(), size: "386.10 MB".into() },
            VideoQualityOption { label: "720p HD".into(), detail: "MP4 · 30fps".into(), size: "174.80 MB".into() },
            VideoQualityOption { label: "Audio only".into(), detail: "M4A · Best audio".into(), size: "14.90 MB".into() },
        ])));
        ui.set_video_dialog_selected_quality(2);
        ui.set_video_dialog_audios(ModelRc::new(VecModel::from(vec![
            VideoAudioItem { lang: "en".into(), name: "English (Original)".into(), detail: "AAC · 5.1".into(), size: "24.10 MB".into(), is_default: true, selected: true },
            VideoAudioItem { lang: "es".into(), name: "Spanish".into(), detail: "AAC · Stereo".into(), size: "14.20 MB".into(), is_default: false, selected: false },
            VideoAudioItem { lang: "fr".into(), name: "French".into(), detail: "AAC · Stereo".into(), size: "14.10 MB".into(), is_default: false, selected: false },
        ])));
        ui.set_video_dialog_show_audio(true);
        ui.set_video_dialog_audio_selected_count(1);
        ui.set_video_dialog_subtitles(ModelRc::new(VecModel::from(vec![
            VideoSubtitleItem { lang: "en".into(), name: "English".into(), exts: "VTT".into(), selected: true },
            VideoSubtitleItem { lang: "es".into(), name: "Spanish".into(), exts: "VTT".into(), selected: false },
            VideoSubtitleItem { lang: "fr".into(), name: "French".into(), exts: "VTT".into(), selected: false },
        ])));
        ui.set_video_dialog_show_subtitles(true);
        ui.set_video_dialog_subtitle_selected_count(1);
        ui.set_video_dialog_tab(0);
        advance(400);
        save(&win, w, h, &format!("{out}/screenshot-3-video-options.png"));

        ui.set_video_dialog_open(false);
        ui.set_page(5);
        advance(400);
        save(&win, w, h, &format!("{out}/screenshot-4-browser-extension.png"));

        println!("saved CWS 1280x800 screenshots to {out}");
        drop(app);
        let _ = std::fs::remove_dir_all(&dl);
        let _ = std::fs::remove_dir_all(&data);
        return;
    }

    save(&win, w, h, &format!("{out}/1-light.png"));

    ui.global::<Theme>().set_mode(2);
    advance(400);
    save(&win, w, h, &format!("{out}/2-dark.png"));

    ui.set_dialog_open(true);
    ui.set_dialog_url("https://example.com/files/dataset-v3.tar.gz".into());
    advance(400);
    save(&win, w, h, &format!("{out}/3-dialog-dark.png"));
    ui.set_dialog_open(false);
    advance(300);

    ui.global::<Theme>().set_mode(1);
    ui.set_page(4);
    win.set_size(PhysicalSize::new(w, 960));
    advance(500);
    save(&win, w, 960, &format!("{out}/4-preferences-light.png"));
    ui.set_page(5);
    advance(300);
    save(&win, w, 960, &format!("{out}/5-extension-light.png"));
    win.set_size(PhysicalSize::new(w, h));
    ui.set_page(2);
    advance(300);
    save(&win, w, h, &format!("{out}/6-completed-light.png"));
    ui.set_page(1);
    ui.global::<Theme>().set_mode(2);
    advance(300);
    save(&win, w, h, &format!("{out}/7-active-dark.png"));
    println!("saved to {out}");
    drop(app);
    let _ = std::fs::remove_dir_all(&dl);
    let _ = std::fs::remove_dir_all(&data);
}
