//! Desktop integration: registers SDM as the browsers' native-messaging host,
//! unpacks the bundled browser extension, and (on Linux) installs the
//! launcher entry and icons. `sdm --install` / `--uninstall` run all of it.

use serde_json::json;
use std::io;
use std::path::{Path, PathBuf};

pub const HOST_NAME: &str = "com.sdm.host";
/// Fixed ID of the Chromium extension (derived from the key in its manifest).
pub const CHROMIUM_EXTENSION_ID: &str = env!("SDM_EXTENSION_ID");
pub const FIREFOX_EXTENSION_ID: &str = "sdm@local.sdm";

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Chromium,
    Firefox,
}

#[derive(Clone, Debug)]
pub struct Browser {
    pub name: &'static str,
    pub kind: Kind,
    /// The browser's profile root: if it exists, the browser has been used here.
    pub detect: PathBuf,
    /// Where its native-messaging manifests live.
    pub manifests: PathBuf,
}

#[cfg(target_os = "linux")]
pub fn browsers() -> Vec<Browser> {
    let home = dirs::home_dir().unwrap_or_default();
    let cfg = dirs::config_dir().unwrap_or_else(|| home.join(".config"));
    let chromium = |name, sub: &str| {
        let detect = cfg.join(sub);
        Browser { name, kind: Kind::Chromium, manifests: detect.join("NativeMessagingHosts"), detect }
    };
    vec![
        chromium("Google Chrome", "google-chrome"),
        chromium("Chromium", "chromium"),
        chromium("Brave", "BraveSoftware/Brave-Browser"),
        chromium("Microsoft Edge", "microsoft-edge"),
        chromium("Vivaldi", "vivaldi"),
        chromium("Opera", "opera"),
        Browser { name: "Firefox", kind: Kind::Firefox, detect: home.join(".mozilla"), manifests: home.join(".mozilla/native-messaging-hosts") },
    ]
}

#[cfg(target_os = "macos")]
pub fn browsers() -> Vec<Browser> {
    let base = dirs::home_dir().unwrap_or_default().join("Library/Application Support");
    let b = |name, sub: &str, kind| {
        let detect = base.join(sub);
        Browser { name, kind, manifests: detect.join("NativeMessagingHosts"), detect }
    };
    vec![
        b("Google Chrome", "Google/Chrome", Kind::Chromium),
        b("Chromium", "Chromium", Kind::Chromium),
        b("Brave", "BraveSoftware/Brave-Browser", Kind::Chromium),
        b("Microsoft Edge", "Microsoft Edge", Kind::Chromium),
        b("Vivaldi", "Vivaldi", Kind::Chromium),
        b("Firefox", "Mozilla", Kind::Firefox),
    ]
}

#[cfg(target_os = "windows")]
pub fn browsers() -> Vec<Browser> {
    // Windows registers hosts in the registry; the manifest lives in our data dir.
    let dir = crate::ipc::data_dir();
    let b = |name, kind| Browser { name, kind, detect: dir.clone(), manifests: dir.clone() };
    vec![b("Google Chrome", Kind::Chromium), b("Microsoft Edge", Kind::Chromium), b("Brave", Kind::Chromium), b("Firefox", Kind::Firefox)]
}

fn manifest_file(b: &Browser) -> PathBuf {
    let suffix = match (cfg!(windows), b.kind) {
        (false, _) => "",
        (true, Kind::Chromium) => ".chromium",
        (true, Kind::Firefox) => ".firefox",
    };
    b.manifests.join(format!("{HOST_NAME}{suffix}.json"))
}

pub fn manifest_json(kind: Kind, exe: &Path) -> serde_json::Value {
    let mut m = json!({ "name": HOST_NAME, "description": "SDM download manager", "path": exe, "type": "stdio" });
    match kind {
        Kind::Chromium => m["allowed_origins"] = json!([format!("chrome-extension://{CHROMIUM_EXTENSION_ID}/")]),
        Kind::Firefox => m["allowed_extensions"] = json!([FIREFOX_EXTENSION_ID]),
    }
    m
}

/// Register `exe` (the sdm binary) as native host with every browser found.
/// Returns the names configured.
pub fn install_native_host(exe: &Path) -> io::Result<Vec<String>> {
    let mut done = Vec::new();
    for b in browsers() {
        if cfg!(not(windows)) && !b.detect.exists() {
            continue;
        }
        std::fs::create_dir_all(&b.manifests)?;
        let file = manifest_file(&b);
        std::fs::write(&file, serde_json::to_vec_pretty(&manifest_json(b.kind, exe))?)?;
        #[cfg(windows)]
        register_windows(&b, &file)?;
        done.push(b.name.to_string());
    }
    Ok(done)
}

pub fn uninstall_native_host() -> Vec<String> {
    browsers().into_iter().filter(|b| std::fs::remove_file(manifest_file(b)).is_ok()).map(|b| b.name.to_string()).collect()
}

/// Map a detected browser to `yt-dlp`'s `--cookies-from-browser` identifier.
pub fn ytdlp_browser_key(b: &Browser) -> &'static str {
    match b.name {
        "Google Chrome" => "chrome",
        "Chromium" => "chromium",
        "Brave" => "brave",
        "Microsoft Edge" => "edge",
        "Vivaldi" => "vivaldi",
        "Opera" => "opera",
        "Firefox" => "firefox",
        _ => "chrome",
    }
}

