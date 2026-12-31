//! Text shown in the UI.
use crate::FileKind;

pub fn kind_of(name: &str) -> FileKind {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "zip" | "rar" | "7z" | "tar" | "gz" | "xz" | "bz2" | "zst" | "iso" => FileKind::Archive,
        "mp4" | "mkv" | "avi" | "mov" | "webm" => FileKind::Video,
        "mp3" | "flac" | "wav" | "ogg" | "m4a" | "aac" | "opus" => FileKind::Audio,
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" => FileKind::Image,
        "pdf" | "doc" | "docx" | "txt" | "epub" | "xls" | "xlsx" | "ppt" | "pptx" => FileKind::Doc,
        "exe" | "msi" | "deb" | "rpm" | "appimage" | "dmg" | "apk" => FileKind::App,
        _ => FileKind::Other,
    }
}

fn fmt_scaled(b: f64, decimals: usize) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let (mut v, mut i) = (b.max(0.0), 0);
    while v >= 1024.0 && i < 4 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{} B", v as u64)
    } else {
        format!("{v:.decimals$} {}", UNITS[i])
    }
}

pub fn fmt_size(b: u64) -> String {
    fmt_scaled(b as f64, 2)
}

pub fn fmt_speed(bps: f64) -> String {
    format!("{}/s", fmt_scaled(bps, 2))
}

pub fn fmt_percent(progress: f32) -> String {
    format!("{:.2}%", progress.clamp(0.0, 1.0) * 100.0)
}

pub fn fmt_eta(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s left"),
        60..=3599 => format!("{}m {:02}s left", secs / 60, secs % 60),
        _ => format!("{}h {:02}m left", secs / 3600, (secs % 3600) / 60),
    }
}

pub fn fmt_ago(secs: u64) -> String {
    match secs {
        0..=10 => "Just now".into(),
        11..=59 => format!("{secs}s ago"),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86399 => format!("{}h ago", secs / 3600),
        86400..=172799 => "Yesterday".into(),
        _ => format!("{}d ago", secs / 86400),
    }
}

/// Non-blocking in-kernel routing table probe (UDP `connect()` sends zero packets).
/// Returns `true` when an active IPv4 or IPv6 default/public route exists, and `false`
/// when the device has no network connection (no Wi-Fi, Ethernet, or USB tethering).
pub fn has_network_route() -> bool {
    if std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| s.connect("1.1.1.1:80"))
        .is_ok()
    {
        return true;
    }
    std::net::UdpSocket::bind("[::]:0")
        .and_then(|s| s.connect("[2606:4700:4700::1111]:80"))
        .is_ok()
}

fn is_loopback_url(url: Option<&engine::Url>) -> bool {
    url.and_then(|u| u.host_str())
        .is_some_and(|h| h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1" || h == "[::1]")
}

fn classify_connect_error(chain_lower: &str, is_loopback: bool, online: bool) -> &'static str {
    if ["network is unreachable", "network is down", "unreachable network", "no route to host"]
        .iter()
        .any(|k| chain_lower.contains(k))
    {
        return "No internet connection";
    }
    if chain_lower.contains("temporary failure in name resolution") {
        return "No internet connection";
    }
    if !is_loopback && !chain_lower.contains("connection refused") && !online {
        return "No internet connection";
    }
    if ["dns", "lookup", "name or service", "no such host", "getaddrinfo"]
        .iter()
        .any(|k| chain_lower.contains(k))
    {
        "Can't find that server"
    } else {
        "Couldn't connect to the server"
    }
}

fn classify_external_offline(msg: &str, online: bool) -> Option<&'static str> {
    let low = msg.to_ascii_lowercase();
    if [
        "network is unreachable",
        "network is down",
        "unreachable network",
        "temporary failure in name resolution",
    ]
    .iter()
    .any(|k| low.contains(k))
    {
        return Some("No internet connection");
    }
    if !online
        && [
            "failed to resolve",
            "getaddrinfo failed",
            "name or service not known",
            "nodename nor servname",
            "urlopen error",
            "could not resolve host",
        ]
        .iter()
        .any(|k| low.contains(k))
    {
        return Some("No internet connection");
    }
    None
}

