#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use sdm_app::ipc::{self, Message, Request, Source};
use sdm_app::{App, Config, MainWindow, format, host, install, update};
use slint::ComponentHandle;
#[cfg(target_os = "linux")]
use slint::winit_030::{CustomApplicationHandler, EventResult, winit};
use std::time::{Duration, Instant};

#[cfg(windows)]
fn attach_parent_console_if_cli() {
    unsafe extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
    }
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(windows)]
fn show_windows_error(msg: &str) {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBoxW(hwnd: *mut core::ffi::c_void, text: *const u16, caption: *const u16, flags: u32) -> i32;
    }
    const MB_OK: u32 = 0x0000_0000;
    const MB_ICONERROR: u32 = 0x0000_0010;
    let text: Vec<u16> = msg.encode_utf16().chain(core::iter::once(0)).collect();
    let title: Vec<u16> = "SDM".encode_utf16().chain(core::iter::once(0)).collect();
    unsafe {
        let _ = MessageBoxW(core::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR);
    }
}

const HELP: &str = "SDM - Smart Download Manager

Usage:
  sdm [URL]          Open SDM (and start downloading URL)

Options:
  --install          Add SDM to the app menu and register it with your browsers
  -U, --update       Update SDM and managed video tools to the latest releases
  -V, --version      Print the version
  -h, --help         Print this help";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Started by a browser for the extension: relay messages, no UI.
    if host::is_host_invocation(&args) {
        return host::run();
    }
    if matches!(
        args.first().map(String::as_str),
        Some("-h" | "--help" | "-V" | "-v" | "--version" | "-U" | "--update" | "--install")
    ) {
        #[cfg(windows)]
        attach_parent_console_if_cli();
    }
    match args.first().map(String::as_str) {
        Some("-h" | "--help") => println!("{HELP}"),
        Some("-V" | "-v" | "--version") => println!("sdm {}", ipc::VERSION),
        Some("-U" | "--update") => {
            if let Err(e) = update::run_cli() {
                eprintln!("Update failed: {e:#}");
                std::process::exit(1);
            }
        }
        Some("--install") => std::process::exit(install_cli()),
        // Invoked silently by Windows Settings -> Apps / Control Panel.
        Some("--uninstall") => uninstall_cli(),
        _ => {
            let background = args.iter().any(|a| a == "--background");
            if let Err(e) = run_gui(args.into_iter().find(|a| format::is_http_link(a)), background) {
                let msg = format!("SDM failed to start: {e}");
                eprintln!("{msg}");
                #[cfg(windows)]
                if !background {
                    show_windows_error(&msg);
                }
                std::process::exit(1);
            }
        }
    }
}

fn install_cli() -> i32 {
    let Ok(exe) = std::env::current_exe() else { return 1 };
    if let Err(e) = install::install_desktop(&exe) {
        eprintln!("Could not add SDM to the app menu: {e}");
        return 1;
    }
    if let Err(e) = install::install_native_host(&exe) {
        eprintln!("Warning: browser integration setup failed: {e}");
    }
    // The extension is compiled into this binary, so writing it here keeps the
    // unpacked copy in sync with the app that was just installed.
    let dir = ipc::data_dir().join("extension");
    if let Err(e) = install::extract_extension(&dir) {
        eprintln!("Could not write the extension files: {e}");
        return 1;
    }
    println!("sdm installed.");
    if !sdm_app::tools::all_tools_ready() {
        println!("Run `sdm` to finish setting up yt-dlp, ffmpeg, and deno.");
    }
    0
}

