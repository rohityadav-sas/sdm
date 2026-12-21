//! Desktop integration: registers SDM as the browsers' native-messaging host,
//! unpacks the bundled browser extension, and (on Linux) installs the
//! launcher entry and icons. `sdm --install` / `--uninstall` run all of it.

use serde_json::json;
use std::io;
use std::path::{Path, PathBuf};

pub const HOST_NAME: &str = "com.sdm.host";
/// Fixed ID(s) of the Chromium extension (unpacked local ID + published Chrome Web Store ID).
pub const CHROMIUM_EXTENSION_ID: &str = env!("SDM_EXTENSION_ID");
pub const CHROME_WEB_STORE_ID: &str = "lfadnbjagnoinfeampaijibgbapeddbh";
pub const CHROME_WEB_STORE_URL: &str = "https://chromewebstore.google.com/detail/lfadnbjagnoinfeampaijibgbapeddbh";

#[derive(Clone, Debug)]
pub struct Browser {
    pub name: &'static str,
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
        Browser { name, manifests: detect.join("NativeMessagingHosts"), detect }
    };
    vec![
        chromium("Google Chrome", "google-chrome"),
        chromium("Chromium", "chromium"),
        chromium("Brave", "BraveSoftware/Brave-Browser"),
        chromium("Brave Origin", "BraveSoftware/Brave-Origin"),
        chromium("Microsoft Edge", "microsoft-edge"),
        chromium("Vivaldi", "vivaldi"),
        chromium("Opera", "opera"),
    ]
}

#[cfg(target_os = "windows")]
pub fn browsers() -> Vec<Browser> {
    // Windows registers hosts in the registry; the manifest lives in our data dir.
    let dir = crate::ipc::data_dir();
    let b = |name| Browser { name, detect: dir.clone(), manifests: dir.clone() };
    vec![b("Google Chrome"), b("Microsoft Edge"), b("Brave")]
}

fn manifest_file(b: &Browser) -> PathBuf {
    let suffix = if cfg!(windows) { ".chromium" } else { "" };
    b.manifests.join(format!("{HOST_NAME}{suffix}.json"))
}

pub fn manifest_json(exe: &Path) -> serde_json::Value {
    let origins: Vec<String> = CHROMIUM_EXTENSION_ID
        .split([',', '\n', '\r', ' ', '\t'])
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| format!("chrome-extension://{id}/"))
        .collect();
    json!({
        "name": HOST_NAME,
        "description": "SDM download manager",
        "path": exe,
        "type": "stdio",
        "allowed_origins": origins,
    })
}

/// Register `exe` (the sdm binary) as native host with every Chromium browser found.
/// Returns the names configured.
pub fn install_native_host(exe: &Path) -> io::Result<Vec<String>> {
    let mut done = Vec::new();
    for b in browsers() {
        if cfg!(not(windows)) && !b.detect.exists() {
            continue;
        }
        std::fs::create_dir_all(&b.manifests)?;
        let file = manifest_file(&b);
        std::fs::write(&file, serde_json::to_vec_pretty(&manifest_json(exe))?)?;
        #[cfg(windows)]
        register_windows(&b, &file)?;
        done.push(b.name.to_string());
    }
    #[cfg(windows)]
    let _ = register_windows_uninstall(exe);
    Ok(done)
}

pub fn uninstall_native_host() -> Vec<String> {
    let removed: Vec<String> = browsers()
        .into_iter()
        .filter(|b| {
            let file_ok = std::fs::remove_file(manifest_file(b)).is_ok();
            #[cfg(windows)]
            let reg_ok = unregister_windows(b);
            #[cfg(not(windows))]
            let reg_ok = false;
            file_ok || reg_ok
        })
        .map(|b| b.name.to_string())
        .collect();
    #[cfg(windows)]
    unregister_windows_uninstall();
    removed
}

/// Map a detected browser to `yt-dlp`'s `--cookies-from-browser` identifier.
pub fn ytdlp_browser_key(b: &Browser) -> &'static str {
    match b.name {
        "Google Chrome" => "chrome",
        "Chromium" => "chromium",
        "Brave" | "Brave Origin" => "brave",
        "Microsoft Edge" => "edge",
        "Vivaldi" => "vivaldi",
        "Opera" => "opera",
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
fn windows_host_reg_key(b: &Browser) -> String {
    match b.name {
        "Microsoft Edge" => format!("HKCU\\Software\\Microsoft\\Edge\\NativeMessagingHosts\\{HOST_NAME}"),
        "Brave" => format!("HKCU\\Software\\BraveSoftware\\Brave-Browser\\NativeMessagingHosts\\{HOST_NAME}"),
        _ => format!("HKCU\\Software\\Google\\Chrome\\NativeMessagingHosts\\{HOST_NAME}"),
    }
}

#[cfg(windows)]
const WIN_UNINSTALL_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\SDM";

#[cfg(windows)]
fn no_window(cmd: &mut std::process::Command) -> &mut std::process::Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW)
}

