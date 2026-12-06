//! The app as seen from the browser extension and the command line, headless,
//! plus the local-socket channel itself.
use sdm_app::ipc::{self, Handler, Message, Reply, Request, Server, Source};
use sdm_app::{App, Config, ExtState, MainWindow, Status, store};
use slint::{ComponentHandle, Model};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, mpsc};
use std::time::Duration;
use testkit::{Cfg, expected};

mod common;
use common::*;

/// Send from another thread (like the browser host does) while the UI keeps running.
fn request(data: &Path, msg: Message) -> Reply {
    let (tx, rx) = mpsc::channel();
    let d = data.to_path_buf();
    std::thread::spawn(move || {
        let _ = tx.send(ipc::send(&d, &msg, Duration::from_secs(10)));
    });
    let mut out = None;
    pump_until(12, "ipc reply", || {
        out = rx.try_recv().ok();
        out.is_some()
    });
    out.unwrap().expect("ipc call failed")
}

fn add(url: &str, source: Option<Source>) -> Message {
    Message::new(Request::Add { url: url.into(), headers: BTreeMap::new(), filename: None, intercept: false }, source)
}

#[test]
fn browser_extension_and_cli_requests() {
    let _win = setup();
    let data = tmp("data");
    let dl = tmp("dl");
    // This server only serves clients that present the browser's Cookie header.
    let site = testkit::serve(Cfg { require: Some(("Cookie".into(), "sid=42".into())), ..Cfg::new(3_000_000) });

    let ui = MainWindow::new().unwrap();
    let _app = App::install(&ui, Config { data_dir: data.clone(), ipc: true }).unwrap();
    ui.show().unwrap();
    ui.set_download_folder(dl.to_string_lossy().as_ref().into());

    // a second instance for the same data dir is refused
    let ui2 = MainWindow::new().unwrap();
    let e = App::install(&ui2, Config { data_dir: data.clone(), ipc: true }).err().expect("only one instance");
    assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse);

    // connection check from the extension popup
    let r = request(&data, Message::new(Request::Ping, Some(Source::Extension)));
    assert!(r.ok);
    assert_eq!(r.version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
    assert_eq!(ui.get_ext_state(), ExtState::Connected, "UI shows the extension as connected");

    // an intercepted download returning 404/403 or an HTML page for a binary filename is
    // declined before canceling the browser's copy and adds no failed row to SDM
    let err_intercept = Message::new(
        Request::Add {
            url: site.url("files/nocookie.bin"),
            headers: BTreeMap::new(),
            filename: Some("app.apk".into()),
            intercept: true,
        },
        Some(Source::Extension),
    );
    let declined = request(&data, err_intercept);
    assert!(!declined.ok, "unreachable intercepted download must be left with the browser");
    assert_eq!(ui.get_downloads().row_count(), 0, "declined capture must not leave an error row");

    // a tiny HTTP server serving a 200 text/html page for an .apk filename must also be declined
    let html_l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let html_addr = html_l.local_addr().unwrap();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        if let Ok((mut s, _)) = html_l.accept() {
            let mut buf = [0u8; 512];
            let _ = s.read(&mut buf);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 11\r\nConnection: close\r\n\r\n<html>404</html>");
        }
    });
    let html_declined = request(
        &data,
        Message::new(
            Request::Add {
                url: format!("http://{html_addr}/download"),
                headers: BTreeMap::new(),
                filename: Some("4 Shots.apk".into()),
                intercept: true,
            },
            Some(Source::Extension),
        ),
    );
    assert!(!html_declined.ok, "HTML response for binary .apk capture must stay in browser");
    assert_eq!(ui.get_downloads().row_count(), 0);

    // a captured download with the browser's cookies completes (with intercept preflight)
    let msg = Message::new(
        Request::Add {
            url: site.url("files/secret.bin"),
            headers: BTreeMap::from([("Cookie".into(), "sid=42".into()), ("Referer".into(), "https://example.com/".into())]),
            filename: Some("secret.bin".into()),
            intercept: true,
        },
        Some(Source::Extension),
    );
    assert!(request(&data, msg).ok);
    pump_until(20, "captured download to finish", || status(&ui, 0) == Some(Status::Done));
    assert_eq!(std::fs::read(dl.join("secret.bin")).unwrap(), expected(3_000_000));

    // Chrome restores interrupted downloads after a crash and offers them
    // again. A finished URL must not be downloaded a second time.
    let again = Message::new(
        Request::Add { url: site.url("files/secret.bin"), headers: BTreeMap::new(), filename: Some("secret.bin".into()), intercept: true },
        Some(Source::Extension),
    );
    assert!(request(&data, again).ok);
    pump_for(100);
    assert_eq!(ui.get_downloads().row_count(), 1, "no duplicate row");
    assert_eq!(std::fs::read(dl.join("secret.bin")).unwrap(), expected(3_000_000));

    // without the cookie (non-intercepted Add), the site refuses and the row says so
    assert!(request(&data, add(&site.url("files/nocookie.bin"), Some(Source::Extension))).ok, "accepted; the failure shows in the list");
    pump_until(10, "403 row", || status(&ui, 0) == Some(Status::Error));
    assert!(ui.get_downloads().row_data(0).unwrap().detail.contains("403"));

    // finished downloads drop their cookies, while unfinished ones keep them for resume
    pump_until(5, "finished history saved without cookies", || {
        store::load_history(&data).iter().any(|h| h.name == "secret.bin" && h.complete && h.headers.is_empty())
    });
    ui.set_default_conns(2);
    let slow = testkit::serve(Cfg { bps: 500_000, require: Some(("Cookie".into(), "sid=42".into())), ..Cfg::new(8_000_000) });
    let paused_msg = Message::new(
        Request::Add {
            url: slow.url("files/paused.bin"),
            headers: BTreeMap::from([("Cookie".into(), "sid=42".into())]),
            filename: Some("paused.bin".into()),
            intercept: false,
        },
        Some(Source::Extension),
    );
    assert!(request(&data, paused_msg).ok);
    pump_until(10, "paused.bin progress", || progress(&ui, 0) > 0.05);
    let paused_id = ui.get_downloads().row_data(0).unwrap().id;
    ui.invoke_toggle(paused_id);
    pump_until(5, "paused.bin paused", || status(&ui, 0) == Some(Status::Paused));
    pump_until(5, "paused history saved with cookies", || {
        store::load_history(&data).iter().any(|h| h.name == "paused.bin" && !h.complete && h.headers.iter().any(|(k, v)| k == "Cookie" && v == "sid=42"))
    });
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(data.join("downloads.json")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "history holds cookies: user-only");
    }

    // bad input is refused with a reason
    let r = request(&data, add("javascript:alert(1)", None));
    assert!(!r.ok);
    assert!(r.error.unwrap().contains("web link"));

    // "show" (second launch of the app) is accepted
    assert!(request(&data, Message::new(Request::Show, Some(Source::Cli))).ok);

    // the New Download dialog's choices don't change the defaults
    let (folder, conns) = (ui.get_download_folder(), ui.get_default_conns());
    ui.set_dialog_folder("/somewhere/else".into());
    ui.set_dialog_conns(3);
    pump_for(50);
    assert_eq!((ui.get_download_folder(), ui.get_default_conns()), (folder, conns));
}

