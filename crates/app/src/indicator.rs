//! Background top-bar / system-tray progress indicator across desktop OSes.
//!
//! * **Linux GNOME**: writes `$XDG_RUNTIME_DIR/sdm-status.json` (read by our bundled
//!   GNOME Shell extension `sdm-indicator@rohityadav-sas` placed to the right of Date & Time),
//!   and falls back to D-Bus `org.kde.StatusNotifierItem` (`zbus`) if the GNOME extension isn't active.
//! * **Other Linux DEs** (KDE Plasma, XFCE, Cinnamon, Waybar, Hyprland, ...): D-Bus `StatusNotifierItem`.
//! * **macOS**: native `NSStatusBar` menu bar item via AppKit FFI.
//! * **Windows**: native `Shell_NotifyIconW` notification area icon via Win32 FFI.

use std::sync::Arc;
use std::time::Instant;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BgProgress {
    pub active_count: usize,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub speed_bps: f64,
}

fn fmt_compact_speed(bps: f64) -> Option<String> {
    if !bps.is_finite() || bps < 1.0 {
        return None;
    }
    const UNITS: [&str; 4] = ["B/s", "KB/s", "MB/s", "GB/s"];
    let mut v = bps;
    let mut idx = 0;
    while v >= 1024.0 && idx + 1 < UNITS.len() {
        v /= 1024.0;
        idx += 1;
    }
    Some(if idx == 0 {
        format!("{} B/s", v as u64)
    } else {
        format!("{v:.1} {}", UNITS[idx])
    })
}

/// Format combined progress text for the top-bar indicator:
/// `mode`: 0 = Off, 1 = %, 2 = Speed, 3 = % + Speed.
pub fn format_indicator(mode: i32, p: &BgProgress) -> Option<String> {
    if mode == 0 || p.active_count == 0 {
        return None;
    }
    let pct_val = (p.total_bytes > 0).then(|| ((p.done_bytes.min(p.total_bytes) as u128 * 100) / p.total_bytes as u128).min(100) as u8);
    let pct_str = pct_val.map_or_else(|| "…".to_string(), |v| format!("{v}%"));
    let speed_str = fmt_compact_speed(p.speed_bps);

    match mode {
        1 => Some(pct_str),
        2 => Some(speed_str.unwrap_or_else(|| "0 B/s".into())),
        3 => Some(match speed_str {
            Some(sp) => format!("{pct_str} · {sp}"),
            None => pct_str,
        }),
        _ => None,
    }
}

pub struct BgIndicator {
    enabled: bool,
    on_activate: Arc<dyn Fn() + Send + Sync>,
    last_text: Option<String>,
    last_update: Instant,
    backend: platform::Backend,
}

impl BgIndicator {
    pub fn new(enabled: bool, on_activate: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            enabled,
            on_activate,
            last_text: None,
            last_update: Instant::now() - std::time::Duration::from_secs(10),
            backend: platform::Backend::new(),
        }
    }

    pub fn update(&mut self, mode: i32, progress: &BgProgress) {
        if !self.enabled {
            return;
        }
        let next = format_indicator(mode, progress);
        if next.is_none() {
            self.hide();
            return;
        }
        let text = next.unwrap();
        if self.last_text.as_deref() == Some(text.as_str()) {
            return;
        }
        // Throttle rapid sub-second redraws unless transitioning from hidden -> visible.
        if self.last_text.is_some() && self.last_update.elapsed() < std::time::Duration::from_millis(350) {
            return;
        }
        self.last_text = Some(text.clone());
        self.last_update = Instant::now();
        self.backend.show(&text, progress, &self.on_activate);
    }

    pub fn hide(&mut self) {
        if self.last_text.take().is_some() {
            self.backend.hide();
        }
    }
}