#[cfg(windows)]
fn reg_add(key: &str, name: Option<&str>, kind: &str, val: &str) -> io::Result<()> {
    let mut cmd = std::process::Command::new("reg");
    no_window(&mut cmd).args(["add", key]);
    match name {
        Some(n) => {
            cmd.args(["/v", n]);
        }
        None => {
            cmd.arg("/ve");
        }
    }
    let st = cmd.args(["/t", kind, "/d", val, "/f"]).status()?;
    if st.success() { Ok(()) } else { Err(io::Error::other("reg add failed")) }
}

#[cfg(windows)]
fn reg_delete(key: &str) -> bool {
    let mut cmd = std::process::Command::new("reg");
    no_window(&mut cmd).args(["delete", key, "/f"]).status().is_ok_and(|s| s.success())
}

#[cfg(windows)]
fn register_windows(b: &Browser, manifest: &Path) -> io::Result<()> {
    reg_add(&windows_host_reg_key(b), None, "REG_SZ", &manifest.to_string_lossy())
}

#[cfg(windows)]
fn unregister_windows(b: &Browser) -> bool {
    reg_delete(&windows_host_reg_key(b))
}

#[cfg(windows)]
fn register_windows_uninstall(exe: &Path) -> io::Result<()> {
    let exe_str = exe.to_string_lossy();
    let dir_str = exe.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    reg_add(WIN_UNINSTALL_KEY, Some("DisplayName"), "REG_SZ", "Smart Download Manager")?;
    reg_add(WIN_UNINSTALL_KEY, Some("DisplayVersion"), "REG_SZ", crate::ipc::VERSION)?;
    reg_add(WIN_UNINSTALL_KEY, Some("Publisher"), "REG_SZ", "SDM")?;
    reg_add(WIN_UNINSTALL_KEY, Some("DisplayIcon"), "REG_SZ", &format!("{exe_str},0"))?;
    reg_add(WIN_UNINSTALL_KEY, Some("InstallLocation"), "REG_SZ", &dir_str)?;
    reg_add(WIN_UNINSTALL_KEY, Some("UninstallString"), "REG_SZ", &format!("\"{exe_str}\" --uninstall"))?;
    reg_add(WIN_UNINSTALL_KEY, Some("NoModify"), "REG_DWORD", "1")?;
    reg_add(WIN_UNINSTALL_KEY, Some("NoRepair"), "REG_DWORD", "1")?;
    Ok(())
}

#[cfg(windows)]
fn unregister_windows_uninstall() {
    let _ = reg_delete(WIN_UNINSTALL_KEY);
}

