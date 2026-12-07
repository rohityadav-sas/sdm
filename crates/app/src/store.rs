//! Settings and download history as small JSON files in the data directory.
//! Only the UI thread reads or writes them.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

fn default_bg_indicator() -> i32 {
    3
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Settings {
    pub download_folder: String,
    pub connections: i32,
    pub max_active: i32,
    pub speed_limit: i32,
    /// 0 = follow the system, 1 = light, 2 = dark
    pub theme: i32,
    pub clipboard: bool,
    pub notifications: bool,
    /// Keep downloading after the window is closed.
    pub keep_running: bool,
    /// Background top bar / tray indicator: 0 = Off, 1 = %, 2 = Speed, 3 = % + Speed
    #[serde(default = "default_bg_indicator")]
    pub bg_indicator: i32,
    /// Last window size in logical pixels (0 = default).
    pub window_width: i32,
    pub window_height: i32,
    /// 0 = best, 1 = 1080p, 2 = 720p, 3 = 480p, 4 = audio only
    #[serde(default)]
    pub video_quality: i32,
    /// `yt-dlp` cookie source: `""` (none), a browser key (`chrome`, `firefox`, …),
    /// or `file:<path>` pointing at a Netscape `cookies.txt` file.
    #[serde(default)]
    pub video_cookies: String,
    /// True once the first-install prompt to set up `yt-dlp`, `ffmpeg`, and `deno` has been shown/handled.
    #[serde(default)]
    pub tools_prompted: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            download_folder: dirs::download_dir().unwrap_or_else(|| PathBuf::from(".")).to_string_lossy().into_owned(),
            connections: 16,
            max_active: 4,
            speed_limit: 0,
            theme: 0,
            clipboard: true,
            notifications: true,
            keep_running: true,
            bg_indicator: 3,
            window_width: 0,
            window_height: 0,
            video_quality: 0,
            video_cookies: String::new(),
            tools_prompted: false,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Saved {
    pub id: i32,
    pub url: String,
    pub name: String,
    pub dir: String,
    pub path: Option<String>,
    pub total: u64,
    pub done: u64,
    pub complete: bool,
    pub connections: i32,
    pub finished: Option<u64>,
    /// Cookies / referer captured by the browser extension (needed to resume).
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub video_quality: Option<i32>,
    #[serde(default)]
    pub video_format: Option<String>,
    #[serde(default)]
    pub video_prefs: Option<crate::ytdlp::VideoPrefs>,
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".tmp");
    PathBuf::from(s)
}

/// Create `dir` (and set `0700` on Unix so cookies and the IPC socket stay private).
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

/// Write via a temporary file + rename, so a crash never leaves half a file.
/// `private` files are readable by the user only (Unix).
pub fn write_atomic(path: &Path, bytes: &[u8], private: bool) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        create_private_dir(dir)?;
    }
    let tmp = tmp_path(path);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let _ = private;
    let mut f = opts.open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(tmp, path)
}

/// A file that no longer parses is renamed to `*.json.bad`, so the next save
/// doesn't destroy it.
fn read<T: for<'a> Deserialize<'a>>(path: &Path) -> Option<T> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes)
        .inspect_err(|_| {
            let _ = std::fs::rename(path, path.with_extension("json.bad"));
        })
        .ok()
}

pub fn load_settings(dir: &Path) -> Settings {
    read(&dir.join("settings.json")).unwrap_or_default()
}

pub fn save_settings(dir: &Path, s: &Settings) {
    let _ = write_atomic(&dir.join("settings.json"), &serde_json::to_vec_pretty(s).expect("serializable"), false);
}

pub fn load_history(dir: &Path) -> Vec<Saved> {
    read(&dir.join("downloads.json")).unwrap_or_default()
}

pub fn save_history(dir: &Path, items: &[Saved]) {
    // May contain session cookies: readable by the user only.
    let _ = write_atomic(&dir.join("downloads.json"), &serde_json::to_vec(items).expect("serializable"), true);
}
