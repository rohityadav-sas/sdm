//! Small OS integrations: open files/folders, reveal files in the file manager,
//! and desktop notifications.
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::process::{Command, Stdio};
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(target_os = "linux")]
static INJECTED_VBLANK_MODE: AtomicBool = AtomicBool::new(false);
#[cfg(target_os = "linux")]
static INJECTED_NVIDIA_VBLANK: AtomicBool = AtomicBool::new(false);

/// Disable blocking GLX swap-interval waits for SDM's own Linux X11/XWayland
/// process without overriding user-supplied values. Must be called once on the
/// main thread before any worker threads or OpenGL contexts are created.
#[cfg(target_os = "linux")]
pub fn disable_x11_blocking_vblank() {
    if std::env::var_os("vblank_mode").is_none() {
        // SAFETY: invoked during single-threaded startup before threads/GL init.
        unsafe { std::env::set_var("vblank_mode", "0") };
        INJECTED_VBLANK_MODE.store(true, Ordering::Relaxed);
    }
    if std::env::var_os("__GL_SYNC_TO_VBLANK").is_none() {
        // SAFETY: invoked during single-threaded startup before threads/GL init.
        unsafe { std::env::set_var("__GL_SYNC_TO_VBLANK", "0") };
        INJECTED_NVIDIA_VBLANK.store(true, Ordering::Relaxed);
    }
}

/// Start a helper program without waiting for it, but reap it once it exits
/// (otherwise every call would leave a zombie process behind).
fn spawn(mut c: Command) {
    #[cfg(target_os = "linux")]
    {
        if INJECTED_VBLANK_MODE.load(Ordering::Relaxed) {
            c.env_remove("vblank_mode");
        }
        if INJECTED_NVIDIA_VBLANK.load(Ordering::Relaxed) {
            c.env_remove("__GL_SYNC_TO_VBLANK");
        }
    }
    c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Ok(mut child) = c.spawn() {
        std::thread::spawn(move || child.wait());
    }
}

pub fn open(path: &Path) {
    let program = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut c = Command::new(program);
    c.arg(path);
    spawn(c);
}

#[cfg(any(target_os = "linux", all(test, unix)))]
fn file_uri(path: &Path) -> Option<String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let url = engine::Url::from_file_path(&abs).ok()?;
    // Percent-encode single quotes so the URI is always safe inside GVariant `['...']`.
    Some(url.as_str().replace('\'', "%27"))
}

#[cfg(any(windows, test))]
fn windows_select_arg(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let clean = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    };
    format!("/select,\"{}\"", clean.replace('"', ""))
}