/// Browsers detected on this machine as `(display_name, yt-dlp browser key)`.
pub fn cookie_browsers() -> Vec<(&'static str, &'static str)> {
    browsers()
        .into_iter()
        .filter(|b| cfg!(windows) || b.detect.exists())
        .map(|b| (b.name, ytdlp_browser_key(&b)))
        .collect()
}

/// Is the host registered with at least one installed browser?
pub fn is_installed() -> bool {
    browsers().iter().any(|b| manifest_file(b).exists())
}

#[cfg(windows)]
fn register_windows(b: &Browser, manifest: &Path) -> io::Result<()> {
    let key = match (b.kind, b.name) {
        (Kind::Firefox, _) => format!("HKCU\\Software\\Mozilla\\NativeMessagingHosts\\{HOST_NAME}"),
        (_, "Microsoft Edge") => format!("HKCU\\Software\\Microsoft\\Edge\\NativeMessagingHosts\\{HOST_NAME}"),
        (_, "Brave") => format!("HKCU\\Software\\BraveSoftware\\Brave-Browser\\NativeMessagingHosts\\{HOST_NAME}"),
        _ => format!("HKCU\\Software\\Google\\Chrome\\NativeMessagingHosts\\{HOST_NAME}"),
    };
    let st = std::process::Command::new("reg").args(["add", &key, "/ve", "/t", "REG_SZ", "/d"]).arg(manifest).arg("/f").status()?;
    if st.success() { Ok(()) } else { Err(io::Error::other("reg add failed")) }
}

// ---- bundled extension -------------------------------------------------------

macro_rules! bundled {
    ($($path:literal),* $(,)?) => {
        &[$(($path, include_bytes!(concat!("../../../extension/", $path)) as &[u8])),*]
    };
}

const COMMON_FILES: &[(&str, &[u8])] = bundled!(
    "common.js",
    "background.js",
    "popup.html",
    "popup.js",
    "icons/icon16.png",
    "icons/icon32.png",
    "icons/icon48.png",
    "icons/icon128.png",
);
const MANIFEST_CHROMIUM: &[u8] = include_bytes!("../../../extension/manifest.chromium.json");
const MANIFEST_FIREFOX: &[u8] = include_bytes!("../../../extension/manifest.firefox.json");

fn write_if_changed(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if std::fs::read(path).is_ok_and(|old| old == bytes) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, bytes)
}

/// Write the two ready-to-load extension folders under `base`:
/// `base/chromium` (Chrome, Edge, Brave, ...) and `base/firefox`.
pub fn extract_extension(base: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let out = |sub: &str, manifest: &[u8]| -> io::Result<PathBuf> {
        let dir = base.join(sub);
        for (name, bytes) in COMMON_FILES {
            write_if_changed(&dir.join(name), bytes)?;
        }
        write_if_changed(&dir.join("manifest.json"), manifest)?;
        Ok(dir)
    };
    Ok((out("chromium", MANIFEST_CHROMIUM)?, out("firefox", MANIFEST_FIREFOX)?))
}

// ---- launcher entry (Linux) ----------------------------------------------------

#[cfg(target_os = "linux")]
mod desktop {
    use std::io;
    use std::path::{Path, PathBuf};

    const DESKTOP: &str = include_str!("../../../packaging/sdm.desktop");
    const SVG: &[u8] = include_bytes!("../../../packaging/icons/sdm.svg");
    macro_rules! pngs {
        ($($s:literal),*) => { &[$(($s, include_bytes!(concat!("../../../packaging/icons/sdm-", $s, ".png")) as &[u8])),*] };
    }
    const PNGS: &[(&str, &[u8])] = pngs!("16", "32", "48", "64", "128", "256", "512");

    fn share() -> PathBuf {
        dirs::data_dir().unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".local/share"))
    }

    fn files() -> Vec<PathBuf> {
        let (s, icons) = (share(), share().join("icons/hicolor"));
        let mut v = vec![s.join("applications/sdm.desktop"), icons.join("scalable/apps/sdm.svg")];
        v.extend(PNGS.iter().map(|(n, _)| icons.join(format!("{n}x{n}/apps/sdm.png"))));
        v
    }

    fn refresh() {
        let s = share();
        let _ = std::process::Command::new("update-desktop-database").arg(s.join("applications")).status();
        let _ = std::process::Command::new("gtk-update-icon-cache").args(["-q", "-t"]).arg(s.join("icons/hicolor")).status();
    }

    pub fn install(exe: &Path) -> io::Result<()> {
        let files = files();
        // Absolute Exec so the launcher works even when ~/.local/bin is not on the desktop's PATH.
        let entry: String = DESKTOP
            .lines()
            .map(|l| if l.starts_with("Exec=") { format!("Exec=\"{}\" %U\n", exe.display()) } else { format!("{l}\n") })
            .collect();
        let contents = [entry.as_bytes(), SVG].into_iter().chain(PNGS.iter().map(|(_, b)| *b));
        for (path, bytes) in files.iter().zip(contents) {
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(path, bytes)?;
        }
        refresh();
        Ok(())
    }

    pub fn uninstall() {
        for f in files() {
            let _ = std::fs::remove_file(f);
        }
        refresh();
    }
}

/// Launcher entry + icons (Linux only; other systems have no such thing for a bare binary).
pub fn install_desktop(exe: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    desktop::install(exe)?;
    let _ = exe;
    Ok(())
}

pub fn uninstall_desktop() {
    #[cfg(target_os = "linux")]
    desktop::uninstall();
}
