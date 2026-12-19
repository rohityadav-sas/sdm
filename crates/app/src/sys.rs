//! Small OS integrations: open files/folders, reveal files in the file manager,
//! and desktop notifications.
use std::path::{Path, PathBuf};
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

#[cfg(any(target_os = "linux", test))]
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

#[cfg(test)]
mod tests {
    use super::*;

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