impl Drop for BgIndicator {
    fn drop(&mut self) {
        self.hide();
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
pub use platform::{
    gnome_extension_bundle, gnome_extension_dir, install_gnome_extension, is_gnome_session, status_file_path,
    uninstall_gnome_extension,
};

#[cfg(not(all(unix, not(target_os = "macos"))))]
pub fn install_gnome_extension() -> std::io::Result<()> {
    Ok(())
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
pub fn uninstall_gnome_extension() {}

#[cfg(all(unix, not(target_os = "macos")))]
mod platform {
    use super::BgProgress;
    use std::io::{self, Write};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Once, mpsc};
    use std::time::Duration;
    use zbus::interface;
    use zbus::zvariant::ObjectPath;

    pub const GNOME_EXT_UUID: &str = "sdm-indicator@rohityadav-sas";

    pub const GNOME_METADATA_JSON: &str = r#"{
  "uuid": "sdm-indicator@rohityadav-sas",
  "name": "SDM Download Indicator",
  "description": "Shows background download progress and speed in the GNOME top bar.",
  "shell-version": ["45", "46", "47", "48", "49", "50", "51", "52"],
  "version": 1
}
"#;

    pub const GNOME_EXTENSION_JS: &str = r#"import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import St from 'gi://St';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PanelMenu from 'resource:///org/gnome/shell/ui/panelMenu.js';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

export default class SdmIndicatorExtension extends Extension {
    enable() {
        const runtime = GLib.get_user_runtime_dir();
        this._statusPath = runtime
            ? GLib.build_filenamev([runtime, 'sdm-status.json'])
            : GLib.build_filenamev(['/tmp', `sdm-status-${GLib.getenv('USER') || 'user'}.json`]);
        this._exe = 'sdm';
        this._pid = 0;
        this._watchdogId = 0;

        this._btn = new PanelMenu.Button(0.0, 'SDM', true);
        this._btn.visible = false;

        const box = new St.BoxLayout({
            style_class: 'panel-status-menu-box',
            y_align: Clutter.ActorAlign.CENTER,
        });
        this._icon = new St.Icon({
            icon_name: 'folder-download-symbolic',
            style_class: 'system-status-icon',
        });
        this._label = new St.Label({
            text: '',
            y_align: Clutter.ActorAlign.CENTER,
            style: 'margin-left: 4px; font-variant-numeric: tabular-nums;',
        });
        box.add_child(this._icon);
        box.add_child(this._label);
        this._btn.add_child(box);

        this._pressId = this._btn.connect('button-press-event', () => {
            this._openSdm();
            return Clutter.EVENT_STOP;
        });
        this._touchId = this._btn.connect('touch-event', (_actor, event) => {
            if (event.type() === Clutter.EventType.TOUCH_END)
                this._openSdm();
            return Clutter.EVENT_PROPAGATE;
        });

        // Position 1 inside centerBox places SDM immediately to the right of Date & Time.
        Main.panel.addToStatusArea('sdm-indicator', this._btn, 1, 'center');

        this._file = Gio.File.new_for_path(this._statusPath);
        this._monitor = this._file.monitor_file(Gio.FileMonitorFlags.NONE, null);
        this._monitorId = this._monitor.connect('changed', () => this._sync());
        this._sync();
    }

    _openSdm() {
        try {
            GLib.spawn_async(null, [this._exe || 'sdm'], null, GLib.SpawnFlags.SEARCH_PATH, null);
        } catch (_e) {
            try {
                GLib.spawn_async(null, ['sdm'], null, GLib.SpawnFlags.SEARCH_PATH, null);
            } catch (_e2) {}
        }
    }

    _stopWatchdog() {
        if (this._watchdogId) {
            GLib.source_remove(this._watchdogId);
            this._watchdogId = 0;
        }
    }

    _startWatchdog() {
        if (this._watchdogId || !this._pid)
            return;
        this._watchdogId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 5, () => {
            if (!this._btn || !this._btn.visible || !this._pid) {
                this._watchdogId = 0;
                return GLib.SOURCE_REMOVE;
            }
            const alive = Gio.File.new_for_path(`/proc/${this._pid}`).query_exists(null);
            if (!alive) {
                this._btn.visible = false;
                this._pid = 0;
                this._watchdogId = 0;
                return GLib.SOURCE_REMOVE;
            }
            return GLib.SOURCE_CONTINUE;
        });
    }

    _sync() {
        if (!this._btn)
            return;
        try {
            const [ok, bytes] = GLib.file_get_contents(this._statusPath);
            if (!ok) {
                this._btn.visible = false;
                this._pid = 0;
                this._stopWatchdog();
                return;
            }
            const data = JSON.parse(new TextDecoder().decode(bytes));
            if (data && data.active && data.text) {
                this._label.text = String(data.text);
                this._exe = data.exe || 'sdm';
                this._pid = Number(data.pid || 0);
                this._btn.visible = true;
                this._startWatchdog();
            } else {
                this._btn.visible = false;
                this._pid = 0;
                this._stopWatchdog();
            }
        } catch (_e) {
            this._btn.visible = false;
            this._pid = 0;
            this._stopWatchdog();
        }
    }

    disable() {
        this._stopWatchdog();
        if (this._monitor && this._monitorId)
            this._monitor.disconnect(this._monitorId);
        if (this._monitor)
            this._monitor.cancel();
        if (this._btn && this._pressId)
            this._btn.disconnect(this._pressId);
        if (this._btn && this._touchId)
            this._btn.disconnect(this._touchId);
        if (this._btn)
            this._btn.destroy();
        this._monitor = null;
        this._file = null;
        this._btn = null;
        this._icon = null;
        this._label = null;
    }
}
"#;

