use crate::{Error, Result};
use percent_encoding::percent_decode_str;
use reqwest::header::{AUTHORIZATION, CONTENT_DISPOSITION, CONTENT_RANGE, CONTENT_TYPE, COOKIE, ETAG, HeaderMap, LAST_MODIFIED, PROXY_AUTHORIZATION, RANGE};
use reqwest::{Client, Response, StatusCode, Url};

pub(crate) struct Probe {
    pub final_url: String,
    /// Headers that may be sent to `final_url` (no credentials after a cross-origin redirect).
    pub headers: HeaderMap,
    pub total: Option<u64>,
    pub accepts_ranges: bool,
    pub filename: String,
    pub content_type: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// The probe's own response, still streaming from byte 0. The first worker
    /// (or the single-connection path) consumes it instead of asking again.
    pub body: Option<Response>,
}

impl Probe {
    pub(crate) fn is_html(&self) -> bool {
        self.content_type.as_deref().is_some_and(|ct| {
            let mime = ct.split(';').next().unwrap_or("").trim();
            mime.eq_ignore_ascii_case("text/html") || mime.eq_ignore_ascii_case("application/xhtml+xml")
        })
    }
}

/// Probe with an open-ended `Range: bytes=0-` (many servers reject HEAD). A 206
/// tells us the size and range support; either way the body is the start of the file.
pub(crate) async fn probe(client: &Client, url: &str, headers: &HeaderMap) -> Result<Probe> {
    let mut attempt = 0u32;
    let resp = loop {
        attempt += 1;
        match client.get(url).headers(headers.clone()).header(RANGE, "bytes=0-").send().await {
            Ok(r) => {
                let st = r.status();
                if matches!(st, StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE) && attempt < 4 {
                    let wait = r
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok())
                        .map(|s| s.min(5))
                        .unwrap_or_else(|| u64::from(attempt));
                    tokio::time::sleep(std::time::Duration::from_secs(wait.max(1))).await;
                    continue;
                }
                break r;
            }
            Err(e) if attempt < 3 && (e.is_timeout() || e.is_connect()) => {
                tokio::time::sleep(std::time::Duration::from_millis(250 * u64::from(attempt))).await;
            }
            Err(e) => return Err(e.into()),
        }
    };
    parse_probe_response(url, headers, resp)
}

/// Fast single-attempt probe without backoff sleeps (for interactive browser handoff).
pub(crate) async fn probe_once(client: &Client, url: &str, headers: &HeaderMap) -> Result<Probe> {
    let resp = client.get(url).headers(headers.clone()).header(RANGE, "bytes=0-").send().await?;
    parse_probe_response(url, headers, resp)
}

/// Parsed HTTP `Content-Range` header value (RFC 9110 §14.4, `bytes` unit).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentRange {
    /// `bytes <start>-<end>/<total|*>` with validated `start <= end` and `total.is_none_or(|t| end < t)`.
    Satisfied { start: u64, end: u64, total: Option<u64> },
    /// `bytes */<total>` (used in HTTP 416 Range Not Satisfiable).
    Unsatisfied { total: u64 },
}

/// Parse an HTTP `Content-Range` header using the `bytes` unit.
/// Rejects malformed values, reversed ranges (`start > end`), and out-of-bounds
/// ranges (`end >= total`).
pub fn parse_content_range(raw: &str) -> Option<ContentRange> {
    let raw = raw.trim();
    if raw.len() < 6 || !raw[..5].eq_ignore_ascii_case("bytes") {
        return None;
    }
    let rest = &raw[5..];
    if !rest.chars().next()?.is_ascii_whitespace() {
        return None;
    }
    let (range_part, total_part) = rest.trim_start().split_once('/')?;
    let range_part = range_part.trim();
    let total_part = total_part.trim();
    if range_part == "*" {
        let total = total_part.parse::<u64>().ok()?;
        return Some(ContentRange::Unsatisfied { total });
    }
    let (start_s, end_s) = range_part.split_once('-')?;
    let start = start_s.trim().parse::<u64>().ok()?;
    let end = end_s.trim().parse::<u64>().ok()?;
    if start > end {
        return None;
    }
    let total = if total_part == "*" {
        None
    } else {
        let t = total_part.parse::<u64>().ok()?;
        if end >= t {
            return None;
        }
        Some(t)
    };
    Some(ContentRange::Satisfied { start, end, total })
}

