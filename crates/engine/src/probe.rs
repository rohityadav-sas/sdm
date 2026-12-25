use crate::{Error, Result};
use percent_encoding::percent_decode_str;
use reqwest::header::{AUTHORIZATION, CONTENT_DISPOSITION, CONTENT_RANGE, CONTENT_TYPE, COOKIE, ETAG, HeaderMap, LAST_MODIFIED, PROXY_AUTHORIZATION, RANGE};
use reqwest::{Client, Response, StatusCode, Url};

use std::time::{SystemTime, UNIX_EPOCH};

/// Parsed expiration metadata from signed CDN/object-storage URLs
/// (AWS S3 SigV4/SigV2, GCS, Azure SAS, CloudFront, Akamai).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UrlExpiry {
    /// Explicit TTL in seconds (e.g. `X-Amz-Expires=30`), when declared in the URL.
    pub declared_ttl_secs: Option<u64>,
    /// Unix epoch timestamp (seconds) when the signature expires.
    pub expires_epoch: u64,
}

impl UrlExpiry {
    pub fn remaining_secs(self, now_epoch: u64) -> u64 {
        self.expires_epoch.saturating_sub(now_epoch)
    }

    pub fn is_expired(self, now_epoch: u64) -> bool {
        self.expires_epoch <= now_epoch
    }

    /// Remaining seconds capped by `declared_ttl_secs` so short-TTL signatures
    /// (such as `X-Amz-Expires=30`) are still recognized even with local clock skew.
    pub fn effective_remaining_secs(self, now_epoch: u64) -> u64 {
        let rem = self.remaining_secs(now_epoch);
        match self.declared_ttl_secs {
            Some(ttl) => rem.min(ttl),
            None => rem,
        }
    }
}

