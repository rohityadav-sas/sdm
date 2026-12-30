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
    Message::new(Request::Add { url: url.into(), headers: BTreeMap::new(), filename: None, intercept: false, verified: false, open_dialog: false, media: false, subtitles: Vec::new(), thumbnail: None }, source)
}

#[test]
fn browser_extension_and_cli_requests() {
    let _win = setup();
    let data = tmp("data");
    let dl = tmp("dl");
    // This server only serves clients that present the browser's Cookie header.
    let site = testkit::serve(Cfg { require: Some(("Cookie".into(), "sid=42".into())), ..Cfg::new(3_000_000) });

    let ui = MainWindow::new().unwrap();
    let _app = App::install(&ui, Config { data_dir: data.to_path_buf(), ipc: true }).unwrap();
    ui.show().unwrap();
    ui.set_download_folder(dl.to_string_lossy().as_ref().into());

    // a second instance for the same data dir is refused
    let ui2 = MainWindow::new().unwrap();
    let e = App::install(&ui2, Config { data_dir: data.to_path_buf(), ipc: true }).err().expect("only one instance");
    assert_eq!(e.kind(), std::io::ErrorKind::AddrInUse);

    // connection check from the extension popup
    let r = request(&data, Message::new(Request::Ping, Some(Source::Extension)));
    assert!(r.ok);
    assert_eq!(r.version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
    assert_eq!(ui.get_ext_state(), ExtState::Connected, "UI shows the extension as connected");

    // dynamic extractor list for browser extension
    let ex = request(&data, Message::new(Request::Extractors, Some(Source::Extension)));
    assert!(ex.ok);
    assert!(ex.domains.as_ref().is_some_and(|d| d.iter().any(|s| s == "youtube.com")));

    // an intercepted download returning 404/403 or an HTML page for a binary filename is
    // declined before canceling the browser's copy and adds no failed row to SDM
    let err_intercept = Message::new(
        Request::Add {
            url: site.url("files/nocookie.bin"),
            headers: BTreeMap::new(),
            filename: Some("app.apk".into()),
            intercept: true,
            verified: false,
            open_dialog: false,
            media: false,
            subtitles: Vec::new(),
            thumbnail: None,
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
                verified: false,
                open_dialog: false,
                media: false,
                subtitles: Vec::new(),
                thumbnail: None,
            },
            Some(Source::Extension),
        ),
    );
    assert!(!html_declined.ok, "HTML response for binary .apk capture must stay in browser");
    assert_eq!(ui.get_downloads().row_count(), 0);

    // a captured download with the browser's cookies completes (with intercept preflight)
    // and switches away from non-download tabs like Preferences to All Downloads
    ui.set_page(8);
    ui.invoke_page_changed(8);
    let msg = Message::new(
        Request::Add {
            url: site.url("files/secret.bin"),
            headers: BTreeMap::from([("Cookie".into(), "sid=42".into()), ("Referer".into(), "https://example.com/".into())]),
            filename: Some("secret.bin".into()),
            intercept: true,
            verified: false,
            open_dialog: false,
            media: false,
            subtitles: Vec::new(),
            thumbnail: None,
        },
        Some(Source::Extension),
    );
    assert!(request(&data, msg).ok);
    assert_eq!(ui.get_page(), 0, "captured download switches from Preferences to All Downloads");
    pump_until(20, "captured download to finish", || status(&ui, 0) == Some(Status::Done));
    assert_eq!(std::fs::read(dl.join("secret.bin")).unwrap(), expected(3_000_000));

    // Chrome restores interrupted downloads after a crash and offers them
    // again. A finished URL must not be downloaded a second time.
    let again = Message::new(
        Request::Add { url: site.url("files/secret.bin"), headers: BTreeMap::new(), filename: Some("secret.bin".into()), intercept: true, verified: false, open_dialog: false, media: false, subtitles: Vec::new(), thumbnail: None },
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
    // Staying on a category tab (Other) keeps it selected when a new download is captured.
    ui.set_page(7);
    ui.invoke_page_changed(7);
    let slow = testkit::serve(Cfg { bps: 500_000, require: Some(("Cookie".into(), "sid=42".into())), ..Cfg::new(8_000_000) });
    let paused_msg = Message::new(
        Request::Add {
            url: slow.url("files/paused.bin"),
            headers: BTreeMap::from([("Cookie".into(), "sid=42".into())]),
            filename: Some("paused.bin".into()),
            intercept: false,
            verified: false,
            open_dialog: false,
            media: false,
            subtitles: Vec::new(),
            thumbnail: None,
        },
        Some(Source::Extension),
    );
    assert!(request(&data, paused_msg).ok);
    assert_eq!(ui.get_page(), 7, "Category tab remains selected when already viewing downloads");
    pump_until(10, "paused.bin progress", || progress(&ui, 0) > 0.05);
    ui.set_page(0);
    ui.invoke_page_changed(0);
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

    // Clicking extension on a video page opens ONLY the standalone video dialog
    // without touching the main window page or opening MainWindow's overlay.
    ui.set_page(8);
    ui.invoke_page_changed(8);
    let video_dialog_msg = Message::new(
        Request::Add {
            url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(),
            headers: BTreeMap::new(),
            filename: None,
            intercept: false,
            verified: false,
            open_dialog: true,
            media: false,
            subtitles: Vec::new(),
            thumbnail: None,
        },
        Some(Source::Extension),
    );
    assert!(request(&data, video_dialog_msg.clone()).ok);
    assert!(_app.is_standalone_video_dialog_open(), "extension click must open standalone VideoDialogWindow");
    assert!(!ui.get_video_dialog_open(), "main window VideoDialog overlay must remain closed");
    assert_eq!(ui.get_page(), 8, "main window page must not switch when only standalone dialog opens");
    let seq_first = _app.video_dialog_seq();

    // Clicking extension again on the exact same link must reuse/focus the
    // already-open dialog instead of clearing and restarting extraction.
    assert!(request(&data, video_dialog_msg).ok);
    assert_eq!(_app.video_dialog_seq(), seq_first, "same URL must not restart active dialog");

    // Clicking extension on a different video URL restarts extraction cleanly.
    let other_video_msg = Message::new(
        Request::Add {
            url: "https://www.youtube.com/watch?v=oHg5SJYRHA0".into(),
            headers: BTreeMap::new(),
            filename: None,
            intercept: false,
            verified: false,
            open_dialog: true,
            media: false,
            subtitles: Vec::new(),
            thumbnail: None,
        },
        Some(Source::Extension),
    );
    assert!(request(&data, other_video_msg).ok);
    assert_ne!(_app.video_dialog_seq(), seq_first, "different URL must inspect the new video");

    // Captured embedded media stream (e.g. HLS .m3u8 with title hint + Referer)
    // opens the standalone video dialog even on non-extractor hosts.
    let seq_before_hls = _app.video_dialog_seq();
    let captured_hls_msg = Message::new(
        Request::Add {
            url: "https://cdn.justfingram.com/hls/abc/master.m3u8".into(),
            headers: BTreeMap::from([("Referer".into(), "https://justfingram.com/".into())]),
            filename: Some("Bigg Boss 20 17th December 2026".into()),
            intercept: false,
            verified: false,
            open_dialog: true,
            media: true,
            subtitles: Vec::new(),
            thumbnail: None,
        },
        Some(Source::Extension),
    );
    assert!(request(&data, captured_hls_msg).ok);
    assert!(_app.is_standalone_video_dialog_open(), "captured stream must open standalone VideoDialogWindow");
    assert_ne!(_app.video_dialog_seq(), seq_before_hls);

    _app.close_standalone_video_dialog();
    assert!(!_app.is_standalone_video_dialog_open());

    // An intercepted browser download with verified headers (`verified: true`)
    // skips blocking HTTP preflight and appears in SDM immediately even when
    // the remote server takes >1s to accept/respond.
    let stall_l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let stall_addr = stall_l.local_addr().unwrap();
    let _stall_srv = std::thread::spawn(move || {
        if let Ok((_s, _)) = stall_l.accept() {
            std::thread::sleep(Duration::from_secs(3));
        }
    });
    let t_verified = std::time::Instant::now();
    let fast_verified = request(
        &data,
        Message::new(
            Request::Add {
                url: format!("http://{stall_addr}/movie.mkv"),
                headers: BTreeMap::new(),
                filename: Some("movie.mkv".into()),
                intercept: true,
                verified: true,
                open_dialog: false,
                media: false,
                subtitles: Vec::new(),
                thumbnail: None,
            },
            Some(Source::Extension),
        ),
    );
    assert!(fast_verified.ok, "verified browser download must be accepted immediately");
    assert!(t_verified.elapsed() < Duration::from_millis(500), "verified intercept must not block on preflight: {:?}", t_verified.elapsed());
    assert_eq!(ui.get_downloads().row_data(0).unwrap().name, "movie.mkv");

    // "show" (second launch of the app) is accepted
    assert!(request(&data, Message::new(Request::Show, Some(Source::Cli))).ok);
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

    // Add requests serialize/deserialize both with and without extension subtitle & thumbnail hints.
    let no_subs: Message = serde_json::from_str(r#"{"type":"add","url":"https://e.com/v.mp4"}"#).unwrap();
    assert!(matches!(no_subs.req, Request::Add { subtitles, thumbnail, .. } if subtitles.is_empty() && thumbnail.is_none()));

    let with_subs: Message = serde_json::from_str(
        r#"{"type":"add","url":"https://e.com/master.m3u8","open_dialog":true,"media":true,"thumbnail":"https://img.e.com/poster.jpg","subtitles":[{"url":"https://e.com/en.vtt","lang":"en","name":"English","ext":"vtt"}]}"#,
    )
    .unwrap();
    assert!(matches!(
        &with_subs.req,
        Request::Add { open_dialog: true, media: true, subtitles, thumbnail, .. }
            if subtitles.len() == 1
                && subtitles[0].url == "https://e.com/en.vtt"
                && subtitles[0].ext.as_deref() == Some("vtt")
                && thumbnail.as_deref() == Some("https://img.e.com/poster.jpg")
    ));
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
    let d2 = dir.to_path_buf();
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
    let fail_dir = tmp("ipc-launch-fail");
    let r = ipc::ensure_running(&fail_dir, || Err(std::io::Error::other("no such app")), Duration::from_secs(3));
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