fn parse_probe_response(url: &str, headers: &HeaderMap, resp: Response) -> Result<Probe> {
    let status = resp.status();
    let h = resp.headers();
    let text = |name| h.get(name).and_then(|v| v.to_str().ok()).map(str::to_owned);
    let parsed_range = text(CONTENT_RANGE).as_deref().and_then(parse_content_range);

    let (total, accepts_ranges, keep) = match status {
        // 416 on "bytes=0-" is only a confirmed empty file when Content-Range is explicitly "bytes */0".
        StatusCode::RANGE_NOT_SATISFIABLE => match parsed_range {
            Some(ContentRange::Unsatisfied { total: 0 }) => (Some(0), false, false),
            _ => return Err(Error::Http(status)),
        },
        // 206 on "bytes=0-" must start at byte 0 and carry a valid total length;
        // never fall back to single-stream downloading a partial slice as complete.
        StatusCode::PARTIAL_CONTENT => match parsed_range {
            Some(ContentRange::Satisfied { start: 0, total: Some(t), .. }) => (Some(t), true, true),
            _ => return Err(Error::WrongRange),
        },
        s if s.is_success() => (resp.content_length(), false, true),
        s => return Err(Error::Http(s)),
    };
    // Many servers put raw UTF-8 here, which `to_str` rejects.
    let filename = h
        .get(CONTENT_DISPOSITION)
        .and_then(|v| filename_from_disposition(&String::from_utf8_lossy(v.as_bytes())))
        .or_else(|| filename_from_url(resp.url()))
        .map(|n| sanitize(&n))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "download".into());
    let mut headers = headers.clone();
    if Url::parse(url).is_ok_and(|u| u.origin() != resp.url().origin()) {
        for name in [AUTHORIZATION, COOKIE, PROXY_AUTHORIZATION] {
            headers.remove(name);
        }
    }
    Ok(Probe {
        headers,
        final_url: resp.url().to_string(),
        total,
        accepts_ranges,
        filename,
        content_type: text(CONTENT_TYPE),
        etag: text(ETAG),
        last_modified: text(LAST_MODIFIED),
        body: keep.then_some(resp),
    })
}

fn filename_from_disposition(cd: &str) -> Option<String> {
    let lower = cd.to_ascii_lowercase();
    if let Some(i) = lower.find("filename*=") {
        let v = cd[i + 10..].split(';').next()?.trim().trim_matches('"');
        let v = v.splitn(3, '\'').last()?;
        return Some(percent_decode_str(v).decode_utf8_lossy().into_owned());
    }
    let i = lower.find("filename=")?;
    let v = cd[i + 9..].trim_start();
    // A quoted name may itself contain ';'.
    let name = match v.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?,
        None => v.split(';').next()?.trim(),
    };
    Some(name.to_string())
}

fn filename_from_url(url: &Url) -> Option<String> {
    let seg = url.path_segments()?.next_back().filter(|s| !s.is_empty())?;
    Some(percent_decode_str(seg).decode_utf8_lossy().into_owned())
}

/// A clean display/file name for a URL that hasn't been probed yet.
pub fn name_from_url(url: &str) -> String {
    Url::parse(url.trim())
        .ok()
        .and_then(|u| filename_from_url(&u))
        .map(|n| sanitize(&n))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "download".into())
}

const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4",
    "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