pub(crate) fn now_unix_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Convert a UTC civil date/time to Unix epoch seconds (Howard Hinnant's algorithm).
fn utc_to_epoch(year: i64, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> Option<u64> {
    if !(1970..=2100).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe as i64 - 719_468;
    if days < 0 {
        return None;
    }
    Some((days as u64) * 86_400 + u64::from(hour) * 3_600 + u64::from(min) * 60 + u64::from(sec))
}

fn parse_compact_utc(s: &str) -> Option<u64> {
    // e.g. "20261224T151811Z"
    let b = s.as_bytes();
    if b.len() != 16 || b[8] != b'T' || b[15] != b'Z' {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[4..6].parse().ok()?;
    let day: u32 = s[6..8].parse().ok()?;
    let hour: u32 = s[9..11].parse().ok()?;
    let min: u32 = s[11..13].parse().ok()?;
    let sec: u32 = s[13..15].parse().ok()?;
    utc_to_epoch(year, month, day, hour, min, sec)
}

fn parse_iso_utc(s: &str) -> Option<u64> {
    // e.g. "2026-12-24T15:18:11Z" or "2026-12-24"
    if s.len() < 10 {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    if s.len() >= 19 && matches!(s.as_bytes().get(10), Some(b'T' | b' ')) {
        let hour: u32 = s.get(11..13)?.parse().ok()?;
        let min: u32 = s.get(14..16)?.parse().ok()?;
        let sec: u32 = s.get(17..19)?.parse().ok()?;
        utc_to_epoch(year, month, day, hour, min, sec)
    } else {
        utc_to_epoch(year, month, day, 23, 59, 59)
    }
}

/// Extract expiration information from common signed download URLs.
pub fn parse_url_expiry(raw_url: &str, now_epoch: u64) -> Option<UrlExpiry> {
    let url = Url::parse(raw_url).ok()?;
    let mut amz_date: Option<u64> = None;
    let mut amz_expires: Option<u64> = None;
    let mut goog_date: Option<u64> = None;
    let mut goog_expires: Option<u64> = None;
    let mut azure_se: Option<u64> = None;
    let mut epoch_exp: Option<u64> = None;

    for (k, v) in url.query_pairs() {
        let kl = k.to_ascii_lowercase();
        let val = v.trim();
        match kl.as_str() {
            "x-amz-date" => amz_date = parse_compact_utc(val),
            "x-amz-expires" => amz_expires = val.parse::<u64>().ok().filter(|&n| n > 0),
            "x-goog-date" => goog_date = parse_compact_utc(val),
            "x-goog-expires" => goog_expires = val.parse::<u64>().ok().filter(|&n| n > 0),
            "se" => azure_se = parse_iso_utc(val),
            "expires" | "exp" => {
                if let Ok(n) = val.parse::<u64>()
                    && (1_500_000_000..=4_102_444_800).contains(&n)
                {
                    epoch_exp = Some(epoch_exp.map_or(n, |cur| cur.min(n)));
                }
            }
            "hdnts" | "hdnea" => {
                for tok in val.split('~') {
                    if let Some(rest) = tok.strip_prefix("exp=")
                        && let Ok(n) = rest.parse::<u64>()
                        && (1_500_000_000..=4_102_444_800).contains(&n)
                    {
                        epoch_exp = Some(epoch_exp.map_or(n, |cur| cur.min(n)));
                    }
                }
            }
            _ => {}
        }
    }

    if let Some(ttl) = amz_expires {
        let expires_epoch = amz_date.map_or_else(|| now_epoch.saturating_add(ttl), |d| d.saturating_add(ttl));
        return Some(UrlExpiry { declared_ttl_secs: Some(ttl), expires_epoch });
    }
    if let Some(ttl) = goog_expires {
        let expires_epoch = goog_date.map_or_else(|| now_epoch.saturating_add(ttl), |d| d.saturating_add(ttl));
        return Some(UrlExpiry { declared_ttl_secs: Some(ttl), expires_epoch });
    }
    if let Some(exp) = azure_se {
        return Some(UrlExpiry { declared_ttl_secs: None, expires_epoch: exp });
    }
    epoch_exp.map(|expires_epoch| UrlExpiry { declared_ttl_secs: None, expires_epoch })
}

pub fn is_url_expired(raw_url: &str) -> bool {
    let now = now_unix_secs();
    parse_url_expiry(raw_url, now).is_some_and(|e| e.is_expired(now))
}

fn is_ephemeral_sig_param(key_lower: &str) -> bool {
    key_lower.starts_with("x-amz-")
        || key_lower.starts_with("x-goog-")
        || matches!(
            key_lower,
            "signature"
                | "sig"
                | "expires"
                | "exp"
                | "policy"
                | "key-pair-id"
                | "se"
                | "st"
                | "sp"
                | "sr"
                | "sv"
                | "spr"
                | "si"
                | "hdnts"
                | "hdnea"
                | "token"
                | "auth"
                | "response-cache-control"
        )
}

/// Stable identity for an expiring signed URL (S3, GCS, Azure SAS, CloudFront, Akamai)
/// with ephemeral signature/expiry query parameters removed. Returns `None` for ordinary URLs.
pub fn canonical_signed_url(raw_url: &str) -> Option<String> {
    parse_url_expiry(raw_url, now_unix_secs())?;
    let mut url = Url::parse(raw_url).ok()?;
    let mut kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !is_ephemeral_sig_param(&k.to_ascii_lowercase()))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    kept.sort();
    url.set_query(None);
    if !kept.is_empty() {
        let mut pairs = url.query_pairs_mut();
        for (k, v) in kept {
            pairs.append_pair(&k, &v);
        }
    }
    url.set_fragment(None);
    Some(url.to_string())
}

/// True when both URLs are expiring signed URLs pointing to the exact same underlying resource.
pub fn same_signed_resource(a: &str, b: &str) -> bool {
    let Some(ca) = canonical_signed_url(a) else {
        return false;
    };
    canonical_signed_url(b).is_some_and(|cb| ca == cb)
}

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

const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Probe with an open-ended `Range: bytes=0-` (many servers reject HEAD). A 206
/// tells us the size and range support; either way the body is the start of the file.
pub(crate) async fn probe(client: &Client, url: &str, headers: &HeaderMap) -> Result<Probe> {
    let mut attempt = 0u32;
    let resp = loop {
        attempt += 1;
        match tokio::time::timeout(PROBE_TIMEOUT, client.get(url).headers(headers.clone()).header(RANGE, "bytes=0-").send()).await {
            Ok(Ok(r)) => {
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
            Ok(Err(e)) if attempt < 3 && (e.is_timeout() || e.is_connect()) => {
                tokio::time::sleep(std::time::Duration::from_millis(250 * u64::from(attempt))).await;
            }
            Err(_) if attempt < 3 => {
                tokio::time::sleep(std::time::Duration::from_millis(250 * u64::from(attempt))).await;
            }
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => return Err(Error::Stalled),
        }
    };
    parse_probe_response(url, headers, resp)
}

/// Fast single-attempt probe without backoff sleeps (for interactive browser handoff).
pub(crate) async fn probe_once(client: &Client, url: &str, headers: &HeaderMap) -> Result<Probe> {
    let resp = tokio::time::timeout(PROBE_TIMEOUT, client.get(url).headers(headers.clone()).header(RANGE, "bytes=0-").send())
        .await
        .map_err(|_| Error::Stalled)??;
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
        StatusCode::FORBIDDEN if is_url_expired(resp.url().as_str()) || is_url_expired(url) => return Err(Error::LinkExpired),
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

    #[test]
    fn url_expiry_parsing() {
        let now = utc_to_epoch(2026, 12, 24, 15, 18, 20).unwrap();
        let s3 = "https://prod-tf-ui.s3.amazonaws.com/f.deb?X-Amz-Date=20261224T151811Z&X-Amz-Expires=30&X-Amz-Signature=abc";
        let exp = parse_url_expiry(s3, now).unwrap();
        assert_eq!(exp.declared_ttl_secs, Some(30));
        assert_eq!(exp.remaining_secs(now), 21);
        assert!(!exp.is_expired(now));
        assert!(exp.is_expired(now + 21));

        let gcs = "https://storage.googleapis.com/b/f?X-Goog-Date=20261224T151811Z&X-Goog-Expires=60";
        let g = parse_url_expiry(gcs, now).unwrap();
        assert_eq!(g.declared_ttl_secs, Some(60));
        assert_eq!(g.remaining_secs(now), 51);

        let cf = format!("https://d1.cloudfront.net/f.zip?Expires={}&Signature=x", now + 45);
        assert_eq!(parse_url_expiry(&cf, now).unwrap().remaining_secs(now), 45);

        let az = "https://acct.blob.core.windows.net/c/f.bin?se=2026-12-24T15:19:00Z&sig=x";
        assert_eq!(parse_url_expiry(az, now).unwrap().remaining_secs(now), 40);

        let ak = format!("https://cdn.example.com/f.bin?hdnts=st=1700000000~exp={}~acl=/*", now + 90);
        assert_eq!(parse_url_expiry(&ak, now).unwrap().remaining_secs(now), 90);

        assert_eq!(parse_url_expiry("https://example.com/plain.iso", now), None);

        let s3_a = "https://prod-tf-ui.s3.amazonaws.com/f.deb?response-cache-control=no-cache&X-Amz-Date=20261224T151811Z&X-Amz-Expires=30&X-Amz-Signature=aaa";
        let s3_b = "https://prod-tf-ui.s3.amazonaws.com/f.deb?X-Amz-Date=20261224T154500Z&X-Amz-Expires=30&X-Amz-Signature=bbb";
        let s3_other = "https://prod-tf-ui.s3.amazonaws.com/other.deb?X-Amz-Date=20261224T154500Z&X-Amz-Expires=30&X-Amz-Signature=bbb";
        assert!(same_signed_resource(s3_a, s3_b));
        assert!(!same_signed_resource(s3_a, s3_other));
        assert!(!same_signed_resource("https://example.com/a.bin?v=1", "https://example.com/a.bin?v=2"));
    }
}