fn echo() -> Handler {
    Arc::new(|m: Message| Reply { ok: true, error: Some(format!("{:?}", m.req)), ..Default::default() })
}

#[test]
fn round_trip_single_instance_and_cleanup() {
    let dir = tmp("ipc-rt");
    {
        let _s = Server::start(&dir, echo()).unwrap();
        let r = ipc::send(&dir, &add("https://e.com/x", None), Duration::from_secs(2)).unwrap();
        assert!(r.ok && r.error.unwrap().contains("https://e.com/x"));
        assert!(ipc::is_running(&dir));
        assert_eq!(Server::start(&dir, echo()).err().unwrap().kind(), std::io::ErrorKind::AddrInUse);
    }
    std::thread::sleep(Duration::from_millis(100));
    assert!(!ipc::is_running(&dir), "nothing answers once the server is gone");
    // a stale socket file from a crashed instance doesn't block the next one
    let _s = Server::start(&dir, echo()).unwrap();
    assert!(ipc::is_running(&dir));
}

#[test]
fn garbage_is_answered_with_an_error() {
    use interprocess_free::raw_send;
    let dir = tmp("ipc-garbage");
    let _s = Server::start(&dir, echo()).unwrap();
    for payload in ["garbage", r#"{"type":"frobnicate"}"#, r#"{"type":"add"}"#] {
        let r: Reply = serde_json::from_str(&raw_send(&dir, payload)).unwrap();
        assert!(!r.ok, "{payload}");
    }
}

/// Talk to the socket without the typed client.
mod interprocess_free {
    use std::path::Path;
    pub fn raw_send(dir: &Path, line: &str) -> String {
        #[cfg(unix)]
        {
            use std::io::{BufRead, BufReader, Write};
            let mut s = std::os::unix::net::UnixStream::connect(dir.join("sdm.sock")).unwrap();
            s.write_all(format!("{line}\n").as_bytes()).unwrap();
            let mut out = String::new();
            BufReader::new(s).read_line(&mut out).unwrap();
            out
        }
        #[cfg(not(unix))]
        {
            let _ = (dir, line);
            r#"{"ok":false}"#.into()
        }
    }
}

#[test]
fn ensure_running_launches_then_waits() {
    let dir = tmp("ipc-launch");
    let d2 = dir.clone();
    let mut keep = None;
    let r = ipc::ensure_running(
        &dir,
        || {
            keep = Some(Server::start(&d2, echo()).unwrap()); // "start the app"
            Ok(())
        },
        Duration::from_secs(3),
    );
    assert!(r.is_ok());
    drop(keep);
    // a failing launch is reported immediately
    let r = ipc::ensure_running(&tmp("ipc-launch-fail"), || Err(std::io::Error::other("no such app")), Duration::from_secs(3));
    assert!(r.is_err());
}

#[test]
fn try_send_distinguishes_connect_error_and_probe_once_is_fast() {
    // Missing socket reports SendError::Connect so host can launch cleanly;
    // existing socket answers in a single round-trip without Ping.
    let missing = tmp("ipc-missing");
    assert!(matches!(
        ipc::try_send(&missing, &add("https://e.com/x", None), Duration::from_secs(1)),
        Err(ipc::SendError::Connect(_))
    ));
    let dir = tmp("ipc-fast");
    let _s = Server::start(&dir, echo()).unwrap();
    let r = ipc::try_send(&dir, &add("https://e.com/fast", None), Duration::from_secs(2)).unwrap();
    assert!(r.ok && r.error.unwrap().contains("https://e.com/fast"));

    // probe_once fails fast on 503 without sleeping through 1s+2s+3s retries.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        if let Ok((mut s, _)) = l.accept() {
            let mut buf = [0u8; 512];
            let _ = s.read(&mut buf);
            let _ = s.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    });
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let client = engine::client().unwrap();
    let t0 = std::time::Instant::now();
    let res = rt.block_on(engine::probe_once(&client, &format!("http://{addr}/file.zip"), &engine::HeaderMap::new()));
    assert!(res.is_err(), "503 must error on probe_once");
    assert!(t0.elapsed() < Duration::from_secs(1), "probe_once must not retry-sleep: {:?}", t0.elapsed());
}
