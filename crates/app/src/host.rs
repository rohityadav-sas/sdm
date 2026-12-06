//! Native-messaging host mode: what browsers start for the SDM extension
//! (`sdm chrome-extension://<id>/` from Chromium, `sdm <manifest> <id>` from Firefox).
//! Protocol (stdin/stdout): 4-byte native-endian length + JSON, both directions.
//! Requests are forwarded to the running app, which is started if necessary.

use crate::ipc::{self, Message, Reply, Request};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const MAX_MESSAGE: usize = 1 << 20;

/// Did a browser start us as its native-messaging host?
pub fn is_host_invocation(args: &[String]) -> bool {
    args.iter().any(|a| a.starts_with("chrome-extension://") || a == crate::install::FIREFOX_EXTENSION_ID)
}

fn read_message(r: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_ne_bytes(len) as usize;
    if n > MAX_MESSAGE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "message too large"));
    }
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

fn write_message(w: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    w.write_all(&(bytes.len() as u32).to_ne_bytes())?;
    w.write_all(bytes)?;
    w.flush()
}

fn app_path() -> PathBuf {
    std::env::var_os("SDM_APP_PATH")
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| "sdm".into())
}

fn launch_app() -> io::Result<()> {
    let mut c = Command::new(app_path());
    c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // Keep the app alive even if the browser tears down our process group.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0000_0008 | 0x0000_0200); // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
    }
    // Reap it in the background so it never lingers as a zombie of this short-lived process.
    let mut child = c.spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

fn safe_url_for_log(url: &str) -> String {
    if let Ok(u) = engine::Url::parse(url.trim()) {
        let host = u.host_str().unwrap_or("");
        let base = format!("{}://{host}{}", u.scheme(), u.path());
        return base.chars().take(120).collect();
    }
    url.split(['?', '#']).next().unwrap_or("").chars().take(120).collect()
}

fn log(dir: &Path, line: &str) {
    let path = dir.join("host.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 200_000) {
        let _ = std::fs::remove_file(&path);
    }
    let _ = crate::store::create_private_dir(dir);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
}

fn handle(dir: &Path, msg: Message) -> Reply {
    if let Request::Add { url, .. } = &msg.req {
        let l = url.to_ascii_lowercase();
        if !(l.starts_with("http://") || l.starts_with("https://")) {
            return Reply::err("Not a web link");
        }
    }
    if msg.req == Request::Ping {
        // Checking the connection must not start the app.
        return match ipc::send(dir, &msg, Duration::from_secs(3)) {
            Ok(r) if r.ok => Reply { running: Some(true), ..r },
            _ => Reply { ok: true, version: Some(ipc::VERSION.into()), running: Some(false), error: None },
        };
    }
    match ipc::try_send(dir, &msg, Duration::from_secs(10)) {
        Ok(r) => r,
        Err(ipc::SendError::Connect(_)) => {
            if let Err(e) = ipc::ensure_running(dir, launch_app, Duration::from_secs(15)) {
                return Reply::err(format!("Couldn't start SDM: {e}"));
            }
            ipc::send(dir, &msg, Duration::from_secs(10)).unwrap_or_else(|e| Reply::err(format!("Couldn't reach SDM: {e}")))
        }
        Err(ipc::SendError::Io(e)) => Reply::err(format!("Couldn't reach SDM: {e}")),
    }
}

/// The host loop: one reply per message until the browser closes stdin.
pub fn run() {
    let dir = ipc::data_dir();
    let (mut stdin, mut stdout) = (io::stdin().lock(), io::stdout().lock());
    loop {
        let msg = match read_message(&mut stdin) {
            Ok(Some(m)) => m,
            Ok(None) => break,
            Err(e) => {
                log(&dir, &format!("read error: {e}"));
                break;
            }
        };
        let reply = match serde_json::from_slice::<Message>(&msg) {
            Ok(m) => {
                let what = match &m.req {
                    Request::Add { url, .. } => format!("add {}", safe_url_for_log(url)),
                    Request::Ping => "ping".into(),
                    Request::Show => "show".into(),
                    Request::Quit => "quit".into(),
                };
                let r = handle(&dir, m);
                log(&dir, &format!("{what} -> ok={} {}", r.ok, r.error.as_deref().unwrap_or_default()));
                r
            }
            Err(e) => Reply::err(format!("bad message: {e}")),
        };
        if let Err(e) = write_message(&mut stdout, &serde_json::to_vec(&reply).expect("serializable")) {
            log(&dir, &format!("write error: {e}"));
            break;
        }
    }
}
