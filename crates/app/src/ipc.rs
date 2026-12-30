//! Local control channel between the running app, the browser's native-messaging
//! host (`sdm chrome-extension://…`) and second launches (`sdm <url>`).
//!
//! The app listens on a local socket: `sdm.sock` in the data directory on Unix
//! (only the user can reach it), a named pipe on Windows. A lock file makes sure
//! only one app instance listens. Clients send one JSON line and read one back.

use interprocess::local_socket::{GenericFilePath, ListenerOptions, Name, Stream, ToFsName, prelude::*};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Where SDM keeps its settings, history and socket.
/// `SDM_DATA_DIR` overrides the default (used by tests).
pub fn data_dir() -> PathBuf {
    std::env::var_os("SDM_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::config_dir().unwrap_or_else(|| PathBuf::from(".")).join("sdm"))
}

/// A subtitle track hint discovered by the browser extension.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubtitleHint {
    pub url: String,
    #[serde(default)]
    pub lang: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub ext: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Request {
    Ping,
    /// Return the dynamic list of yt-dlp extractor hosts/names for the browser extension.
    Extractors,
    /// Bring the window to the front.
    Show,
    /// Ask the running instance to shut down cleanly (used by Windows ARP uninstall).
    Quit,
    Add {
        url: String,
        /// Extra HTTP headers for the download (Cookie, Referer, User-Agent, ...).
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default)]
        filename: Option<String>,
        /// True when intercepted from an active browser download that can be resumed if SDM declines.
        #[serde(default)]
        intercept: bool,
        /// True when the browser already verified non-HTML response headers (skip blocking HTTP preflight).
        #[serde(default)]
        verified: bool,
        /// True when an explicit browser click should open the Video Download Options dialog.
        #[serde(default)]
        open_dialog: bool,
        /// True when the extension captured an active media stream/video element from the tab.
        #[serde(default)]
        media: bool,
        /// Subtitle tracks discovered in the active tab / player frame.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        subtitles: Vec<SubtitleHint>,
        /// Optional poster/thumbnail URL discovered from the hosting web page.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thumbnail: Option<String>,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Extension,
    Cli,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Message {
    #[serde(flatten)]
    pub req: Request,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    /// Desktop startup-notification ID / activation token forwarded from a second launch on Linux.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_id: Option<String>,
}

impl Message {
    pub fn new(req: Request, source: Option<Source>) -> Self {
        Self { req, source, startup_id: None }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
pub struct Reply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Only set by the native host: is the SDM app itself running?
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stamp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domains: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub names: Option<Vec<String>>,
}

impl Reply {
    pub fn ok() -> Self {
        Self { ok: true, ..Default::default() }
    }
    pub fn err(msg: impl Into<String>) -> Self {
        Self { ok: false, error: Some(msg.into()), ..Default::default() }
    }
}

fn socket_name(dir: &Path) -> io::Result<Name<'static>> {
    #[cfg(windows)]
    let path = {
        // Named pipes live in a flat namespace: derive a stable name from the data dir.
        let h = dir.to_string_lossy().bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3));
        PathBuf::from(format!(r"\\.\pipe\sdm-{h:016x}"))
    };
    #[cfg(not(windows))]
    let path = dir.join("sdm.sock");
    path.to_fs_name::<GenericFilePath>().map(|n| n.into_owned())
}

/// Best effort: Windows named pipes have no I/O timeouts and report `Unsupported`.
fn set_timeouts(s: &Stream, recv: Duration, send: Duration) {
    let _ = s.set_recv_timeout(Some(recv));
    let _ = s.set_send_timeout(Some(send));
}

// ---- client -------------------------------------------------------------

use std::fmt;

#[derive(Debug)]
pub enum SendError {
    Connect(io::Error),
    Io(io::Error),
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect(e) | Self::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for SendError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Connect(e) | Self::Io(e) => Some(e),
        }
    }
}

impl From<SendError> for io::Error {
    fn from(e: SendError) -> Self {
        match e {
            SendError::Connect(err) | SendError::Io(err) => err,
        }
    }
}