fn is_bidi_or_format(c: char) -> bool {
    matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// A server-supplied name must never escape the download folder or break on any OS.
pub fn sanitize(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|&c| !is_bidi_or_format(c))
        .map(|c| if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() { '_' } else { c })
        .collect();
    let mut n = cleaned.trim().trim_matches('.').trim().to_string();
    // Keep names well under common 255-byte limits, preserving the extension.
    if n.len() > 180 {
        let (stem, ext) = match n.rfind('.') {
            Some(i) if n.len() - i <= 12 => (&n[..i], &n[i..]),
            _ => (n.as_str(), ""),
        };
        let cut = stem.floor_char_boundary(180usize.saturating_sub(ext.len()));
        n = format!("{}{}", &stem[..cut], ext);
    }
    if RESERVED.contains(&n.split('.').next().unwrap_or("").to_ascii_uppercase().as_str()) {
        n.insert(0, '_');
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_escape_the_folder() {
        assert_eq!(sanitize("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(sanitize(".."), "");
        assert_eq!(sanitize("..\\..\\evil.exe"), "_.._evil.exe");
        assert_eq!(sanitize("/abs/path.txt"), "_abs_path.txt");
        assert_eq!(sanitize("  report.pdf  "), "report.pdf");
        assert_eq!(sanitize("a\nb.txt"), "a_b.txt");
        assert_eq!(sanitize("invoice_\u{202E}fdp.exe"), "invoice_fdp.exe");
    }

    #[test]
    fn long_and_reserved_names() {
        let n = sanitize(&format!("{}.tar.gz", "x".repeat(400)));
        assert!(n.len() <= 180 && n.ends_with(".gz"), "{n}");
        let n = sanitize(&format!("{}.zip", "é".repeat(300)));
        assert!(n.len() <= 180 && n.ends_with(".zip"));
        assert_eq!(sanitize("CON.txt"), "_CON.txt");
        assert_eq!(sanitize("nul"), "_nul");
        assert_eq!(sanitize("console.txt"), "console.txt");
    }

    #[test]
    fn content_disposition_variants() {
        assert_eq!(filename_from_disposition("attachment; filename=\"a b.zip\"").unwrap(), "a b.zip");
        assert_eq!(filename_from_disposition("attachment; filename*=UTF-8''caf%C3%A9.txt").unwrap(), "café.txt");
        assert_eq!(filename_from_disposition("inline; filename=plain.bin; size=3").unwrap(), "plain.bin");
        assert!(filename_from_disposition("attachment").is_none());
    }

    #[test]
    fn names_from_urls() {
        assert_eq!(name_from_url("https://a.com/x/My%20File.zip?token=1"), "My File.zip");
        assert_eq!(name_from_url("https://a.com/"), "download");
        assert_eq!(name_from_url("https://a.com/caf%C3%A9%2Bbar.txt"), "café+bar.txt");
        assert_eq!(name_from_url("https://a.com/100%25.zip"), "100%.zip");
        assert_eq!(name_from_url("https://a.com/bad%zz%"), "bad%zz%");
        assert_eq!(name_from_url("https://a.com/file%€name.bin"), "file%€name.bin");
        assert_eq!(name_from_url("https://a.com/a%2Fb%3F.txt"), "a_b_.txt");
    }

    #[test]
    fn content_range_parsing_validates_bounds_and_formats() {
        assert_eq!(parse_content_range("bytes 0-99/100"), Some(ContentRange::Satisfied { start: 0, end: 99, total: Some(100) }));
        assert_eq!(parse_content_range("BYTES 4-6/*"), Some(ContentRange::Satisfied { start: 4, end: 6, total: None }));
        assert_eq!(parse_content_range("bytes */0"), Some(ContentRange::Unsatisfied { total: 0 }));
        assert_eq!(parse_content_range("bytes */42"), Some(ContentRange::Unsatisfied { total: 42 }));
        // Invalid or out-of-bounds values must be rejected.
        assert_eq!(parse_content_range(""), None);
        assert_eq!(parse_content_range("items 0-9/10"), None);
        assert_eq!(parse_content_range("bytes 10-5/100"), None);
        assert_eq!(parse_content_range("bytes 0-100/100"), None);
        assert_eq!(parse_content_range("bytes 0-0/0"), None);
        assert_eq!(parse_content_range("bytes */*"), None);
    }
}