    pub fn is_gnome_session() -> bool {
        std::env::var("XDG_CURRENT_DESKTOP")
            .or_else(|_| std::env::var("XDG_SESSION_DESKTOP"))
            .is_ok_and(|d| d.to_ascii_lowercase().contains("gnome"))
    }

    pub fn status_file_path() -> PathBuf {
        if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
            && !dir.is_empty()
        {
            return PathBuf::from(dir).join("sdm-status.json");
        }
        let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
        PathBuf::from(format!("/tmp/sdm-status-{user}.json"))
    }

    pub fn gnome_extension_dir() -> Option<PathBuf> {
        Some(dirs::data_local_dir()?.join("gnome-shell/extensions").join(GNOME_EXT_UUID))
    }

    pub fn gnome_extension_bundle() -> io::Result<Vec<u8>> {
        let mut cursor = io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut cursor);
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            zw.start_file("metadata.json", opts).map_err(io::Error::other)?;
            zw.write_all(GNOME_METADATA_JSON.as_bytes())?;
            zw.start_file("extension.js", opts).map_err(io::Error::other)?;
            zw.write_all(GNOME_EXTENSION_JS.as_bytes())?;
            zw.finish().map_err(io::Error::other)?;
        }
        Ok(cursor.into_inner())
    }

    pub fn install_gnome_extension() -> io::Result<()> {
        let Some(ext_dir) = gnome_extension_dir() else {
            return Ok(());
        };
        let bundle = gnome_extension_bundle()?;
        let mut installed_via_cli = false;
        if let Ok(mut tmp) = tempfile::Builder::new().prefix("sdm-gnome-ext-").suffix(".zip").tempfile() {
            if tmp.write_all(&bundle).is_ok() && tmp.flush().is_ok() {
                if let Ok(st) = Command::new("gnome-extensions")
                    .args(["install", "--force", "--quiet"])
                    .arg(tmp.path())
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    && st.success()
                {
                    installed_via_cli = true;
                }
            }
        }
        if !installed_via_cli {
            std::fs::create_dir_all(&ext_dir)?;
            std::fs::write(ext_dir.join("metadata.json"), GNOME_METADATA_JSON)?;
            std::fs::write(ext_dir.join("extension.js"), GNOME_EXTENSION_JS)?;
        }
        let ok = Command::new("gnome-extensions")
            .args(["enable", GNOME_EXT_UUID])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            enable_gnome_extension_in_gsettings();
        }
        Ok(())
    }

    fn enable_gnome_extension_in_gsettings() {
        let Ok(out) = Command::new("gsettings")
            .args(["get", "org.gnome.shell", "enabled-extensions"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return;
        };
        if !out.status.success() {
            return;
        }
        let cur = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if cur.contains(GNOME_EXT_UUID) {
            return;
        }
        let updated = if cur == "@as []" || cur == "[]" {
            format!("['{GNOME_EXT_UUID}']")
        } else if let Some(prefix) = cur.strip_suffix(']') {
            if prefix.trim().ends_with('[') {
                format!("['{GNOME_EXT_UUID}']")
            } else {
                format!("{prefix}, '{GNOME_EXT_UUID}']")
            }
        } else {
            return;
        };
        let _ = Command::new("gsettings")
            .args(["set", "org.gnome.shell", "enabled-extensions", &updated])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    pub fn uninstall_gnome_extension() {
        let _ = Command::new("gnome-extensions")
            .args(["disable", GNOME_EXT_UUID])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = Command::new("gnome-extensions")
            .args(["uninstall", GNOME_EXT_UUID])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Some(dir) = gnome_extension_dir() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn is_gnome_extension_active() -> bool {
        if !is_gnome_session() {
            return false;
        }
        let Ok(out) = Command::new("gnome-extensions")
            .args(["info", GNOME_EXT_UUID])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        else {
            return false;
        };
        if !out.status.success() {
            return false;
        }
        let txt = String::from_utf8_lossy(&out.stdout);
        txt.lines().any(|l| l.trim().eq_ignore_ascii_case("State: ACTIVE"))
    }

    fn maybe_ensure_gnome_extension() {
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            if !is_gnome_session() {
                return;
            }
            let installed = gnome_extension_dir().is_some_and(|d| d.join("extension.js").exists());
            if !installed {
                std::thread::spawn(|| {
                    let _ = install_gnome_extension();
                });
            } else {
                std::thread::spawn(|| {
                    let _ = Command::new("gnome-extensions")
                        .args(["enable", GNOME_EXT_UUID])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                });
            }
        });
    }

    struct SniState {
        title: String,
        label: String,
        on_activate: Arc<dyn Fn() + Send + Sync>,
    }

    struct StatusNotifierItem {
        state: Arc<std::sync::Mutex<SniState>>,
    }

    #[interface(name = "org.kde.StatusNotifierItem")]
    impl StatusNotifierItem {
        #[zbus(property)]
        fn category(&self) -> &str {
            "ApplicationStatus"
        }

        #[zbus(property)]
        fn id(&self) -> &str {
            "sdm"
        }

        #[zbus(property)]
        fn title(&self) -> String {
            self.state.lock().map_or_else(|_| "SDM".into(), |s| s.title.clone())
        }

        #[zbus(property)]
        fn status(&self) -> &str {
            "Active"
        }

        #[zbus(property)]
        fn icon_name(&self) -> &str {
            "folder-download-symbolic"
        }

        #[zbus(property)]
        fn item_is_menu(&self) -> bool {
            false
        }

        #[zbus(property)]
        fn menu(&self) -> ObjectPath<'static> {
            ObjectPath::from_static_str("/NO_DBUSMENU").unwrap()
        }

        #[zbus(property)]
        fn x_ayatana_label(&self) -> String {
            self.state.lock().map_or_else(|_| String::new(), |s| s.label.clone())
        }

        #[zbus(property)]
        fn x_ayatana_label_guide(&self) -> &str {
            "100% · 99.9 MB/s"
        }

        fn activate(&self, _x: i32, _y: i32) {
            if let Ok(s) = self.state.lock() {
                (s.on_activate)();
            }
        }

        fn secondary_activate(&self, _x: i32, _y: i32) {
            self.activate(0, 0);
        }

        fn context_menu(&self, _x: i32, _y: i32) {
            self.activate(0, 0);
        }

        fn scroll(&self, _delta: i32, _orientation: &str) {}

        #[zbus(signal)]
        async fn new_title(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;

        #[zbus(signal)]
        async fn new_icon(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;

        #[zbus(signal)]
        async fn x_ayatana_new_label(
            emitter: &zbus::object_server::SignalEmitter<'_>,
            label: &str,
            guide: &str,
        ) -> zbus::Result<()>;
    }

    enum TrayCmd {
        Update(String),
        Stop,
    }

    pub struct Backend {
        wrote_status: bool,
        tray_tx: Option<mpsc::Sender<TrayCmd>>,
        gnome_active_cached: Option<bool>,
    }

    impl Backend {
        pub fn new() -> Self {
            Self {
                wrote_status: false,
                tray_tx: None,
                gnome_active_cached: None,
            }
        }

        pub fn write_status_file(text: &str, progress: &BgProgress) {
            let path = status_file_path();
            let exe = crate::update::exe().map_or_else(|_| "sdm".into(), |p| p.to_string_lossy().into_owned());
            let pct = (progress.total_bytes > 0)
                .then(|| ((progress.done_bytes.min(progress.total_bytes) as u128 * 100) / progress.total_bytes as u128).min(100) as u64);
            let payload = serde_json::json!({
                "active": true,
                "pid": std::process::id(),
                "text": text,
                "percent": pct,
                "speed": progress.speed_bps,
                "count": progress.active_count,
                "exe": exe,
            });
            if let Ok(bytes) = serde_json::to_vec(&payload) {
                let _ = crate::store::write_atomic(&path, &bytes, false);
            }
        }

        fn spawn_tray(&mut self, text: &str, on_activate: &Arc<dyn Fn() + Send + Sync>) {
            let (tx, rx) = mpsc::channel::<TrayCmd>();
            let init_text = text.to_string();
            let cb = on_activate.clone();
            let alive = Arc::new(AtomicBool::new(true));
            let alive_bg = alive.clone();
            std::thread::spawn(move || {
                let state = Arc::new(std::sync::Mutex::new(SniState {
                    title: format!("SDM · {init_text}"),
                    label: init_text.clone(),
                    on_activate: cb,
                }));
                let sni = StatusNotifierItem { state: state.clone() };
                let service_name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
                let Ok(conn) = zbus::block_on(async {
                    let conn = zbus::connection::Builder::session()?
                        .serve_at("/StatusNotifierItem", sni)?
                        .build()
                        .await?;
                    let _ = conn.request_name(service_name.as_str()).await;
                    let _ = conn
                        .call_method(
                            Some("org.kde.StatusNotifierWatcher"),
                            "/StatusNotifierWatcher",
                            Some("org.kde.StatusNotifierWatcher"),
                            "RegisterStatusNotifierItem",
                            &(service_name.as_str(),),
                        )
                        .await;
                    Ok::<_, zbus::Error>(conn)
                }) else {
                    alive_bg.store(false, Ordering::Relaxed);
                    return;
                };
                let iface_ref = zbus::block_on(conn.object_server().interface::<_, StatusNotifierItem>("/StatusNotifierItem")).ok();

                loop {
                    match rx.recv_timeout(Duration::from_millis(250)) {
                        Ok(TrayCmd::Update(t)) => {
                            if let Ok(mut s) = state.lock() {
                                s.title = format!("SDM · {t}");
                                s.label = t.clone();
                            }
                            if let Some(ref ir) = iface_ref {
                                let ctxt = ir.signal_emitter();
                                let _ = zbus::block_on(async {
                                    let _ = StatusNotifierItem::new_title(ctxt).await;
                                    let _ = StatusNotifierItem::x_ayatana_new_label(ctxt, &t, "100% · 99.9 MB/s").await;
                                });
                            }
                        }
                        Ok(TrayCmd::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                }
            });
            self.tray_tx = Some(tx);
        }

        pub fn show(&mut self, text: &str, progress: &BgProgress, on_activate: &Arc<dyn Fn() + Send + Sync>) {
            maybe_ensure_gnome_extension();
            Self::write_status_file(text, progress);
            self.wrote_status = true;

            let gnome_active = *self.gnome_active_cached.get_or_insert_with(is_gnome_extension_active);
            if gnome_active {
                if let Some(tx) = self.tray_tx.take() {
                    let _ = tx.send(TrayCmd::Stop);
                }
                return;
            }

            if let Some(ref tx) = self.tray_tx {
                if tx.send(TrayCmd::Update(text.to_string())).is_err() {
                    self.tray_tx = None;
                }
            }
            if self.tray_tx.is_none() {
                self.spawn_tray(text, on_activate);
            }
        }

        pub fn hide(&mut self) {
            if self.wrote_status {
                let _ = std::fs::remove_file(status_file_path());
                self.wrote_status = false;
            }
            if let Some(tx) = self.tray_tx.take() {
                let _ = tx.send(TrayCmd::Stop);
            }
            self.gnome_active_cached = None;
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::BgProgress;
    use std::ffi::{CStr, CString, c_char, c_double, c_void};
    use std::sync::{Arc, Mutex, Once};

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_msgSend();
        fn objc_allocateClassPair(superclass: *mut c_void, name: *const c_char, extra_bytes: usize) -> *mut c_void;
        fn objc_registerClassPair(cls: *mut c_void);
        fn class_addMethod(cls: *mut c_void, name: *mut c_void, imp: *const c_void, types: *const c_char) -> i8;
    }

    static ACTIVATE_CB: Mutex<Option<Arc<dyn Fn() + Send + Sync>>> = Mutex::new(None);
    static TARGET_CLASS: Once = Once::new();

    extern "C" fn on_status_click(_self: *mut c_void, _cmd: *mut c_void, _sender: *mut c_void) {
        if let Ok(guard) = ACTIVATE_CB.lock()
            && let Some(cb) = guard.as_ref().cloned()
        {
            drop(guard);
            cb();
        }
    }

    unsafe fn sel(name: &CStr) -> *mut c_void {
        unsafe { sel_registerName(name.as_ptr()) }
    }

    unsafe fn msg0(obj: *mut c_void, s: *mut c_void) -> *mut c_void {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void = unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { f(obj, s) }
    }

    unsafe fn msg1_ptr(obj: *mut c_void, s: *mut c_void, a: *mut c_void) -> *mut c_void {
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { f(obj, s, a) }
    }

    unsafe fn nsstring(text: &str) -> *mut c_void {
        let Ok(cstr) = CString::new(text) else { return std::ptr::null_mut() };
        let cls = unsafe { objc_getClass(c"NSString".as_ptr()) };
        let s = unsafe { sel(c"stringWithUTF8String:") };
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_char) -> *mut c_void =
            unsafe { std::mem::transmute(objc_msgSend as *const ()) };
        unsafe { f(cls, s, cstr.as_ptr()) }
    }

    pub struct Backend {
        item: *mut c_void,
        target: *mut c_void,
    }

    impl Backend {
        pub fn new() -> Self {
            Self { item: std::ptr::null_mut(), target: std::ptr::null_mut() }
        }

        pub fn show(&mut self, text: &str, _progress: &BgProgress, on_activate: &Arc<dyn Fn() + Send + Sync>) {
            if let Ok(mut g) = ACTIVATE_CB.lock() {
                *g = Some(on_activate.clone());
            }
            unsafe {
                TARGET_CLASS.call_once(|| {
                    let super_cls = objc_getClass(c"NSObject".as_ptr());
                    let cls = objc_allocateClassPair(super_cls, c"SdmStatusTarget".as_ptr(), 0);
                    if !cls.is_null() {
                        class_addMethod(cls, sel(c"sdmActivate:"), on_status_click as *const c_void, c"v@:@".as_ptr());
                        objc_registerClassPair(cls);
                    }
                });
                let bar_cls = objc_getClass(c"NSStatusBar".as_ptr());
                let bar = msg0(bar_cls, sel(c"systemStatusBar"));
                if bar.is_null() {
                    return;
                }
                if self.item.is_null() {
                    let f: unsafe extern "C" fn(*mut c_void, *mut c_void, c_double) -> *mut c_void =
                        std::mem::transmute(objc_msgSend as *const ());
                    let item = f(bar, sel(c"statusItemWithLength:"), -1.0);
                    if item.is_null() {
                        return;
                    }
                    msg0(item, sel(c"retain"));
                    let t_cls = objc_getClass(c"SdmStatusTarget".as_ptr());
                    let target = msg0(msg0(t_cls, sel(c"alloc")), sel(c"init"));
                    let btn = msg0(item, sel(c"button"));
                    if !btn.is_null() && !target.is_null() {
                        msg1_ptr(btn, sel(c"setTarget:"), target);
                        msg1_ptr(btn, sel(c"setAction:"), sel(c"sdmActivate:"));
                    }
                    self.item = item;
                    self.target = target;
                }
                let btn = msg0(self.item, sel(c"button"));
                if !btn.is_null() {
                    let ns = nsstring(&format!("↓ {text}"));
                    if !ns.is_null() {
                        msg1_ptr(btn, sel(c"setTitle:"), ns);
                    }
                }
            }
        }

        pub fn hide(&mut self) {
            unsafe {
                if !self.item.is_null() {
                    let bar_cls = objc_getClass(c"NSStatusBar".as_ptr());
                    let bar = msg0(bar_cls, sel(c"systemStatusBar"));
                    if !bar.is_null() {
                        msg1_ptr(bar, sel(c"removeStatusItem:"), self.item);
                    }
                    msg0(self.item, sel(c"release"));
                    self.item = std::ptr::null_mut();
                }
                if !self.target.is_null() {
                    msg0(self.target, sel(c"release"));
                    self.target = std::ptr::null_mut();
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod platform {
    use super::BgProgress;
    use std::ffi::c_void;
    use std::sync::{Arc, Mutex, mpsc};

    const WM_USER: u32 = 0x0400;
    const WM_TRAY: u32 = WM_USER + 42;
    const WM_TRAY_UPDATE: u32 = WM_USER + 43;
    const WM_CLOSE: u32 = 0x0010;
    const WM_DESTROY: u32 = 0x0002;
    const WM_LBUTTONUP: u32 = 0x0202;
    const NIM_ADD: u32 = 0x0000_0000;
    const NIM_MODIFY: u32 = 0x0000_0001;
    const NIM_DELETE: u32 = 0x0000_0002;
    const NIF_MESSAGE: u32 = 0x0000_0001;
    const NIF_ICON: u32 = 0x0000_0002;
    const NIF_TIP: u32 = 0x0000_0004;
    const IDI_APPLICATION: usize = 32512;
    const HWND_MESSAGE: isize = -3;

    #[repr(C)]
    struct WndClassExW {
        cb_size: u32,
        style: u32,
        lpfn_wnd_proc: unsafe extern "system" fn(*mut c_void, u32, usize, isize) -> isize,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: *mut c_void,
        h_icon: *mut c_void,
        h_cursor: *mut c_void,
        hbr_background: *mut c_void,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
        h_icon_sm: *mut c_void,
    }

    #[repr(C)]
    struct NotifyIconDataW {
        cb_size: u32,
        hwnd: *mut c_void,
        u_id: u32,
        u_flags: u32,
        u_callback_message: u32,
        h_icon: *mut c_void,
        sz_tip: [u16; 128],
        dw_state: u32,
        dw_state_mask: u32,
        sz_info: [u16; 256],
        u_timeout_or_version: u32,
        sz_info_title: [u16; 64],
        dw_info_flags: u32,
        guid_item: [u8; 16],
        h_balloon_icon: *mut c_void,
    }

    #[repr(C)]
    struct Msg {
        hwnd: *mut c_void,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        pt_x: i32,
        pt_y: i32,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterClassExW(lpwcx: *const WndClassExW) -> u16;
        fn CreateWindowExW(
            ex_style: u32,
            class_name: *const u16,
            window_name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            parent: *mut c_void,
            menu: *mut c_void,
            instance: *mut c_void,
            param: *mut c_void,
        ) -> *mut c_void;
        fn DefWindowProcW(hwnd: *mut c_void, msg: u32, w: usize, l: isize) -> isize;
        fn GetMessageW(msg: *mut Msg, hwnd: *mut c_void, min: u32, max: u32) -> i32;
        fn TranslateMessage(msg: *const Msg) -> i32;
        fn DispatchMessageW(msg: *const Msg) -> isize;
        fn PostMessageW(hwnd: *mut c_void, msg: u32, w: usize, l: isize) -> i32;
        fn PostQuitMessage(exit_code: i32);
        fn DestroyWindow(hwnd: *mut c_void) -> i32;
        fn LoadIconW(instance: *mut c_void, icon_name: *const u16) -> *mut c_void;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn Shell_NotifyIconW(dw_message: u32, lp_data: *mut NotifyIconDataW) -> i32;
    }

    static WIN_CB: Mutex<Option<Arc<dyn Fn() + Send + Sync>>> = Mutex::new(None);
    static WIN_TIP: Mutex<String> = Mutex::new(String::new());

    fn set_tip(dst: &mut [u16; 128], text: &str) {
        dst.fill(0);
        for (i, ch) in text.encode_utf16().take(127).enumerate() {
            dst[i] = ch;
        }
    }

    fn nid_for(hwnd: *mut c_void, tip: &str, h_icon: *mut c_void) -> NotifyIconDataW {
        let mut nid = unsafe { std::mem::zeroed::<NotifyIconDataW>() };
        nid.cb_size = std::mem::size_of::<NotifyIconDataW>() as u32;
        nid.hwnd = hwnd;
        nid.u_id = 1;
        nid.u_flags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.u_callback_message = WM_TRAY;
        nid.h_icon = h_icon;
        set_tip(&mut nid.sz_tip, tip);
        nid
    }

    unsafe extern "system" fn wnd_proc(hwnd: *mut c_void, msg: u32, w: usize, l: isize) -> isize {
        match msg {
            WM_TRAY if l as u32 == WM_LBUTTONUP => {
                if let Ok(g) = WIN_CB.lock()
                    && let Some(cb) = g.as_ref().cloned()
                {
                    drop(g);
                    cb();
                }
                0
            }
            WM_TRAY_UPDATE => {
                let tip = WIN_TIP.lock().map_or_else(|_| "SDM".into(), |s| s.clone());
                let icon = unsafe { LoadIconW(std::ptr::null_mut(), IDI_APPLICATION as *const u16) };
                let mut nid = nid_for(hwnd, &tip, icon);
                unsafe { Shell_NotifyIconW(NIM_MODIFY, &mut nid) };
                0
            }
            WM_CLOSE => {
                unsafe { DestroyWindow(hwnd) };
                0
            }
            WM_DESTROY => {
                let mut nid = nid_for(hwnd, "", std::ptr::null_mut());
                unsafe {
                    Shell_NotifyIconW(NIM_DELETE, &mut nid);
                    PostQuitMessage(0);
                }
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
        }
    }

    struct WinHandle(usize);

    pub struct Backend {
        hwnd: Option<WinHandle>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl Backend {
        pub fn new() -> Self {
            Self { hwnd: None, join: None }
        }

        pub fn show(&mut self, text: &str, _progress: &BgProgress, on_activate: &Arc<dyn Fn() + Send + Sync>) {
            if let Ok(mut g) = WIN_CB.lock() {
                *g = Some(on_activate.clone());
            }
            if let Ok(mut g) = WIN_TIP.lock() {
                *g = format!("SDM · {text}");
            }
            if let Some(WinHandle(h)) = self.hwnd {
                unsafe { PostMessageW(h as *mut c_void, WM_TRAY_UPDATE, 0, 0) };
                return;
            }
            let (tx, rx) = mpsc::channel();
            let jh = std::thread::spawn(move || unsafe {
                let cls_name: Vec<u16> = "SdmTrayWnd\0".encode_utf16().collect();
                let wc = WndClassExW {
                    cb_size: std::mem::size_of::<WndClassExW>() as u32,
                    style: 0,
                    lpfn_wnd_proc: wnd_proc,
                    cb_cls_extra: 0,
                    cb_wnd_extra: 0,
                    h_instance: std::ptr::null_mut(),
                    h_icon: std::ptr::null_mut(),
                    h_cursor: std::ptr::null_mut(),
                    hbr_background: std::ptr::null_mut(),
                    lpsz_menu_name: std::ptr::null(),
                    lpsz_class_name: cls_name.as_ptr(),
                    h_icon_sm: std::ptr::null_mut(),
                };
                RegisterClassExW(&wc);
                let hwnd = CreateWindowExW(
                    0,
                    cls_name.as_ptr(),
                    cls_name.as_ptr(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE as *mut c_void,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
                let _ = tx.send(hwnd as usize);
                if hwnd.is_null() {
                    return;
                }
                let tip = WIN_TIP.lock().map_or_else(|_| "SDM".into(), |s| s.clone());
                let icon = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION as *const u16);
                let mut nid = nid_for(hwnd, &tip, icon);
                Shell_NotifyIconW(NIM_ADD, &mut nid);

                let mut msg = std::mem::zeroed::<Msg>();
                while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            });
            if let Ok(h) = rx.recv()
                && h != 0
            {
                self.hwnd = Some(WinHandle(h));
                self.join = Some(jh);
            }
        }

        pub fn hide(&mut self) {
            if let Some(WinHandle(h)) = self.hwnd.take() {
                unsafe { PostMessageW(h as *mut c_void, WM_CLOSE, 0, 0) };
            }
            if let Some(jh) = self.join.take() {
                let _ = jh.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_combined_progress_and_speed_across_modes() {
        let p = BgProgress {
            active_count: 2,
            done_bytes: 50 * 1024 * 1024,
            total_bytes: 120 * 1024 * 1024,
            speed_bps: 8.4 * 1024.0 * 1024.0,
        };
        assert_eq!(format_indicator(0, &p), None);
        assert_eq!(format_indicator(1, &p).as_deref(), Some("41%"));
        assert_eq!(format_indicator(2, &p).as_deref(), Some("8.4 MB/s"));
        assert_eq!(format_indicator(3, &p).as_deref(), Some("41% · 8.4 MB/s"));

        // Idle / zero active downloads always yields None.
        let idle = BgProgress { active_count: 0, ..p };
        assert_eq!(format_indicator(3, &idle), None);

        // Unknown total size + zero initial speed.
        let unknown = BgProgress { active_count: 1, done_bytes: 5000, total_bytes: 0, speed_bps: 0.0 };
        assert_eq!(format_indicator(1, &unknown).as_deref(), Some("…"));
        assert_eq!(format_indicator(2, &unknown).as_deref(), Some("0 B/s"));
        assert_eq!(format_indicator(3, &unknown).as_deref(), Some("…"));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn gnome_bundle_and_status_file_lifecycle() {
        let zip_bytes = gnome_extension_bundle().unwrap();
        let mut zr = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).unwrap();
        let mut meta = String::new();
        std::io::Read::read_to_string(&mut zr.by_name("metadata.json").unwrap(), &mut meta).unwrap();
        assert!(meta.contains("sdm-indicator@rohityadav-sas"));
        assert!(meta.contains("\"51\""));
        let mut js = String::new();
        std::io::Read::read_to_string(&mut zr.by_name("extension.js").unwrap(), &mut js).unwrap();
        assert!(js.contains("addToStatusArea('sdm-indicator', this._btn, 1, 'center')"));

        // Status file atomic write + cleanup works safely.
        let p = BgProgress { active_count: 1, done_bytes: 50, total_bytes: 100, speed_bps: 1024.0 };
        platform::Backend::write_status_file("50% · 1.0 KB/s", &p);
        let sp = status_file_path();
        let txt = std::fs::read_to_string(&sp).unwrap();
        assert!(txt.contains("\"active\":true") && txt.contains("50% · 1.0 KB/s"));
        let _ = std::fs::remove_file(&sp);
    }
}