fn uninstall_cli() {
    let dir = ipc::data_dir();
    if ipc::is_running(&dir) {
        let _ = ipc::send(&dir, &Message::new(Request::Quit, Some(Source::Cli)), Duration::from_secs(2));
        let deadline = Instant::now() + Duration::from_secs(2);
        while ipc::is_running(&dir) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let _ = update::exe();
    install::uninstall_completely(&dir, update::exe().ok());
}

/// Hand the request to the running instance. Retries for a while when another
/// instance holds the lock but is still starting up.
fn forward(msg: &Message, patience: Duration) -> bool {
    let (dir, end) = (ipc::data_dir(), Instant::now() + patience);
    loop {
        if ipc::send(&dir, msg, Duration::from_secs(5)).is_ok_and(|r| r.ok) {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Follow winit's Wayland-first selection. Users who need XWayland's
/// browser-window activation can opt back in with SDM_NATIVE_WAYLAND=0.
#[cfg(target_os = "linux")]
fn use_x11() -> bool {
    let present = |key: &str| std::env::var_os(key).is_some_and(|v| !v.is_empty());
    present("DISPLAY")
        && (std::env::var("SDM_NATIVE_WAYLAND").as_deref() == Ok("0")
            || !(present("WAYLAND_DISPLAY") || present("WAYLAND_SOCKET")))
}

/// Wayland takes pointer focus during interactive moves and resizes and can
/// consume the button release. Slint's winit backend ignores CursorLeft while
/// pressed, leaving the window grip or header in control of later mouse moves.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct WaylandPointer {
    pressed: Option<winit::window::WindowId>,
}

#[cfg(target_os = "linux")]
impl CustomApplicationHandler for WaylandPointer {
    fn window_event(
        &mut self,
        _: &winit::event_loop::ActiveEventLoop,
        id: winit::window::WindowId,
        _: Option<&winit::window::Window>,
        window: Option<&slint::Window>,
        event: &winit::event::WindowEvent,
    ) -> EventResult {
        use winit::event::{ElementState, MouseButton, WindowEvent};
        match event {
            WindowEvent::MouseInput { state, button: MouseButton::Left, .. } => {
                self.pressed = (*state == ElementState::Pressed).then_some(id);
            }
            WindowEvent::CursorLeft { .. } if self.pressed == Some(id) => {
                // Cancel the grab without synthesizing a click. Keep mirroring
                // winit's pressed state until it receives a real release.
                if let Some(window) = window {
                    window.dispatch_event(slint::platform::WindowEvent::PointerExited);
                }
            }
            WindowEvent::Destroyed if self.pressed == Some(id) => self.pressed = None,
            _ => {}
        }
        EventResult::Propagate
    }
}

#[cfg(target_os = "linux")]
fn configure_x11(selector: slint::BackendSelector) -> slint::BackendSelector {
    use slint::winit_030::winit::{event_loop::EventLoop, platform::x11::EventLoopBuilderExtX11};
    // Under XWayland (e.g., GNOME Mutter), Mesa's DRI3 glXSwapBuffers with
    // swap interval 1 synchronously blocks the single-threaded Slint event loop
    // in xcb_wait_for_special_event whenever an occluded or minimized window
    // (such as MainWindow behind Chrome during an active download) repaints,
    // freezing VideoDialogWindow at 0-1 FPS or a black frame. Slint's
    // TimerBasedFrameThrottle already paces X11 redraws to the monitor refresh
    // rate and the Wayland compositor composites XWayland buffers at vblank.
    sdm_app::sys::disable_x11_blocking_vblank();
    // Chosen on the event loop, not by editing the environment, so programs SDM
    // opens still see the Wayland session.
    let mut event_loop = EventLoop::with_user_event();
    event_loop.with_x11();
    selector
        .with_winit_event_loop_builder(event_loop)
        .with_winit_custom_application_handler(sdm_app::x11_sync::X11ResizeSync::new())
}

fn run_gui(url: Option<String>, background: bool) -> Result<(), Box<dyn std::error::Error>> {
    update::exe()?; // remember the path before any self-update replaces the file

    let req = match url.clone() {
        Some(url) => Request::Add { url, headers: Default::default(), filename: None, intercept: false, verified: false, open_dialog: false, media: false, subtitles: Vec::new(), thumbnail: None },
        None => Request::Show,
    };
    #[cfg(target_os = "linux")]
    let msg = {
        let mut m = Message::new(req, Some(Source::Cli));
        m.startup_id = std::env::var("DESKTOP_STARTUP_ID")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| std::env::var("XDG_ACTIVATION_TOKEN").ok().filter(|s| !s.is_empty()));
        m
    };
    #[cfg(not(target_os = "linux"))]
    let msg = Message::new(req, Some(Source::Cli));
    // Already running? Hand the link (or a "bring to front") over and quit.
    if forward(&msg, Duration::ZERO) {
        return Ok(());
    }

    let selector = slint::BackendSelector::new();
    #[cfg(windows)]
    let selector = if std::env::var_os("SDM_SYSTEM_TITLEBAR").is_none()
        && std::env::var_os("SLINT_BACKEND").is_none_or(|backend| backend.is_empty())
    {
        // The Windows OpenGL renderer can draw the custom frame offset from
        // Slint's pointer targets. The software renderer keeps them aligned.
        selector.renderer_name("software".into())
    } else {
        selector
    };
    #[cfg(target_os = "linux")]
    let x11 = use_x11();
    #[cfg(target_os = "linux")]
    let selector = {
        let token = std::env::var("XDG_ACTIVATION_TOKEN").or_else(|_| std::env::var("DESKTOP_STARTUP_ID")).ok();
        let selector = selector.with_winit_window_attributes_hook(move |attrs| match &token {
            Some(t) => {
                use slint::winit_030::winit::platform::startup_notify::WindowAttributesExtStartupNotify;
                attrs.with_activation_token(slint::winit_030::winit::window::ActivationToken::from_raw(t.clone()))
            }
            None => attrs,
        });
        if x11 {
            configure_x11(selector)
        } else {
            selector.with_winit_custom_application_handler(WaylandPointer::default())
        }
    };
    selector.select()?;
    let _ = slint::set_xdg_app_id("sdm");

    let ui = MainWindow::new()?;
    #[cfg(target_os = "linux")]
    if x11 {
        sdm_app::x11_sync::install_pre_map_sync(&ui);
    }
    let app = match App::install(&ui, Config::from_system()) {
        Ok(app) => app,
        // Another instance won the race to start: give it our request instead.
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            return if forward(&msg, Duration::from_secs(10)) { Ok(()) } else { Err(e.into()) };
        }
        Err(e) => return Err(e.into()),
    };
    if let Some(u) = url {
        app.add_url(&u);
    }
    if background {
        app.set_background(true);
    } else {
        ui.show()?;
        app.center_main_window(&ui);
    }
    #[cfg(target_os = "linux")]
    slint::winit_030::winit::platform::startup_notify::reset_activation_token_env();
    // Keeps running while the window is hidden so downloads can continue in the background.
    slint::run_event_loop_until_quit()?;
    let restart = app.restart_requested();
    drop(app); // releases the single-instance lock before the new copy starts
    if restart {
        let mut cmd = std::process::Command::new(update::exe()?);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        cmd.spawn()?;
    }
    Ok(())
}