/// Send one message to the running app, distinguishing a connect failure (no
/// running instance) from a post-connect I/O or decode failure.
pub fn try_send(dir: &Path, msg: &Message, timeout: Duration) -> Result<Reply, SendError> {
    let name = socket_name(dir).map_err(SendError::Connect)?;
    let s = Stream::connect(name).map_err(SendError::Connect)?;
    set_timeouts(&s, timeout, Duration::from_secs(5));
    let mut line = serde_json::to_vec(msg).map_err(|e| SendError::Io(io::Error::new(io::ErrorKind::InvalidData, e)))?;
    line.push(b'\n');
    let mut s = BufReader::new(s);
    s.get_mut().write_all(&line).map_err(SendError::Io)?;
    let mut reply = String::new();
    s.read_line(&mut reply).map_err(SendError::Io)?;
    serde_json::from_str(&reply).map_err(|e| SendError::Io(io::Error::new(io::ErrorKind::InvalidData, e)))
}

/// Send one message to the running app. Errors if no app is listening.
pub fn send(dir: &Path, msg: &Message, timeout: Duration) -> io::Result<Reply> {
    try_send(dir, msg, timeout).map_err(io::Error::from)
}

/// Is an app instance answering right now?
pub fn is_running(dir: &Path) -> bool {
    send(dir, &Message::new(Request::Ping, None), Duration::from_secs(2)).is_ok_and(|r| r.ok)
}

/// Make sure an app instance is answering, starting one with `launch` if needed.
pub fn ensure_running(dir: &Path, launch: impl FnOnce() -> io::Result<()>, wait: Duration) -> io::Result<()> {
    if is_running(dir) {
        return Ok(());
    }
    launch()?;
    let end = Instant::now() + wait;
    let mut delay = Duration::from_millis(5);
    while Instant::now() < end {
        if is_running(dir) {
            return Ok(());
        }
        std::thread::sleep(delay);
        delay = (delay * 2).min(Duration::from_millis(25));
    }
    Err(io::Error::new(io::ErrorKind::TimedOut, "SDM didn't start in time"))
}

// ---- server -------------------------------------------------------------

pub type Handler = Arc<dyn Fn(Message) -> Reply + Send + Sync>;

const MAX_ACTIVE_CONNS: usize = 32;

pub struct Server {
    dir: PathBuf,
    stop: Arc<AtomicBool>,
    /// Held for the lifetime of the server: the single-instance lock.
    _lock: File,
}

impl Server {
    /// Become *the* SDM instance for `dir`. Fails with `AddrInUse` if another
    /// instance holds the lock (it may still be starting up).
    pub fn start(dir: &Path, handler: Handler) -> io::Result<Server> {
        crate::store::create_private_dir(dir)?;
        let lock = File::options().create(true).truncate(false).write(true).open(dir.join("sdm.lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(io::Error::new(io::ErrorKind::AddrInUse, "SDM is already running")),
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
        // We hold the lock, so any socket file left behind is stale.
        let listener = ListenerOptions::new().name(socket_name(dir)?).try_overwrite(true).create_sync()?;
        let stop = Arc::new(AtomicBool::new(false));
        let (stop2, active) = (stop.clone(), Arc::new(AtomicUsize::new(0)));
        std::thread::Builder::new().name("sdm-ipc".into()).spawn(move || {
            for conn in listener.incoming() {
                if stop2.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                if active.fetch_add(1, Ordering::SeqCst) >= MAX_ACTIVE_CONNS {
                    active.fetch_sub(1, Ordering::SeqCst);
                    continue;
                }
                let (handler, active) = (handler.clone(), active.clone());
                std::thread::spawn(move || {
                    let _ = serve_one(conn, &handler);
                    active.fetch_sub(1, Ordering::SeqCst);
                });
            }
        })?;
        Ok(Server { dir: dir.to_path_buf(), stop, _lock: lock })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the accept loop so the thread exits (and removes the socket).
        if let Ok(name) = socket_name(&self.dir) {
            let _ = Stream::connect(name);
        }
    }
}

fn serve_one(conn: Stream, handler: &Handler) -> io::Result<()> {
    set_timeouts(&conn, Duration::from_secs(5), Duration::from_secs(10));
    let mut line = String::new();
    // One JSON line; capped so a stray client can't eat memory.
    let mut r = BufReader::new(conn);
    (&mut r).take(1 << 20).read_line(&mut line)?;
    let reply = match serde_json::from_str::<Message>(&line) {
        Ok(msg) => handler(msg),
        Err(e) => Reply::err(format!("bad request: {e}")),
    };
    let mut out = serde_json::to_vec(&reply)?;
    out.push(b'\n');
    r.get_mut().write_all(&out)
}