/// Short, human-friendly text for an engine error.
pub fn friendly(e: &engine::Error) -> String {
    use engine::Error as E;
    match e {
        E::LinkExpired => "Download link expired — click the link again to resume".into(),
        E::Http(s) => match s.as_u16() {
            403 => "Server refused access (403)".into(),
            404 => "File not found (404)".into(),
            429 | 503 => "Server is busy (too many connections)".into(),
            code => format!("Server error ({code})"),
        },
        E::Network(n) if n.is_timeout() => {
            if !is_loopback_url(n.url()) && !has_network_route() {
                "No internet connection".into()
            } else {
                "Connection timed out".into()
            }
        }
        E::Network(n) if n.is_connect() => {
            let mut chain = String::new();
            let mut src: Option<&dyn std::error::Error> = Some(n);
            while let Some(s) = src {
                chain += &s.to_string().to_lowercase();
                src = s.source();
            }
            classify_connect_error(&chain, is_loopback_url(n.url()), has_network_route()).into()
        }
        E::Network(n) => {
            if !is_loopback_url(n.url()) && !has_network_route() {
                "No internet connection".into()
            } else {
                "Connection lost".into()
            }
        }
        E::Io(_) => "Couldn't write to disk (full or no permission?)".into(),
        E::External(msg) => classify_external_offline(msg, has_network_route())
            .map(str::to_string)
            .unwrap_or_else(|| msg.clone()),
        other => other.to_string(),
    }
}

pub fn is_http_link(s: &str) -> bool {
    engine::Url::parse(s.trim()).is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.host().is_some())
}

/// Every http(s) link found in a block of text (one per whitespace-separated token).
pub fn links_in(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|t| t.trim_matches(|c| matches!(c, '"' | '\'' | '<' | '>' | '(')).trim_end_matches([',', ';', ')', '.']))
        .filter(|t| is_http_link(t))
        .map(str::to_string)
        .take(25)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn formatting_and_links() {
        assert_eq!(links_in("see https://a.com/1.zip and\nhttp://b.org/2.iso, not-a-link (https://c.net/x)."), vec![
            "https://a.com/1.zip",
            "http://b.org/2.iso",
            "https://c.net/x"
        ]);
        assert!(!is_http_link("javascript:alert(1)") && !is_http_link("ftp://a.com/x") && !is_http_link("https://"));
        assert_eq!(kind_of("movie.MKV"), FileKind::Video);
        assert_eq!(kind_of("iso"), FileKind::Other);
        assert_eq!(fmt_size(1536), "1.50 KB");
        assert_eq!(fmt_size(10), "10 B");
        assert_eq!(fmt_size(2u64 << 40), "2.00 TB");
        assert_eq!(fmt_speed(0.0), "0 B/s");
        assert_eq!(fmt_speed(1536.0), "1.50 KB/s");
        assert_eq!(fmt_speed(5_892_997.0), "5.62 MB/s");
        assert_eq!(fmt_percent(0.0), "0.00%");
        assert_eq!(fmt_percent(0.0425), "4.25%");
        assert_eq!(fmt_percent(1.0), "100.00%");
        assert_eq!(fmt_eta(3725), "1h 02m left");
        assert_eq!(friendly(&engine::Error::Http(engine::StatusCode::NOT_FOUND)), "File not found (404)");
    }

    #[test]
    fn offline_vs_dns_error_classification() {
        // Offline (no Wi-Fi / USB tethering): DNS lookup / unreachable errors report "No internet connection".
        assert_eq!(
            classify_connect_error("dns error: failed to lookup address information: temporary failure in name resolution", false, true),
            "No internet connection"
        );
        assert_eq!(
            classify_connect_error("dns error: failed to lookup address information: name or service not known", false, false),
            "No internet connection"
        );
        assert_eq!(
            classify_connect_error("tcp connect error: network is unreachable (os error 101)", false, false),
            "No internet connection"
        );
        assert_eq!(
            classify_connect_error("dns error: failed to lookup address information: no such host is known", false, false),
            "No internet connection"
        );

        // Online with genuinely nonexistent host still reports "Can't find that server".
        assert_eq!(
            classify_connect_error("dns error: failed to lookup address information: name or service not known", false, true),
            "Can't find that server"
        );

        // Loopback or explicit connection refused never falsely reports "No internet connection".
        assert_eq!(
            classify_connect_error("tcp connect error: connection refused (os error 111)", false, false),
            "Couldn't connect to the server"
        );
        assert_eq!(
            classify_connect_error("tcp connect error: connection refused (os error 111)", true, false),
            "Couldn't connect to the server"
        );

        // yt-dlp subprocess offline errors also map cleanly to "No internet connection".
        assert_eq!(
            classify_external_offline("ERROR: Unable to download webpage: <urlopen error [Errno -3] Temporary failure in name resolution>", true),
            Some("No internet connection")
        );
        assert_eq!(
            classify_external_offline("ERROR: Failed to resolve 'youtube.com' ([Errno 11001] getaddrinfo failed)", false),
            Some("No internet connection")
        );
        assert_eq!(
            classify_external_offline("ERROR: Video unavailable", false),
            None
        );
    }
}
