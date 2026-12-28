//! Settings and download history as small JSON files in the data directory.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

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
    /// Save new non-playlist downloads into category subfolders (`Videos/`, `Audio/`, `Compressed/`, ...).
    #[serde(default)]
    pub auto_subfolders: bool,
    /// Group `All Downloads` into collapsible category sections (legacy setting; superseded by `group_mode`).
    #[serde(default = "default_true")]
    pub group_by_type: bool,
    /// Grouping mode: `0` = None, `1` = Type (`All Downloads`), `2` = Date (all pages).
    #[serde(default)]
    pub group_mode: Option<i32>,
}

fn default_true() -> bool {
    true
}

impl Settings {
    pub fn effective_group_mode(&self) -> i32 {
        match self.group_mode {
            Some(m) => m.clamp(0, 2),
            None => if self.group_by_type { 1 } else { 0 },
        }
    }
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
            window_width: 0,
            window_height: 0,
            video_quality: 0,
            video_cookies: String::new(),
            tools_prompted: false,
            auto_subfolders: false,
            group_by_type: true,
            group_mode: Some(1),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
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
    #[serde(default)]
    pub duration: Option<String>,
    #[serde(default)]
    pub quality: Option<String>,
    /// Exact temporary track paths owned by this unfinished video download
    /// (`None` = legacy record without stored ownership; `Some(vec![])` = explicitly
    /// empty ownership list that must never fall back to legacy directory scans).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temp_tracks: Option<Vec<String>>,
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

/// Result of loading a persisted JSON file from disk, distinguishing a clean load
/// from a missing file vs. an unreadable or corrupted file (which is renamed to `*.json.bad`).
pub enum LoadOutcome<T> {
    Loaded(T),
    Missing,
    Failed,
}

fn read_outcome<T: for<'a> Deserialize<'a>>(path: &Path) -> LoadOutcome<T> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return LoadOutcome::Missing,
        Err(_) => return LoadOutcome::Failed,
    };
    match serde_json::from_slice(&bytes) {
        Ok(v) => LoadOutcome::Loaded(v),
        Err(_) => {
            let _ = std::fs::rename(path, path.with_extension("json.bad"));
            LoadOutcome::Failed
        }
    }
}

/// A file that no longer parses is renamed to `*.json.bad`, so the next save
/// doesn't destroy it.
fn read<T: for<'a> Deserialize<'a>>(path: &Path) -> Option<T> {
    match read_outcome(path) {
        LoadOutcome::Loaded(v) => Some(v),
        LoadOutcome::Missing | LoadOutcome::Failed => None,
    }
}

pub fn try_load_settings(dir: &Path) -> Option<Settings> {
    read(&dir.join("settings.json"))
}

pub fn load_settings(dir: &Path) -> Settings {
    try_load_settings(dir).unwrap_or_default()
}

pub fn save_settings(dir: &Path, s: &Settings) -> std::io::Result<()> {
    write_atomic(&dir.join("settings.json"), &serde_json::to_vec_pretty(s).expect("serializable"), false)
}

pub fn load_history_outcome(dir: &Path) -> LoadOutcome<Vec<Saved>> {
    read_outcome(&dir.join("downloads.json"))
}

pub fn try_load_history(dir: &Path) -> Option<Vec<Saved>> {
    read(&dir.join("downloads.json"))
}

pub fn load_history(dir: &Path) -> Vec<Saved> {
    try_load_history(dir).unwrap_or_default()
}

pub fn save_history(dir: &Path, items: &[Saved]) -> std::io::Result<()> {
    // May contain session cookies: readable by the user only.
    write_atomic(&dir.join("downloads.json"), &serde_json::to_vec(items).expect("serializable"), true)
}