#[cfg(windows)]
fn remove_from_user_path(dir: &Path) {
    let target = dir.to_string_lossy().into_owned();
    let script = format!(
        "$d = '{}'; $p = [Environment]::GetEnvironmentVariable('Path', 'User'); \
         if ($p) {{ $n = (($p -split ';') | Where-Object {{ $_ -and $_ -ne $d }}) -join ';'; \
         [Environment]::SetEnvironmentVariable('Path', $n, 'User') }}",
        target.replace('\'', "''")
    );
    let mut cmd = std::process::Command::new("powershell");
    let _ = no_window(&mut cmd)
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .status();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UninstallOutcome {
    Removed,
    NeedsSystemPackageRemoval,
}

pub(crate) fn is_dev_target_exe(exe: &Path) -> bool {
    let mut prev = None;
    for comp in exe.components() {
        let s = comp.as_os_str().to_string_lossy();
        if prev == Some("target") && (s == "debug" || s == "release") {
            return true;
        }
        prev = Some(if s == "target" { "target" } else { "" });
    }
    false
}

fn is_packaging_lib_layout(exe: &Path) -> Option<(PathBuf, PathBuf)> {
    let lib_sdm = exe.parent()?;
    if lib_sdm.file_name()?.to_str()? != "sdm" {
        return None;
    }
    let lib_dir = lib_sdm.parent()?;
    if lib_dir.file_name()?.to_str()? != "lib" {
        return None;
    }
    let prefix = lib_dir.parent()?;
    Some((prefix.join("bin").join("sdm"), lib_sdm.to_path_buf()))
}

fn remove_installed_exe(exe: &Path, self_delete: bool) -> UninstallOutcome {
    if is_dev_target_exe(exe) {
        return UninstallOutcome::Removed;
    }

    if let Some((bin_link, lib_sdm)) = is_packaging_lib_layout(exe) {
        if std::fs::symlink_metadata(&bin_link).is_ok_and(|m| m.file_type().is_symlink())
            && let Err(e) = std::fs::remove_file(&bin_link)
            && e.kind() == io::ErrorKind::PermissionDenied
        {
            return UninstallOutcome::NeedsSystemPackageRemoval;
        }
        let res = if self_delete {
            self_replace::self_delete_outside_path(&lib_sdm)
        } else {
            std::fs::remove_file(exe)
        };
        if let Err(e) = res {
            return if e.kind() == io::ErrorKind::PermissionDenied {
                UninstallOutcome::NeedsSystemPackageRemoval
            } else {
                UninstallOutcome::Removed
            };
        }
        let _ = std::fs::remove_dir_all(&lib_sdm);
        return UninstallOutcome::Removed;
    }

    #[cfg(windows)]
    if let Some(dir) = exe.parent()
        && dir.file_name().and_then(|s| s.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("sdm"))
    {
        remove_from_user_path(dir);
        let res = if self_delete {
            self_replace::self_delete_outside_path(dir)
        } else {
            std::fs::remove_file(exe)
        };
        if res.is_ok() {
            let _ = std::fs::remove_dir_all(dir);
        }
        return UninstallOutcome::Removed;
    }

    let res = if self_delete {
        self_replace::self_delete_at(exe)
    } else {
        std::fs::remove_file(exe)
    };
    if let Err(e) = res
        && e.kind() == io::ErrorKind::PermissionDenied
    {
        return UninstallOutcome::NeedsSystemPackageRemoval;
    }
    UninstallOutcome::Removed
}

/// Remove every SDM component: desktop integration, browser native hosts (and Windows ARP entry),
/// the entire data/config directory (`settings.json`, `downloads.json`, `tools/`, `extension/`),
/// and the installed binary. Downloaded user files in Downloads are left untouched.
pub fn uninstall_completely(data_dir: &Path, exe: Option<&Path>) -> UninstallOutcome {
    uninstall_desktop();
    uninstall_native_host();
    let _ = std::fs::remove_dir_all(data_dir);
    match exe {
        Some(p) => remove_installed_exe(p, true),
        None => UninstallOutcome::Removed,
    }
}

// ---- bundled extension -------------------------------------------------------

macro_rules! bundled {
    ($($path:literal),* $(,)?) => {
        &[$(($path, include_bytes!(concat!("../../../extension/", $path)) as &[u8])),*]
    };
}

const COMMON_FILES: &[(&str, &[u8])] = bundled!(
    "common.js",
    "content.js",
    "hook.js",
    "background.js",
    "popup.html",
    "popup.js",
    "icons/icon16.png",
    "icons/icon32.png",
    "icons/icon48.png",
    "icons/icon128.png",
);
const MANIFEST_CHROMIUM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/manifest.chromium.json"));

fn write_if_changed(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if std::fs::read(path).is_ok_and(|old| old == bytes) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, bytes)
}