/// Open the OS file manager with `path` selected/highlighted. Falls back to
/// opening the parent folder if revealing isn't supported or `path` is missing.
pub fn reveal_in_folder(path: &Path) {
    if !path.exists() {
        if let Some(dir) = path.parent().filter(|d| d.exists()) {
            open(dir);
        }
        return;
    }

    #[cfg(target_os = "linux")]
    {
        let target: PathBuf = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let fallback_dir = path.parent().map(Path::to_path_buf);
        let uri = file_uri(&target);
        std::thread::spawn(move || {
            let shown = uri.as_deref().is_some_and(|u| {
                // Standard freedesktop.org D-Bus API supported by Nautilus, Dolphin, Thunar, Nemo, Caja, etc.
                let gvariant = format!("['{u}']");
                let ok_gdbus = Command::new("gdbus")
                    .args([
                        "call",
                        "--session",
                        "--dest",
                        "org.freedesktop.FileManager1",
                        "--object-path",
                        "/org/freedesktop/FileManager1",
                        "--method",
                        "org.freedesktop.FileManager1.ShowItems",
                        &gvariant,
                        "",
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                if ok_gdbus {
                    return true;
                }
                Command::new("busctl")
                    .args([
                        "--user",
                        "call",
                        "org.freedesktop.FileManager1",
                        "/org/freedesktop/FileManager1",
                        "org.freedesktop.FileManager1",
                        "ShowItems",
                        "ass",
                        "1",
                        u,
                        "",
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
            });
            if !shown
                && let Some(dir) = fallback_dir.filter(|d| d.exists())
            {
                open(&dir);
            }
        });
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let mut c = Command::new("explorer");
        c.raw_arg(windows_select_arg(&target));
        spawn(c);
    }

    #[cfg(target_os = "macos")]
    {
        let mut c = Command::new("open");
        c.arg("-R").arg(path);
        spawn(c);
    }

    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        if let Some(dir) = path.parent().filter(|d| d.exists()) {
            open(dir);
        }
    }
}

#[cfg(target_os = "linux")]
fn escape_markup(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

pub fn notify(title: &str, body: &str) {
    #[cfg(target_os = "linux")]
    {
        let mut c = Command::new("notify-send");
        c.args(["--app-name=SDM", "--icon=sdm", "--", &escape_markup(title)]);
        if !body.is_empty() {
            c.arg(escape_markup(body));
        }
        spawn(c);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (title, body);
}

/// Extract the X11 user timestamp from a freedesktop `DESKTOP_STARTUP_ID`
/// value (format `..._TIME<u32>`).
#[cfg(any(target_os = "linux", test))]
pub fn parse_startup_timestamp(startup_id: &str) -> Option<u32> {
    let (_, ts) = startup_id.rsplit_once("_TIME")?;
    ts.parse::<u32>().ok().filter(|&t| t != 0)
}

#[cfg(target_os = "linux")]
fn x11_quote_startup_value(s: &str, out: &mut Vec<u8>) {
    out.push(b'"');
    for &b in s.as_bytes() {
        if b == b'"' || b == b'\\' {
            out.push(b'\\');
        }
        out.push(b);
    }
    out.push(b'"');
}

/// Update `_NET_STARTUP_ID` and `_NET_WM_USER_TIME` on an existing X11 window
/// before remapping it, and broadcast freedesktop startup-notification `remove`
/// so GNOME Shell / Mutter immediately clears any busy loading cursor and lets
/// the remapped window take focus above other apps.
#[cfg(target_os = "linux")]
pub fn x11_prepare_present(xwindow: u32, startup_id: Option<&str>) {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{
        AtomEnum, ClientMessageEvent, ConnectionExt, CreateWindowAux, EventMask, PropMode, WindowClass,
    };

    let Some(id) = startup_id.filter(|s| !s.is_empty() && !s.as_bytes().contains(&0)) else { return };
    let Ok((conn, screen_num)) = x11rb::connect(None) else { return };
    let Some(screen) = conn.setup().roots.get(screen_num) else { return };
    let root = screen.root;

    let atom = |name: &[u8]| -> Option<u32> { conn.intern_atom(false, name).ok()?.reply().ok().map(|r| r.atom) };
    if let (Some(startup_atom), Some(utf8_atom)) = (atom(b"_NET_STARTUP_ID"), atom(b"UTF8_STRING")) {
        let _ = conn.change_property(PropMode::REPLACE, xwindow, startup_atom, utf8_atom, 8, id.len() as u32, id.as_bytes());
    }
    if let (Some(ts), Some(user_time_atom)) = (parse_startup_timestamp(id), atom(b"_NET_WM_USER_TIME")) {
        let _ = conn.change_property(
            PropMode::REPLACE,
            xwindow,
            user_time_atom,
            AtomEnum::CARDINAL,
            32,
            1,
            &ts.to_ne_bytes(),
        );
    }
    // Broadcast `remove: ID="..."` via _NET_STARTUP_INFO_BEGIN/_NET_STARTUP_INFO so
    // desktop environments clear the startup spinner immediately even if the window
    // was already mapped or remapped from background mode.
    if let (Some(begin_atom), Some(cont_atom)) = (atom(b"_NET_STARTUP_INFO_BEGIN"), atom(b"_NET_STARTUP_INFO"))
        && let Ok(msg_win) = conn.generate_id()
    {
        let aux = CreateWindowAux::new()
            .override_redirect(1)
            .event_mask(EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE);
        if conn
            .create_window(
                screen.root_depth,
                msg_win,
                root,
                -100,
                -100,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                screen.root_visual,
                &aux,
            )
            .is_ok()
        {
            let mut payload = Vec::with_capacity(16 + id.len());
            payload.extend_from_slice(b"remove: ID=");
            x11_quote_startup_value(id, &mut payload);
            payload.push(0);
            let mut msg_type = begin_atom;
            for chunk in payload.chunks(20) {
                let mut data = [0u8; 20];
                data[..chunk.len()].copy_from_slice(chunk);
                let ev = ClientMessageEvent::new(8, msg_win, msg_type, data);
                let _ = conn.send_event(false, root, EventMask::PROPERTY_CHANGE, ev);
                msg_type = cont_atom;
            }
            let _ = conn.destroy_window(msg_win);
        }
    }
    let _ = conn.flush();
}

/// Send `_NET_ACTIVE_WINDOW` directly on X11 with the launch timestamp (if any),
/// bypassing winit's `Visibility::YesWait` guard that drops `focus_window()` right
/// after `set_visible(true)` and satisfying Mutter's focus-stealing checks.
#[cfg(target_os = "linux")]
pub fn x11_activate_window(xwindow: u32, startup_id: Option<&str>) {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ClientMessageEvent, ConnectionExt, EventMask};

    let Ok((conn, screen_num)) = x11rb::connect(None) else { return };
    let Some(screen) = conn.setup().roots.get(screen_num) else { return };
    let root = screen.root;
    let Ok(Ok(active_atom)) = conn.intern_atom(false, b"_NET_ACTIVE_WINDOW").map(|c| c.reply()) else { return };
    let ts = startup_id.and_then(parse_startup_timestamp).unwrap_or(0);
    // source_indication = 2 (pager / launcher handoff) ensures Mutter raises and focuses
    // the remapped window instead of burying it behind Chrome.
    let ev = ClientMessageEvent::new(32, xwindow, active_atom.atom, [2u32, ts, 0, 0, 0]);
    let _ = conn.send_event(false, root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, ev);
    let _ = conn.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_freedesktop_startup_timestamps() {
        assert_eq!(parse_startup_timestamp("gnome-shell/SDM/3239-12-Rohit_TIME98765432"), Some(98765432));
        assert_eq!(parse_startup_timestamp("launcher_TIME0"), None);
        assert_eq!(parse_startup_timestamp("plain-token-no-time"), None);
    }

    #[test]
    fn file_uri_encodes_special_chars_and_quotes() {
        #[cfg(unix)]
        {
            let uri = file_uri(Path::new("/tmp/it's a #1, test — 100%.mkv")).unwrap();
            assert!(uri.starts_with("file:///tmp/"));
            assert!(!uri.contains('\''), "single quote must be percent-encoded for GVariant: {uri}");
            assert!(!uri.contains(' '), "spaces must be percent-encoded: {uri}");
            assert!(uri.contains("%27"));
            assert!(uri.contains("%23"));
            assert!(uri.contains("%25"));
        }
    }

    #[test]
    fn windows_select_arg_strips_verbatim_prefix() {
        assert_eq!(
            windows_select_arg(Path::new(r"\\?\C:\Users\rohit\Downloads\my file.apk")),
            r#"/select,"C:\Users\rohit\Downloads\my file.apk""#
        );
        assert_eq!(
            windows_select_arg(Path::new(r"\\?\UNC\server\share\clip.mkv")),
            r#"/select,"\\server\share\clip.mkv""#
        );
    }
}
