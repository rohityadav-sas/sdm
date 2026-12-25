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
        0..=10 => "just now".into(),
        11..=59 => format!("{secs} seconds ago"),
        60..=119 => "1 minute ago".into(),
        120..=3599 => format!("{} minutes ago", secs / 60),
        3600..=7199 => "1 hour ago".into(),
        7200..=86399 => format!("{} hours ago", secs / 3600),
        86400..=172799 => "yesterday".into(),
        _ => format!("{} days ago", secs / 86400),
    }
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
        E::Network(n) if n.is_timeout() => "Connection timed out".into(),
        E::Network(n) if n.is_connect() => {
            let mut chain = String::new();
            let mut src: Option<&dyn std::error::Error> = Some(n);
            while let Some(s) = src {
                chain += &s.to_string().to_lowercase();
                src = s.source();
            }
            if ["dns", "lookup", "name or service"].iter().any(|k| chain.contains(k)) {
                "Can't find that server".into()
            } else {
                "Couldn't connect to the server".into()
            }
        }
        E::Network(_) => "Connection lost".into(),
        E::Io(_) => "Couldn't write to disk (full or no permission?)".into(),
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
}