/// Write the Chromium extension folder under `base/chromium` (and remove any stale legacy `firefox/` dir).
pub fn extract_extension(base: &Path) -> io::Result<PathBuf> {
    let _ = std::fs::remove_dir_all(base.join("firefox"));
    let dir = base.join("chromium");
    for (name, bytes) in COMMON_FILES {
        write_if_changed(&dir.join(name), bytes)?;
    }
    write_if_changed(&dir.join("manifest.json"), MANIFEST_CHROMIUM)?;
    Ok(dir)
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

    pub(super) fn render_entry(exe: &Path) -> String {
        // Absolute Exec so the launcher works even when ~/.local/bin is not on the desktop's PATH.
        DESKTOP
            .lines()
            .map(|l| if l.starts_with("Exec=") { format!("Exec=\"{}\" %U\n", exe.display()) } else { format!("{l}\n") })
            .collect()
    }

    pub fn install(exe: &Path) -> io::Result<()> {
        let files = files();
        let entry = render_entry(exe);
        let contents = [entry.as_bytes(), SVG].into_iter().chain(PNGS.iter().map(|(_, b)| *b));
        for (path, bytes) in files.iter().zip(contents) {
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(path, bytes)?;
        }
        refresh();
        Ok(())
    }

    /// Quietly update an already-installed user `sdm.desktop` when bundled metadata changes
    /// (for example switching `StartupNotify=false` after an upgrade).
    pub fn sync_if_installed(exe: &Path) {
        let desktop_file = share().join("applications/sdm.desktop");
        let Ok(cur) = std::fs::read_to_string(&desktop_file) else { return };
        let wanted = render_entry(exe);
        if cur != wanted && std::fs::write(&desktop_file, wanted).is_ok() {
            let apps_dir = share().join("applications");
            let _ = std::process::Command::new("update-desktop-database")
                .arg(apps_dir)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }

    pub fn uninstall() {
        for f in files() {
            let _ = std::fs::remove_file(f);
        }
        refresh();
    }
}

#[cfg(target_os = "linux")]
fn remove_ext_from_gsettings_list(cur: &str, uuid: &str) -> Option<String> {
    let trimmed = cur.trim();
    if !trimmed.contains(uuid) {
        return None;
    }
    let inner = trimmed.strip_prefix('[')?.strip_suffix(']')?;
    let kept: Vec<&str> = inner
        .split(',')
        .map(str::trim)
        .filter(|entry| {
            let unquoted = entry.trim_matches(|c| c == '\'' || c == '"');
            !entry.is_empty() && unquoted != uuid
        })
        .collect();
    Some(format!("[{}]", kept.join(", ")))
}

#[cfg(target_os = "linux")]
fn remove_ext_gsettings_key(key: &str, uuid: &str) {
    use std::process::Stdio;
    let Ok(out) = std::process::Command::new("gsettings")
        .args(["get", "org.gnome.shell", key])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let cur = String::from_utf8_lossy(&out.stdout);
    if let Some(updated) = remove_ext_from_gsettings_list(&cur, uuid) {
        let _ = std::process::Command::new("gsettings")
            .args(["set", "org.gnome.shell", key, &updated])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Remove any previously installed GNOME Shell top-bar indicator extension and status file.
#[cfg(target_os = "linux")]
pub fn cleanup_legacy_gnome_extension() {
    use std::process::Stdio;
    const UUID: &str = "sdm-indicator@rohityadav-sas";
    let _ = std::process::Command::new("gnome-extensions")
        .args(["disable", UUID])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = std::process::Command::new("gnome-extensions")
        .args(["uninstall", UUID])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if let Some(dir) = dirs::data_local_dir().map(|d| d.join("gnome-shell/extensions").join(UUID)) {
        let _ = std::fs::remove_dir_all(dir);
    }
    remove_ext_gsettings_key("enabled-extensions", UUID);
    remove_ext_gsettings_key("disabled-extensions", UUID);
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        let _ = std::fs::remove_file(PathBuf::from(dir).join("sdm-status.json"));
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
    let _ = std::fs::remove_file(format!("/tmp/sdm-status-{user}.json"));
}

#[cfg(windows)]
mod desktop {
    use super::{reg_add, reg_delete};
    use std::io;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};

    const APP_PATHS_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\App Paths\sdm.exe";
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn shortcut_path() -> Option<PathBuf> {
        dirs::data_dir().map(|d| d.join(r"Microsoft\Windows\Start Menu\Programs\SDM.lnk"))
    }

    fn ps_quote(p: &Path) -> String {
        p.to_string_lossy().replace('\'', "''")
    }

    pub fn install(exe: &Path) -> io::Result<()> {
        let lnk = shortcut_path().ok_or_else(|| io::Error::other("Start Menu folder unavailable"))?;
        if let Some(parent) = lnk.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let dir = exe.parent().unwrap_or_else(|| Path::new(""));
        let script = format!(
            "$ws = New-Object -ComObject WScript.Shell; \
             $s = $ws.CreateShortcut('{}'); \
             $s.TargetPath = '{}'; \
             $s.WorkingDirectory = '{}'; \
             $s.IconLocation = '{},0'; \
             $s.Description = 'Smart Download Manager'; \
             $s.Save()",
            ps_quote(&lnk),
            ps_quote(exe),
            ps_quote(dir),
            ps_quote(exe),
        );
        let st = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .status()?;
        if !st.success() {
            return Err(io::Error::other("could not create Start Menu shortcut"));
        }
        let exe_str = exe.to_string_lossy();
        let dir_str = dir.to_string_lossy();
        let _ = reg_add(APP_PATHS_KEY, None, "REG_SZ", &exe_str);
        let _ = reg_add(APP_PATHS_KEY, Some("Path"), "REG_SZ", &dir_str);
        let _ = std::process::Command::new("ie4uinit.exe")
            .arg("-show")
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        Ok(())
    }

    pub fn uninstall() {
        if let Some(lnk) = shortcut_path() {
            let _ = std::fs::remove_file(lnk);
        }
        let _ = reg_delete(APP_PATHS_KEY);
    }
}

/// Launcher entry + icons (desktop file/icons on Linux, Start Menu shortcut on Windows).
pub fn install_desktop(exe: &Path) -> io::Result<()> {
    #[cfg(any(target_os = "linux", windows))]
    desktop::install(exe)?;
    #[cfg(target_os = "linux")]
    cleanup_legacy_gnome_extension();
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = exe;
    Ok(())
}

pub fn uninstall_desktop() {
    #[cfg(any(target_os = "linux", windows))]
    desktop::uninstall();
    #[cfg(target_os = "linux")]
    cleanup_legacy_gnome_extension();
}

/// Update an already-installed Linux `.desktop` entry if it differs from the bundled template.
pub fn sync_desktop_if_installed(exe: &Path) {
    #[cfg(target_os = "linux")]
    if !is_dev_target_exe(exe) {
        desktop::sync_if_installed(exe);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = exe;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uninstall_wipes_data_and_lib_layout() {
        let root = std::env::temp_dir().join(format!("sdm-uninstall-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("config");
        let bin_dir = root.join("prefix/bin");
        let lib_sdm = root.join("prefix/lib/sdm");
        std::fs::create_dir_all(data.join("tools")).unwrap();
        std::fs::create_dir_all(data.join("extension/chromium")).unwrap();
        std::fs::write(data.join("settings.json"), b"{}").unwrap();
        std::fs::write(data.join("downloads.json"), b"[]").unwrap();
        std::fs::write(data.join("tools/yt-dlp"), b"bin").unwrap();
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&lib_sdm).unwrap();
        let exe = lib_sdm.join("sdm");
        std::fs::write(&exe, b"sdm-bin").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&exe, bin_dir.join("sdm")).unwrap();

        assert!(is_dev_target_exe(Path::new("/home/u/sdm/target/release/sdm")));
        assert!(!is_dev_target_exe(&exe));
        assert_eq!(remove_installed_exe(&exe, false), UninstallOutcome::Removed);
        assert!(!exe.exists());
        assert!(!lib_sdm.exists());
        #[cfg(unix)]
        assert!(!bin_dir.join("sdm").exists());

        std::fs::remove_dir_all(&data).unwrap();
        assert!(!data.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bundled_extension_manifests_use_workspace_version() {
        let root = std::env::temp_dir().join(format!("sdm-ext-ver-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cr = extract_extension(&root).unwrap();
        let needle = format!("\"version\": \"{}\"", env!("CARGO_PKG_VERSION"));
        assert!(std::fs::read_to_string(cr.join("manifest.json")).unwrap().contains(&needle));
        assert!(cr.join("content.js").exists());
        let host = manifest_json(Path::new("/usr/bin/sdm"));
        let origins = host["allowed_origins"].as_array().unwrap();
        assert!(origins.iter().any(|v| v.as_str().unwrap().contains(CHROME_WEB_STORE_ID)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn removes_legacy_gnome_extension_from_gsettings_list() {
        const UUID: &str = "sdm-indicator@rohityadav-sas";
        assert_eq!(remove_ext_from_gsettings_list("['other@ext', 'third@ext']", UUID), None);
        assert_eq!(
            remove_ext_from_gsettings_list("['sdm-indicator@rohityadav-sas']", UUID).as_deref(),
            Some("[]")
        );
        assert_eq!(
            remove_ext_from_gsettings_list("['a@b', 'sdm-indicator@rohityadav-sas', 'c@d']", UUID).as_deref(),
            Some("['a@b', 'c@d']")
        );
        assert_eq!(
            remove_ext_from_gsettings_list("['sdm-indicator@rohityadav-sas', 'c@d']", UUID).as_deref(),
            Some("['c@d']")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_desktop_entry_disables_startup_notify() {
        let entry = desktop::render_entry(Path::new("/home/u/.local/lib/sdm/sdm"));
        assert!(entry.contains("StartupNotify=false"), "expected StartupNotify=false in:\n{entry}");
        assert!(!entry.contains("StartupNotify=true"));
        assert!(entry.contains("Exec=\"/home/u/.local/lib/sdm/sdm\" %U"));
    }
}
