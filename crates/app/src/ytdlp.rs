//! Hybrid video download support powered by `yt-dlp` + `ffmpeg` + SDM's `engine`.
//!
//! * Uses only SDM's self-managed binaries (`yt-dlp`, `ffmpeg`, `deno`) inside
//!   `managed_tools_dir()`—never falls back to system packages or `PATH`.
//! * Extracts stream URLs with `yt-dlp -J`, then downloads direct HTTP/HTTPS
//!   video & audio tracks in parallel using SDM's multi-connection `engine` and
//!   remuxes with `ffmpeg -c copy` (zero re-encoding).
//! * Falls back to `yt-dlp` subprocess for HLS/segmented streams with live progress.

use engine::{CancellationToken, Client, Error, Info, Outcome, RateLimiter, Stats, Target};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{BufReader as StdBufReader, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::Relaxed};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::task::JoinSet;

pub mod phase {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
    use std::time::Instant;

    pub const IDLE: u8 = 0;
    pub const INSTALLING: u8 = 1;
    pub const EXTRACTING: u8 = 2;
    pub const MERGING: u8 = 3;

    // Temporary diagnostic tags packed into the upper nibble so UI shows SDM vs yt-dlp.
    const PHASE_MASK: u8 = 0x0F;
    const BACKEND_MASK: u8 = 0xF0;
    pub const BACKEND_SDM: u8 = 0x10;
    pub const BACKEND_SDM_HLS: u8 = 0x20;
    pub const BACKEND_YTDLP: u8 = 0x30;

    /// Live phase + current extraction/cooldown step shown in the UI row.
    pub struct Phase {
        packed: AtomicU8,
        detail: Mutex<(String, Option<&'static str>, Instant)>,
    }

    impl Phase {
        pub fn new(stage: u8) -> Self {
            Self {
                packed: AtomicU8::new(stage & PHASE_MASK),
                detail: Mutex::new((String::new(), None, Instant::now())),
            }
        }

        pub fn idle() -> Self {
            Self::new(IDLE)
        }

        pub fn stage(&self) -> u8 {
            self.packed.load(Relaxed) & PHASE_MASK
        }

        pub fn backend_label(&self) -> Option<&'static str> {
            backend_label(self.packed.load(Relaxed))
        }

        pub fn set_stage(&self, stage: u8) {
            super::update_packed(&self.packed, PHASE_MASK, stage);
            self.clear_detail();
        }

        pub fn clear_detail(&self) {
            if let Ok(mut g) = self.detail.lock() {
                g.0.clear();
                g.1 = None;
                g.2 = Instant::now();
            }
        }

        pub fn set_backend(&self, backend: u8) {
            super::update_packed(&self.packed, BACKEND_MASK, backend);
        }

        pub fn set_detail(&self, msg: impl Into<String>) {
            let next = msg.into();
            if let Ok(mut g) = self.detail.lock()
                && (g.0 != next || g.1.is_some())
            {
                g.0 = next;
                g.1 = None;
                g.2 = Instant::now();
            }
        }

        pub fn set_step(&self, tool: &'static str, msg: impl Into<String>) {
            let next = msg.into();
            if let Ok(mut g) = self.detail.lock()
                && (g.0 != next || g.1 != Some(tool))
            {
                g.0 = next;
                g.1 = Some(tool);
                g.2 = Instant::now();
            }
        }

        pub fn status_text(&self) -> Option<String> {
            let g = self.detail.lock().ok()?;
            let msg = g.0.trim();
            if msg.is_empty() {
                return None;
            }
            let secs = g.2.elapsed().as_secs();
            Some(if secs >= 2 { format!("{msg} ({secs}s)…") } else { format!("{msg}…") })
        }
    }

    pub fn stage(v: u8) -> u8 {
        v & PHASE_MASK
    }

    pub fn backend_label(v: u8) -> Option<&'static str> {
        match v & BACKEND_MASK {
            BACKEND_SDM => Some("SDM"),
            BACKEND_SDM_HLS => Some("HLS"),
            BACKEND_YTDLP => Some("yt-dlp"),
            _ => None,
        }
    }
}

fn update_packed(phase: &AtomicU8, mask: u8, bits: u8) {
    let mut cur = phase.load(Relaxed);
    while let Err(v) = phase.compare_exchange_weak(cur, (cur & !mask) | (bits & mask), Relaxed, Relaxed) {
        cur = v;
    }
}

fn set_stage(phase: &phase::Phase, stage: u8) {
    phase.set_stage(stage);
}

fn set_backend(phase: &phase::Phase, backend: u8) {
    phase.set_backend(backend);
}

fn set_step(phase: Option<&phase::Phase>, tool: &'static str, msg: &str) {
    if let Some(p) = phase {
        p.set_step(tool, msg);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum Quality {
    Best = 0,
    P1080 = 1,
    P720 = 2,
    P480 = 3,
    Audio = 4,
}

impl Quality {
    pub fn from_i32(v: i32) -> Self {
        match v {
            1 => Self::P1080,
            2 => Self::P720,
            3 => Self::P480,
            4 => Self::Audio,
            _ => Self::Best,
        }
    }

    pub fn format_expr(self) -> &'static str {
        match self {
            Self::Best => "bv*+ba/b",
            Self::P1080 => "bv*[height<=1080]+ba/b[height<=1080]/bv*+ba/b",
            Self::P720 => "bv*[height<=720]+ba/b[height<=720]/bv*+ba/b",
            Self::P480 => "bv*[height<=480]+ba/b[height<=480]/bv*+ba/b",
            Self::Audio => "ba/b",
        }
    }
}

const DIRECT_EXTS: &[&str] = &[
    "zip", "rar", "7z", "tar", "gz", "xz", "bz2", "zst", "iso", "img", "exe", "msi", "dmg", "deb", "rpm", "appimage", "apk", "pdf", "doc",
    "docx", "xls", "xlsx", "ppt", "pptx", "epub", "mp4", "mkv", "avi", "mov", "webm", "flv", "ts", "mp3", "flac", "wav", "ogg", "m4a",
    "aac", "opus", "png", "jpg", "jpeg", "gif", "webp", "svg", "json", "csv", "txt", "bin",
];

const VIDEO_HOSTS: &[&str] = &[
    "youtube.com",
    "youtu.be",
    "youtube-nocookie.com",
    "vimeo.com",
    "twitch.tv",
    "dailymotion.com",
    "dai.ly",
    "tiktok.com",
    "soundcloud.com",
    "bandcamp.com",
    "rumble.com",
    "kick.com",
    "streamable.com",
    "loom.com",
    "odysee.com",
    "bilibili.com",
    "b23.tv",
    "fb.watch",
    "v.redd.it",
];

fn host_matches(host: &str, domain: &str) -> bool {
    host == domain || host.ends_with(&format!(".{domain}"))
}

// Meta/internal pseudo-extractors, cloud file hosts, and path-gated social platforms
// (the social platforms use path rules below so profiles don't trigger video capture).
const SKIP_EXTRACTOR_TOKENS: &[&str] = &[
    "generic",
    "html5",
    "rtmp",
    "blob",
    "testurl",
    "commonmistakes",
    "viewsource",
    "unicodebom",
    "drm",
    "piracy",
    "href.li",
    "video.google",
    "wikimedia.org",
    "dropbox",
    "googledrive",
    "box",
    "sharepoint",
    "owncloud",
    "yandexdisk",
    "apple",
    "ebay",
    "alibaba",
    "steam",
    "linkedin",
    "pinterest",
    "twitter",
    "reddit",
    "instagram",
    "facebook",
];

#[derive(Default, Clone)]
struct ExtractorIndex {
    stamp: String,
    domains: HashSet<String>,
    names: HashSet<String>,
}

#[derive(Serialize, Deserialize)]
struct ExtractorCache {
    stamp: String,
    domains: Vec<String>,
    names: Vec<String>,
}

fn extractor_index() -> &'static RwLock<Option<ExtractorIndex>> {
    static IDX: OnceLock<RwLock<Option<ExtractorIndex>>> = OnceLock::new();
    IDX.get_or_init(|| RwLock::new(None))
}

fn binary_stamp(exe: &Path) -> String {
    let Ok(meta) = std::fs::metadata(exe) else {
        return String::new();
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}:{mtime}", meta.len())
}

/// Parse the full output of `yt-dlp --list-extractors` into dotted domain rules
/// and root extractor names.
pub fn parse_extractor_list(stdout: &str) -> (HashSet<String>, HashSet<String>) {
    let mut domains = HashSet::new();
    let mut names = HashSet::new();
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let line = line
            .strip_suffix("(CURRENTLY BROKEN)")
            .unwrap_or(line)
            .trim();
        let root = line.split(':').next().unwrap_or("").trim();
        let lower = root.to_ascii_lowercase();
        if lower.is_empty() || SKIP_EXTRACTOR_TOKENS.contains(&lower.as_str()) {
            continue;
        }
        if lower.contains('.') {
            domains.insert(lower);
        } else {
            let norm: String = lower.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
            if norm.len() >= 4 && !SKIP_EXTRACTOR_TOKENS.contains(&norm.as_str()) {
                names.insert(norm);
            }
        }
    }
    (domains, names)
}

fn extractor_cache_path() -> PathBuf {
    managed_tools_dir().join("extractors.json")
}

fn load_extractor_cache(stamp: &str) -> Option<ExtractorIndex> {
    let bytes = std::fs::read(extractor_cache_path()).ok()?;
    let cache: ExtractorCache = serde_json::from_slice(&bytes).ok()?;
    if cache.stamp != stamp || (cache.domains.is_empty() && cache.names.is_empty()) {
        return None;
    }
    Some(ExtractorIndex {
        stamp: cache.stamp,
        domains: cache.domains.into_iter().collect(),
        names: cache.names.into_iter().collect(),
    })
}

/// Refresh the cached `yt-dlp --list-extractors` index from SDM's managed `yt-dlp`
/// binary if missing or outdated (for example, right after updating `yt-dlp`).
pub fn refresh_extractors_if_stale() {
    let Some(exe) = find_tool("yt-dlp") else {
        return;
    };
    let stamp = binary_stamp(&exe);
    if stamp.is_empty() {
        return;
    }
    if let Ok(guard) = extractor_index().read()
        && guard.as_ref().is_some_and(|idx| idx.stamp == stamp)
    {
        return;
    }
    if let Some(cached) = load_extractor_cache(&stamp) {
        if let Ok(mut guard) = extractor_index().write() {
            *guard = Some(cached);
        }
        return;
    }
    refresh_extractors_from_exe(&exe, &stamp);
}

pub fn refresh_extractors_now() {
    let Some(exe) = find_tool("yt-dlp") else {
        return;
    };
    let stamp = binary_stamp(&exe);
    if !stamp.is_empty() {
        refresh_extractors_from_exe(&exe, &stamp);
    }
}

/// Export the full dynamic extractor domain/name lists (plus baseline `VIDEO_HOSTS`)
/// for fast O(1) matching in the browser extension.
pub fn export_extractor_lists() -> (String, Vec<String>, Vec<String>) {
    refresh_extractors_if_stale();
    let mut domains: HashSet<String> = VIDEO_HOSTS.iter().map(|s| (*s).to_string()).collect();
    let mut names = HashSet::new();
    let mut stamp = String::from("seed");
    if let Ok(guard) = extractor_index().read()
        && let Some(idx) = guard.as_ref()
    {
        if !idx.stamp.is_empty() {
            stamp = idx.stamp.clone();
        }
        domains.extend(idx.domains.iter().cloned());
        names.extend(idx.names.iter().cloned());
    }
    let mut domains_vec: Vec<String> = domains.into_iter().collect();
    domains_vec.sort();
    let mut names_vec: Vec<String> = names.into_iter().collect();
    names_vec.sort();
    (stamp, domains_vec, names_vec)
}

fn refresh_extractors_from_exe(exe: &Path, stamp: &str) {
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--list-extractors")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let Ok(out) = cmd.output() else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let (domains, names) = parse_extractor_list(&stdout);
    if domains.is_empty() && names.is_empty() {
        return;
    }
    let cache = ExtractorCache {
        stamp: stamp.to_string(),
        domains: domains.iter().cloned().collect(),
        names: names.iter().cloned().collect(),
    };
    if let Ok(bytes) = serde_json::to_vec(&cache) {
        let _ = crate::store::write_atomic(&extractor_cache_path(), &bytes, false);
    }
    if let Ok(mut guard) = extractor_index().write() {
        *guard = Some(ExtractorIndex {
            stamp: stamp.to_string(),
            domains,
            names,
        });
    }
}

fn ensure_extractor_index_nonblocking() {
    static REFRESHING: AtomicBool = AtomicBool::new(false);
    let Some(exe) = find_tool("yt-dlp") else {
        return;
    };
    let stamp = binary_stamp(&exe);
    if stamp.is_empty() {
        return;
    }
    if let Ok(guard) = extractor_index().read()
        && guard.as_ref().is_some_and(|idx| idx.stamp == stamp)
    {
        return;
    }
    if let Some(cached) = load_extractor_cache(&stamp) {
        if let Ok(mut guard) = extractor_index().write() {
            *guard = Some(cached);
        }
        return;
    }
    if REFRESHING.compare_exchange(false, true, Relaxed, Relaxed).is_ok() {
        std::thread::spawn(move || {
            refresh_extractors_from_exe(&exe, &stamp);
            REFRESHING.store(false, Relaxed);
        });
    }
}

fn host_registrable_label(host: &str) -> Option<&str> {
    let labels: Vec<&str> = host.split('.').filter(|s| !s.is_empty()).collect();
    if labels.len() < 2 {
        return None;
    }
    let last = labels[labels.len() - 1];
    let second = labels[labels.len() - 2];
    let two_part_tld = last.len() == 2
        && matches!(second, "co" | "com" | "org" | "net" | "edu" | "gov" | "ac" | "ne" | "or" | "go" | "tv");
    if two_part_tld && labels.len() >= 3 {
        Some(labels[labels.len() - 3])
    } else {
        Some(second)
    }
}

fn matches_extractor_index(idx: &ExtractorIndex, host: &str, path: &str, has_query: bool) -> bool {
    if path == "/" && !has_query {
        return false;
    }
    if idx.domains.iter().any(|d| host_matches(host, d)) {
        return true;
    }
    if let Some(label) = host_registrable_label(host) {
        let norm: String = label.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        if norm.len() >= 4 && idx.names.contains(&norm) {
            return true;
        }
    }
    false
}

/// True for adaptive streaming manifests (`.m3u8` / `.mpd`) that require the video pipeline
/// rather than saving the playlist text file as a direct HTTP binary.
pub fn is_stream_manifest_url(url: &str) -> bool {
    let Ok(u) = engine::Url::parse(url.trim()) else {
        return false;
    };
    if !matches!(u.scheme(), "http" | "https") {
        return false;
    }
    let path = u.path().to_ascii_lowercase();
    path.ends_with(".m3u8") || path.ends_with(".mpd")
}

fn normalize_brand_token(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn is_bare_domain_token(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() < 2 {
        return false;
    }
    let Some(tld) = parts.last() else { return false };
    if !(2..=12).contains(&tld.len()) || !tld.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    parts[..parts.len() - 1]
        .iter()
        .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

fn extract_host_brands(url: &str) -> Vec<String> {
    const COMMON_SUBS: &[&str] = &[
        "www", "m", "mobile", "watch", "play", "player", "app", "en", "embed", "stream", "video", "videos", "tv", "hd", "cdn",
    ];
    const SECOND_LEVEL_TLDS: &[&str] = &["co", "com", "net", "org", "gov", "edu", "ac", "ne", "or"];

    let Ok(parsed) = engine::Url::parse(url.trim()) else {
        return Vec::new();
    };
    let Some(host) = parsed.host_str() else {
        return Vec::new();
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || host == "localhost" || host.parse::<std::net::IpAddr>().is_ok() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let full = normalize_brand_token(&host);
    if !full.is_empty() {
        out.push(full);
    }
    let parts: Vec<&str> = host.split('.').filter(|p| !p.is_empty()).collect();
    if parts.len() >= 2 {
        let mut idx = parts.len() - 2;
        if parts.len() >= 3 && SECOND_LEVEL_TLDS.contains(&parts[idx]) && parts[parts.len() - 1].len() == 2 {
            idx = parts.len() - 3;
        }
        let brand = normalize_brand_token(parts[idx]);
        if !brand.is_empty() && !out.contains(&brand) {
            out.push(brand);
        }
        if idx > 0 {
            let first = parts[0];
            let is_common = COMMON_SUBS.contains(&first)
                || (first.starts_with("www") && first[3..].bytes().all(|b| b.is_ascii_digit()));
            if !is_common {
                let sub = normalize_brand_token(first);
                if sub.len() >= 4 && !out.contains(&sub) {
                    out.push(sub);
                }
            }
        }
    }
    out
}

fn is_site_brand_segment(seg: &str, brands: &[String]) -> bool {
    let trimmed = seg.trim();
    if trimmed.is_empty() {
        return true;
    }
    if is_bare_domain_token(trimmed) {
        return true;
    }
    if brands.is_empty() {
        return false;
    }
    let norm = normalize_brand_token(trimmed);
    if norm.is_empty() {
        return true;
    }
    let words = trimmed.split_whitespace().count();
    for b in brands {
        if norm == *b {
            return true;
        }
        if b.len() >= 4 && trimmed.chars().count() <= 40 && words <= 5 && norm.contains(b.as_str()) {
            return true;
        }
    }
    false
}

/// True when `s` looks like a machine-generated opaque token (UUID, ≥16-char hex,
/// or a ≥24-char spaceless high-entropy base64/URL token) rather than a human title.
pub fn is_opaque_machine_token(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() || t.chars().any(char::is_whitespace) {
        return false;
    }
    let bytes = t.as_bytes();
    if bytes.len() >= 16 && bytes.iter().all(u8::is_ascii_hexdigit) {
        return true;
    }
    if bytes.len() == 36
        && bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[18] == b'-'
        && bytes[23] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit())
    {
        return true;
    }
    if bytes.len() < 24 || !bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) {
        return false;
    }
    let (mut has_upper, mut has_lower, mut has_digit) = (false, false, false);
    let mut transitions = 0usize;
    let mut prev = 0u8;
    let mut run_pos = 0usize;
    for &b in bytes {
        let cls = if b.is_ascii_lowercase() {
            has_lower = true;
            1
        } else if b.is_ascii_uppercase() {
            has_upper = true;
            2
        } else if b.is_ascii_digit() {
            has_digit = true;
            3
        } else {
            prev = 0;
            run_pos = 0;
            continue;
        };
        if prev != 0 && prev != cls && !(run_pos == 1 && prev == 2 && cls == 1) {
            transitions += 1;
        }
        prev = cls;
        run_pos += 1;
    }
    has_upper && has_lower && has_digit && transitions >= 8
}

fn percent_decode_segment(seg: &str) -> String {
    let bytes = seg.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((hi << 4) | lo) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn ascii_ci_prefix_match(a: &str, b: &str) -> bool {
    let min_len = a.len().min(b.len());
    min_len >= 24 && a.is_char_boundary(min_len) && b.is_char_boundary(min_len) && a[..min_len].eq_ignore_ascii_case(&b[..min_len])
}

/// Clean a page/tab title hint by collapsing whitespace, rejecting generic placeholders,
/// and stripping leading/trailing site-branding suffixes (such as `Movie — SiteName`)
/// when the suffix matches the hosting page's domain or looks like a bare domain.
pub fn clean_title_hint(raw: &str, page_url: Option<&str>) -> String {
    const PADDED_SEPS: &[&str] = &[" - ", " // "];
    const FLEX_SEPS: &[&str] = &["—", "–", "|", "·", "•", "::", "»"];
    const GENERIC: &[&str] = &["redirecting", "redirecting...", "loading", "loading...", "player", "video player", "embed", "untitled", "about:blank"];

    let mut s: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.is_empty()
        || s.starts_with("http://")
        || s.starts_with("https://")
        || GENERIC.contains(&s.to_ascii_lowercase().as_str())
    {
        return String::new();
    }

    let brands = page_url.map(extract_host_brands).unwrap_or_default();
    if !brands.is_empty() {
        // Tokenize into alternating `(segment, separator)` pairs so inner separators stay verbatim.
        let mut segs: Vec<&str> = Vec::new();
        let mut seps: Vec<&str> = Vec::new();
        let mut rest = s.as_str();
        while !rest.is_empty() {
            let next_padded = PADDED_SEPS
                .iter()
                .filter_map(|&sep| rest.find(sep).map(|pos| (pos, pos + sep.len())))
                .min_by_key(|&(pos, _)| pos);
            let next_flex = FLEX_SEPS
                .iter()
                .filter_map(|&sep| {
                    rest.find(sep).map(|pos| {
                        let start = rest[..pos].trim_end().len();
                        let after = pos + sep.len();
                        let ws_after = rest[after..].len() - rest[after..].trim_start().len();
                        (start, after + ws_after)
                    })
                })
                .min_by_key(|&(pos, _)| pos);
            let next_sep = match (next_padded, next_flex) {
                (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
                (a, b) => a.or(b),
            };
            if let Some((start, end)) = next_sep {
                segs.push(&rest[..start]);
                seps.push(&rest[start..end]);
                rest = &rest[end..];
            } else {
                segs.push(rest);
                break;
            }
        }
        if segs.len() >= 2 {
            let mut start = 0usize;
            let mut end = segs.len() - 1;
            while end > start && is_site_brand_segment(segs[end], &brands) {
                end -= 1;
            }
            while end > start && is_site_brand_segment(segs[start], &brands) {
                start += 1;
            }
            let mut rebuilt = String::new();
            for i in start..=end {
                if i > start {
                    rebuilt.push_str(seps[i - 1]);
                }
                rebuilt.push_str(segs[i]);
            }
            let rebuilt = rebuilt.trim().to_string();
            if !rebuilt.is_empty() && !GENERIC.contains(&rebuilt.to_ascii_lowercase().as_str()) {
                s = rebuilt;
            }
        }
    }

    if s.is_empty() || GENERIC.contains(&s.to_ascii_lowercase().as_str()) || is_opaque_machine_token(&s) {
        return String::new();
    }
    if s.chars().count() > 160 {
        let mut out: String = s.chars().take(159).collect();
        out = out.trim_end().to_string();
        out.push('…');
        out
    } else {
        s
    }
}

/// True when `extracted_title` is a generic fallback (like `master`, `index`, `playlist`,
/// an opaque machine token, or a URL path segment—even if truncated differently from
/// `engine::name_from_url`'s 180-byte limit) so a browser page/frame title hint should replace it.
pub fn should_apply_title_hint(extracted_title: &str, url: &str) -> bool {
    let trimmed = extracted_title.trim();
    if trimmed.is_empty() {
        return true;
    }
    let low = trimmed.to_ascii_lowercase();
    if matches!(
        low.as_str(),
        "master"
            | "index"
            | "playlist"
            | "chunklist"
            | "manifest"
            | "video"
            | "stream"
            | "media"
            | "hls"
            | "dash"
            | "embed"
            | "player"
            | "download"
            | "play"
            | "watch"
            | "file"
            | "raw"
            | "m3u8"
            | "mpd"
    ) {
        return true;
    }
    if is_opaque_machine_token(trimmed) {
        return true;
    }
    let url_name = engine::name_from_url(url);
    let url_stem = url_name.rsplit_once('.').map(|(s, _)| s).unwrap_or(&url_name);
    if !url_name.is_empty()
        && (trimmed.eq_ignore_ascii_case(&url_name)
            || (!url_stem.is_empty() && trimmed.eq_ignore_ascii_case(url_stem))
            || ascii_ci_prefix_match(trimmed, &url_name)
            || ascii_ci_prefix_match(trimmed, url_stem))
    {
        return true;
    }
    if let Ok(parsed) = engine::Url::parse(url.trim())
        && let Some(segs) = parsed.path_segments()
    {
        let no_ws = !trimmed.chars().any(char::is_whitespace);
        let decoded_segs: Vec<String> = segs.filter(|s| !s.is_empty()).map(percent_decode_segment).collect();
        if let Some(last) = decoded_segs.last() {
            let last_stem = last.rsplit_once('.').map(|(s, _)| s).unwrap_or(last);
            if trimmed.eq_ignore_ascii_case(last)
                || (!last_stem.is_empty() && trimmed.eq_ignore_ascii_case(last_stem))
                || ascii_ci_prefix_match(trimmed, last)
                || ascii_ci_prefix_match(trimmed, last_stem)
            {
                return true;
            }
        }
        if no_ws {
            for seg in &decoded_segs {
                let stem = seg.rsplit_once('.').map(|(s, _)| s).unwrap_or(seg);
                if trimmed.eq_ignore_ascii_case(seg)
                    || (!stem.is_empty() && trimmed.eq_ignore_ascii_case(stem))
                    || ascii_ci_prefix_match(trimmed, seg)
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Fast heuristic: does `url` point to a video/audio web page handled by `yt-dlp`
/// rather than a direct downloadable file?
pub fn is_video_url(url: &str) -> bool {
    let Ok(u) = engine::Url::parse(url.trim()) else {
        return false;
    };
    if !matches!(u.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = u.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    let path = u.path().to_ascii_lowercase();
    if path.ends_with(".m3u8") || path.ends_with(".mpd") {
        return true;
    }
    if let Some(ext) = path.rsplit('/').next().and_then(|s| s.rsplit_once('.')).map(|(_, e)| e)
        && DIRECT_EXTS.contains(&ext)
    {
        return false;
    }
    if VIDEO_HOSTS.iter().any(|d| host_matches(&host, d)) {
        return true;
    }
    if (host_matches(&host, "x.com") || host_matches(&host, "twitter.com")) && path.contains("/status/") {
        return true;
    }
    if host_matches(&host, "reddit.com") && (path.contains("/comments/") || path.contains("/s/")) {
        return true;
    }
    if host_matches(&host, "instagram.com")
        && (path.starts_with("/reel") || path.starts_with("/p/") || path.starts_with("/tv/"))
    {
        return true;
    }
    if host_matches(&host, "facebook.com")
        && (path.starts_with("/watch") || path.starts_with("/reel") || path.contains("/videos/"))
    {
        return true;
    }
    ensure_extractor_index_nonblocking();
    if let Ok(guard) = extractor_index().read()
        && let Some(idx) = guard.as_ref()
    {
        return matches_extractor_index(idx, &host, &path, u.query().is_some());
    }
    false
}

pub fn youtube_id(url: &str) -> Option<String> {
    let u = engine::Url::parse(url.trim()).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    if host_matches(&host, "youtu.be") {
        let id = u.path_segments()?.next().filter(|s| !s.is_empty())?;
        return Some(id.to_string());
    }
    if host_matches(&host, "youtube.com") || host_matches(&host, "youtube-nocookie.com") {
        let mut segs = u.path_segments()?;
        match segs.next() {
            Some("watch") => return u.query_pairs().find(|(k, _)| k == "v").map(|(_, v)| v.into_owned()).filter(|s| !s.is_empty()),
            Some("shorts" | "live" | "embed") => return segs.next().filter(|s| !s.is_empty()).map(str::to_string),
            _ => {}
        }
    }
    None
}

/// True when `url` points directly to a playlist/set/album/collection rather than a single video.
pub fn is_playlist_url(url: &str) -> bool {
    let Ok(u) = engine::Url::parse(url.trim()) else {
        return false;
    };
    if !matches!(u.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = u.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    let path = u.path().to_ascii_lowercase();
    if host_matches(&host, "youtube.com") || host_matches(&host, "youtube-nocookie.com") {
        let has_list = u.query_pairs().any(|(k, v)| k == "list" && !v.trim().is_empty());
        return path.starts_with("/playlist") && has_list;
    }
    if host_matches(&host, "soundcloud.com") {
        return path.contains("/sets/");
    }
    if host_matches(&host, "dailymotion.com") {
        return path.starts_with("/playlist/");
    }
    if host_matches(&host, "vimeo.com") {
        return path.starts_with("/showcase/") || path.starts_with("/album/");
    }
    if host_matches(&host, "bilibili.com") {
        return path.starts_with("/list/") || path.starts_with("/medialist/");
    }
    if host_matches(&host, "twitch.tv") {
        return path.starts_with("/collections/");
    }
    if host_matches(&host, "bandcamp.com") {
        return path.starts_with("/album/");
    }
    false
}

/// True when `url` is a playlist URL OR a single video link carrying a playlist query param (e.g. `watch?v=...&list=...`).
pub fn has_playlist_context(url: &str) -> bool {
    if is_playlist_url(url) {
        return true;
    }
    let Ok(u) = engine::Url::parse(url.trim()) else {
        return false;
    };
    if !matches!(u.scheme(), "http" | "https") {
        return false;
    }
    let Some(host) = u.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    if host_matches(&host, "youtube.com") || host_matches(&host, "youtube-nocookie.com") || host_matches(&host, "youtu.be") {
        return u.query_pairs().any(|(k, v)| k == "list" && !v.trim().is_empty());
    }
    false
}

/// True for YouTube auto-generated Mix/Radio playlists (`list=RD...`), which cannot be opened via `/playlist?list=...`.
pub fn is_youtube_mix_url(url: &str) -> bool {
    let Ok(u) = engine::Url::parse(url.trim()) else {
        return false;
    };
    let Some(host) = u.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    if !(host_matches(&host, "youtube.com") || host_matches(&host, "youtube-nocookie.com") || host_matches(&host, "youtu.be")) {
        return false;
    }
    u.query_pairs().any(|(k, v)| k == "list" && v.trim().starts_with("RD"))
}

/// Rewrite standard YouTube `watch?v=...&list=PL...` links into `youtube.com/playlist?list=PL...`
/// so `yt-dlp --flat-playlist` skips loading the watch page. Leaves Mix/Radio (`RD...`) and other
/// synthetic list IDs untouched because YouTube rejects them on `/playlist?list=...`.
pub fn canonical_playlist_url(url: &str) -> String {
    let trimmed = url.trim();
    if let Ok(u) = engine::Url::parse(trimmed)
        && let Some(host) = u.host_str().map(|h| h.to_ascii_lowercase())
        && (host_matches(&host, "youtube.com") || host_matches(&host, "youtube-nocookie.com") || host_matches(&host, "youtu.be"))
        && let Some((_, list_id)) = u.query_pairs().find(|(k, v)| k == "list" && !v.trim().is_empty())
    {
        let id = list_id.trim();
        let standalone = ["PL", "OLAK", "UU", "FL", "LL", "WL"].iter().any(|p| id.starts_with(p));
        if standalone {
            return format!("https://www.youtube.com/playlist?list={id}");
        }
    }
    trimmed.to_string()
}

/// Sanitize a playlist title for use as a subfolder name.
pub fn sanitize_folder_name(title: &str) -> String {
    let cleaned = engine::sanitize(title);
    if cleaned.trim_matches(|c: char| c == '_' || c == '.' || c.is_whitespace()).is_empty() {
        "Playlist".into()
    } else {
        cleaned
    }
}

/// Format a playlist item filename stem as `<index>. <sanitized title>` (no extension, no zero-padding).
pub fn playlist_item_stem(index: usize, title: &str) -> String {
    let clean = engine::sanitize(title);
    let body = if clean.trim_matches(|c: char| c == '_' || c == '.' || c.is_whitespace()).is_empty() {
        "video"
    } else {
        clean.as_str()
    };
    let prefix = format!("{index}. ");
    let max_body = 165usize.saturating_sub(prefix.len());
    let cut = if body.len() > max_body {
        body.floor_char_boundary(max_body)
    } else {
        body.len()
    };
    let trimmed = body[..cut].trim().trim_end_matches('.').trim();
    format!("{prefix}{}", if trimmed.is_empty() { "video" } else { trimmed })
}

/// Format a non-numbered playlist item filename stem as `<sanitized title>` (no extension).
pub fn playlist_plain_stem(title: &str) -> String {
    let clean = engine::sanitize(title);
    let body = if clean.trim_matches(|c: char| c == '_' || c == '.' || c.is_whitespace()).is_empty() {
        "video"
    } else {
        clean.as_str()
    };
    let cut = if body.len() > 165 {
        body.floor_char_boundary(165)
    } else {
        body.len()
    };
    let trimmed = body[..cut].trim().trim_end_matches('.').trim();
    if trimmed.is_empty() { "video".into() } else { trimmed.into() }
}

#[derive(Clone, Debug)]
pub struct PlaylistEntry {
    pub index: usize,
    pub id: Option<String>,
    pub url: String,
    pub title: String,
    pub duration: String,
    pub duration_secs: Option<f64>,
    pub thumbnail_url: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PlaylistInfo {
    pub url: String,
    pub title: String,
    pub extractor: String,
    pub entries: Vec<PlaylistEntry>,
    pub resolved_cookies: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct FlatThumb {
    url: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct FlatEntry {
    #[serde(rename = "_type")]
    kind: Option<String>,
    ie_key: Option<String>,
    id: Option<String>,
    url: Option<String>,
    title: Option<String>,
    duration: Option<f64>,
    thumbnail: Option<String>,
    thumbnails: Option<Vec<FlatThumb>>,
    entries: Option<Vec<FlatEntry>>,
}

#[derive(Debug, Deserialize)]
struct FlatPlaylist {
    #[serde(rename = "_type")]
    kind: Option<String>,
    id: Option<String>,
    title: Option<String>,
    extractor_key: Option<String>,
    webpage_url: Option<String>,
    entries: Option<Vec<FlatEntry>>,
}

fn is_unavailable_playlist_entry(e: &FlatEntry) -> bool {
    matches!(
        e.title.as_deref().map(str::trim),
        Some("[Private video]" | "[Deleted video]" | "[Unavailable video]")
    )
}

/// Map playlist quality selector index (`0..=5`) to `(Quality i32, yt-dlp format expression)`.
pub fn playlist_quality_spec(idx: i32) -> (i32, &'static str) {
    match idx {
        1 => (Quality::P1080 as i32, "bv*[height<=1080]+ba/b[height<=1080]/bv*+ba/b"),
        2 => (Quality::P720 as i32, "bv*[height<=720]+ba/b[height<=720]/bv*+ba/b"),
        3 => (Quality::P480 as i32, "bv*[height<=480]+ba/b[height<=480]/bv*+ba/b"),
        4 => (Quality::P480 as i32, "bv*[height<=360]+ba/b[height<=360]/bv*+ba/b"),
        5 => (Quality::Audio as i32, "ba/b"),
        _ => (Quality::Best as i32, "bv*+ba/b"),
    }
}

fn resolve_flat_entry_url(playlist_url: &str, e: &FlatEntry) -> Option<String> {
    let raw = e.url.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let ie = e.ie_key.as_deref().unwrap_or("");
    if let Some(u) = raw {
        if u.starts_with("http://") || u.starts_with("https://") {
            return Some(u.to_string());
        }
        if ie.eq_ignore_ascii_case("Youtube") && is_valid_yt_video_id(u) {
            return Some(format!("https://www.youtube.com/watch?v={u}"));
        }
        if u.starts_with('/')
            && let Ok(base) = engine::Url::parse(playlist_url)
            && let Ok(joined) = base.join(u)
        {
            return Some(joined.into());
        }
    }
    if ie.eq_ignore_ascii_case("Youtube")
        && let Some(id) = e.id.as_deref().map(str::trim).filter(|s| is_valid_yt_video_id(s))
    {
        return Some(format!("https://www.youtube.com/watch?v={id}"));
    }
    None
}

fn collect_flat_entries(playlist_url: &str, raw_entries: &[FlatEntry], out: &mut Vec<PlaylistEntry>) {
    for e in raw_entries {
        if e.kind.as_deref() == Some("playlist")
            && let Some(nested) = e.entries.as_deref()
        {
            collect_flat_entries(playlist_url, nested, out);
            continue;
        }
        if is_unavailable_playlist_entry(e) {
            continue;
        }
        let Some(url) = resolve_flat_entry_url(playlist_url, e) else {
            continue;
        };
        let index = out.len() + 1;
        let title = e
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| e.id.as_deref().map(str::trim).filter(|s| !s.is_empty()))
            .unwrap_or("Video")
            .to_string();
        let duration_secs = e.duration.filter(|&d| d.is_finite() && d > 0.0);
        let duration = duration_secs.map(fmt_duration_secs).unwrap_or_default();
        let thumbnail_url = e
            .thumbnail
            .as_deref()
            .map(str::trim)
            .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
            .map(str::to_string)
            .or_else(|| {
                e.thumbnails
                    .as_deref()
                    .and_then(|ts| ts.last())
                    .and_then(|t| t.url.as_deref())
                    .map(str::trim)
                    .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                    .map(str::to_string)
            });
        out.push(PlaylistEntry {
            index,
            id: e.id.clone().filter(|s| !s.trim().is_empty()),
            url,
            title,
            duration,
            duration_secs,
            thumbnail_url,
        });
    }
}

pub fn parse_playlist_json(url: &str, raw_json: &[u8]) -> engine::Result<PlaylistInfo> {
    let pl: FlatPlaylist = serde_json::from_slice(raw_json)
        .map_err(|e| Error::External(format!("invalid playlist metadata: {e}")))?;
    let base_url = pl
        .webpage_url
        .as_deref()
        .map(str::trim)
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .unwrap_or(url);
    let mut entries = Vec::new();
    if let Some(raw_entries) = pl.entries.as_deref() {
        collect_flat_entries(base_url, raw_entries, &mut entries);
    } else if pl.kind.as_deref() != Some("playlist") && pl.id.is_some() {
        // Single-entry fallback if yt-dlp returned a standalone video object.
        if let Ok(single) = serde_json::from_slice::<Extract>(raw_json) {
            let entry_url = single.url.unwrap_or_else(|| url.to_string());
            let dur = single.duration.filter(|&d| d.is_finite() && d > 0.0);
            entries.push(PlaylistEntry {
                index: 1,
                id: single.id,
                url: entry_url,
                title: single.title.unwrap_or_else(|| "Video".into()),
                duration: dur.map(fmt_duration_secs).unwrap_or_default(),
                duration_secs: dur,
                thumbnail_url: single.thumbnail,
            });
        }
    }
    if entries.is_empty() {
        return Err(Error::External("No downloadable videos found in this playlist".into()));
    }
    let title = pl
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Playlist")
        .to_string();
    let extractor = pl
        .extractor_key
        .as_deref()
        .map(|s| s.strip_suffix("Tab").unwrap_or(s))
        .unwrap_or("")
        .to_string();
    Ok(PlaylistInfo {
        url: base_url.to_string(),
        title,
        extractor,
        entries,
        resolved_cookies: None,
    })
}

/// Canonical key for deduplicating video URLs (e.g. `youtu.be/X` == `watch?v=X&t=30`).
pub fn dedupe_key(url: &str) -> String {
    match youtube_id(url) {
        Some(id) => format!("yt:{id}"),
        None => url.trim().to_string(),
    }
}

/// Fast non-blocking title lookup (YouTube oEmbed) so rows don't sit showing a raw ID.
pub async fn quick_title(client: &Client, url: &str) -> Option<String> {
    youtube_id(url)?;
    let oembed = engine::Url::parse_with_params("https://www.youtube.com/oembed", &[("format", "json"), ("url", url.trim())]).ok()?;
    let resp = tokio::time::timeout(Duration::from_secs(4), client.get(oembed).send()).await.ok()?.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = tokio::time::timeout(Duration::from_secs(4), resp.bytes()).await.ok()?.ok()?;
    #[derive(Deserialize)]
    struct OEmbed {
        title: Option<String>,
    }
    serde_json::from_slice::<OEmbed>(&bytes).ok()?.title.map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

pub use crate::tools::{all_tools_ready, find_tool, managed_tools_dir, setup_deno, setup_ffmpeg, setup_ytdlp, tools_ready, upgrade_ytdlp};

/// Detect SDM's managed JavaScript runtime (`deno`) for `yt-dlp --js-runtimes`.
fn detect_js_runtime() -> Option<String> {
    find_tool("deno").map(|path| format!("deno:{}", path.display()))
}

async fn ensure_tools(
    client: &Client,
    need_ffmpeg: bool,
    phase: &phase::Phase,
    cancel: &CancellationToken,
) -> engine::Result<(PathBuf, Option<PathBuf>)> {
    use crate::tools::{Tool, setup_or_update_tool};
    use crate::update::UpdateProgress;

    let (yt, ff) = tools_ready();
    let has_deno = Tool::Deno.is_ready();
    if yt && (!need_ffmpeg || ff) && (has_deno || need_ffmpeg && ff) {
        return Ok((find_tool("yt-dlp").unwrap(), find_tool("ffmpeg")));
    }

    let need_yt = !yt;
    let need_ff = need_ffmpeg && !ff;
    let need_deno = !has_deno && need_yt;
    if !need_yt && !need_ff {
        return Ok((find_tool("yt-dlp").unwrap(), find_tool("ffmpeg")));
    }

    set_stage(phase, phase::INSTALLING);
    let install_one = |tool: Tool, required: bool| async move {
        let progress = UpdateProgress::new();
        match setup_or_update_tool(client, tool, &progress, cancel).await {
            Ok(_) => Ok(()),
            Err(_) if cancel.is_cancelled() => Err(Error::External("Paused".into())),
            Err(e) if required => Err(Error::External(e)),
            Err(_) => Ok(()),
        }
    };

    if need_yt {
        set_step(Some(phase), "SDM", "Setting up video tools");
        install_one(Tool::YtDlp, true).await?;
        refresh_extractors_now();
    }
    if need_deno {
        set_step(Some(phase), "SDM", "Setting up video tools");
        install_one(Tool::Deno, false).await?;
    }
    if need_ff {
        set_step(Some(phase), "SDM", "Setting up video tools");
        install_one(Tool::Ffmpeg, true).await?;
    }

    let yt = find_tool("yt-dlp").ok_or_else(|| Error::External("yt-dlp not found after install".into()))?;
    let ff = find_tool("ffmpeg");
    if need_ffmpeg && ff.is_none() {
        return Err(Error::External("ffmpeg not found after install".into()));
    }
    Ok((yt, ff))
}

#[derive(Clone, Serialize, Deserialize)]
pub struct FormatInfo {
    format_id: Option<String>,
    url: Option<String>,
    ext: Option<String>,
    protocol: Option<String>,
    filesize: Option<u64>,
    filesize_approx: Option<u64>,
    vcodec: Option<String>,
    acodec: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<f32>,
    tbr: Option<f64>,
    abr: Option<f64>,
    format_note: Option<String>,
    http_headers: Option<HashMap<String, String>>,
    #[serde(default)]
    cookies: Option<String>,
    #[serde(default)]
    unauthenticated: bool,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    language_preference: Option<i32>,
}

impl FormatInfo {
    fn is_http_or_hls(&self) -> bool {
        self.url.as_deref().is_some_and(|u| u.starts_with("http://") || u.starts_with("https://"))
            && matches!(self.protocol.as_deref(), Some("http" | "https" | "m3u8" | "m3u8_native"))
    }
    fn has_video(&self) -> bool {
        self.vcodec.as_deref().is_some_and(|c| !c.is_empty() && c != "none")
    }
    fn has_audio(&self) -> bool {
        self.acodec.as_deref().is_some_and(|c| !c.is_empty() && c != "none")
    }
    fn size_hint(&self) -> Option<(u64, bool)> {
        if let Some(exact) = self.filesize {
            Some((exact, false))
        } else if let Some(exact) = self.url.as_deref().and_then(youtube_clen) {
            Some((exact, false))
        } else {
            self.filesize_approx.map(|est| (est, true))
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct SubtitleEntry {
    ext: Option<String>,
    name: Option<String>,
    url: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct ChapterEntry {
    start_time: Option<f64>,
    end_time: Option<f64>,
    title: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Extract {
    id: Option<String>,
    title: Option<String>,
    ext: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    filesize: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    filesize_approx: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    protocol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    http_headers: Option<HashMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cookies: Option<String>,
    #[serde(default)]
    unauthenticated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_formats: Option<Vec<FormatInfo>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    uploader: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    channel: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_string: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thumbnail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    extractor_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_live: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    was_live: Option<bool>,
    // Deliberately omit `automatic_captions` so only real manual subtitles are kept.
    #[serde(skip_serializing_if = "Option::is_none")]
    subtitles: Option<HashMap<String, Vec<SubtitleEntry>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chapters: Option<Vec<ChapterEntry>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    formats: Option<Vec<FormatInfo>>,
}

#[derive(Clone)]
pub struct PreExtracted {
    pub id: Option<String>,
    pub title: String,
    pub ext: String,
    pub tracks: Vec<FormatInfo>,
    pub single: Option<FormatInfo>,
    /// Shared immutable raw JSON buffer reused across all quality options and retries.
    pub raw_json: Arc<[u8]>,
}

#[derive(Clone)]
pub struct VideoQualityEntry {
    pub label: String,
    pub detail: String,
    pub size: String,
    pub proto: String,
    pub ext: String,
    pub format_expr: String,
    pub pre_extract: Option<Arc<PreExtracted>>,
}

#[derive(Clone)]
pub struct VideoAudioEntry {
    pub id: String,
    pub lang: String,
    pub name: String,
    pub detail: String,
    pub size: String,
    pub is_default: bool,
    pub format: FormatInfo,
}

#[derive(Clone)]
pub struct VideoSubtitleEntry {
    pub lang: String,
    pub name: String,
    pub exts: String,
    pub srt_url: Option<String>,
    pub vtt_url: Option<String>,
}

#[derive(Clone)]
pub struct VideoChapterEntry {
    pub time: String,
    pub title: String,
}

pub struct VideoInspection {
    pub url: String,
    pub title: String,
    pub extractor: String,
    pub duration: String,
    pub duration_secs: Option<f64>,
    pub artist: Option<String>,
    pub thumbnail_url: Option<String>,
    pub playlist_note: String,
    pub live_badge: String,
    pub qualities: Vec<VideoQualityEntry>,
    pub audio_tracks: Vec<VideoAudioEntry>,
    pub subtitles: Vec<VideoSubtitleEntry>,
    pub chapters: Vec<VideoChapterEntry>,
    pub chapters_raw: Vec<(f64, f64, String)>,
    /// Cookie source that succeeded during inspection (e.g. `chrome` or `file:/path`), if any.
    pub resolved_cookies: Option<String>,
}

#[derive(Clone)]
pub struct ThumbData {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub encoded: Vec<u8>,
    pub mime: &'static str,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SubtitleDownload {
    pub lang: String,
    pub ext: String,
    pub url: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct VideoPrefs {
    #[serde(default)]
    pub subtitles: Vec<SubtitleDownload>,
    #[serde(default)]
    pub embed_subtitles: bool,
    #[serde(default)]
    pub embed_thumbnail: bool,
    #[serde(default)]
    pub thumbnail_url: Option<String>,
    #[serde(default)]
    pub embed_chapters: bool,
    #[serde(default)]
    pub chapters: Vec<(f64, f64, String)>,
    #[serde(default)]
    pub embed_metadata: Option<(String, Option<String>)>,
    /// Effective cookie source (`""` = none, `chrome` / `firefox` / `file:<path>`).
    #[serde(default)]
    pub cookies: Option<String>,
    /// Optional fixed filename stem (without extension) for playlist numbering (`1. Video Title`).
    #[serde(default)]
    pub filename_stem: Option<String>,
    /// Selected audio language codes (persisted across retries and restarts so format fallbacks keep them).
    #[serde(default)]
    pub audio_langs: Vec<String>,
}

#[derive(Clone, Default)]
pub struct VideoDownloadOpts {
    pub quality: Quality,
    pub format_expr: Option<String>,
    pub pre_extract: Option<Arc<PreExtracted>>,
    pub thumbnail: Option<Arc<ThumbData>>,
    pub prefs: VideoPrefs,
}

impl Default for Quality {
    fn default() -> Self {
        Self::Best
    }
}

fn short_codec(raw: Option<&str>) -> &'static str {
    let c = raw.unwrap_or("").to_ascii_lowercase();
    if c.starts_with("avc") || c.starts_with("h264") {
        "H.264"
    } else if c.starts_with("vp09") || c.starts_with("vp9") {
        "VP9"
    } else if c.starts_with("av01") {
        "AV1"
    } else if c.starts_with("hev") || c.starts_with("hvc") {
        "HEVC"
    } else if c.contains("opus") {
        "Opus"
    } else if c.starts_with("mp4a") || c.contains("aac") {
        "AAC"
    } else if c.contains("vorbis") {
        "Vorbis"
    } else {
        ""
    }
}

fn codec_for_format(f: &FormatInfo) -> &'static str {
    let direct = short_codec(f.vcodec.as_deref());
    if !direct.is_empty() {
        return direct;
    }
    let Some(u) = f.url.as_deref() else { return "" };
    let low = u.to_ascii_lowercase();
    if low.contains("/avc1/") || low.contains("/avc1.") || low.contains("/h264/") {
        "H.264"
    } else if low.contains("/av01/") || low.contains("/av01.") || low.contains("/av1/") {
        "AV1"
    } else if low.contains("/vp09/") || low.contains("/vp9/") {
        "VP9"
    } else if low.contains("/hev1/") || low.contains("/hvc1/") || low.contains("/hevc/") {
        "HEVC"
    } else {
        ""
    }
}

fn is_mp4_codec(raw: Option<&str>) -> bool {
    let c = raw.unwrap_or("").to_ascii_lowercase();
    c.starts_with("avc") || c.starts_with("h264") || c.starts_with("av01") || c.starts_with("hev") || c.starts_with("hvc") || c.starts_with("mp4a")
}

fn is_webm_codec(raw: Option<&str>) -> bool {
    let c = raw.unwrap_or("").to_ascii_lowercase();
    c.starts_with("vp") || c.starts_with("av01") || c.contains("opus") || c.contains("vorbis")
}

fn choose_mux_ext(v: &FormatInfo, a: &FormatInfo) -> String {
    if is_mp4_codec(v.vcodec.as_deref()) && is_mp4_codec(a.acodec.as_deref()) {
        "mp4".into()
    } else if is_webm_codec(v.vcodec.as_deref()) && is_webm_codec(a.acodec.as_deref()) {
        "webm".into()
    } else {
        "mkv".into()
    }
}

pub fn choose_multi_mux_ext(v: &FormatInfo, audios: &[FormatInfo]) -> String {
    if audios.is_empty() {
        return v.ext.clone().unwrap_or_else(|| "mp4".into());
    }
    if audios.len() == 1 {
        return choose_mux_ext(v, &audios[0]);
    }
    let all_mp4 = is_mp4_codec(v.vcodec.as_deref())
        && audios.iter().all(|a| a.ext.as_deref() == Some("m4a") || is_mp4_codec(a.acodec.as_deref()));
    if all_mp4 { "mp4".into() } else { "mkv".into() }
}

fn lang_display_name(lang: &str) -> String {
    let base = lang.trim().to_ascii_lowercase();
    let code = base.split(['-', '_']).next().unwrap_or(&base);
    let label = match code {
        "en" | "eng" => "English",
        "hi" | "hin" => "Hindi",
        "es" | "spa" => "Spanish",
        "fr" | "fre" | "fra" => "French",
        "de" | "ger" | "deu" => "German",
        "ta" | "tam" => "Tamil",
        "te" | "tel" => "Telugu",
        "ml" | "mal" => "Malayalam",
        "kn" | "kan" => "Kannada",
        "bn" | "ben" => "Bengali",
        "mr" | "mar" => "Marathi",
        "gu" | "guj" => "Gujarati",
        "pa" | "pan" => "Punjabi",
        "ur" | "urd" => "Urdu",
        "ne" | "nep" => "Nepali",
        "ar" | "ara" => "Arabic",
        "fa" | "fas" | "per" => "Persian",
        "he" | "heb" => "Hebrew",
        "pt" | "por" => "Portuguese",
        "ja" | "jpn" => "Japanese",
        "ko" | "kor" => "Korean",
        "zh" | "chi" | "zho" => "Chinese",
        "ru" | "rus" => "Russian",
        "uk" | "ukr" => "Ukrainian",
        "it" | "ita" => "Italian",
        "tr" | "tur" => "Turkish",
        "nl" | "nld" => "Dutch",
        "pl" | "pol" => "Polish",
        "vi" | "vie" => "Vietnamese",
        "th" | "tha" => "Thai",
        "id" | "ind" => "Indonesian",
        "sv" | "swe" => "Swedish",
        "no" | "nor" => "Norwegian",
        "da" | "dan" => "Danish",
        "fi" | "fin" => "Finnish",
        "cs" | "ces" => "Czech",
        "ro" | "ron" => "Romanian",
        "hu" | "hun" => "Hungarian",
        "el" | "ell" => "Greek",
        _ => return lang.to_string(),
    };
    label.to_string()
}

fn clean_audio_name(note: Option<&str>, lang: &str) -> String {
    if let Some(raw) = note.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = raw.to_ascii_lowercase();
        let is_generic = matches!(
            lower.as_str(),
            "low" | "medium" | "high" | "default" | "audio" | "audio only" | "unknown"
        ) || lower.ends_with("kbps");
        if !is_generic {
            return raw.to_string();
        }
    }
    if lang.eq_ignore_ascii_case("und") { "Audio".into() } else { lang_display_name(lang) }
}

/// Builds selectable audio tracks only when 2+ distinct languages/tracks exist.
fn build_audio_tracks(extract: &Extract) -> Vec<VideoAudioEntry> {
    let formats = extract.formats.as_deref().unwrap_or(&[]);
    let is_hls = |f: &FormatInfo| matches!(f.protocol.as_deref(), Some("m3u8" | "m3u8_native"));
    let audios: Vec<&FormatInfo> = formats
        .iter()
        .filter(|f| {
            (f.has_audio() || (f.vcodec.as_deref() == Some("none") && f.height.is_none() && f.width.is_none()))
                && !f.has_video()
                && f.format_id.is_some()
                && f.is_http_or_hls()
        })
        .collect();
    if audios.len() < 2 {
        return Vec::new();
    }

    let mut best_by_track: HashMap<(String, String), &FormatInfo> = HashMap::new();
    let rank = |f: &FormatInfo| {
        let direct = usize::from(!is_hls(f));
        let mp4_ok = usize::from(f.ext.as_deref() == Some("m4a") || is_mp4_codec(f.acodec.as_deref()));
        let br = f.abr.or(f.tbr).unwrap_or(0.0).round() as u64;
        (direct, mp4_ok, br, f.filesize.unwrap_or(0))
    };

    for a in &audios {
        let lang = a
            .language
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("und")
            .to_ascii_lowercase();
        let name = clean_audio_name(a.format_note.as_deref(), &lang);
        if lang == "und" && name == "Audio" {
            continue;
        }
        let key = (lang, name.to_ascii_lowercase());
        match best_by_track.entry(key) {
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(*a);
            }
            std::collections::hash_map::Entry::Occupied(mut e) => {
                if rank(a) > rank(*e.get()) {
                    e.insert(*a);
                }
            }
        }
    }

    if best_by_track.len() < 2 {
        return Vec::new();
    }

    let mut out: Vec<(i32, bool, VideoAudioEntry)> = best_by_track
        .into_values()
        .map(|a| {
            let lang = a
                .language
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("und")
                .to_string();
            let name = clean_audio_name(a.format_note.as_deref(), &lang);
            let codec = short_codec(a.acodec.as_deref());
            let ext = a.ext.as_deref().unwrap_or("m4a").to_ascii_uppercase();
            let mut parts = Vec::new();
            if !codec.is_empty() {
                parts.push(codec.to_string());
            } else if ext != "MP4" {
                parts.push(ext);
            }
            if let Some(br) = a.abr.or(a.tbr).filter(|&b| b > 0.0) {
                parts.push(format!("{} kbps", br.round() as u64));
            }
            let pref = a.language_preference.unwrap_or(0);
            let is_default = pref >= 10 || a.format_note.as_deref().is_some_and(|n| n.to_ascii_lowercase().contains("default") || n.to_ascii_lowercase().contains("original"));
            let entry = VideoAudioEntry {
                id: a.format_id.clone().unwrap_or_default(),
                lang,
                name,
                detail: parts.join(" · "),
                size: format_size_label(&[a], extract.duration),
                is_default,
                format: a.clone(),
            };
            (pref, is_default, entry)
        })
        .collect();

    out.sort_by(|a, b| {
        let key = |(pref, def, e): &(i32, bool, VideoAudioEntry)| {
            let en_rank = usize::from(!is_english_lang(&e.lang));
            (std::cmp::Reverse(*def), std::cmp::Reverse(*pref), en_rank, e.name.to_ascii_lowercase(), e.lang.to_ascii_lowercase())
        };
        key(a).cmp(&key(b))
    });

    let mut entries: Vec<VideoAudioEntry> = out.into_iter().map(|(_, _, e)| e).collect();
    if !entries.iter().any(|e| e.is_default) {
        if let Some(pos) = entries.iter().position(|e| is_english_lang(&e.lang)) {
            entries[pos].is_default = true;
        } else if let Some(first) = entries.first_mut() {
            first.is_default = true;
        }
    }
    entries
}

/// Applies the user's selected audio tracks onto a chosen video quality row.
/// Leaves audio-only rows and empty selections untouched.
pub fn apply_selected_audio(
    q: &VideoQualityEntry,
    selected_audios: &[VideoAudioEntry],
) -> (Option<Arc<PreExtracted>>, String, String) {
    if selected_audios.is_empty() || q.label.starts_with("Audio only") {
        return (q.pre_extract.clone(), q.format_expr.clone(), q.ext.clone());
    }
    let Some(pre) = q.pre_extract.as_ref() else {
        return (None, q.format_expr.clone(), q.ext.clone());
    };
    let video = if let Some(v) = pre.tracks.first() {
        v.clone()
    } else if let Some(s) = pre.single.as_ref() {
        s.clone()
    } else {
        return (q.pre_extract.clone(), q.format_expr.clone(), q.ext.clone());
    };

    let audio_fmts: Vec<FormatInfo> = selected_audios.iter().map(|a| a.format.clone()).collect();
    let ext = choose_multi_mux_ext(&video, &audio_fmts);
    let mut tracks = Vec::with_capacity(1 + audio_fmts.len());
    tracks.push(video.clone());
    tracks.extend(audio_fmts.iter().cloned());

    let mut expr_parts = Vec::with_capacity(1 + audio_fmts.len());
    if let Some(vid) = video.format_id.as_deref() {
        expr_parts.push(vid.to_string());
    }
    for a in &audio_fmts {
        if let Some(aid) = a.format_id.as_deref() {
            expr_parts.push(aid.to_string());
        }
    }
    let format_expr = if expr_parts.len() >= 2 { expr_parts.join("+") } else { q.format_expr.clone() };
    let new_pre = Arc::new(PreExtracted {
        id: pre.id.clone(),
        title: pre.title.clone(),
        ext: ext.clone(),
        tracks,
        single: None,
        raw_json: pre.raw_json.clone(),
    });
    (Some(new_pre), format_expr, ext)
}

pub fn fmt_duration_secs(secs: f64) -> String {
    let total = secs.max(0.0).round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

fn proto_badge(formats: &[&FormatInfo]) -> String {
    if formats.iter().any(|f| matches!(f.protocol.as_deref(), Some("m3u8" | "m3u8_native"))) {
        "HLS".into()
    } else if formats.iter().all(|f| f.is_http_or_hls()) {
        "SDM".into()
    } else {
        "yt-dlp".into()
    }
}

pub fn is_english_lang(lang: &str) -> bool {
    let l = lang.trim().to_ascii_lowercase();
    l == "en"
        || l.starts_with("en-")
        || l.starts_with("en_")
        || l == "eng"
        || l.starts_with("eng-")
        || l.starts_with("eng_")
}

fn resolve_format_size(
    f: &FormatInfo,
    duration: Option<f64>,
    overrides: &HashMap<String, (u64, bool)>,
) -> Option<(u64, bool)> {
    f.url
        .as_deref()
        .and_then(|u| overrides.get(u).copied())
        .or_else(|| f.size_hint())
        .or_else(|| {
            let dur = duration.filter(|&d| d > 0.0)?;
            let br = f.tbr.or(f.abr).filter(|&b| b > 0.0)?;
            let bytes = ((br * 1000.0 / 8.0) * dur).round() as u64;
            (bytes > 0).then_some((bytes, true))
        })
}

fn format_size_with_overrides(
    formats: &[&FormatInfo],
    duration: Option<f64>,
    overrides: &HashMap<String, (u64, bool)>,
) -> String {
    let mut total: u64 = 0;
    let mut approx = false;
    for f in formats {
        let Some((sz, is_approx)) = resolve_format_size(f, duration, overrides) else {
            return "Size unknown".into();
        };
        total = total.saturating_add(sz);
        approx |= is_approx;
    }
    if approx {
        format!("~{}", crate::format::fmt_size(total))
    } else {
        crate::format::fmt_size(total)
    }
}

fn format_size_label(formats: &[&FormatInfo], duration: Option<f64>) -> String {
    static EMPTY: std::sync::OnceLock<HashMap<String, (u64, bool)>> = std::sync::OnceLock::new();
    format_size_with_overrides(formats, duration, EMPTY.get_or_init(HashMap::new))
}

fn pick_best_audio<'a>(audios: &[&'a FormatInfo], want_mp4: bool) -> Option<&'a FormatInfo> {
    audios
        .iter()
        .copied()
        .max_by(|a, b| {
            let score = |f: &FormatInfo| {
                let compat = usize::from(!want_mp4 || f.ext.as_deref() == Some("m4a") || is_mp4_codec(f.acodec.as_deref()));
                let direct = usize::from(!matches!(f.protocol.as_deref(), Some("m3u8" | "m3u8_native")));
                let pref = f.language_preference.unwrap_or(0);
                let br = f.abr.or(f.tbr).unwrap_or(0.0);
                (pref, compat, direct, br.round() as u64, f.filesize.unwrap_or(0))
            };
            score(a).cmp(&score(b))
        })
}

fn parse_note_tier(note: &str) -> Option<u32> {
    for tok in note.split(|c: char| c.is_whitespace() || c == ',') {
        let digit_len = tok.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digit_len < 3 {
            continue;
        }
        let rest = &tok[digit_len..];
        let Some(after_p) = rest.strip_prefix(['p', 'P']) else {
            continue;
        };
        let valid_suffix = after_p.is_empty()
            || !after_p.as_bytes()[0].is_ascii_alphanumeric()
            || after_p.bytes().all(|b| b.is_ascii_digit());
        if !valid_suffix {
            continue;
        }
        if let Ok(tier) = tok[..digit_len].parse::<u32>()
            && (144..=8640).contains(&tier)
        {
            return Some(tier);
        }
    }
    None
}

fn quality_tier(v: &FormatInfo) -> u32 {
    if let Some(tier) = v.format_note.as_deref().and_then(parse_note_tier) {
        return tier;
    }
    match (v.width.unwrap_or(0), v.height.unwrap_or(0)) {
        (w, h) if w > 0 && h > 0 && h > w => w,
        (w, h) if w > 0 && h > 0 && w * 9 > h * 16 => (w * 9 + 8) / 16,
        (_, h) => h,
    }
}

fn quality_res_tag(v: &FormatInfo) -> String {
    match quality_tier(v) {
        t if t > 0 => format!("{t}p"),
        _ => v.format_note.clone().unwrap_or_else(|| "Video".into()),
    }
}

fn build_qualities(url: &str, extract: &Extract, raw_arc: Arc<[u8]>) -> Vec<VideoQualityEntry> {
    let title = extract.title.clone().unwrap_or_else(|| engine::name_from_url(url));
    let formats = extract.formats.as_deref().unwrap_or(&[]);

    let audios: Vec<&FormatInfo> = formats
        .iter()
        .filter(|f| {
            (f.has_audio() || (f.vcodec.as_deref() == Some("none") && f.height.is_none() && f.width.is_none()))
                && !f.has_video()
                && f.format_id.is_some()
                && f.is_http_or_hls()
        })
        .collect();

    let videos: Vec<&FormatInfo> = formats
        .iter()
        .filter(|f| {
            f.format_id.is_some()
                && f.protocol.as_deref() != Some("mhtml")
                && f.url.as_deref().is_some_and(|u| u.starts_with("http://") || u.starts_with("https://"))
                && (f.has_video() || f.height.is_some())
        })
        .collect();

    let is_premium = |f: &FormatInfo| f.format_note.as_deref().is_some_and(|n| n.to_ascii_lowercase().contains("premium"));
    let is_hls_proto = |f: &FormatInfo| matches!(f.protocol.as_deref(), Some("m3u8" | "m3u8_native"));

    // Collapse all codecs and duplicate mirrors (HTTPS vs HLS, muxed vs video-only, low-fps variants)
    // to ONE best-quality option per resolution tier so users just pick 2160p, 1080p, 720p, 360p, etc.
    let mut tier_by_dims: HashMap<(u32, u32), u32> = HashMap::new();
    for v in &videos {
        if let (Some(w), Some(h)) = (v.width, v.height)
            && let Some(tier) = v.format_note.as_deref().and_then(parse_note_tier)
        {
            tier_by_dims.entry((w, h)).or_insert(tier);
        }
    }
    let resolved_tier = |f: &FormatInfo| -> u32 {
        if let Some(tier) = f.format_note.as_deref().and_then(parse_note_tier) {
            return tier;
        }
        if let (Some(w), Some(h)) = (f.width, f.height)
            && let Some(&tier) = tier_by_dims.get(&(w, h))
        {
            return tier;
        }
        quality_tier(f)
    };

    let mut best_by_tier: HashMap<(u32, u32, u32), &FormatInfo> = HashMap::new();
    let mut bucket_tbr: HashMap<(u32, bool, bool), f64> = HashMap::new();
    let candidate_rank = |f: &FormatInfo| {
        let prem = usize::from(is_premium(f));
        let fps = f.fps.map(|v| v.round() as u32).unwrap_or(0);
        let high_fps = usize::from(fps >= 48);
        let direct = usize::from(!is_hls_proto(f));
        let video_only = usize::from(f.acodec.as_deref() == Some("none"));
        let br = f.tbr.unwrap_or(0.0).round() as u64;
        let sz = f.filesize.unwrap_or(0);
        let h = f.height.unwrap_or(0);
        (prem, high_fps, h, direct, video_only, fps, br, sz)
    };
    for &v in &videos {
        let tier = resolved_tier(v);
        let h = v.height.unwrap_or(0);
        let w = v.width.unwrap_or(0);
        let fps = v.fps.map(|f| f.round() as u32).unwrap_or(0);
        let high_fps = fps >= 48;
        let prem = is_premium(v);
        if let Some(tbr) = v.tbr.filter(|&b| b > 0.0) {
            bucket_tbr
                .entry((h, high_fps, prem))
                .and_modify(|cur| *cur = cur.max(tbr))
                .or_insert(tbr);
        }
        let key = if tier > 0 { (tier, 0, 0) } else { (0, w, h) };
        match best_by_tier.entry(key) {
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(v);
            }
            std::collections::hash_map::Entry::Occupied(mut e) => {
                if candidate_rank(v) > candidate_rank(*e.get()) {
                    e.insert(v);
                }
            }
        }
    }

    let mut deduped: Vec<&FormatInfo> = best_by_tier.into_values().collect();
    deduped.sort_by(|a, b| {
        let display_rank = |f: &FormatInfo| {
            let tier = resolved_tier(f);
            let h = f.height.unwrap_or(0);
            let prem = usize::from(is_premium(f));
            let high_fps = usize::from(f.fps.map(|v| v.round() as u32).unwrap_or(0) >= 48);
            let br = f.tbr.unwrap_or(0.0).round() as u64;
            let sz = f.filesize.unwrap_or(0);
            (tier, h, prem, high_fps, br, sz)
        };
        display_rank(b).cmp(&display_rank(a))
    });

    let mut out = Vec::new();
    for v in deduped {
        let v_id = v.format_id.as_deref().unwrap();
        let h = v.height.unwrap_or(0);
        let fps = v.fps.map(|f| f.round() as u32).unwrap_or(0);
        let high_fps = fps >= 48;
        let vcodec = codec_for_format(v);
        let is_hls = is_hls_proto(v);
        let prem = is_premium(v);
        let mut v_eff = (*v).clone();
        if v_eff.tbr.is_none()
            && let Some(&tbr) = bucket_tbr.get(&(h, high_fps, prem))
        {
            v_eff.tbr = Some(tbr);
        }
        let video_only = v.acodec.as_deref() == Some("none");
        let muxed = !video_only;

        let want_mp4_audio = v.ext.as_deref() == Some("mp4") && (is_mp4_codec(v.vcodec.as_deref()) || vcodec == "H.264") && !is_hls;
        let pair_audio = (!muxed).then(|| pick_best_audio(&audios, want_mp4_audio)).flatten();

        let label = match resolved_tier(v) {
            t if t > 0 => format!("{t}p"),
            _ => quality_res_tag(v),
        };

        let mut detail_parts = Vec::new();
        if let (Some(w), Some(hh)) = (v.width, v.height) {
            detail_parts.push(format!("{w}×{hh}"));
        }
        if fps > 0 {
            detail_parts.push(format!("{fps}fps"));
        }

        let (format_expr, size, proto, pre_ext, pre_extract) = if let Some(a) = pair_audio {
            let a_id = a.format_id.as_deref().unwrap();
            let ext = choose_mux_ext(v, a);
            detail_parts.push(ext.to_ascii_uppercase());
            let pre = PreExtracted {
                id: extract.id.clone(),
                title: title.clone(),
                ext: ext.clone(),
                tracks: vec![v_eff.clone(), (*a).clone()],
                single: None,
                raw_json: Arc::clone(&raw_arc),
            };
            (format!("{v_id}+{a_id}"), format_size_label(&[&v_eff, a], extract.duration), proto_badge(&[v, a]), ext, Some(Arc::new(pre)))
        } else {
            let ext = v.ext.clone().unwrap_or_else(|| "mp4".into());
            detail_parts.push(ext.to_ascii_uppercase());
            let pre = PreExtracted {
                id: extract.id.clone(),
                title: title.clone(),
                ext: ext.clone(),
                tracks: Vec::new(),
                single: Some(v_eff.clone()),
                raw_json: Arc::clone(&raw_arc),
            };
            (v_id.to_string(), format_size_label(&[&v_eff], extract.duration), proto_badge(&[v]), ext, Some(Arc::new(pre)))
        };

        out.push(VideoQualityEntry {
            label,
            detail: detail_parts.join(" · "),
            size,
            proto,
            ext: pre_ext,
            format_expr,
            pre_extract,
        });
    }

    // Audio-only options: one best-quality option per distinct language (or a single row otherwise).
    let mut audio_seen = std::collections::HashSet::new();
    let mut sorted_audios = audios;
    let distinct_audio_langs: std::collections::HashSet<String> = sorted_audios
        .iter()
        .filter_map(|f| f.language.as_deref().map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()))
        .collect();
    let multi_lang_audio = distinct_audio_langs.len() >= 2;
    sorted_audios.sort_by(|a, b| {
        let br = |f: &FormatInfo| {
            let direct = usize::from(!is_hls_proto(f));
            (direct, f.language_preference.unwrap_or(0), f.abr.or(f.tbr).unwrap_or(0.0).round() as u64, f.filesize.unwrap_or(0))
        };
        br(b).cmp(&br(a))
    });
    for a in sorted_audios {
        let Some(a_id) = a.format_id.as_deref() else { continue };
        let ext = a.ext.as_deref().unwrap_or("m4a");
        let lang_key = a.language.as_deref().map(|s| s.trim().to_ascii_lowercase()).unwrap_or_default();
        let dedup_key = if multi_lang_audio { lang_key.clone() } else { String::new() };
        if !audio_seen.insert(dedup_key) {
            continue;
        }
        let label = if multi_lang_audio && !lang_key.is_empty() {
            format!("Audio only · {}", clean_audio_name(a.format_note.as_deref(), &lang_key))
        } else {
            "Audio only".into()
        };
        let br_text = a.abr.or(a.tbr).map(|b| format!("{} kbps · ", b.round() as u64)).unwrap_or_default();
        let pre = PreExtracted {
            id: extract.id.clone(),
            title: title.clone(),
            ext: ext.to_string(),
            tracks: Vec::new(),
            single: Some((*a).clone()),
            raw_json: Arc::clone(&raw_arc),
        };
        out.push(VideoQualityEntry {
            label,
            detail: format!("{br_text}{}", ext.to_ascii_uppercase()),
            size: format_size_label(&[a], extract.duration),
            proto: proto_badge(&[a]),
            ext: ext.to_string(),
            format_expr: a_id.to_string(),
            pre_extract: Some(Arc::new(pre)),
        });
    }

    if out.is_empty() {
        let fallback_fid = extract.formats.as_deref().and_then(|fs| fs.first()).and_then(|f| f.format_id.clone());
        let single_fmt = FormatInfo {
            format_id: fallback_fid,
            url: extract.url.clone(),
            ext: extract.ext.clone(),
            protocol: extract.protocol.clone(),
            filesize: extract.filesize,
            filesize_approx: extract.filesize_approx,
            vcodec: None,
            acodec: None,
            width: None,
            height: None,
            fps: None,
            tbr: None,
            abr: None,
            format_note: None,
            http_headers: extract.http_headers.clone(),
            cookies: extract.cookies.clone(),
            unauthenticated: extract.unauthenticated,
            language: None,
            language_preference: None,
        };
        let ext = extract.ext.clone().unwrap_or_else(|| "mp4".into());
        out.push(VideoQualityEntry {
            label: "Best available".into(),
            detail: ext.to_ascii_uppercase(),
            size: format_size_label(&[&single_fmt], extract.duration),
            proto: proto_badge(&[&single_fmt]),
            ext: ext.clone(),
            format_expr: Quality::Best.format_expr().into(),
            pre_extract: single_fmt.is_http_or_hls().then(|| {
                Arc::new(PreExtracted {
                    id: extract.id.clone(),
                    title,
                    ext,
                    tracks: Vec::new(),
                    single: Some(single_fmt),
                    raw_json: Arc::clone(&raw_arc),
                })
            }),
        });
    }
    out
}

fn build_subtitles(extract: &Extract) -> Vec<VideoSubtitleEntry> {
    let Some(map) = &extract.subtitles else { return Vec::new() };
    let mut out = Vec::new();
    for (lang, entries) in map {
        if lang.eq_ignore_ascii_case("live_chat") {
            continue;
        }
        let srt_url = entries.iter().find(|e| e.ext.as_deref() == Some("srt")).and_then(|e| e.url.clone());
        let vtt_url = entries
            .iter()
            .find(|e| matches!(e.ext.as_deref(), Some("vtt" | "webvtt")))
            .or_else(|| {
                entries.iter().find(|e| {
                    e.ext.as_deref() == Some("m3u8")
                        || e.url.as_deref().is_some_and(|u| u.split(['?', '#']).next().unwrap_or(u).to_ascii_lowercase().ends_with(".m3u8"))
                })
            })
            .and_then(|e| e.url.clone());
        if srt_url.is_none() && vtt_url.is_none() {
            continue;
        }
        let name = entries
            .iter()
            .find_map(|e| e.name.as_deref())
            .filter(|n| !n.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| lang_display_name(lang));
        let exts = match (srt_url.is_some(), vtt_url.is_some()) {
            (true, true) => "SRT / VTT",
            (true, false) => "SRT",
            (false, true) => "VTT",
            (false, false) => unreachable!(),
        }
        .to_string();
        out.push(VideoSubtitleEntry { lang: lang.clone(), name, exts, srt_url, vtt_url });
    }
    out.sort_by(|a, b| {
        let rank = |l: &str| {
            if l.eq_ignore_ascii_case("en") || l.eq_ignore_ascii_case("eng") {
                0
            } else if is_english_lang(l) {
                1
            } else {
                2
            }
        };
        (rank(&a.lang), a.name.to_ascii_lowercase(), a.lang.clone()).cmp(&(rank(&b.lang), b.name.to_ascii_lowercase(), b.lang.clone()))
    });
    out
}

/// Merges browser-discovered subtitle hints into `subs`, avoiding duplicate
/// URLs or duplicate tracks when `yt-dlp` already extracted the same language.
pub fn merge_subtitle_hints(subs: &mut Vec<VideoSubtitleEntry>, hints: &[crate::ipc::SubtitleHint]) {
    if hints.is_empty() {
        return;
    }
    for hint in hints {
        let url = hint.url.trim();
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            continue;
        }
        if subs.iter().any(|s| {
            s.srt_url.as_deref() == Some(url) || s.vtt_url.as_deref() == Some(url)
        }) {
            continue;
        }
        let path_only = url.split(['?', '#']).next().unwrap_or(url);
        let ext = hint
            .ext
            .as_deref()
            .map(|e| e.trim().to_ascii_lowercase())
            .filter(|e| e == "srt" || e == "vtt")
            .unwrap_or_else(|| {
                if path_only.to_ascii_lowercase().ends_with(".srt") {
                    "srt".to_string()
                } else {
                    "vtt".to_string()
                }
            });
        let lang = hint
            .lang
            .as_deref()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .unwrap_or("und")
            .to_string();
        let name = hint
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                if lang.eq_ignore_ascii_case("und") {
                    format!("External ({})", ext.to_ascii_uppercase())
                } else {
                    lang.clone()
                }
            });

        if !lang.eq_ignore_ascii_case("und") {
            if let Some(existing) = subs.iter_mut().find(|s| {
                s.lang.eq_ignore_ascii_case(&lang) || s.name.eq_ignore_ascii_case(&name)
            }) {
                let slot = if ext == "srt" { &mut existing.srt_url } else { &mut existing.vtt_url };
                if slot.is_none() {
                    *slot = Some(url.to_string());
                    existing.exts = match (existing.srt_url.is_some(), existing.vtt_url.is_some()) {
                        (true, true) => "SRT / VTT",
                        (true, false) => "SRT",
                        (false, true) => "VTT",
                        (false, false) => "",
                    }
                    .to_string();
                    continue;
                }
            }
        }

        let (srt_url, vtt_url, exts) = if ext == "srt" {
            (Some(url.to_string()), None, "SRT".to_string())
        } else {
            (None, Some(url.to_string()), "VTT".to_string())
        };
        subs.push(VideoSubtitleEntry { lang, name, exts, srt_url, vtt_url });
    }

    subs.sort_by(|a, b| {
        let rank = |l: &str| {
            if l.eq_ignore_ascii_case("en") || l.eq_ignore_ascii_case("eng") {
                0
            } else if is_english_lang(l) {
                1
            } else {
                2
            }
        };
        (rank(&a.lang), a.name.to_ascii_lowercase(), a.lang.clone()).cmp(&(
            rank(&b.lang),
            b.name.to_ascii_lowercase(),
            b.lang.clone(),
        ))
    });
}

fn build_chapters(extract: &Extract) -> (Vec<VideoChapterEntry>, Vec<(f64, f64, String)>) {
    let entries = extract.chapters.as_deref().unwrap_or(&[]);
    let total_dur = extract.duration.unwrap_or(0.0);
    let mut ui_list = Vec::new();
    let mut raw_list = Vec::new();
    let valid: Vec<&ChapterEntry> = entries
        .iter()
        .filter(|c| c.title.as_deref().is_some_and(|t| !t.trim().is_empty()))
        .collect();
    for (idx, c) in valid.iter().enumerate() {
        let title = c.title.as_deref().unwrap().trim().to_string();
        let start = c.start_time.unwrap_or(0.0).max(0.0);
        let next_start = valid.get(idx + 1).and_then(|n| n.start_time).unwrap_or(total_dur);
        let end = c.end_time.unwrap_or(next_start).max(start + 0.1);
        ui_list.push(VideoChapterEntry { time: fmt_duration_secs(start), title: title.clone() });
        raw_list.push((start, end, title));
    }
    (ui_list, raw_list)
}

fn parse_inspection_from_extract(url: &str, extract: Extract, raw_json: Arc<[u8]>) -> VideoInspection {
    let title = extract.title.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| engine::name_from_url(url));
    let artist = extract.channel.clone().or_else(|| extract.uploader.clone()).filter(|s| !s.trim().is_empty());
    let extractor = extract.extractor_key.clone().unwrap_or_default();
    let is_live = extract.is_live == Some(true);
    let was_live = extract.was_live == Some(true);
    let live_badge = if is_live {
        "Live stream".into()
    } else if was_live {
        "Recorded stream".into()
    } else {
        String::new()
    };
    let duration = extract
        .duration_string
        .clone()
        .or_else(|| extract.duration.map(fmt_duration_secs))
        .unwrap_or_else(|| if is_live { "LIVE".into() } else { String::new() });
    let playlist_note = if url.contains("list=") || url.contains("/playlist") {
        "Single video from playlist".into()
    } else {
        String::new()
    };

    let qualities = build_qualities(url, &extract, raw_json);
    let audio_tracks = build_audio_tracks(&extract);
    let subtitles = build_subtitles(&extract);
    let (chapters, chapters_raw) = build_chapters(&extract);

    VideoInspection {
        url: url.to_string(),
        title,
        extractor,
        duration,
        duration_secs: extract.duration.filter(|&d| d > 0.0),
        artist,
        thumbnail_url: extract.thumbnail,
        playlist_note,
        live_badge,
        qualities,
        audio_tracks,
        subtitles,
        chapters,
        chapters_raw,
        resolved_cookies: None,
    }
}

pub fn parse_inspection(url: &str, raw_json: &[u8]) -> engine::Result<VideoInspection> {
    let extract: Extract = serde_json::from_slice(raw_json)
        .map_err(|e| Error::External(format!("invalid yt-dlp metadata: {e}")))?;
    Ok(parse_inspection_from_extract(url, extract, Arc::<[u8]>::from(raw_json)))
}

pub fn is_auth_required_error(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    low.contains("sign in to confirm")
        || low.contains("verify you're signed in")
        || low.contains("not a bot")
        || low.contains("--cookies-from-browser")
        || low.contains("--cookies")
        || low.contains("members-only")
        || low.contains("private video")
        || low.contains("login required")
}

fn stale_ytdlp_signal(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    low.contains("n challenge solving failed")
        || low.contains("only images are available")
        || low.contains("requested format is not available")
        || low.contains("no such option")
}

fn can_auto_upgrade_ytdlp(ytdlp: &Path) -> bool {
    if !ytdlp.starts_with(managed_tools_dir()) {
        return true;
    }
    static LAST_CHECK: std::sync::OnceLock<std::sync::Mutex<Option<std::time::Instant>>> = std::sync::OnceLock::new();
    let lock = LAST_CHECK.get_or_init(|| std::sync::Mutex::new(None));
    let Ok(mut guard) = lock.lock() else { return false };
    let due = guard.is_none_or(|t| t.elapsed() >= Duration::from_secs(6 * 3600));
    if due {
        *guard = Some(std::time::Instant::now());
    }
    due
}

fn extract_has_playable_media(e: &Extract) -> bool {
    if e.url.is_some() {
        return true;
    }
    if e.requested_formats.as_deref().is_some_and(|fs| fs.iter().any(FormatInfo::is_http_or_hls)) {
        return true;
    }
    e.formats.as_deref().is_some_and(|fs| {
        fs.iter().any(|f| {
            f.format_id.is_some()
                && f.protocol.as_deref() != Some("mhtml")
                && f.url.as_deref().is_some_and(|u| u.starts_with("http://") || u.starts_with("https://"))
                && (f.has_video() || f.has_audio() || f.height.is_some())
        })
    })
}

pub fn is_keyring_locked_error(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    low.contains("secret.error.islocked")
        || (low.contains("keyring") && low.contains("locked"))
        || (low.contains("/org/freedesktop/secrets/") && low.contains("locked"))
}

pub fn format_ytdlp_error(raw: &str) -> String {
    let clean = raw.trim().strip_prefix("ERROR:").unwrap_or(raw).trim();
    if is_keyring_locked_error(clean) {
        return "Your Linux keyring is locked, so SDM couldn't read browser cookies. Unlock your Login keyring (or open your browser), or choose a cookies.txt file.".into();
    }
    if is_auth_required_error(clean) {
        return "YouTube / this site asked to verify you're signed in. Pick a browser you're signed into below (or choose a cookies.txt file) and retry.".into();
    }
    if clean.to_ascii_lowercase().starts_with("unsupported url") {
        return "No downloadable file or video found at this link".into();
    }
    clean.to_string()
}

fn cookie_host_key(url: &str) -> Option<String> {
    let parsed = engine::Url::parse(url.trim()).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host == "youtu.be" || host.ends_with(".youtube.com") || host == "youtube.com" {
        return Some("youtube.com".into());
    }
    Some(host.strip_prefix("www.").unwrap_or(&host).to_string())
}

fn host_cookie_cache() -> &'static std::sync::Mutex<HashMap<String, (String, std::time::Instant)>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<HashMap<String, (String, std::time::Instant)>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn locked_browser_cache() -> &'static std::sync::Mutex<HashMap<String, (String, std::time::Instant)>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<HashMap<String, (String, std::time::Instant)>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

pub fn cached_cookie_for_url(url: &str) -> Option<String> {
    let key = cookie_host_key(url)?;
    let mut g = host_cookie_cache().lock().ok()?;
    let (cookie, at) = g.get(&key)?.clone();
    if at.elapsed() >= Duration::from_secs(30 * 60) {
        g.remove(&key);
        return None;
    }
    if !cookie.starts_with("file:") && is_browser_locked(&cookie) {
        g.remove(&key);
        return None;
    }
    Some(cookie)
}

pub fn cache_cookie_for_url(url: &str, cookie: &str) {
    let c = cookie.trim();
    if c.is_empty() {
        return;
    }
    if let Some(key) = cookie_host_key(url)
        && let Ok(mut g) = host_cookie_cache().lock()
    {
        g.insert(key, (c.to_string(), std::time::Instant::now()));
    }
}

fn evict_cached_cookie(cookie: &str) {
    if let Ok(mut g) = host_cookie_cache().lock() {
        g.retain(|_, (v, _)| v != cookie);
    }
}

fn mark_browser_locked(browser: &str, err: &str) {
    if let Ok(mut g) = locked_browser_cache().lock() {
        g.insert(browser.to_string(), (err.to_string(), std::time::Instant::now()));
    }
}

fn locked_browser_error(browser: &str) -> Option<String> {
    let mut g = locked_browser_cache().lock().ok()?;
    let (msg, at) = g.get(browser)?;
    if at.elapsed() < Duration::from_secs(5 * 60) {
        Some(msg.clone())
    } else {
        g.remove(browser);
        None
    }
}

fn is_browser_locked(browser: &str) -> bool {
    locked_browser_error(browser).is_some()
}

/// Inspect full video metadata (`yt-dlp -J`) without starting a download yet.
/// Uses cookie-less extraction first for speed and automatically falls back to
/// unlocked browser cookies when a site asks for sign-in verification.
pub async fn inspect(
    client: &Client,
    url: &str,
    cookies: &str,
    headers: &[(String, String)],
    cancel: &CancellationToken,
) -> engine::Result<Option<VideoInspection>> {
    let phase = phase::Phase::new(phase::EXTRACTING);
    inspect_with_phase(client, url, cookies, headers, &phase, cancel).await
}

async fn fetch_http_head_len(
    client: &Client,
    url: &str,
    headers: &engine::HeaderMap,
    cancel: &CancellationToken,
    wait: Duration,
) -> Option<u64> {
    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return None,
        r = tokio::time::timeout(wait, client.head(url).headers(headers.clone()).send()) => r.ok()?.ok()?,
    };
    if !resp.status().is_success() {
        return None;
    }
    resp.headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
}

async fn fetch_http_exact_len_tagged(
    client: &Client,
    url: &str,
    headers: engine::HeaderMap,
    cancel: &CancellationToken,
) -> Option<(u64, bool)> {
    if let Some(len) = fetch_http_head_len(client, url, &headers, cancel, Duration::from_millis(3000)).await {
        return Some((len, true));
    }
    if cancel.is_cancelled() {
        return None;
    }
    let range_resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return None,
        r = tokio::time::timeout(
            Duration::from_millis(2500),
            client.get(url).headers(headers).header("range", "bytes=0-0").send(),
        ) => r.ok()?.ok()?,
    };
    if range_resp.status() != engine::StatusCode::PARTIAL_CONTENT {
        return None;
    }
    match range_resp
        .headers()
        .get("content-range")
        .and_then(|v| v.to_str().ok())
        .and_then(engine::parse_content_range)
    {
        Some(engine::ContentRange::Satisfied { total: Some(n), .. }) if n > 0 => Some((n, false)),
        _ => None,
    }
}

async fn fetch_http_exact_len(
    client: &Client,
    url: &str,
    headers: engine::HeaderMap,
    cancel: &CancellationToken,
) -> Option<u64> {
    fetch_http_exact_len_tagged(client, url, headers, cancel).await.map(|(n, _)| n)
}

async fn probe_http_stream_size(
    client: &Client,
    url: &str,
    headers: engine::HeaderMap,
    cancel: &CancellationToken,
) -> Option<(u64, bool)> {
    fetch_http_exact_len(client, url, headers, cancel).await.map(|len| (len, false))
}

enum FetchedHlsBody {
    Clen(u64),
    Text { final_url: String, text: String },
}

async fn fetch_hls_playlist_body(
    client: &Client,
    m3u8_url: &str,
    headers: &engine::HeaderMap,
    cancel: &CancellationToken,
) -> Option<FetchedHlsBody> {
    let mut resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return None,
        r = tokio::time::timeout(Duration::from_millis(2500), client.get(m3u8_url).headers(headers.clone()).send()) => r.ok()?.ok()?,
    };
    if !resp.status().is_success() {
        return None;
    }
    // Resolve relative URIs against the final redirected playlist URL (RFC 8216).
    let base = resp.url().clone();

    let mut buf = Vec::with_capacity(8192);
    let mut scan_pos = 0usize;
    let mut checked_first_seg = false;
    while buf.len() < 2 * 1024 * 1024 {
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return None,
            c = tokio::time::timeout(Duration::from_millis(1500), resp.chunk()) => c.ok()?.ok()?,
        };
        let Some(c) = chunk else { break };
        buf.extend_from_slice(&c);

        // Scan newly arrived complete lines for the first segment URL. If it carries
        // YouTube `clen=`, return immediately without downloading the rest of the playlist.
        while !checked_first_seg
            && let Some(rel_nl) = buf[scan_pos..].iter().position(|&b| b == b'\n')
        {
            let line = String::from_utf8_lossy(&buf[scan_pos..scan_pos + rel_nl]);
            let trimmed = line.trim();
            scan_pos += rel_nl + 1;
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            checked_first_seg = true;
            if let Ok(seg_url) = base.join(trimmed)
                && let Some(clen) = youtube_clen(seg_url.as_str())
            {
                return Some(FetchedHlsBody::Clen(clen));
            }
            break;
        }
    }
    Some(FetchedHlsBody::Text { final_url: base.to_string(), text: String::from_utf8_lossy(&buf).into_owned() })
}

#[derive(Clone, Copy)]
struct HlsSizeOpts {
    duration_hint: Option<f64>,
    full_head_limit: Option<usize>,
    /// Max additional HEAD requests for adaptive sampling when a playlist exceeds `full_head_limit`.
    sample_head_budget: usize,
    soft_budget: Option<Duration>,
    concurrency: usize,
}

type HlsProbeCacheMap = HashMap<String, (bool, Option<(u64, bool)>)>;

fn hls_probe_cache() -> &'static std::sync::Mutex<HlsProbeCacheMap> {
    static CACHE: OnceLock<std::sync::Mutex<HlsProbeCacheMap>> = OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn cache_hls_meta(url: &str, needs_subprocess: bool, size: Option<(u64, bool)>) {
    if let Ok(mut g) = hls_probe_cache().lock() {
        if g.len() >= 64
            && !g.contains_key(url)
            && let Some(k) = g.keys().next().cloned()
        {
            g.remove(&k);
        }
        let merged_sz = match (g.get(url).and_then(|v| v.1), size) {
            (Some((old, false)), Some((_, true))) => Some((old, false)),
            (_, Some(new)) => Some(new),
            (old, None) => old,
        };
        let prev_sub = g.get(url).is_some_and(|v| v.0);
        g.insert(url.to_string(), (prev_sub || needs_subprocess, merged_sz));
    }
}

fn cached_hls_meta(url: &str) -> Option<(bool, Option<(u64, bool)>)> {
    hls_probe_cache().lock().ok().and_then(|g| g.get(url).copied())
}

fn playlist_needs_subprocess(text: &str) -> bool {
    text.lines().map(str::trim).any(|l| {
        (l.starts_with("#EXT-X-KEY") && !l.contains("METHOD=NONE"))
            || l.starts_with("#EXT-X-SESSION-KEY")
            || l.starts_with("#EXT-X-STREAM-INF")
            || l.starts_with("#EXT-X-BYTERANGE")
            || l.starts_with("#EXT-X-DISCONTINUITY")
    })
}

fn weighted_hls_estimate(
    segments: &[HlsProbeSegment],
    resolved: &[Option<u64>],
    init_map: Option<&(String, Option<u64>)>,
    resolved_init: Option<u64>,
    total_secs: f64,
) -> Option<(u64, bool)> {
    let n = segments.len();
    let mut resolved_count = 0usize;
    let mut resolved_bytes = 0u64;
    let mut resolved_secs = 0.0f64;
    for (i, seg) in segments.iter().enumerate() {
        if let Some(len) = resolved[i] {
            resolved_count += 1;
            resolved_bytes = resolved_bytes.saturating_add(len);
            resolved_secs += seg.secs;
        }
    }
    if resolved_count == 0 || resolved_bytes == 0 {
        return None;
    }

    let init_bytes = resolved_init.unwrap_or(0);
    if resolved_count == n && (init_map.is_none() || resolved_init.is_some()) {
        return Some((resolved_bytes.saturating_add(init_bytes), false));
    }

    let est = if resolved_secs > 0.0 && total_secs > resolved_secs {
        let rem_secs = total_secs - resolved_secs;
        let rem_bytes = ((resolved_bytes as f64 / resolved_secs) * rem_secs).round() as u64;
        resolved_bytes.saturating_add(init_bytes).saturating_add(rem_bytes)
    } else {
        let avg = (resolved_bytes / resolved_count as u64).saturating_mul(n as u64);
        avg.saturating_add(init_bytes)
    };
    (est > 0).then_some((est, true))
}

/// Choose evenly-spaced sample indices from `pending`, scaling the sample size
/// to the bitrate dispersion observed across the initial anchor segments.
fn adaptive_hls_sample_indices(
    segments: &[HlsProbeSegment],
    resolved: &[Option<u64>],
    pending: &[usize],
    budget: usize,
) -> Vec<usize> {
    if pending.is_empty() || budget == 0 {
        return Vec::new();
    }
    let rates: Vec<f64> = resolved
        .iter()
        .enumerate()
        .filter_map(|(i, len)| {
            let b = (*len)? as f64;
            let s = segments[i].secs;
            Some(if s > 0.0 { b / s } else { b })
        })
        .collect();
    let target = if rates.len() >= 2 {
        let mean = rates.iter().sum::<f64>() / rates.len() as f64;
        if mean > 0.0 {
            let var = rates.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / rates.len() as f64;
            let cv = var.sqrt() / mean;
            if cv < 0.08 {
                budget.min(8)
            } else if cv < 0.25 {
                budget.min(20)
            } else {
                budget
            }
        } else {
            budget.min(8)
        }
    } else {
        budget.min(12)
    };
    let k = target.min(pending.len());
    if k == pending.len() {
        return pending.to_vec();
    }
    let mut picked = Vec::with_capacity(k);
    for i in 0..k {
        let pos = if k == 1 {
            pending.len() / 2
        } else {
            (i * (pending.len() - 1)) / (k - 1)
        };
        picked.push(pending[pos]);
    }
    picked.dedup();
    picked
}

async fn resolve_hls_items_size_with_progress(
    client: &Client,
    segments: &[HlsProbeSegment],
    init_map: Option<&(String, Option<u64>)>,
    total_secs: f64,
    headers: &engine::HeaderMap,
    opts: HlsSizeOpts,
    progress_key: &str,
    progress_tx: Option<&tokio::sync::mpsc::UnboundedSender<(String, u64, bool)>>,
    cancel: &CancellationToken,
) -> Option<(u64, bool)> {
    let n = segments.len();
    if n == 0 {
        return None;
    }
    if let Some(clen) = youtube_clen(&segments[n / 2].url) {
        return Some((clen, false));
    }

    // 0-RTT path: `#EXT-X-BYTERANGE` gives exact byte lengths directly from the playlist.
    if segments.iter().all(|s| s.byte_len.is_some()) {
        let seg_sum: u64 = segments.iter().filter_map(|s| s.byte_len).fold(0u64, u64::saturating_add);
        let init_sum = match init_map {
            Some((_, Some(len))) => *len,
            Some((u, None)) => fetch_http_exact_len(client, u, headers.clone(), cancel).await.unwrap_or(0),
            None => 0,
        };
        let total = seg_sum.saturating_add(init_sum);
        return (total > 0).then_some((total, false));
    }

    let mut resolved: Vec<Option<u64>> = vec![None; n];
    let mut resolved_init = init_map.and_then(|(_, len)| *len);
    let mut head_ok = false;

    // 1-RTT anchor probe: sample up to 7 evenly-spaced segments (plus init map if needed).
    let raw_anchors = if n <= 7 {
        (0..n).collect::<Vec<_>>()
    } else {
        let mut pts = vec![0, n / 6, n / 3, n / 2, (n * 2) / 3, (n * 5) / 6, n - 1];
        pts.sort_unstable();
        pts.dedup();
        pts
    };

    let mut anchor_set = JoinSet::new();
    for idx in raw_anchors {
        let (cl, u, h, tok) = (client.clone(), segments[idx].url.clone(), headers.clone(), cancel.clone());
        anchor_set.spawn(async move { (Some(idx), fetch_http_exact_len_tagged(&cl, &u, h, &tok).await) });
    }
    if let Some((u, None)) = init_map {
        let (cl, u, h, tok) = (client.clone(), u.clone(), headers.clone(), cancel.clone());
        anchor_set.spawn(async move { (None, fetch_http_exact_len_tagged(&cl, &u, h, &tok).await) });
    }
    while let Some(res) = anchor_set.join_next().await {
        if let Ok((slot, Some((len, via_head)))) = res {
            head_ok |= via_head;
            match slot {
                Some(idx) => resolved[idx] = Some(len),
                None => resolved_init = Some(len),
            }
        }
    }
    if cancel.is_cancelled() {
        return None;
    }

    let pending_indices: Vec<usize> = (0..n).filter(|&i| resolved[i].is_none()).collect();
    let to_probe = if !head_ok || pending_indices.is_empty() {
        Vec::new()
    } else if opts.full_head_limit.is_none_or(|lim| n <= lim) {
        pending_indices
    } else {
        adaptive_hls_sample_indices(segments, &resolved, &pending_indices, opts.sample_head_budget)
    };
    // Emit fast 1-RTT sample (~150ms) immediately before probing remaining/sampled segments.
    if !to_probe.is_empty() {
        if let Some(tx) = progress_tx
            && let Some((est, approx)) = weighted_hls_estimate(segments, &resolved, init_map, resolved_init, total_secs)
        {
            let _ = tx.send((progress_key.to_string(), est, approx));
        }

        let max_conc = opts.concurrency.clamp(4, 64);
        let mut iter = to_probe.into_iter();
        let mut set = JoinSet::new();
        let spawn_head = |set: &mut JoinSet<(usize, Option<u64>)>, idx: usize| {
            let (cl, u, h, tok) = (client.clone(), segments[idx].url.clone(), headers.clone(), cancel.clone());
            set.spawn(async move { (idx, fetch_http_head_len(&cl, &u, &h, &tok, Duration::from_millis(2200)).await) });
        };
        for _ in 0..max_conc {
            let Some(idx) = iter.next() else { break };
            spawn_head(&mut set, idx);
        }
        let deadline = opts.soft_budget.map(|b| tokio::time::Instant::now() + b);
        loop {
            let joined = if let Some(dl) = deadline {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return None,
                    _ = tokio::time::sleep_until(dl) => None,
                    res = set.join_next() => res,
                }
            } else {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return None,
                    res = set.join_next() => res,
                }
            };
            let Some(res) = joined else { break };
            if let Ok((idx, Some(len))) = res {
                resolved[idx] = Some(len);
            }
            if let Some(idx) = iter.next() {
                spawn_head(&mut set, idx);
            }
        }
    }

    weighted_hls_estimate(segments, &resolved, init_map, resolved_init, total_secs)
}

async fn resolve_hls_items_size(
    client: &Client,
    segments: &[HlsProbeSegment],
    init_map: Option<&(String, Option<u64>)>,
    total_secs: f64,
    headers: &engine::HeaderMap,
    opts: HlsSizeOpts,
    cancel: &CancellationToken,
) -> Option<(u64, bool)> {
    resolve_hls_items_size_with_progress(client, segments, init_map, total_secs, headers, opts, "", None, cancel).await
}

async fn probe_hls_stream_size_with_opts(
    client: &Client,
    m3u8_url: &str,
    headers: engine::HeaderMap,
    opts: HlsSizeOpts,
    progress_key: &str,
    progress_tx: Option<&tokio::sync::mpsc::UnboundedSender<(String, u64, bool)>>,
    cancel: &CancellationToken,
) -> Option<(u64, bool)> {
    let mut cur_url = m3u8_url.to_string();
    let mut master_bw: Option<u64> = None;
    let mut needs_subprocess = false;

    for _hop in 0..2 {
        let (base_url, text) = match fetch_hls_playlist_body(client, &cur_url, &headers, cancel).await {
            Some(FetchedHlsBody::Clen(clen)) => {
                cache_hls_meta(m3u8_url, needs_subprocess, Some((clen, false)));
                return Some((clen, false));
            }
            Some(FetchedHlsBody::Text { final_url, text }) => (final_url, text),
            None => {
                if let (Some(bw), Some(dur)) = (master_bw, opts.duration_hint.filter(|&d| d > 0.0)) {
                    let est = ((bw as f64 / 8.0) * dur).round() as u64;
                    if est > 0 {
                        cache_hls_meta(m3u8_url, true, Some((est, true)));
                        return Some((est, true));
                    }
                }
                return None;
            }
        };

        needs_subprocess |= playlist_needs_subprocess(&text);
        match parse_hls_probe_playlist(&base_url, &text) {
            Some(HlsProbeParsed::Master { best_url, bandwidth_bps }) => {
                needs_subprocess = true;
                cache_hls_meta(m3u8_url, true, None);
                cur_url = best_url;
                master_bw = bandwidth_bps.or(master_bw);
            }
            Some(HlsProbeParsed::Media(manifest)) => {
                cache_hls_meta(m3u8_url, needs_subprocess, None);
                let res = resolve_hls_items_size_with_progress(
                    client,
                    &manifest.segments,
                    manifest.init_map.as_ref(),
                    manifest.total_secs,
                    &headers,
                    opts,
                    progress_key,
                    progress_tx,
                    cancel,
                )
                .await;
                if let Some(val) = res {
                    cache_hls_meta(m3u8_url, needs_subprocess, Some(val));
                    return Some(val);
                }
                if let Some(bw) = master_bw
                    && manifest.total_secs > 0.0
                {
                    let est = ((bw as f64 / 8.0) * manifest.total_secs).round() as u64;
                    if est > 0 {
                        cache_hls_meta(m3u8_url, needs_subprocess, Some((est, true)));
                        return Some((est, true));
                    }
                }
                return None;
            }
            None => {
                if let (Some(bw), Some(dur)) = (master_bw, opts.duration_hint.filter(|&d| d > 0.0)) {
                    let est = ((bw as f64 / 8.0) * dur).round() as u64;
                    if est > 0 {
                        cache_hls_meta(m3u8_url, needs_subprocess, Some((est, true)));
                        return Some((est, true));
                    }
                }
                return None;
            }
        }
    }
    None
}

#[cfg_attr(not(test), allow(dead_code))]
async fn probe_hls_stream_size(
    client: &Client,
    m3u8_url: &str,
    headers: engine::HeaderMap,
    cancel: &CancellationToken,
) -> Option<(u64, bool)> {
    probe_hls_stream_size_with_opts(
        client,
        m3u8_url,
        headers,
        HlsSizeOpts {
            duration_hint: None,
            full_head_limit: Some(64),
            sample_head_budget: 24,
            soft_budget: Some(Duration::from_millis(2200)),
            concurrency: 16,
        },
        "",
        None,
        cancel,
    )
    .await
}

pub const CALCULATING_SIZE: &str = "Calculating…";
pub type QualitySizeUpdate = (usize, String, Option<Arc<PreExtracted>>);

fn format_needs_size_probe(f: &FormatInfo) -> bool {
    f.is_http_or_hls()
        && f.filesize.is_none()
        && f.url.as_deref().is_some_and(|u| youtube_clen(u).is_none())
}

pub fn has_pending_size_probes(info: &VideoInspection) -> bool {
    info.qualities.iter().any(|q| {
        q.pre_extract.as_ref().is_some_and(|pre| {
            pre.tracks.iter().any(format_needs_size_probe) || pre.single.as_ref().is_some_and(format_needs_size_probe)
        })
    })
}

fn mark_calculating_sizes(info: &mut VideoInspection) {
    for q in &mut info.qualities {
        let needs = q.pre_extract.as_ref().is_some_and(|pre| {
            pre.tracks.iter().any(format_needs_size_probe) || pre.single.as_ref().is_some_and(format_needs_size_probe)
        });
        if needs && q.size == "Size unknown" {
            q.size = CALCULATING_SIZE.into();
        }
    }
}

fn apply_overrides_to_quality(
    q: &mut VideoQualityEntry,
    dur: Option<f64>,
    overrides: &HashMap<String, (u64, bool)>,
    pending_urls: &HashSet<String>,
) -> bool {
    let Some(pre_arc) = q.pre_extract.as_mut() else {
        return false;
    };
    let prev_size = q.size.clone();
    let pre = Arc::make_mut(pre_arc);
    let mut still_pending = false;
    let mut apply = |f: &mut FormatInfo| {
        if let Some(u) = f.url.as_deref() {
            if let Some(&(sz, approx)) = overrides.get(u) {
                if approx {
                    f.filesize_approx = Some(sz);
                } else {
                    f.filesize = Some(sz);
                    f.filesize_approx = None;
                }
            } else if pending_urls.contains(u) {
                still_pending = true;
            }
        }
    };
    for t in &mut pre.tracks {
        apply(t);
    }
    if let Some(ref mut s) = pre.single {
        apply(s);
    }
    let resolved = if let Some(ref s) = pre.single {
        format_size_with_overrides(&[s], dur, overrides)
    } else if !pre.tracks.is_empty() {
        let refs: Vec<&FormatInfo> = pre.tracks.iter().collect();
        format_size_with_overrides(&refs, dur, overrides)
    } else {
        return false;
    };
    q.size = if resolved == "Size unknown" && still_pending {
        CALCULATING_SIZE.into()
    } else {
        resolved
    };
    q.size != prev_size
}

pub async fn probe_inspection_sizes(
    client: &Client,
    headers: &[(String, String)],
    qualities: &mut [VideoQualityEntry],
    duration_secs: Option<f64>,
    cancel: &CancellationToken,
    mut on_update: impl FnMut(Vec<QualitySizeUpdate>),
) {
    let mut pending: Vec<(String, bool, engine::HeaderMap)> = Vec::new();
    let mut seen_urls = HashSet::new();
    let collect_fmt = |f: &FormatInfo, seen: &mut HashSet<String>, out: &mut Vec<(String, bool, engine::HeaderMap)>| {
        if !format_needs_size_probe(f) {
            return;
        }
        let Some(u) = f.url.as_deref() else { return };
        if !seen.insert(u.to_string()) {
            return;
        }
        let is_hls = matches!(f.protocol.as_deref(), Some("m3u8" | "m3u8_native"));
        out.push((
            u.to_string(),
            is_hls,
            format_headers_with_cookies(headers, f.http_headers.as_ref(), f.cookies.as_deref(), f.unauthenticated),
        ));
    };

    for q in qualities.iter() {
        if let Some(ref pre) = q.pre_extract {
            for t in &pre.tracks {
                collect_fmt(t, &mut seen_urls, &mut pending);
            }
            if let Some(ref s) = pre.single {
                collect_fmt(s, &mut seen_urls, &mut pending);
            }
        }
    }
    if pending.is_empty() {
        return;
    }

    let hls_count = pending.iter().filter(|(_, is_hls, _)| *is_hls).count();
    let hls_opts = HlsSizeOpts {
        duration_hint: duration_secs,
        full_head_limit: Some(if hls_count <= 2 { 64 } else { 32 }),
        sample_head_budget: if hls_count <= 2 { 24 } else { 12 },
        soft_budget: Some(Duration::from_millis(if hls_count <= 2 { 2200 } else { 1500 })),
        concurrency: if hls_count <= 2 { 16 } else { 8 },
    };

    let (prog_tx, mut prog_rx) = tokio::sync::mpsc::unbounded_channel::<(String, u64, bool)>();
    let mut overrides: HashMap<String, (u64, bool)> = HashMap::new();
    let mut iter = pending.into_iter();
    let mut set = JoinSet::new();
    let spawn_one = |set: &mut JoinSet<(String, Option<(u64, bool)>)>,
                     tx: &tokio::sync::mpsc::UnboundedSender<(String, u64, bool)>,
                     (u, is_hls, h): (String, bool, engine::HeaderMap)| {
        let (cl, tok, tx) = (client.clone(), cancel.clone(), tx.clone());
        set.spawn(async move {
            let res = if is_hls {
                probe_hls_stream_size_with_opts(&cl, &u, h, hls_opts, &u, Some(&tx), &tok).await
            } else {
                probe_http_stream_size(&cl, &u, h, &tok).await
            };
            (u, res)
        });
    };
    for _ in 0..12 {
        let Some(item) = iter.next() else { break };
        spawn_one(&mut set, &prog_tx, item);
    }
    let mut prog_tx = (iter.len() > 0).then_some(prog_tx);

    let emit_changes = |qualities: &mut [VideoQualityEntry],
                        overrides: &HashMap<String, (u64, bool)>,
                        seen_urls: &HashSet<String>,
                        on_update: &mut dyn FnMut(Vec<QualitySizeUpdate>)| {
        let mut changed = Vec::new();
        for (idx, q) in qualities.iter_mut().enumerate() {
            if apply_overrides_to_quality(q, duration_secs, overrides, seen_urls) {
                changed.push((idx, q.size.clone(), q.pre_extract.clone()));
            }
        }
        if !changed.is_empty() {
            on_update(changed);
        }
    };

    let deadline = tokio::time::Instant::now() + Duration::from_millis(6500);
    let mut prog_open = true;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep_until(deadline) => break,
            prog = prog_rx.recv(), if prog_open => {
                match prog {
                    Some((u, sz, approx)) => {
                        if seen_urls.contains(&u)
                            && !overrides.get(&u).is_some_and(|&(_, cur_ap)| !cur_ap && approx)
                        {
                            overrides.insert(u, (sz, approx));
                            emit_changes(qualities, &overrides, &seen_urls, &mut on_update);
                        }
                    }
                    None => prog_open = false,
                }
            }
            joined = set.join_next() => {
                match joined {
                    Some(Ok((u, Some(val)))) => {
                        seen_urls.remove(&u);
                        overrides.insert(u, val);
                        emit_changes(qualities, &overrides, &seen_urls, &mut on_update);
                    }
                    Some(Ok((u, None))) => {
                        seen_urls.remove(&u);
                        emit_changes(qualities, &overrides, &seen_urls, &mut on_update);
                    }
                    Some(Err(_)) => {}
                    None => break,
                }
                if let Some(item) = iter.next() {
                    if let Some(ref tx) = prog_tx {
                        spawn_one(&mut set, tx, item);
                    }
                    if iter.len() == 0 {
                        prog_tx = None;
                    }
                } else {
                    prog_tx = None;
                }
            }
        }
    }

    if cancel.is_cancelled() {
        return;
    }
    seen_urls.clear();
    let mut final_updates = Vec::new();
    for (idx, q) in qualities.iter_mut().enumerate() {
        if apply_overrides_to_quality(q, duration_secs, &overrides, &seen_urls) || q.size == CALCULATING_SIZE {
            if q.size == CALCULATING_SIZE {
                q.size = "Size unknown".into();
            }
            final_updates.push((idx, q.size.clone(), q.pre_extract.clone()));
        }
    }
    if !final_updates.is_empty() {
        on_update(final_updates);
    }
}

#[cfg_attr(not(test), allow(dead_code))]
async fn enrich_inspection_sizes(
    client: &Client,
    headers: &[(String, String)],
    info: &mut VideoInspection,
    cancel: &CancellationToken,
) {
    probe_inspection_sizes(client, headers, &mut info.qualities, info.duration_secs, cancel, |_| {}).await;
}

/// Inspect full video metadata (`yt-dlp -J`) while publishing live steps into `phase`.
pub async fn inspect_with_phase(
    client: &Client,
    url: &str,
    cookies: &str,
    headers: &[(String, String)],
    phase: &phase::Phase,
    cancel: &CancellationToken,
) -> engine::Result<Option<VideoInspection>> {
    phase.set_stage(phase::EXTRACTING);
    // Tier 1: Native Rust YouTube Innertube fast-path (~0.4s, no subprocess or JS solver).
    if let Some(info) = try_youtube_innertube_inspect(client, url, cookies, Some(phase), cancel).await {
        return Ok(Some(info));
    }
    if cancel.is_cancelled() {
        return Ok(None);
    }

    let (mut ytdlp, _) = match ensure_tools(client, false, phase, cancel).await {
        Ok(t) => t,
        Err(Error::External(m)) if m == "Paused" && cancel.is_cancelled() => return Ok(None),
        Err(e) => return Err(e),
    };

    let Some((extract, raw, resolved)) =
        run_ytdlp_json(client, &mut ytdlp, url, None, headers, cookies.trim(), Some(phase), cancel).await?
    else {
        return Ok(None);
    };

    phase.set_detail("Parsing video formats");
    let mut info = parse_inspection_from_extract(url, extract, raw);
    info.resolved_cookies = resolved;
    enrich_from_hls_master(client, url, headers, &mut info, cancel).await;
    mark_calculating_sizes(&mut info);
    Ok(Some(info))
}

const YT_BROWSER_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36";
const YT_HOME_URL: &str = "https://www.youtube.com/";
const YT_PLAYER_URL: &str = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";

struct InnertubeClient {
    name: &'static str,
    client_name: &'static str,
    client_version: &'static str,
    client_id: &'static str,
    user_agent: &'static str,
    device_make: Option<&'static str>,
    device_model: Option<&'static str>,
    os_name: Option<&'static str>,
    os_version: Option<&'static str>,
    android_sdk: Option<u32>,
}

const INNERTUBE_CLIENTS: &[InnertubeClient] = &[
    InnertubeClient {
        name: "visionos",
        client_name: "VISIONOS",
        client_version: "1.02",
        client_id: "101",
        user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.5 Safari/605.1.15",
        device_make: None,
        device_model: None,
        os_name: None,
        os_version: None,
        android_sdk: None,
    },
    InnertubeClient {
        name: "ios_producer",
        client_name: "IOS_PRODUCER",
        client_version: "0.147.945",
        client_id: "5",
        user_agent: "com.google.ios.youtubeproducer/0.147.945 (iPhone16,2; U; CPU iOS 18_3_2 like Mac OS X;)",
        device_make: Some("Apple"),
        device_model: Some("iPhone16,2"),
        os_name: Some("iPhone"),
        os_version: Some("18.3.2.22D82"),
        android_sdk: None,
    },
];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct InnertubeSession {
    visitor: String,
    cookie: String,
    #[serde(default)]
    saved_at: u64,
}

fn is_valid_yt_video_id(id: &str) -> bool {
    id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn innertube_session_cache() -> &'static tokio::sync::Mutex<Option<InnertubeSession>> {
    static CACHE: std::sync::OnceLock<tokio::sync::Mutex<Option<InnertubeSession>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| tokio::sync::Mutex::new(None))
}

fn innertube_session_path() -> PathBuf {
    managed_tools_dir().join("yt_session.json")
}

fn unix_secs_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn load_innertube_session_disk() -> Option<InnertubeSession> {
    let bytes = std::fs::read(innertube_session_path()).ok()?;
    let s: InnertubeSession = serde_json::from_slice(&bytes).ok()?;
    let now = unix_secs_now();
    // Refresh persisted sessions older than 24h to avoid stale visitor data.
    if s.saved_at > 0 && now.saturating_sub(s.saved_at) > 24 * 3600 {
        return None;
    }
    (!s.visitor.is_empty() && !s.cookie.is_empty()).then_some(s)
}

fn save_innertube_session_disk(session: &InnertubeSession) {
    let path = innertube_session_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(bytes) = serde_json::to_vec(session) {
        let _ = crate::store::write_atomic(&path, &bytes, false);
    }
}

fn extract_json_string_field(html: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let mut rest = html;
    while let Some(pos) = rest.find(&pat) {
        rest = &rest[pos + pat.len()..];
        let after = rest.trim_start();
        let Some(after_colon) = after.strip_prefix(':') else { continue };
        let after_ws = after_colon.trim_start();
        let Some(after_quote) = after_ws.strip_prefix('"') else { continue };
        if let Some(end) = after_quote.find('"') {
            let val = &after_quote[..end];
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

async fn fetch_innertube_session_from(
    client: &Client,
    home_url: &str,
    cancel: &CancellationToken,
) -> Option<InnertubeSession> {
    let req = client
        .get(home_url)
        .header("User-Agent", YT_BROWSER_UA)
        .header("Accept-Language", "en-US,en;q=0.9");
    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return None,
        r = tokio::time::timeout(Duration::from_secs(8), req.send()) => r.ok()?.ok()?,
    };
    if !resp.status().is_success() {
        return None;
    }
    let mut cookies = Vec::new();
    for val in resp.headers().get_all("set-cookie") {
        if let Ok(s) = val.to_str()
            && let Some(pair) = s.split(';').next().map(str::trim)
            && pair.contains('=')
        {
            cookies.push(pair.to_string());
        }
    }
    let html = tokio::select! {
        biased;
        _ = cancel.cancelled() => return None,
        t = tokio::time::timeout(Duration::from_secs(8), resp.text()) => t.ok()?.ok()?,
    };
    let visitor = extract_json_string_field(&html, "VISITOR_DATA")
        .or_else(|| extract_json_string_field(&html, "visitorData"))
        .unwrap_or_default();
    Some(InnertubeSession { visitor, cookie: cookies.join("; "), saved_at: unix_secs_now() })
}

async fn get_or_fetch_innertube_session(
    client: &Client,
    force_refresh: bool,
    cancel: &CancellationToken,
) -> Option<InnertubeSession> {
    if !force_refresh {
        let guard = innertube_session_cache().lock().await;
        if let Some(s) = guard.as_ref() {
            return Some(s.clone());
        }
        drop(guard);
        if let Some(disk) = load_innertube_session_disk() {
            let mut guard = innertube_session_cache().lock().await;
            *guard = Some(disk.clone());
            return Some(disk);
        }
    }
    let fresh = fetch_innertube_session_from(client, YT_HOME_URL, cancel).await?;
    {
        let mut guard = innertube_session_cache().lock().await;
        *guard = Some(fresh.clone());
    }
    if !fresh.visitor.is_empty() && !fresh.cookie.is_empty() {
        save_innertube_session_disk(&fresh);
    }
    Some(fresh)
}

enum InnertubeOutcome {
    Ok(&'static str, serde_json::Value),
    /// Video requires login / age verification / membership — skip further anonymous retries and fall back to yt-dlp.
    AuthBlocked,
    Miss,
}

fn is_innertube_auth_block(status: &str, reason: &str) -> bool {
    let low = reason.to_ascii_lowercase();
    if status == "LOGIN_REQUIRED" && (low.contains("age") || low.contains("private") || low.contains("member")) {
        return true;
    }
    status == "UNPLAYABLE" && (low.contains("member") || low.contains("private") || low.contains("payment") || low.contains("purchase"))
}

async fn fetch_innertube_player_from(
    client: &Client,
    player_url: &str,
    vid: &str,
    session: &InnertubeSession,
    clients: &[InnertubeClient],
    cancel: &CancellationToken,
) -> InnertubeOutcome {
    for c in clients {
        if cancel.is_cancelled() {
            return InnertubeOutcome::Miss;
        }
        let mut client_ctx = serde_json::Map::new();
        client_ctx.insert("clientName".into(), serde_json::Value::String(c.client_name.into()));
        client_ctx.insert("clientVersion".into(), serde_json::Value::String(c.client_version.into()));
        if let Some(v) = c.device_make {
            client_ctx.insert("deviceMake".into(), serde_json::Value::String(v.into()));
        }
        if let Some(v) = c.device_model {
            client_ctx.insert("deviceModel".into(), serde_json::Value::String(v.into()));
        }
        if let Some(v) = c.os_name {
            client_ctx.insert("osName".into(), serde_json::Value::String(v.into()));
        }
        if let Some(v) = c.os_version {
            client_ctx.insert("osVersion".into(), serde_json::Value::String(v.into()));
        }
        if let Some(v) = c.android_sdk {
            client_ctx.insert("androidSdkVersion".into(), serde_json::Value::from(v));
        }
        client_ctx.insert("hl".into(), serde_json::Value::String("en".into()));
        client_ctx.insert("gl".into(), serde_json::Value::String("US".into()));
        if !session.visitor.is_empty() {
            client_ctx.insert("visitorData".into(), serde_json::Value::String(session.visitor.clone()));
        }
        let body = serde_json::json!({
            "context": {
                "client": serde_json::Value::Object(client_ctx),
                "user": { "lockedSafetyMode": false }
            },
            "videoId": vid,
            "contentCheckOk": true,
            "racyCheckOk": true
        });
        let Ok(body_bytes) = serde_json::to_vec(&body) else { continue };
        let mut req = client
            .post(player_url)
            .header("Content-Type", "application/json")
            .header("User-Agent", c.user_agent)
            .header("X-YouTube-Client-Name", c.client_id)
            .header("X-YouTube-Client-Version", c.client_version)
            .header("Origin", "https://www.youtube.com")
            .header("Referer", format!("https://www.youtube.com/watch?v={vid}"));
        if !session.cookie.is_empty() {
            req = req.header("Cookie", &session.cookie);
        }
        if !session.visitor.is_empty() {
            req = req.header("X-Goog-Visitor-Id", &session.visitor);
        }
        let resp = match tokio::select! {
            biased;
            _ = cancel.cancelled() => return InnertubeOutcome::Miss,
            r = tokio::time::timeout(Duration::from_secs(8), req.body(body_bytes).send()) => r,
        } {
            Ok(Ok(r)) if r.status().is_success() => r,
            _ => continue,
        };
        let bytes = match tokio::select! {
            biased;
            _ = cancel.cancelled() => return InnertubeOutcome::Miss,
            b = tokio::time::timeout(Duration::from_secs(8), resp.bytes()) => b,
        } {
            Ok(Ok(b)) => b,
            _ => continue,
        };
        let Ok(data) = serde_json::from_slice::<serde_json::Value>(&bytes) else { continue };
        let status = data.pointer("/playabilityStatus/status").and_then(|v| v.as_str()).unwrap_or("");
        let reason = data.pointer("/playabilityStatus/reason").and_then(|v| v.as_str()).unwrap_or("");
        if is_innertube_auth_block(status, reason) {
            return InnertubeOutcome::AuthBlocked;
        }
        if status != "OK" {
            continue;
        }
        // Let active live streams go through yt-dlp's live HLS/DASH handling.
        if data.pointer("/videoDetails/isLive").and_then(|v| v.as_bool()) == Some(true) {
            return InnertubeOutcome::Miss;
        }
        // Only accept responses with an HLS master manifest: YouTube enforces a 10 MB
        // PO-token cap (HTTP 403) on anonymous direct `adaptiveFormats` HTTPS URLs,
        // whereas VisionOS/iOS HLS playlists download completely without PO tokens.
        let has_hls = data
            .pointer("/streamingData/hlsManifestUrl")
            .and_then(|v| v.as_str())
            .is_some_and(|u| u.starts_with("http://") || u.starts_with("https://"));
        if has_hls {
            let _ = c.name;
            return InnertubeOutcome::Ok(c.user_agent, data);
        }
    }
    InnertubeOutcome::Miss
}

fn parse_innertube_mime(mime: &str) -> (String, String, String) {
    let base = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let is_audio = base.starts_with("audio/");
    let is_video = base.starts_with("video/");
    let ext = match base.as_str() {
        "audio/mp4" => "m4a",
        "video/mp4" => "mp4",
        "video/webm" | "audio/webm" => "webm",
        "video/3gpp" => "3gp",
        _ => {
            if is_audio { "m4a" } else { "mp4" }
        }
    }
    .to_string();

    let codecs_raw = mime
        .split("codecs=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .map(str::trim)
        .unwrap_or("");
    let (vcodec, acodec) = if is_audio {
        ("none".to_string(), if codecs_raw.is_empty() { "unknown".to_string() } else { codecs_raw.to_string() })
    } else if is_video {
        if let Some((vc, ac)) = codecs_raw.split_once(',') {
            (vc.trim().to_string(), ac.trim().to_string())
        } else {
            (if codecs_raw.is_empty() { "unknown".to_string() } else { codecs_raw.to_string() }, "none".to_string())
        }
    } else {
        ("none".to_string(), "none".to_string())
    };
    (ext, vcodec, acodec)
}

fn parse_description_chapters(desc: &str, total_dur: Option<f64>) -> Vec<ChapterEntry> {
    let mut raw: Vec<(f64, String)> = Vec::new();
    for line in desc.lines() {
        let trimmed = line.trim().trim_start_matches(&['-', '•', '*', '(', '['][..]).trim();
        let mut tokens = trimmed.splitn(2, |c: char| c.is_whitespace());
        let Some(ts_raw) = tokens.next() else { continue };
        let Some(rest) = tokens.next() else { continue };
        let ts = ts_raw.trim_matches(&['(', ')', '[', ']', '-', ':'][..]);
        let parts: Vec<&str> = ts.split(':').collect();
        if !(parts.len() == 2 || parts.len() == 3) || parts.iter().any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit())) {
            continue;
        }
        let secs = match parts.as_slice() {
            [m, s] => {
                let (Ok(m), Ok(s)) = (m.parse::<u64>(), s.parse::<u64>()) else { continue };
                if s >= 60 { continue; }
                (m * 60 + s) as f64
            }
            [h, m, s] => {
                let (Ok(h), Ok(m), Ok(s)) = (h.parse::<u64>(), m.parse::<u64>(), s.parse::<u64>()) else { continue };
                if m >= 60 || s >= 60 { continue; }
                (h * 3600 + m * 60 + s) as f64
            }
            _ => continue,
        };
        if let Some(dur) = total_dur
            && secs >= dur
        {
            continue;
        }
        let title = rest.trim().trim_start_matches(&['-', '–', '—', ':', '|', '•'][..]).trim();
        if title.is_empty() {
            continue;
        }
        if raw.last().is_some_and(|(prev, _)| secs <= *prev) {
            continue;
        }
        raw.push((secs, title.to_string()));
    }
    if raw.len() < 2 || raw[0].0 > 15.0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(raw.len());
    for i in 0..raw.len() {
        let start = raw[i].0;
        let end = raw
            .get(i + 1)
            .map(|(s, _)| *s)
            .or(total_dur)
            .unwrap_or(start + 1.0)
            .max(start + 0.1);
        out.push(ChapterEntry {
            start_time: Some(start),
            end_time: Some(end),
            title: Some(raw[i].1.clone()),
        });
    }
    out
}

fn youtube_hls_itag(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("/itag/")?;
    let id = rest.split('/').next()?;
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())).then(|| id.to_string())
}

fn codec_family_tag(codec: Option<&str>) -> &'static str {
    let c = codec.unwrap_or("").to_ascii_lowercase();
    if c.starts_with("avc") || c.contains("h264") {
        "avc"
    } else if c.starts_with("vp09") || c.starts_with("vp9") {
        "vp9"
    } else if c.starts_with("av01") {
        "av1"
    } else {
        ""
    }
}

fn innertube_hls_to_extract_json(
    vid: &str,
    client_ua: &str,
    data: &serde_json::Value,
    hls_url: &str,
    hls_text: &str,
) -> Option<(Extract, Arc<[u8]>)> {
    let details = data.get("videoDetails")?;
    let parsed_hls = parse_hls_master(hls_url, hls_text)?;
    let id = details.get("videoId").and_then(|v| v.as_str()).unwrap_or(vid);
    let title = details.get("title").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).unwrap_or(id);
    let author = details.get("author").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
    let duration = details
        .get("lengthSeconds")
        .and_then(|v| v.as_str().and_then(|s| s.parse::<f64>().ok()).or_else(|| v.as_f64()))
        .filter(|&d| d > 0.0);
    let is_live = details.get("isLive").and_then(|v| v.as_bool()).unwrap_or(false);
    let was_live = !is_live && details.get("isLiveContent").and_then(|v| v.as_bool()).unwrap_or(false);
    let thumbnail = details
        .pointer("/thumbnail/thumbnails")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter()
                .filter_map(|t| {
                    let u = t.get("url")?.as_str()?;
                    let w = t.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
                    Some((w, u))
                })
                .max_by_key(|(w, _)| *w)
                .map(|(_, u)| u.to_string())
        });

    // Build size and quality-tier hints from adaptiveFormats (same video, exact byte sizes
    // and YouTube's canonical qualityLabel such as "2160p" for 3000x2000 3:2 streams) so the
    // dialog shows accurate labels and tight size estimates before HLS `/clen/` probing completes.
    let mut video_size_hints: HashMap<(u32, &'static str, bool), u64> = HashMap::new();
    let mut video_tier_by_dims: HashMap<(u32, u32), u32> = HashMap::new();
    let mut video_tier_by_height: HashMap<u32, u32> = HashMap::new();
    let mut audio_low_size: Option<u64> = None;
    let mut audio_high_size: Option<u64> = None;
    if let Some(arr) = data.pointer("/streamingData/adaptiveFormats").and_then(|v| v.as_array()) {
        for f in arr {
            let mime = f.get("mimeType").and_then(|v| v.as_str()).unwrap_or("");
            let (_, vcodec, acodec) = parse_innertube_mime(mime);
            if vcodec != "none"
                && let Some(h) = f.get("height").and_then(|v| v.as_u64()).map(|v| v as u32)
                && let Some(note) = f.get("qualityLabel").and_then(|v| v.as_str())
                && let Some(tier) = parse_note_tier(note)
            {
                if let Some(w) = f.get("width").and_then(|v| v.as_u64()).map(|v| v as u32) {
                    video_tier_by_dims.entry((w, h)).or_insert(tier);
                }
                video_tier_by_height.entry(h).or_insert(tier);
            }
            let Some(clen) = f
                .get("contentLength")
                .and_then(|v| v.as_str().and_then(|s| s.parse::<u64>().ok()).or_else(|| v.as_u64()))
                .filter(|&n| n > 0)
            else {
                continue;
            };
            if vcodec != "none" {
                if let Some(h) = f.get("height").and_then(|v| v.as_u64()).map(|v| v as u32) {
                    let fam = codec_family_tag(Some(&vcodec));
                    let hfr = f.get("fps").and_then(|v| v.as_f64()).unwrap_or(0.0) >= 48.0;
                    video_size_hints.entry((h, fam, hfr)).and_modify(|s| *s = (*s).max(clen)).or_insert(clen);
                }
            } else if acodec != "none" && mime.starts_with("audio/mp4") {
                let br = f.get("averageBitrate").or_else(|| f.get("bitrate")).and_then(|v| v.as_u64()).unwrap_or(0);
                if br > 0 && br < 80_000 {
                    audio_low_size = Some(audio_low_size.map_or(clen, |s| s.max(clen)));
                } else {
                    audio_high_size = Some(audio_high_size.map_or(clen, |s| s.max(clen)));
                }
            }
        }
    }

    let mut audio_fid_counts: HashMap<String, usize> = HashMap::new();
    for a in &parsed_hls.audios {
        let Some(url) = a.url.as_deref() else { continue };
        let base = youtube_hls_itag(url).or_else(|| a.format_id.clone()).unwrap_or_else(|| "hls-a".into());
        *audio_fid_counts.entry(base).or_insert(0) += 1;
    }
    let mut audio_fid_seen: HashMap<String, usize> = HashMap::new();

    let mut formats: Vec<FormatInfo> = Vec::with_capacity(parsed_hls.audios.len() + parsed_hls.variants.len());
    let mut ua_headers = HashMap::with_capacity(1);
    ua_headers.insert("User-Agent".to_string(), client_ua.to_string());

    for a in parsed_hls.audios {
        let Some(url) = a.url else { continue };
        let itag = youtube_hls_itag(&url);
        let base_fid = itag.clone().or(a.format_id).unwrap_or_else(|| "hls-a".into());
        let fid = if audio_fid_counts.get(&base_fid).copied().unwrap_or(0) > 1 {
            let n = audio_fid_seen.entry(base_fid.clone()).or_insert(0);
            let out = format!("{base_fid}-{n}");
            *n += 1;
            out
        } else {
            base_fid
        };
        let is_low = itag.as_deref() == Some("233");
        let abr = if is_low { 48.0 } else { 128.0 };
        let est_sz = if is_low {
            audio_low_size.or_else(|| duration.map(|d| (abr * 1000.0 / 8.0 * d) as u64))
        } else {
            audio_high_size.or_else(|| duration.map(|d| (abr * 1000.0 / 8.0 * d) as u64))
        };
        formats.push(FormatInfo {
            format_id: Some(fid),
            url: Some(url),
            ext: Some("m4a".into()),
            protocol: Some("m3u8_native".into()),
            filesize: None,
            filesize_approx: est_sz,
            vcodec: Some("none".into()),
            acodec: Some(if is_low { "mp4a.40.5".into() } else { "mp4a.40.2".into() }),
            width: None,
            height: None,
            fps: None,
            tbr: Some(abr),
            abr: Some(abr),
            format_note: a.format_note,
            http_headers: Some(ua_headers.clone()),
            cookies: None,
            unauthenticated: true,
            language: a.language,
            language_preference: Some(a.language_preference.unwrap_or(0)),
        });
    }

    let mut video_fid_counts: HashMap<String, usize> = HashMap::new();
    for v in &parsed_hls.variants {
        let Some(url) = v.url.as_deref() else { continue };
        let base = youtube_hls_itag(url).or_else(|| v.format_id.clone()).unwrap_or_else(|| "hls-v".into());
        *video_fid_counts.entry(base).or_insert(0) += 1;
    }
    let mut video_fid_seen: HashMap<String, usize> = HashMap::new();

    for v in parsed_hls.variants {
        let Some(url) = v.url else { continue };
        let base_fid = youtube_hls_itag(&url).or(v.format_id).unwrap_or_else(|| "hls-v".into());
        let fid = if video_fid_counts.get(&base_fid).copied().unwrap_or(0) > 1 {
            let n = video_fid_seen.entry(base_fid.clone()).or_insert(0);
            let out = format!("{base_fid}-{n}");
            *n += 1;
            out
        } else {
            base_fid
        };
        let fam = codec_family_tag(v.vcodec.as_deref());
        let hfr = v.fps.unwrap_or(0.0) >= 48.0;
        let est_sz = v
            .height
            .and_then(|h| video_size_hints.get(&(h, fam, hfr)).copied().or_else(|| video_size_hints.get(&(h, fam, !hfr)).copied()));
        let format_note = v.format_note.clone().or_else(|| {
            let tier = v
                .width
                .zip(v.height)
                .and_then(|dims| video_tier_by_dims.get(&dims).copied())
                .or_else(|| v.height.and_then(|h| video_tier_by_height.get(&h).copied()))?;
            Some(format!("{tier}p"))
        });
        formats.push(FormatInfo {
            format_id: Some(fid),
            url: Some(url),
            ext: Some("mp4".into()),
            protocol: Some("m3u8_native".into()),
            filesize: None,
            filesize_approx: est_sz,
            vcodec: v.vcodec,
            acodec: Some(v.acodec.unwrap_or_else(|| "none".into())),
            width: v.width,
            height: v.height,
            fps: v.fps,
            tbr: v.tbr,
            abr: None,
            format_note,
            http_headers: Some(ua_headers.clone()),
            cookies: None,
            unauthenticated: true,
            language: None,
            language_preference: None,
        });
    }
    if formats.is_empty() {
        return None;
    }

    let mut subs_map: HashMap<String, Vec<SubtitleEntry>> = HashMap::new();
    if let Some(tracks) = data
        .pointer("/captions/playerCaptionsTracklistRenderer/captionTracks")
        .and_then(|v| v.as_array())
    {
        for t in tracks {
            if t.get("kind").and_then(|v| v.as_str()) == Some("asr") {
                continue;
            }
            let Some(base_url) = t.get("baseUrl").and_then(|v| v.as_str()).filter(|u| u.starts_with("http")) else {
                continue;
            };
            let Some(lang) = t.get("languageCode").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
                continue;
            };
            let vtt_url = if base_url.contains("fmt=") {
                base_url.to_string()
            } else if base_url.contains('?') {
                format!("{base_url}&fmt=vtt")
            } else {
                format!("{base_url}?fmt=vtt")
            };
            let name = t
                .pointer("/name/simpleText")
                .and_then(|v| v.as_str())
                .or_else(|| t.pointer("/name/runs/0/text").and_then(|v| v.as_str()))
                .unwrap_or(lang);
            subs_map.insert(
                lang.to_string(),
                vec![SubtitleEntry {
                    ext: Some("vtt".into()),
                    name: Some(name.to_string()),
                    url: Some(vtt_url),
                }],
            );
        }
    }

    let chapters = details
        .get("shortDescription")
        .and_then(|v| v.as_str())
        .map(|d| parse_description_chapters(d, duration))
        .unwrap_or_default();

    let author_owned = author.map(str::to_string);
    let parsed = Extract {
        id: Some(id.to_string()),
        title: Some(title.to_string()),
        ext: Some("mp4".into()),
        filesize: None,
        filesize_approx: None,
        url: None,
        protocol: None,
        http_headers: None,
        cookies: None,
        unauthenticated: false,
        requested_formats: None,
        uploader: author_owned.clone(),
        channel: author_owned,
        duration,
        duration_string: None,
        thumbnail,
        extractor_key: Some("Youtube".into()),
        is_live: Some(is_live),
        was_live: Some(was_live),
        subtitles: (!subs_map.is_empty()).then_some(subs_map),
        chapters: (!chapters.is_empty()).then_some(chapters),
        formats: Some(formats),
    };
    if !extract_has_playable_media(&parsed) {
        return None;
    }
    let raw: Arc<[u8]> = serde_json::to_vec(&parsed).ok()?.into();
    Some((parsed, raw))
}

async fn fetch_innertube_hls_text(
    client: &Client,
    hls_url: &str,
    client_ua: &str,
    cancel: &CancellationToken,
) -> Option<String> {
    let req = client.get(hls_url).header("User-Agent", client_ua);
    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return None,
        r = tokio::time::timeout(Duration::from_secs(8), req.send()) => r.ok()?.ok()?,
    };
    if !resp.status().is_success() {
        return None;
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        t = tokio::time::timeout(Duration::from_secs(8), resp.text()) => t.ok()?.ok(),
    }
}

async fn try_youtube_innertube_extract(
    client: &Client,
    url: &str,
    cookies: &str,
    phase: Option<&phase::Phase>,
    cancel: &CancellationToken,
) -> Option<(Extract, Arc<[u8]>)> {
    if !cookies.trim().is_empty() || cancel.is_cancelled() {
        return None;
    }
    let vid = youtube_id(url).filter(|id| is_valid_yt_video_id(id))?;
    set_step(phase, "SDM", "Fetching video metadata");
    let primary_clients = &INNERTUBE_CLIENTS[..1];
    let last_resort = &INNERTUBE_CLIENTS[1..];

    let session = get_or_fetch_innertube_session(client, false, cancel).await?;
    let outcome = match fetch_innertube_player_from(client, YT_PLAYER_URL, &vid, &session, primary_clients, cancel).await {
        InnertubeOutcome::Ok(ua, data) => InnertubeOutcome::Ok(ua, data),
        InnertubeOutcome::AuthBlocked => return None,
        InnertubeOutcome::Miss => {
            if cancel.is_cancelled() {
                return None;
            }
            let fresh = get_or_fetch_innertube_session(client, true, cancel).await?;
            match fetch_innertube_player_from(client, YT_PLAYER_URL, &vid, &fresh, primary_clients, cancel).await {
                InnertubeOutcome::Ok(ua, data) => InnertubeOutcome::Ok(ua, data),
                InnertubeOutcome::AuthBlocked => return None,
                InnertubeOutcome::Miss => {
                    fetch_innertube_player_from(client, YT_PLAYER_URL, &vid, &fresh, last_resort, cancel).await
                }
            }
        }
    };
    let InnertubeOutcome::Ok(ua, data) = outcome else {
        return None;
    };
    let hls_url = data.pointer("/streamingData/hlsManifestUrl").and_then(|v| v.as_str())?;
    set_step(phase, "SDM", "Reading stream manifest");
    let hls_text = fetch_innertube_hls_text(client, hls_url, ua, cancel).await?;
    innertube_hls_to_extract_json(&vid, ua, &data, hls_url, &hls_text)
}

async fn try_youtube_innertube_inspect(
    client: &Client,
    url: &str,
    cookies: &str,
    phase: Option<&phase::Phase>,
    cancel: &CancellationToken,
) -> Option<VideoInspection> {
    let (extract, raw) = try_youtube_innertube_extract(client, url, cookies, phase, cancel).await?;
    set_step(phase, "SDM", "Parsing video formats");
    let mut info = parse_inspection_from_extract(url, extract, raw);
    if info.qualities.is_empty() {
        return None;
    }
    mark_calculating_sizes(&mut info);
    Some(info)
}

fn select_innertube_format_expr(extract: &mut Extract, format_expr: &str) -> bool {
    let expr = format_expr.trim();
    if expr.is_empty() {
        return false;
    }
    for alt in expr.split('/').map(str::trim).filter(|s| !s.is_empty()) {
        if select_innertube_format_expr_single(extract, alt) {
            return true;
        }
    }
    false
}

fn select_innertube_format_expr_single(extract: &mut Extract, expr: &str) -> bool {
    let Some(formats) = extract.formats.as_deref() else { return false };
    let parts: Vec<&str> = expr.split('+').map(str::trim).filter(|s| !s.is_empty()).collect();
    let is_reserved_selector = matches!(expr, "b" | "ba" | "bv" | "best" | "bestaudio" | "bestvideo")
        || expr.starts_with("bestvideo")
        || expr.starts_with("bestaudio")
        || expr.starts_with("bv")
        || expr.starts_with("ba");
    if !is_reserved_selector
        && !parts.is_empty()
        && parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    {
        let mut matched = Vec::with_capacity(parts.len());
        let mut all_found = true;
        for pid in &parts {
            if let Some(f) = formats.iter().find(|f| f.format_id.as_deref() == Some(*pid) && f.is_http_or_hls()) {
                matched.push(f.clone());
            } else {
                all_found = false;
                break;
            }
        }
        if all_found {
            if matched.len() >= 2 {
                let ext = choose_mux_ext(&matched[0], &matched[1]);
                extract.ext = Some(ext);
                extract.requested_formats = Some(matched);
                return true;
            } else if let Some(single) = matched.into_iter().next() {
                extract.ext = single.ext.clone();
                extract.url = single.url.clone();
                extract.protocol = single.protocol.clone();
                extract.filesize = single.filesize;
                extract.filesize_approx = single.filesize_approx;
                extract.http_headers = single.http_headers.clone();
                extract.unauthenticated = single.unauthenticated;
                extract.requested_formats = None;
                return true;
            }
        }
    }
    let max_h: Option<u32> = if expr.contains("height<=2160") {
        Some(2160)
    } else if expr.contains("height<=1440") {
        Some(1440)
    } else if expr.contains("height<=1080") {
        Some(1080)
    } else if expr.contains("height<=720") {
        Some(720)
    } else if expr.contains("height<=480") {
        Some(480)
    } else if expr.contains("height<=360") {
        Some(360)
    } else if expr.contains("height<=240") {
        Some(240)
    } else if expr.contains("height<=144") {
        Some(144)
    } else {
        None
    };
    let audio_only = expr.starts_with("bestaudio") || expr.starts_with("ba/") || expr == "ba";
    let audios: Vec<&FormatInfo> = formats
        .iter()
        .filter(|f| f.is_http_or_hls() && f.has_audio() && !f.has_video())
        .collect();
    if audio_only {
        let Some(a) = pick_best_audio(&audios, true).or_else(|| pick_best_audio(&audios, false)) else {
            return false;
        };
        extract.ext = a.ext.clone();
        extract.url = a.url.clone();
        extract.protocol = a.protocol.clone();
        extract.filesize = a.filesize;
        extract.filesize_approx = a.filesize_approx;
        extract.http_headers = a.http_headers.clone();
        extract.unauthenticated = a.unauthenticated;
        extract.requested_formats = None;
        return true;
    }
    if expr.starts_with("bestvideo") || expr.starts_with("bv") || expr == "best" || expr == "b" {
        let best_v = formats
            .iter()
            .filter(|f| f.is_http_or_hls() && f.has_video() && max_h.is_none_or(|mh| f.height.unwrap_or(0) <= mh))
            .max_by_key(|f| {
                (
                    f.height.unwrap_or(0),
                    usize::from(f.ext.as_deref() == Some("mp4")),
                    f.fps.map(|v| v.round() as u32).unwrap_or(0),
                    f.tbr.unwrap_or(0.0).round() as u64,
                )
            });
        let Some(v) = best_v else { return false };
        if v.has_audio() {
            extract.ext = v.ext.clone();
            extract.url = v.url.clone();
            extract.protocol = v.protocol.clone();
            extract.filesize = v.filesize;
            extract.filesize_approx = v.filesize_approx;
            extract.http_headers = v.http_headers.clone();
            extract.unauthenticated = v.unauthenticated;
            extract.requested_formats = None;
            return true;
        }
        let want_mp4 = v.ext.as_deref() == Some("mp4");
        let Some(a) = pick_best_audio(&audios, want_mp4).or_else(|| pick_best_audio(&audios, !want_mp4)) else {
            return false;
        };
        let ext = choose_mux_ext(v, a);
        extract.ext = Some(ext);
        extract.requested_formats = Some(vec![v.clone(), a.clone()]);
        return true;
    }
    false
}

struct ParsedHlsMaster {
    variants: Vec<FormatInfo>,
    audios: Vec<FormatInfo>,
    subtitles: Vec<crate::ipc::SubtitleHint>,
}

fn split_hls_codecs(codecs: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(raw) = codecs else { return (None, None) };
    let mut v = None;
    let mut a = None;
    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let lower = part.to_ascii_lowercase();
        if lower.starts_with("mp4a") || lower.starts_with("opus") || lower.starts_with("vorb")
            || lower.starts_with("ac-3") || lower.starts_with("ec-3") || lower.starts_with("flac")
        {
            if a.is_none() {
                a = Some(part.to_string());
            }
        } else if v.is_none() {
            v = Some(part.to_string());
        }
    }
    (v, a)
}

fn parse_hls_master(base_url: &str, text: &str) -> Option<ParsedHlsMaster> {
    let base = engine::Url::parse(base_url).ok()?;
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    if !lines.next().is_some_and(|l| l.starts_with("#EXTM3U")) {
        return None;
    }
    let mut variants = Vec::new();
    let mut audios = Vec::new();
    let mut subtitles = Vec::new();
    let mut pending_inf: Option<&str> = None;

    for line in lines {
        if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") {
            let mtype = parse_attr_value(rest, "TYPE").unwrap_or("").to_ascii_uppercase();
            let Some(uri_raw) = parse_attr_value(rest, "URI").filter(|u| !u.is_empty()) else { continue };
            let Ok(abs_url) = base.join(uri_raw) else { continue };
            let lang = parse_attr_value(rest, "LANGUAGE").map(str::trim).filter(|s| !s.is_empty());
            let name = parse_attr_value(rest, "NAME").map(str::trim).filter(|s| !s.is_empty());
            let is_default = parse_attr_value(rest, "DEFAULT").is_some_and(|v| v.eq_ignore_ascii_case("YES"));

            if mtype == "AUDIO" {
                let idx = audios.len();
                let fid = format!("hls-a-{}-{}", lang.unwrap_or("und").to_ascii_lowercase(), idx);
                let note = name.map(|n| {
                    if is_default && !n.to_ascii_lowercase().contains("default") {
                        format!("{n} (Default)")
                    } else {
                        n.to_string()
                    }
                });
                audios.push(FormatInfo {
                    format_id: Some(fid),
                    url: Some(abs_url.to_string()),
                    ext: Some("m4a".into()),
                    protocol: Some("m3u8_native".into()),
                    filesize: None,
                    filesize_approx: None,
                    vcodec: Some("none".into()),
                    acodec: Some("mp4a.40.2".into()),
                    width: None,
                    height: None,
                    fps: None,
                    tbr: None,
                    abr: None,
                    format_note: note,
                    http_headers: None,
                    cookies: None,
                    unauthenticated: false,
                    language: lang.map(str::to_string),
                    language_preference: is_default.then_some(10),
                });
            } else if mtype == "SUBTITLES" {
                let path_lower = abs_url.path().to_ascii_lowercase();
                let ext = if path_lower.ends_with(".srt") { "srt" } else { "vtt" };
                subtitles.push(crate::ipc::SubtitleHint {
                    url: abs_url.to_string(),
                    lang: lang.map(str::to_string),
                    name: name.map(str::to_string),
                    ext: Some(ext.into()),
                });
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending_inf = Some(rest);
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if let Some(inf) = pending_inf.take() {
            let Ok(abs_url) = base.join(line) else { continue };
            let (width, height) = parse_attr_value(inf, "RESOLUTION")
                .and_then(|r| {
                    let (w, h) = r.split_once('x').or_else(|| r.split_once('X'))?;
                    Some((w.trim().parse::<u32>().ok()?, h.trim().parse::<u32>().ok()?))
                })
                .map(|(w, h)| (Some(w), Some(h)))
                .unwrap_or((None, None));
            let bw_kbps = parse_attr_value(inf, "AVERAGE-BANDWIDTH")
                .or_else(|| parse_attr_value(inf, "BANDWIDTH"))
                .and_then(|b| b.parse::<f64>().ok())
                .filter(|&b| b > 0.0)
                .map(|b| b / 1000.0);
            let fps = parse_attr_value(inf, "FRAME-RATE").and_then(|f| f.parse::<f32>().ok()).filter(|&f| f > 0.0);
            let (vcodec, acodec_raw) = split_hls_codecs(parse_attr_value(inf, "CODECS"));
            let has_audio_group = parse_attr_value(inf, "AUDIO").is_some();
            let acodec = if has_audio_group {
                Some("none".into())
            } else {
                acodec_raw
            };
            let idx = variants.len();
            variants.push(FormatInfo {
                format_id: Some(format!("hls-v-{idx}")),
                url: Some(abs_url.to_string()),
                ext: Some("mp4".into()),
                protocol: Some("m3u8_native".into()),
                filesize: None,
                filesize_approx: None,
                vcodec,
                acodec,
                width,
                height,
                fps,
                tbr: bw_kbps,
                abr: None,
                format_note: None,
                http_headers: None,
                cookies: None,
                unauthenticated: false,
                language: None,
                language_preference: None,
            });
        }
    }

    if variants.is_empty() && audios.is_empty() && subtitles.is_empty() {
        return None;
    }
    Some(ParsedHlsMaster { variants, audios, subtitles })
}

async fn enrich_from_hls_master(
    client: &Client,
    url: &str,
    headers: &[(String, String)],
    info: &mut VideoInspection,
    cancel: &CancellationToken,
) {
    let maybe_hls = info.qualities.len() <= 1
        || (info.audio_tracks.is_empty() && info.subtitles.is_empty() && info.qualities.iter().all(|q| q.proto == "HLS"));
    if !maybe_hls {
        return;
    }
    let hmap = format_headers(headers, None);
    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        r = tokio::time::timeout(Duration::from_millis(2500), client.get(url).headers(hmap).send()) => match r {
            Ok(Ok(r)) if r.status().is_success() => r,
            _ => return,
        }
    };
    let final_url = resp.url().to_string();
    let bytes = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        b = tokio::time::timeout(Duration::from_millis(2500), resp.bytes()) => match b {
            Ok(Ok(b)) if b.len() <= 2 * 1024 * 1024 => b,
            _ => return,
        }
    };
    let Ok(text) = std::str::from_utf8(bytes.trim_ascii_start()) else { return };
    if !text.starts_with("#EXTM3U") {
        return;
    }
    let Some(parsed) = parse_hls_master(&final_url, text) else { return };

    if !parsed.subtitles.is_empty() {
        merge_subtitle_hints(&mut info.subtitles, &parsed.subtitles);
    }

    let need_variants = !parsed.variants.is_empty()
        && (info.qualities.len() <= 1 || parsed.variants.len() > info.qualities.len() || (info.audio_tracks.is_empty() && parsed.audios.len() >= 2));
    if !need_variants && parsed.audios.len() < 2 {
        return;
    }

    let mut formats = parsed.variants;
    formats.extend(parsed.audios);
    let synth = Extract {
        id: None,
        title: Some(info.title.clone()),
        ext: Some("mp4".into()),
        filesize: None,
        filesize_approx: None,
        url: Some(final_url),
        protocol: Some("m3u8_native".into()),
        http_headers: None,
        cookies: None,
        unauthenticated: false,
        requested_formats: None,
        uploader: None,
        channel: None,
        duration: info.duration_secs,
        duration_string: None,
        thumbnail: info.thumbnail_url.clone(),
        extractor_key: Some(info.extractor.clone()),
        is_live: None,
        was_live: None,
        subtitles: None,
        chapters: None,
        formats: Some(formats),
    };
    if need_variants {
        let q = build_qualities(&info.url, &synth, Arc::<[u8]>::from(&b"{}"[..]));
        if !q.is_empty() {
            info.qualities = q;
        }
    }
    if info.audio_tracks.is_empty() {
        let a = build_audio_tracks(&synth);
        if a.len() >= 2 {
            info.audio_tracks = a;
        }
    }
}

const PREVIEW_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

fn html_unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

fn clean_preview_title(raw: &str) -> Option<String> {
    let first_line = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let collapsed = html_unescape(first_line).split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    if collapsed.chars().count() <= 140 {
        Some(collapsed)
    } else {
        let mut s: String = collapsed.chars().take(139).collect();
        s.push('…');
        Some(s)
    }
}

fn valid_http_url(u: &str) -> Option<String> {
    let parsed = engine::Url::parse(u.trim()).ok()?;
    matches!(parsed.scheme(), "http" | "https").then(|| parsed.to_string())
}

fn twitter_status_id(url: &str) -> Option<String> {
    let parsed = engine::Url::parse(url.trim()).ok()?;
    let host = parsed.host_str()?;
    if !["x.com", "twitter.com", "fxtwitter.com", "vxtwitter.com"].iter().any(|d| host_matches(host, d)) {
        return None;
    }
    let mut segs = parsed.path_segments()?;
    while let Some(seg) = segs.next() {
        if matches!(seg, "status" | "statuses") {
            let id = segs.next()?.trim();
            if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
                return Some(id.to_string());
            }
        }
    }
    None
}

fn format_tweet_title(author: Option<&str>, text: Option<&str>) -> Option<String> {
    let body = text.and_then(clean_preview_title);
    let author = author.and_then(clean_preview_title);
    match (author, body) {
        (Some(a), Some(b)) => clean_preview_title(&format!("{a} - {b}")),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn parse_twitter_syndication_preview(body: &[u8]) -> (Option<String>, Option<String>) {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
        return (None, None);
    };
    let thumb = v
        .get("video")
        .and_then(|x| x.get("poster"))
        .and_then(|x| x.as_str())
        .and_then(valid_http_url)
        .or_else(|| {
            v.get("mediaDetails")?
                .as_array()?
                .iter()
                .find_map(|m| m.get("media_url_https")?.as_str().and_then(valid_http_url))
        })
        .or_else(|| {
            v.get("photos")?
                .as_array()?
                .iter()
                .find_map(|p| p.get("url")?.as_str().and_then(valid_http_url))
        });
    let author = v.get("user").and_then(|u| u.get("name")).and_then(|n| n.as_str());
    let text = v.get("text").and_then(|t| t.as_str());
    (format_tweet_title(author, text), thumb)
}

fn parse_fxtwitter_preview(body: &[u8]) -> (Option<String>, Option<String>) {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
        return (None, None);
    };
    let Some(t) = v.get("tweet") else {
        return (None, None);
    };
    let thumb = t
        .get("media")
        .and_then(|m| {
            m.get("videos")
                .and_then(|vs| vs.as_array())
                .and_then(|arr| arr.iter().find_map(|x| x.get("thumbnail_url")?.as_str().and_then(valid_http_url)))
                .or_else(|| {
                    m.get("photos")
                        .and_then(|ps| ps.as_array())
                        .and_then(|arr| arr.iter().find_map(|x| x.get("url")?.as_str().and_then(valid_http_url)))
                })
                .or_else(|| {
                    m.get("all").and_then(|a| a.as_array()).and_then(|arr| {
                        arr.iter().find_map(|x| {
                            x.get("thumbnail_url")
                                .or_else(|| x.get("url"))
                                .and_then(|u| u.as_str())
                                .and_then(valid_http_url)
                        })
                    })
                })
        });
    let author = t.get("author").and_then(|a| a.get("name")).and_then(|n| n.as_str());
    let text = t.get("text").and_then(|x| x.as_str());
    (format_tweet_title(author, text), thumb)
}

fn parse_oembed_preview(body: &[u8]) -> (Option<String>, Option<String>) {
    #[derive(Deserialize)]
    struct OEmbed {
        title: Option<String>,
        thumbnail_url: Option<String>,
    }
    let Ok(parsed) = serde_json::from_slice::<OEmbed>(body) else {
        return (None, None);
    };
    let title = parsed.title.as_deref().and_then(clean_preview_title);
    let thumb = parsed.thumbnail_url.as_deref().and_then(valid_http_url);
    (title, thumb)
}

fn parse_reddit_json_preview(body: &[u8]) -> (Option<String>, Option<String>) {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) else {
        return (None, None);
    };
    let Some(data) = v
        .as_array()
        .and_then(|a| a.first())
        .and_then(|p| p.get("data"))
        .and_then(|d| d.get("children"))
        .and_then(|c| c.as_array())
        .and_then(|c| c.first())
        .and_then(|item| item.get("data"))
    else {
        return (None, None);
    };
    let title = data.get("title").and_then(|t| t.as_str()).and_then(clean_preview_title);
    let thumb = data
        .get("preview")
        .and_then(|p| p.get("images"))
        .and_then(|imgs| imgs.as_array())
        .and_then(|arr| arr.first())
        .and_then(|img| img.get("source"))
        .and_then(|s| s.get("url"))
        .and_then(|u| u.as_str())
        .map(html_unescape)
        .and_then(|u| valid_http_url(&u))
        .or_else(|| {
            data.get("media_metadata")?.as_object()?.values().find_map(|entry| {
                entry
                    .get("s")
                    .and_then(|s| s.get("u").or_else(|| s.get("gif")))
                    .and_then(|u| u.as_str())
                    .map(html_unescape)
                    .and_then(|u| valid_http_url(&u))
            })
        })
        .or_else(|| data.get("thumbnail").and_then(|t| t.as_str()).and_then(valid_http_url));
    (title, thumb)
}

fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return None;
    }
    h.windows(n.len()).position(|w| w.eq_ignore_ascii_case(n))
}

fn parse_html_attrs(tag: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let bytes = tag.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && !bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let k_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_' | b':')) {
            i += 1;
        }
        if k_start == i {
            break;
        }
        let key = tag[k_start..i].to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let val = if matches!(bytes[i], b'"' | b'\'') {
            let quote = bytes[i];
            i += 1;
            let v_start = i;
            while i < bytes.len() && bytes[i] != quote {
                i += 1;
            }
            let slice = &tag[v_start..i];
            if i < bytes.len() {
                i += 1;
            }
            slice
        } else {
            let v_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                i += 1;
            }
            &tag[v_start..i]
        };
        attrs.push((key, html_unescape(val)));
    }
    attrs
}

fn parse_html_head_preview(base_url: &str, html: &str) -> (Option<String>, Option<String>) {
    let head = find_ascii_ci(html, "</head>").map_or(html, |end| &html[..end]);
    let mut og_secure: Option<String> = None;
    let mut og_image: Option<String> = None;
    let mut tw_image: Option<String> = None;
    let mut tw_image_src: Option<String> = None;
    let mut og_title: Option<String> = None;
    let mut tw_title: Option<String> = None;

    let mut pos = 0usize;
    while let Some(rel) = find_ascii_ci(&head[pos..], "<meta") {
        let start = pos + rel + 5;
        if head.as_bytes().get(start).is_some_and(|b| !b.is_ascii_whitespace()) {
            pos = start;
            continue;
        }
        let Some(gt) = head[start..].find('>') else { break };
        let attrs = parse_html_attrs(&head[start..start + gt]);
        let key = attrs
            .iter()
            .find(|(k, _)| k == "property" || k == "name")
            .map(|(_, v)| v.trim().to_ascii_lowercase());
        let content = attrs.iter().find(|(k, _)| k == "content").map(|(_, v)| v.trim());
        if let (Some(k), Some(c)) = (key, content)
            && !c.is_empty()
        {
            match k.as_str() {
                "og:image:secure_url" if og_secure.is_none() => og_secure = Some(c.to_string()),
                "og:image" if og_image.is_none() => og_image = Some(c.to_string()),
                "twitter:image" if tw_image.is_none() => tw_image = Some(c.to_string()),
                "twitter:image:src" if tw_image_src.is_none() => tw_image_src = Some(c.to_string()),
                "og:title" if og_title.is_none() => og_title = clean_preview_title(c),
                "twitter:title" if tw_title.is_none() => tw_title = clean_preview_title(c),
                _ => {}
            }
        }
        pos = start + gt + 1;
    }

    let tag_title = find_ascii_ci(head, "<title").and_then(|s| {
        let open_end = head[s..].find('>')? + s + 1;
        let close = find_ascii_ci(&head[open_end..], "</title>")?;
        clean_preview_title(&head[open_end..open_end + close])
    });
    let title = og_title.or(tw_title).or(tag_title);

    let base = engine::Url::parse(base_url).ok();
    let thumb = og_secure
        .or(og_image)
        .or(tw_image)
        .or(tw_image_src)
        .and_then(|raw| match valid_http_url(&raw) {
            Some(abs) => Some(abs),
            None => base.as_ref()?.join(raw.trim()).ok().and_then(|u| valid_http_url(u.as_str())),
        });
    (title, thumb)
}

async fn fetch_preview_json(client: &Client, url: &str) -> Option<Vec<u8>> {
    let resp = tokio::time::timeout(
        Duration::from_millis(2500),
        client.get(url).header("user-agent", PREVIEW_UA).send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = tokio::time::timeout(Duration::from_millis(2500), resp.bytes()).await.ok()?.ok()?;
    (bytes.len() <= 1024 * 1024).then(|| bytes.to_vec())
}

async fn fetch_head_preview(client: &Client, url: &str) -> (Option<String>, Option<String>) {
    let Ok(Ok(mut resp)) = tokio::time::timeout(
        Duration::from_millis(3500),
        client
            .get(url.trim())
            .header("user-agent", PREVIEW_UA)
            .header("accept", "text/html,application/xhtml+xml,*/*;q=0.8")
            .send(),
    )
    .await
    else {
        return (None, None);
    };
    if !resp.status().is_success() {
        return (None, None);
    }
    let is_html = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_none_or(|ct| {
            let ct = ct.to_ascii_lowercase();
            ct.contains("text/html") || ct.contains("application/xhtml")
        });
    if !is_html {
        return (None, None);
    }
    let final_url = resp.url().to_string();
    let mut buf = Vec::with_capacity(16 * 1024);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(3500);
    while buf.len() < 96 * 1024 {
        let Ok(Ok(chunk)) = tokio::time::timeout_at(deadline, resp.chunk()).await else { break };
        let Some(c) = chunk else { break };
        buf.extend_from_slice(&c);
        let text = String::from_utf8_lossy(&buf);
        if find_ascii_ci(&text, "</head>").is_some() {
            return parse_html_head_preview(&final_url, &text);
        }
    }
    parse_html_head_preview(&final_url, &String::from_utf8_lossy(&buf))
}

async fn quick_preview_meta(client: &Client, url: &str) -> (Option<String>, Option<String>) {
    let trimmed = url.trim();
    if is_stream_manifest_url(trimmed) {
        return (None, None);
    }
    if let Ok(parsed) = engine::Url::parse(trimmed) {
        let path = parsed.path().to_ascii_lowercase();
        if path.rsplit('/').next().and_then(|s| s.rsplit_once('.')).is_some_and(|(_, ext)| DIRECT_EXTS.contains(&ext)) {
            return (None, None);
        }
    }
    if let Some(tid) = twitter_status_id(trimmed) {
        let syn_url = format!("https://cdn.syndication.twimg.com/tweet-result?id={tid}&token=a");
        if let Some(bytes) = fetch_preview_json(client, &syn_url).await {
            let (title, thumb) = parse_twitter_syndication_preview(&bytes);
            if thumb.is_some() {
                return (title, thumb);
            }
            let fx_url = format!("https://api.fxtwitter.com/status/{tid}");
            if let Some(fx_bytes) = fetch_preview_json(client, &fx_url).await {
                let (fx_title, fx_thumb) = parse_fxtwitter_preview(&fx_bytes);
                return (fx_title.or(title), fx_thumb);
            }
            return (title, None);
        }
        let fx_url = format!("https://api.fxtwitter.com/status/{tid}");
        if let Some(fx_bytes) = fetch_preview_json(client, &fx_url).await {
            return parse_fxtwitter_preview(&fx_bytes);
        }
        return (None, None);
    }

    let host = engine::Url::parse(trimmed)
        .ok()
        .and_then(|u| u.host_str().map(|s| s.to_ascii_lowercase()))
        .unwrap_or_default();

    let oembed_endpoint = if host_matches(&host, "dailymotion.com") || host_matches(&host, "dai.ly") {
        engine::Url::parse_with_params("https://www.dailymotion.com/services/oembed", &[("format", "json"), ("url", trimmed)]).ok()
    } else if host_matches(&host, "vimeo.com") {
        engine::Url::parse_with_params("https://vimeo.com/api/oembed.json", &[("url", trimmed)]).ok()
    } else if host_matches(&host, "tiktok.com") {
        engine::Url::parse_with_params("https://www.tiktok.com/oembed", &[("url", trimmed)]).ok()
    } else {
        None
    };

    if let Some(ep) = oembed_endpoint
        && let Some(bytes) = fetch_preview_json(client, ep.as_str()).await
    {
        let (title, thumb) = parse_oembed_preview(&bytes);
        if thumb.is_some() {
            return (title, thumb);
        }
        let (ht_title, ht_thumb) = fetch_head_preview(client, trimmed).await;
        return (title.or(ht_title), ht_thumb);
    }

    if (host_matches(&host, "reddit.com") || host_matches(&host, "redd.it"))
        && let Ok(parsed) = engine::Url::parse(trimmed)
        && parsed.path().contains("/comments/")
    {
        let path = parsed.path().trim_end_matches('/');
        let json_url = format!("https://www.reddit.com{path}.json?raw_json=1");
        if let Some(bytes) = fetch_preview_json(client, &json_url).await {
            let (title, thumb) = parse_reddit_json_preview(&bytes);
            if thumb.is_some() {
                return (title, thumb);
            }
            let (ht_title, ht_thumb) = fetch_head_preview(client, trimmed).await;
            return (title.or(ht_title), ht_thumb);
        }
    }

    fetch_head_preview(client, trimmed).await
}

/// Fast non-blocking title + thumbnail preview while full `yt-dlp -J` runs.
pub async fn quick_preview(client: &Client, url: &str, cancel: &CancellationToken) -> (Option<String>, Option<ThumbData>) {
    let (title, thumb, _) = quick_preview_with_headers(client, url, &[], None, cancel).await;
    (title, thumb)
}

/// Fast non-blocking title + thumbnail preview supporting an extension-captured
/// `thumb_hint` (either an `http(s)://` poster URL or a bounded `data:image/...;base64,`
/// fallback frame) and safe `Referer`/`User-Agent` headers (never forwarding foreign cookies).
/// Returns `(title, thumb_data, resolved_http_thumb_url)`.
pub async fn quick_preview_with_headers(
    client: &Client,
    url: &str,
    headers: &[(String, String)],
    thumb_hint: Option<&str>,
    cancel: &CancellationToken,
) -> (Option<String>, Option<ThumbData>, Option<String>) {
    if let Some(th_raw) = thumb_hint.map(str::trim).filter(|u| !u.is_empty()) {
        if th_raw.starts_with("data:image/") {
            let title_fut = async {
                if youtube_id(url).is_some() {
                    quick_title(client, url).await
                } else {
                    None
                }
            };
            let thumb_fut = decode_data_url_thumbnail(th_raw, Some(cancel));
            let (title, thumb) = tokio::select! {
                biased;
                _ = cancel.cancelled() => return (None, None, None),
                res = async { tokio::join!(title_fut, thumb_fut) } => res,
            };
            if let Some(t) = thumb {
                // Never persist a `data:` URI into `info.thumbnail_url` / `downloads.json`.
                return (title, Some(t), None);
            }
        } else if th_raw.starts_with("http://") || th_raw.starts_with("https://") {
            let title_fut = async {
                if youtube_id(url).is_some() {
                    quick_title(client, url).await
                } else {
                    None
                }
            };
            let thumb_fut = fetch_thumbnail_with_headers(client, th_raw, headers, Some(cancel));
            let (title, thumb) = tokio::select! {
                biased;
                _ = cancel.cancelled() => return (None, None, None),
                res = async { tokio::join!(title_fut, thumb_fut) } => res,
            };
            if let Some(t) = thumb {
                return (title, Some(t), Some(th_raw.to_string()));
            }
        }
    }

    if let Some(vid) = youtube_id(url) {
        let thumb_url = format!("https://i.ytimg.com/vi/{vid}/hqdefault.jpg");
        let (title, thumb) = tokio::select! {
            biased;
            _ = cancel.cancelled() => return (None, None, None),
            res = async {
                tokio::join!(
                    quick_title(client, url),
                    fetch_thumbnail_with_headers(client, &thumb_url, &[], Some(cancel))
                )
            } => res,
        };
        let resolved = thumb.is_some().then_some(thumb_url);
        return (title, thumb, resolved);
    }

    tokio::select! {
        biased;
        _ = cancel.cancelled() => (None, None, None),
        res = async {
            let (mut title, mut thumb_url) = quick_preview_meta(client, url).await;
            let mut thumb = match thumb_url.as_deref() {
                Some(u) => fetch_thumbnail_with_headers(client, u, headers, Some(cancel)).await,
                None => None,
            };
            // Fallback for generic embedded streams (e.g. CDN HLS URLs without `thumb_hint`):
            // inspect the hosting `Referer` webpage's `<head>` (bounded 96 KiB, 3.5s, no cookies)
            // for standard OpenGraph / Twitter poster metadata.
            if thumb.is_none()
                && let Some(referer) = headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("referer"))
                    .map(|(_, v)| v.trim())
                    .filter(|r| (r.starts_with("http://") || r.starts_with("https://")) && *r != url.trim() && !is_stream_manifest_url(r))
            {
                let (ref_title, ref_thumb_url) = fetch_head_preview(client, referer).await;
                if title.is_none() {
                    title = ref_title.map(|t| clean_title_hint(&t, Some(referer))).filter(|t| !t.is_empty());
                }
                if let Some(ref u) = ref_thumb_url
                    && let Some(t) = fetch_thumbnail_with_headers(client, u, headers, Some(cancel)).await
                {
                    thumb = Some(t);
                    thumb_url = ref_thumb_url;
                }
            }
            let resolved = thumb.is_some().then_some(thumb_url).flatten();
            (title, thumb, resolved)
        } => res,
    }
}

const MAX_DATA_THUMB_LEN: usize = 65_536;

fn decode_base64_bounded(b64: &str, max_decoded: usize) -> Option<Vec<u8>> {
    let val = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let clean: Vec<u8> = b64.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.is_empty() || !clean.len().is_multiple_of(4) {
        return None;
    }
    let est_len = (clean.len() / 4) * 3;
    if est_len > max_decoded + 2 {
        return None;
    }
    let mut out = Vec::with_capacity(est_len);
    for chunk in clean.chunks_exact(4) {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        } else if chunk[3] != b'=' {
            return None;
        }
        if out.len() > max_decoded {
            return None;
        }
    }
    (!out.is_empty()).then_some(out)
}

fn decode_thumb_bytes(bytes: Vec<u8>) -> Option<ThumbData> {
    let img = image::load_from_memory(&bytes).ok()?;
    let is_jpeg = bytes.starts_with(&[0xFF, 0xD8, 0xFF]);
    let is_png = bytes.starts_with(b"\x89PNG\r\n\x1a\n");
    let (encoded, mime) = if is_jpeg {
        (bytes, "image/jpeg")
    } else if is_png {
        (bytes, "image/png")
    } else {
        let mut png_bytes = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png).ok()?;
        (png_bytes, "image/png")
    };
    let resized = if img.width() > 384 || img.height() > 216 {
        img.thumbnail(384, 216)
    } else {
        img
    };
    let rgba = resized.to_rgba8();
    Some(ThumbData { width: rgba.width(), height: rgba.height(), rgba: rgba.into_raw(), encoded, mime })
}

async fn decode_data_url_thumbnail(data_url: &str, cancel: Option<&CancellationToken>) -> Option<ThumbData> {
    if cancel.is_some_and(CancellationToken::is_cancelled) || data_url.len() > MAX_DATA_THUMB_LEN {
        return None;
    }
    let (prefix, b64) = data_url.split_once(";base64,")?;
    let low_prefix = prefix.to_ascii_lowercase();
    if !matches!(low_prefix.as_str(), "data:image/jpeg" | "data:image/jpg" | "data:image/png" | "data:image/webp") {
        return None;
    }
    let b64 = b64.to_string();
    let cancel_bg = cancel.cloned();
    tokio::task::spawn_blocking(move || {
        if cancel_bg.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return None;
        }
        let bytes = decode_base64_bounded(&b64, MAX_DATA_THUMB_LEN)?;
        decode_thumb_bytes(bytes)
    })
    .await
    .ok()
    .flatten()
}

/// True when `s` is a valid bounded `data:image/(jpeg|png|webp);base64,` thumbnail payload.
pub fn is_valid_data_thumb(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() || t.len() > MAX_DATA_THUMB_LEN {
        return false;
    }
    let Some((prefix, _)) = t.split_once(";base64,") else {
        return false;
    };
    matches!(
        prefix.to_ascii_lowercase().as_str(),
        "data:image/jpeg" | "data:image/jpg" | "data:image/png" | "data:image/webp"
    )
}

async fn fetch_bounded_bytes_inner(
    client: &Client,
    url: &str,
    headers: &[(String, String)],
    accept: Option<&str>,
    include_referer: bool,
    max_bytes: usize,
    deadline: tokio::time::Instant,
    cancel: Option<&CancellationToken>,
) -> Result<Vec<u8>, u16> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(0);
    }
    let mut req = client.get(url.trim());
    if let Some(acc) = accept {
        req = req.header("accept", acc);
    }
    for (k, v) in headers {
        if include_referer && k.eq_ignore_ascii_case("referer") {
            if let Ok(val) = engine::HeaderValue::from_str(v.trim()) {
                req = req.header("referer", val);
            }
        } else if k.eq_ignore_ascii_case("user-agent")
            && let Ok(val) = engine::HeaderValue::from_str(v.trim())
        {
            req = req.header("user-agent", val);
        }
    }
    let send_fut = tokio::time::timeout_at(deadline, req.send());
    let mut resp = if let Some(tok) = cancel {
        tokio::select! {
            biased;
            _ = tok.cancelled() => return Err(0),
            r = send_fut => match r {
                Ok(Ok(resp)) => resp,
                _ => return Err(0),
            },
        }
    } else {
        match send_fut.await {
            Ok(Ok(resp)) => resp,
            _ => return Err(0),
        }
    };
    if !resp.status().is_success() {
        return Err(resp.status().as_u16());
    }
    if resp.content_length().is_some_and(|len| len > max_bytes as u64) {
        return Err(0);
    }
    let init_cap = resp
        .content_length()
        .map(|l| (l as usize).min(max_bytes).min(256 * 1024))
        .unwrap_or(16 * 1024);
    let mut buf = Vec::with_capacity(init_cap);
    loop {
        let chunk_fut = tokio::time::timeout_at(deadline, resp.chunk());
        let chunk = if let Some(tok) = cancel {
            tokio::select! {
                biased;
                _ = tok.cancelled() => return Err(0),
                c = chunk_fut => match c {
                    Ok(Ok(ch)) => ch,
                    _ => return Err(0),
                },
            }
        } else {
            match chunk_fut.await {
                Ok(Ok(ch)) => ch,
                _ => return Err(0),
            }
        };
        let Some(chunk) = chunk else { break };
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(0);
        }
        buf.extend_from_slice(&chunk);
    }
    if buf.is_empty() { Err(0) } else { Ok(buf) }
}

/// Fetch a remote resource while enforcing `max_bytes` during streaming so oversized
/// responses are rejected immediately via `Content-Length` or aborted mid-stream
/// via `resp.chunk()` without buffering the entire response into memory.
///
/// Only forwards safe `Referer` and `User-Agent` headers (never `Cookie` or `Authorization`)
/// so hotlink-protected thumbnail CDNs succeed without leaking session cookies cross-origin.
/// If a `Referer` header triggers HTTP 401/403 (cross-origin hotlink rejection), retries once
/// without `Referer` within the same deadline.
pub async fn fetch_bounded_bytes_with_headers_cancellable(
    client: &Client,
    url: &str,
    headers: &[(String, String)],
    max_bytes: usize,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Option<Vec<u8>> {
    fetch_bounded_bytes_with_accept_cancellable(client, url, headers, None, max_bytes, timeout, cancel).await
}

async fn fetch_bounded_bytes_with_accept_cancellable(
    client: &Client,
    url: &str,
    headers: &[(String, String)],
    accept: Option<&str>,
    max_bytes: usize,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Option<Vec<u8>> {
    let deadline = tokio::time::Instant::now() + timeout;
    let has_referer = headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("referer") && !v.trim().is_empty());
    match fetch_bounded_bytes_inner(client, url, headers, accept, true, max_bytes, deadline, cancel).await {
        Ok(bytes) => Some(bytes),
        Err(401 | 403) if has_referer => {
            fetch_bounded_bytes_inner(client, url, headers, accept, false, max_bytes, deadline, cancel)
                .await
                .ok()
        }
        Err(_) => None,
    }
}

/// Fetch a remote resource while enforcing `max_bytes` during streaming.
pub async fn fetch_bounded_bytes_cancellable(
    client: &Client,
    url: &str,
    max_bytes: usize,
    timeout: Duration,
    cancel: Option<&CancellationToken>,
) -> Option<Vec<u8>> {
    fetch_bounded_bytes_with_headers_cancellable(client, url, &[], max_bytes, timeout, cancel).await
}

/// Convenience wrapper around [`fetch_bounded_bytes_cancellable`] without a cancel token.
pub async fn fetch_bounded_bytes(
    client: &Client,
    url: &str,
    max_bytes: usize,
    timeout: Duration,
) -> Option<Vec<u8>> {
    fetch_bounded_bytes_cancellable(client, url, max_bytes, timeout, None).await
}

/// Fetch and decode a thumbnail URL into UI pixels plus container-ready JPEG/PNG bytes,
/// forwarding safe `Referer`/`User-Agent` headers (preferring WebP/PNG/JPEG over AVIF) and honoring `cancel`.
pub async fn fetch_thumbnail_with_headers(
    client: &Client,
    url: &str,
    headers: &[(String, String)],
    cancel: Option<&CancellationToken>,
) -> Option<ThumbData> {
    let bytes = fetch_bounded_bytes_with_accept_cancellable(
        client,
        url,
        headers,
        Some("image/webp,image/png,image/jpeg,*/*;q=0.8"),
        8 * 1024 * 1024,
        Duration::from_secs(10),
        cancel,
    )
    .await?;
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return None;
    }
    let cancel_bg = cancel.cloned();
    tokio::task::spawn_blocking(move || {
        if cancel_bg.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return None;
        }
        decode_thumb_bytes(bytes)
    })
    .await
    .ok()
    .flatten()
}

/// Fetch and decode a thumbnail URL into UI pixels plus container-ready JPEG/PNG bytes.
pub async fn fetch_thumbnail(client: &Client, url: &str) -> Option<ThumbData> {
    fetch_thumbnail_with_headers(client, url, &[], None).await
}

/// Lightweight thumbnail fetch for list rows (no retained encoded bytes, small RGBA target).
pub async fn fetch_thumbnail_small(client: &Client, url: &str, max_w: u32, max_h: u32) -> Option<(u32, u32, Vec<u8>)> {
    let bytes = fetch_bounded_bytes(client, url, 4 * 1024 * 1024, Duration::from_secs(8)).await?;
    tokio::task::spawn_blocking(move || {
        let img = image::load_from_memory(&bytes).ok()?;
        let resized = if img.width() > max_w || img.height() > max_h {
            img.thumbnail(max_w, max_h)
        } else {
            img
        };
        let rgba = resized.to_rgba8();
        Some((rgba.width(), rgba.height(), rgba.into_raw()))
    })
    .await
    .ok()
    .flatten()
}

fn save_subtitles_beside(
    final_video: &Path,
    downloaded_subs: &[(String, String, Vec<u8>)],
) {
    let Some(parent) = final_video.parent() else { return };
    let stem = final_video.file_stem().and_then(|s| s.to_str()).unwrap_or("video");
    for (lang, ext, bytes) in downloaded_subs {
        let lang = engine::sanitize(lang);
        let ext = engine::sanitize(ext);
        if !lang.is_empty() && !ext.is_empty() {
            let _ = std::fs::write(parent.join(format!("{stem}.{lang}.{ext}")), bytes);
        }
    }
}

fn stitch_webvtt_segments(segments: &[Vec<u8>]) -> Vec<u8> {
    let mut out = String::from("WEBVTT\n\n");
    for seg in segments {
        let raw = String::from_utf8_lossy(seg);
        let text = raw.trim_start_matches('\u{feff}');
        let body = if text.trim_start().starts_with("WEBVTT") {
            match text.find("\r\n\r\n").map(|i| i + 4).or_else(|| text.find("\n\n").map(|i| i + 2)) {
                Some(idx) => &text[idx..],
                None => "",
            }
        } else {
            text
        };
        let trimmed = body.trim();
        if !trimmed.is_empty() {
            out.push_str(trimmed);
            out.push_str("\n\n");
        }
    }
    out.into_bytes()
}

async fn fetch_hls_subtitle_vtt(
    client: &Client,
    m3u8_url: &str,
    text: &str,
    headers: &engine::HeaderMap,
    cancel: &CancellationToken,
) -> Option<Vec<u8>> {
    let base = engine::Url::parse(m3u8_url).ok()?;
    let seg_urls: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| base.join(l).ok().map(|u| u.to_string()))
        .take(600)
        .collect();
    if seg_urls.is_empty() {
        return None;
    }
    let mut results: Vec<(usize, Vec<u8>)> = Vec::with_capacity(seg_urls.len());
    let mut iter = seg_urls.into_iter().enumerate();
    let mut set = JoinSet::new();
    for _ in 0..16 {
        if let Some((i, u)) = iter.next() {
            let c = client.clone();
            let h = headers.clone();
            set.spawn(async move {
                let r = tokio::time::timeout(Duration::from_secs(10), c.get(&u).headers(h).send()).await.ok()?.ok()?;
                if !r.status().is_success() {
                    return None;
                }
                let b = tokio::time::timeout(Duration::from_secs(10), r.bytes()).await.ok()?.ok()?;
                Some((i, b.to_vec()))
            });
        }
    }
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                set.shutdown().await;
                return None;
            }
            res = set.join_next() => match res {
                Some(Ok(Some((i, b)))) => {
                    results.push((i, b));
                    if let Some((ni, nu)) = iter.next() {
                        let c = client.clone();
                        let h = headers.clone();
                        set.spawn(async move {
                            let r = tokio::time::timeout(Duration::from_secs(10), c.get(&nu).headers(h).send()).await.ok()?.ok()?;
                            if !r.status().is_success() {
                                return None;
                            }
                            let b = tokio::time::timeout(Duration::from_secs(10), r.bytes()).await.ok()?.ok()?;
                            Some((ni, b.to_vec()))
                        });
                    }
                }
                Some(_) => {
                    if let Some((ni, nu)) = iter.next() {
                        let c = client.clone();
                        let h = headers.clone();
                        set.spawn(async move {
                            let r = tokio::time::timeout(Duration::from_secs(10), c.get(&nu).headers(h).send()).await.ok()?.ok()?;
                            if !r.status().is_success() {
                                return None;
                            }
                            let b = tokio::time::timeout(Duration::from_secs(10), r.bytes()).await.ok()?.ok()?;
                            Some((ni, b.to_vec()))
                        });
                    }
                }
                None => break,
            }
        }
    }
    if results.is_empty() {
        return None;
    }
    results.sort_by_key(|(i, _)| *i);
    let ordered: Vec<Vec<u8>> = results.into_iter().map(|(_, b)| b).collect();
    Some(stitch_webvtt_segments(&ordered))
}

async fn fetch_subtitles_parallel(
    client: &Client,
    headers: &[(String, String)],
    subs: &[SubtitleDownload],
    cancel: &CancellationToken,
) -> Vec<(String, String, Vec<u8>)> {
    if subs.is_empty() {
        return Vec::new();
    }
    let hmap = format_headers(headers, None);
    let mut set = JoinSet::new();
    for (idx, sub) in subs.iter().enumerate() {
        let c = client.clone();
        let h = hmap.clone();
        let s = sub.clone();
        let tok = cancel.clone();
        set.spawn(async move {
            let r = tokio::time::timeout(Duration::from_secs(10), c.get(&s.url).headers(h.clone()).send()).await.ok()?.ok()?;
            if !r.status().is_success() {
                return None;
            }
            let final_url = r.url().to_string();
            let bytes = tokio::time::timeout(Duration::from_secs(10), r.bytes()).await.ok()?.ok()?;
            let trimmed = bytes.trim_ascii_start();
            if trimmed.is_empty() || trimmed.starts_with(b"<!") || trimmed.starts_with(b"<html") || trimmed.starts_with(b"<HTML") {
                return None;
            }
            if trimmed.starts_with(b"#EXTM3U") {
                let text = std::str::from_utf8(trimmed).ok()?;
                let stitched = fetch_hls_subtitle_vtt(&c, &final_url, text, &h, &tok).await?;
                return Some((idx, s.lang, "vtt".to_string(), stitched));
            }
            Some((idx, s.lang, s.ext, bytes.to_vec()))
        });
    }
    let mut out = Vec::new();
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                set.shutdown().await;
                return Vec::new();
            }
            res = set.join_next() => match res {
                Some(Ok(Some((idx, lang, ext, bytes)))) => out.push((idx, lang, ext, bytes)),
                Some(_) => {}
                None => break,
            }
        }
    }
    out.sort_by_key(|(idx, _, _, _)| *idx);
    out.into_iter().map(|(_, lang, ext, bytes)| (lang, ext, bytes)).collect()
}

struct TempFileGuard(PathBuf);
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn filtered_cli_headers(headers: &[(String, String)]) -> Vec<(&str, &str)> {
    headers
        .iter()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("cookie") && !k.eq_ignore_ascii_case("user-agent"))
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect()
}

fn temp_netscape_cookies_in(url: &str, headers: &[(String, String)], dir: Option<&Path>) -> Option<tempfile::TempPath> {
    let cookie_val = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("cookie"))
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())?;
    let parsed = engine::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    let secure = if parsed.scheme().eq_ignore_ascii_case("https") { "TRUE" } else { "FALSE" };
    let mut text = String::from("# Netscape HTTP Cookie File\n");
    for part in cookie_val.split(';') {
        let Some((name, val)) = part.trim().split_once('=') else { continue };
        let (name, val) = (name.trim(), val.trim());
        if name.is_empty() {
            continue;
        }
        text.push_str(&format!(".{host}\tTRUE\t/\t{secure}\t0\t{name}\t{val}\n"));
    }
    let mut builder = tempfile::Builder::new();
    builder.prefix("sdm-cookies-").suffix(".txt");
    let mut file = match dir {
        Some(d) => builder.tempfile_in(d).ok()?,
        None => builder.tempfile().ok()?,
    };
    std::io::Write::write_all(&mut file, text.as_bytes()).ok()?;
    Some(file.into_temp_path())
}

#[cfg(test)]
fn temp_netscape_cookies(url: &str, headers: &[(String, String)]) -> Option<tempfile::TempPath> {
    temp_netscape_cookies_in(url, headers, None)
}

/// Detect dual-stack networks with blackholed IPv6 so `yt-dlp` (which tries every AAAA record
/// sequentially before IPv4) does not stall for minutes in "Fetching video info…".
async fn prefer_ipv4_for_ytdlp(url: &str) -> bool {
    static CACHE: std::sync::OnceLock<tokio::sync::Mutex<Option<(bool, std::time::Instant)>>> = std::sync::OnceLock::new();

    for k in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
        if std::env::var_os(k).is_some_and(|v| !v.is_empty()) {
            return false;
        }
    }
    let Ok(parsed) = engine::Url::parse(url.trim()) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::IpAddr>().is_ok() {
        return false;
    }

    let lock = CACHE.get_or_init(|| tokio::sync::Mutex::new(None));
    {
        let guard = lock.lock().await;
        if let Some((cached, at)) = *guard
            && at.elapsed() < Duration::from_secs(600)
        {
            return cached;
        }
    }

    let port = parsed.port_or_known_default().unwrap_or(443);
    let Ok(Ok(addrs)) = tokio::time::timeout(Duration::from_millis(500), tokio::net::lookup_host((host, port))).await else {
        return false;
    };
    let mut first_v4 = None;
    let mut first_v6 = None;
    for a in addrs {
        match a {
            std::net::SocketAddr::V4(_) if first_v4.is_none() => first_v4 = Some(a),
            std::net::SocketAddr::V6(_) if first_v6.is_none() => first_v6 = Some(a),
            _ => {}
        }
    }
    let (Some(v4), Some(v6)) = (first_v4, first_v6) else {
        return false;
    };
    let v6_fut = tokio::time::timeout(Duration::from_millis(300), tokio::net::TcpStream::connect(v6));
    let v4_fut = tokio::time::timeout(Duration::from_millis(1000), tokio::net::TcpStream::connect(v4));
    tokio::pin!(v6_fut, v4_fut);
    let mut v4_res = None;
    let v6_ok = tokio::select! {
        r6 = &mut v6_fut => matches!(r6, Ok(Ok(_))),
        r4 = &mut v4_fut => {
            v4_res = Some(r4);
            matches!(v6_fut.await, Ok(Ok(_)))
        }
    };
    let force_v4 = if v6_ok {
        false
    } else {
        let r4 = match v4_res {
            Some(r) => r,
            None => v4_fut.await,
        };
        matches!(r4, Ok(Ok(_)))
    };
    if v6_ok || force_v4 {
        *lock.lock().await = Some((force_v4, std::time::Instant::now()));
    }
    force_v4
}

struct YtdlpRunGuard {
    _cookie: Option<tempfile::TempPath>,
    tmp_dir: Option<PathBuf>,
}

impl Drop for YtdlpRunGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.tmp_dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// Allocates an isolated, auto-cleaned scratch directory next to `ytdlp` (on the data volume,
/// avoiding cramped `/tmp` tmpfs quotas and sweeping stale `run-*` dirs from crashed runs).
fn prepare_ytdlp_tmp_dir(ytdlp: &Path) -> Option<PathBuf> {
    use std::sync::atomic::AtomicU64;
    static SEQ: AtomicU64 = AtomicU64::new(0);
    static SWEEP_ONCE: std::sync::Once = std::sync::Once::new();

    let candidates = [
        ytdlp.parent().map(|p| p.join(".tmp")),
        Some(crate::tools::managed_tools_dir().join(".tmp")),
    ];
    let mut chosen_base = None;
    for cand in candidates.into_iter().flatten() {
        if std::fs::create_dir_all(&cand).is_ok() {
            chosen_base = Some(cand);
            break;
        }
    }
    let base = chosen_base?;

    SWEEP_ONCE.call_once(|| {
        let Ok(entries) = std::fs::read_dir(&base) else { return };
        let now = std::time::SystemTime::now();
        for entry in entries.flatten() {
            let p = entry.path();
            let name_ok = p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("run-"));
            if !name_ok || !p.is_dir() {
                continue;
            }
            let stale = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|mt| now.duration_since(mt).ok())
                .is_some_and(|age| age > Duration::from_secs(3600));
            if stale {
                let _ = std::fs::remove_dir_all(p);
            }
        }
    });

    let id = SEQ.fetch_add(1, Relaxed);
    let run_dir = base.join(format!("run-{}-{id}", std::process::id()));
    std::fs::create_dir_all(&run_dir).ok()?;
    Some(run_dir)
}

fn apply_ytdlp_common(
    cmd: &mut Command,
    ytdlp: &Path,
    url: &str,
    headers: &[(String, String)],
    cookies: &str,
    force_ipv4: bool,
    use_js_runtime: bool,
) -> YtdlpRunGuard {
    set_process_group(cmd);
    let tmp_dir = prepare_ytdlp_tmp_dir(ytdlp);
    if let Some(ref d) = tmp_dir {
        cmd.env("TMPDIR", d).env("TEMP", d).env("TMP", d);
    }
    cmd.args(["--ignore-config", "--encoding", "utf-8", "--socket-timeout", "15"]);
    if force_ipv4 {
        cmd.arg("-4");
    }
    if use_js_runtime {
        if let Some(js) = detect_js_runtime() {
            cmd.args(["--js-runtimes", &js]);
        }
    } else if detect_js_runtime().is_some() {
        cmd.arg("--no-js-runtimes");
    }
    let mut cookie_guard = None;
    let c = cookies.trim();
    if let Some(file_path) = c.strip_prefix("file:") {
        let trimmed = file_path.trim();
        if !trimmed.is_empty() {
            cmd.args(["--cookies", trimmed]);
        }
    } else if !c.is_empty() {
        cmd.args(["--cookies-from-browser", c]);
    } else if let Some(guard) = temp_netscape_cookies_in(url, headers, tmp_dir.as_deref()) {
        cmd.arg("--cookies").arg(&*guard);
        cookie_guard = Some(guard);
    }
    for (k, v) in filtered_cli_headers(headers) {
        cmd.args(["--add-header", &format!("{k}: {v}")]);
    }
    YtdlpRunGuard { _cookie: cookie_guard, tmp_dir }
}

fn set_process_group(cmd: &mut Command) {
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(any(unix, windows)))]
    let _ = cmd;
}

struct ProcessGroupGuard(Option<u32>);
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0.take() {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", &format!("-{pid}")])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

fn extraction_step_from_stderr(line: &str) -> Option<(&'static str, &'static str)> {
    let l = line.trim();
    if l.is_empty() || l.starts_with("[debug]") || l.starts_with("ERROR:") {
        return None;
    }
    let low = l.to_ascii_lowercase();
    if low.contains("retrying (") {
        return Some(("yt-dlp", "Retrying connection"));
    }
    if low.contains("extracting url:") {
        return Some(("yt-dlp", "Resolving video link"));
    }
    if low.contains("extracting cookies") {
        return Some(("yt-dlp", "Reading browser cookies"));
    }
    if low.contains("downloading webpage") {
        return Some(("yt-dlp", "Fetching video page"));
    }
    if low.contains("player api json") || low.contains("api json") || low.contains("client config") {
        return Some(("yt-dlp", "Fetching video metadata"));
    }
    if low.contains("downloading player ") {
        return Some(("yt-dlp", "Fetching stream script"));
    }
    if low.contains("solving js challenges") || low.contains("[jsc:") {
        let tool = if low.contains("deno") { "deno" } else { "yt-dlp" };
        return Some((tool, "Solving stream signature"));
    }
    if low.contains("downloading m3u8 information") || low.contains("downloading mpd manifest") {
        return Some(("yt-dlp", "Reading stream manifest"));
    }
    if low.contains("downloading subtitle") || low.contains("subtitles") {
        return Some(("yt-dlp", "Fetching subtitles"));
    }
    if low.contains("downloading 1 format") || low.contains("downloading format") {
        return Some(("yt-dlp", "Preparing streams"));
    }
    None
}

fn max_playable_video_height(extract: &Extract) -> Option<u32> {
    extract
        .formats
        .as_deref()?
        .iter()
        .filter(|f| f.is_http_or_hls() && f.has_video())
        .filter_map(|f| f.height)
        .max()
}

fn should_escalate_to_deno(url: &str, res: &std::result::Result<Option<(Extract, Arc<[u8]>, String)>, String>) -> bool {
    if detect_js_runtime().is_none() {
        return false;
    }
    match res {
        Ok(None) => false,
        Err(err) => {
            if is_keyring_locked_error(err) {
                return false;
            }
            let low = err.to_ascii_lowercase();
            let non_js_error = low.contains("no downloadable video found on this page")
                || low.contains("http error 404")
                || low.contains("http error 410")
                || low.contains("unsupported url")
                || low.contains("video unavailable")
                || low.contains("private video")
                || low.contains("has been removed")
                || low.contains("timed out")
                || low.contains("connection refused");
            !non_js_error
        }
        Ok(Some((parsed, _, stderr))) => {
            if !extract_has_playable_media(parsed) {
                return true;
            }
            let low = stderr.to_ascii_lowercase();
            let js_warn = low.contains("no supported javascript runtime")
                || low.contains("js challenge")
                || low.contains("n challenge")
                || low.contains("formats have been skipped");
            youtube_id(url).is_some() && js_warn && max_playable_video_height(parsed).is_some_and(|h| h <= 360)
        }
    }
}

/// Tier 2 -> Tier 3 wrapper: runs `yt-dlp` without Deno first (~2.5-3s), and
/// automatically retries with Deno only if extraction fails, returns no playable
/// media, or degrades YouTube to <= 360p due to missing JS challenge solving.
async fn run_ytdlp_json_once(
    ytdlp: &Path,
    url: &str,
    format_expr: Option<&str>,
    headers: &[(String, String)],
    cookies: &str,
    phase: Option<&phase::Phase>,
    cancel: &CancellationToken,
) -> std::result::Result<Option<(Extract, Arc<[u8]>, String)>, String> {
    set_step(phase, "SDM", "Checking network");
    let force_ipv4 = prefer_ipv4_for_ytdlp(url).await;
    let first = run_ytdlp_json_once_with_js_and_timeout(
        ytdlp,
        url,
        format_expr,
        headers,
        cookies,
        force_ipv4,
        false,
        Duration::from_secs(45),
        phase,
        cancel,
    )
    .await;
    if cancel.is_cancelled() || !should_escalate_to_deno(url, &first) {
        return first;
    }
    set_step(phase, "deno", "Solving stream signature");
    let second = run_ytdlp_json_once_with_js_and_timeout(
        ytdlp,
        url,
        format_expr,
        headers,
        cookies,
        force_ipv4,
        true,
        Duration::from_secs(45),
        phase,
        cancel,
    )
    .await;
    match (first, second) {
        (_, Ok(Some(s))) => Ok(Some(s)),
        (_, Ok(None)) => Ok(None),
        (Ok(Some(f)), Err(_)) if extract_has_playable_media(&f.0) => Ok(Some(f)),
        (_, Err(e2)) => Err(e2),
    }
}

fn extract_url_from_stderr(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix('[')?;
    let (tag, after_tag) = rest.split_once(']')?;
    let url = after_tag.trim().strip_prefix("Extracting URL:")?.trim();
    (!url.is_empty()).then_some((tag, url))
}

#[cfg(all(test, unix))]
#[allow(clippy::too_many_arguments)]
async fn run_ytdlp_json_once_with_timeout(
    ytdlp: &Path,
    url: &str,
    format_expr: Option<&str>,
    headers: &[(String, String)],
    cookies: &str,
    force_ipv4: bool,
    timeout: Duration,
    phase: Option<&phase::Phase>,
    cancel: &CancellationToken,
) -> std::result::Result<Option<(Extract, Arc<[u8]>, String)>, String> {
    run_ytdlp_json_once_with_js_and_timeout(ytdlp, url, format_expr, headers, cookies, force_ipv4, false, timeout, phase, cancel).await
}

#[allow(clippy::too_many_arguments)]
async fn run_ytdlp_json_once_with_js_and_timeout(
    ytdlp: &Path,
    url: &str,
    format_expr: Option<&str>,
    headers: &[(String, String)],
    cookies: &str,
    force_ipv4: bool,
    use_js_runtime: bool,
    timeout: Duration,
    phase: Option<&phase::Phase>,
    cancel: &CancellationToken,
) -> std::result::Result<Option<(Extract, Arc<[u8]>, String)>, String> {
    set_step(phase, "yt-dlp", "Starting video extractor");
    let mut cmd = Command::new(ytdlp);
    cmd.args(["--dump-single-json", "--no-playlist", "--no-progress", "-v"]);
    if let Some(fmt) = format_expr {
        cmd.args(["-f", fmt]);
        if format_expr_has_multiaudio(fmt) {
            cmd.arg("--audio-multistreams");
        }
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let _run_guard = apply_ytdlp_common(&mut cmd, ytdlp, url, headers, cookies, force_ipv4, use_js_runtime);
    cmd.arg("--").arg(url);

    let mut child = cmd.spawn().map_err(|e| format!("failed to run yt-dlp: {e}"))?;
    let mut group_guard = ProcessGroupGuard(child.id());
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let loop_cancel = CancellationToken::new();
    let (stdout_bytes, stderr_lines, status) = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            drop(group_guard);
            let _ = child.wait().await;
            return Ok(None);
        }
        _ = loop_cancel.cancelled() => {
            drop(group_guard);
            let _ = child.wait().await;
            return Err("No downloadable video found on this page".into());
        }
        res = tokio::time::timeout(timeout, async {
            let out_fut = async {
                let mut buf = Vec::new();
                if let Some(mut s) = stdout {
                    tokio::io::AsyncReadExt::read_to_end(&mut s, &mut buf).await?;
                }
                Ok::<_, std::io::Error>(buf)
            };
            let loop_flag = loop_cancel.clone();
            let err_fut = async move {
                let mut lines = Vec::new();
                let mut seen_urls: HashMap<(String, String), usize> = HashMap::new();
                if let Some(s) = stderr {
                    use tokio::io::AsyncBufReadExt;
                    let mut lr = BufReader::new(s);
                    let mut raw = Vec::new();
                    while lr.read_until(b'\n', &mut raw).await.unwrap_or(0) > 0 {
                        let line = String::from_utf8_lossy(&raw).trim_end_matches(&['\r', '\n'][..]).to_string();
                        raw.clear();
                        if let Some((tag, target)) = extract_url_from_stderr(&line) {
                            let count = seen_urls
                                .entry((tag.to_string(), target.to_string()))
                                .and_modify(|n| *n += 1)
                                .or_insert(1);
                            if *count >= 3 {
                                loop_flag.cancel();
                                break;
                            }
                        }
                        if let Some((tool, step)) = extraction_step_from_stderr(&line) {
                            set_step(phase, tool, step);
                        }
                        lines.push(line);
                    }
                }
                lines
            };
            let (out_res, err_lines, wait_res) = tokio::join!(out_fut, err_fut, child.wait());
            let bytes = out_res.map_err(|e| format!("yt-dlp failed: {e}"))?;
            let status = wait_res.map_err(|e| format!("yt-dlp failed: {e}"))?;
            Ok::<_, String>((bytes, err_lines, status))
        }) => match res {
            Ok(inner) => {
                group_guard.0 = None;
                if loop_cancel.is_cancelled() {
                    return Err("No downloadable video found on this page".into());
                }
                inner?
            }
            Err(_) => {
                drop(group_guard);
                let _ = child.wait().await;
                return Err("yt-dlp timed out while fetching video info".into());
            }
        }
    };
    let stderr_str = stderr_lines.join("\n");
    if !status.success() {
        let line = stderr_lines
            .iter()
            .rfind(|l| l.trim_start().starts_with("ERROR:"))
            .or_else(|| stderr_lines.iter().rfind(|l| !l.trim().is_empty() && !l.starts_with("[debug]")))
            .or_else(|| stderr_lines.iter().rfind(|l| !l.trim().is_empty()))
            .map(|s| s.trim())
            .unwrap_or("yt-dlp failed");
        return Err(format!("{line}\n{stderr_str}"));
    }
    let parsed: Extract = serde_json::from_slice(&stdout_bytes).map_err(|e| format!("invalid yt-dlp metadata: {e}"))?;
    Ok(Some((parsed, Arc::<[u8]>::from(stdout_bytes), stderr_str)))
}

async fn run_ytdlp_json(
    client: &Client,
    ytdlp: &mut PathBuf,
    url: &str,
    format_expr: Option<&str>,
    headers: &[(String, String)],
    cookies: &str,
    phase: Option<&phase::Phase>,
    cancel: &CancellationToken,
) -> engine::Result<Option<(Extract, Arc<[u8]>, Option<String>)>> {
    let requested = cookies.trim();
    let mut initial = if !requested.is_empty() {
        requested.to_string()
    } else {
        cached_cookie_for_url(url).unwrap_or_default()
    };
    let mut locked_err: Option<String> = None;
    if !initial.is_empty()
        && !initial.starts_with("file:")
        && let Some(err) = locked_browser_error(&initial)
    {
        locked_err = Some(err);
        initial.clear();
    }
    let first_err = match run_ytdlp_json_once(ytdlp, url, format_expr, headers, &initial, phase, cancel).await {
        Ok(Some((parsed, raw, stderr_str))) => {
            if !extract_has_playable_media(&parsed)
                && stale_ytdlp_signal(&stderr_str)
                && can_auto_upgrade_ytdlp(ytdlp)
                && let Ok(new_bin) = upgrade_ytdlp(client, cancel).await
            {
                *ytdlp = new_bin;
                if let Some((p2, r2, _)) = run_ytdlp_json_once(ytdlp, url, format_expr, headers, &initial, phase, cancel)
                    .await
                    .map_err(|e| Error::External(format_ytdlp_error(e.lines().next().unwrap_or(&e))))?
                {
                    if !initial.is_empty() {
                        cache_cookie_for_url(url, &initial);
                    }
                    return Ok(Some((p2, r2, (!initial.is_empty()).then_some(initial))));
                }
                return Ok(None);
            }
            if !initial.is_empty() {
                cache_cookie_for_url(url, &initial);
            }
            return Ok(Some((parsed, raw, (!initial.is_empty()).then_some(initial))));
        }
        Ok(None) => return Ok(None),
        Err(raw_err) => raw_err,
    };

    if stale_ytdlp_signal(&first_err)
        && can_auto_upgrade_ytdlp(ytdlp)
        && let Ok(new_bin) = upgrade_ytdlp(client, cancel).await
    {
        *ytdlp = new_bin;
        return match run_ytdlp_json_once(ytdlp, url, format_expr, headers, &initial, phase, cancel).await {
            Ok(Some((p2, r2, _))) => {
                if !initial.is_empty() {
                    cache_cookie_for_url(url, &initial);
                }
                Ok(Some((p2, r2, (!initial.is_empty()).then_some(initial))))
            }
            Ok(None) => Ok(None),
            Err(e2) => Err(Error::External(format_ytdlp_error(e2.lines().next().unwrap_or(&e2)))),
        };
    }

    let mut effective_err = first_err;
    if !initial.is_empty() && !initial.starts_with("file:") && is_keyring_locked_error(&effective_err) {
        mark_browser_locked(&initial, &effective_err);
        evict_cached_cookie(&initial);
        locked_err = Some(effective_err);
        set_step(phase, "yt-dlp", "Keyring locked · trying without cookies");
        match run_ytdlp_json_once(ytdlp, url, format_expr, headers, "", phase, cancel).await {
            Ok(Some((p2, r2, _))) => return Ok(Some((p2, r2, None))),
            Ok(None) => return Ok(None),
            Err(e2) => effective_err = e2,
        }
    } else if !initial.is_empty()
        && is_auth_required_error(effective_err.lines().next().unwrap_or(&effective_err))
    {
        evict_cached_cookie(&initial);
    }

    let err_line = effective_err.lines().next().unwrap_or(&effective_err);
    if is_auth_required_error(err_line) {
        for (name, key) in crate::install::cookie_browsers() {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            if key == initial {
                continue;
            }
            if let Some(be) = locked_browser_error(key) {
                if locked_err.is_none() {
                    locked_err = Some(be);
                }
                continue;
            }
            set_step(phase, "yt-dlp", &format!("Reading {name} cookies"));
            match run_ytdlp_json_once(ytdlp, url, format_expr, headers, key, phase, cancel).await {
                Ok(Some((p2, r2, _))) => {
                    cache_cookie_for_url(url, key);
                    return Ok(Some((p2, r2, Some(key.to_string()))));
                }
                Ok(None) => return Ok(None),
                Err(be) if is_keyring_locked_error(&be) => {
                    mark_browser_locked(key, &be);
                    if locked_err.is_none() {
                        locked_err = Some(be);
                    }
                }
                Err(be) => {
                    let line = be.lines().next().unwrap_or(&be);
                    if !is_auth_required_error(line) {
                        return Err(Error::External(format_ytdlp_error(line)));
                    }
                }
            }
        }
        if let Some(le) = locked_err {
            return Err(Error::External(format_ytdlp_error(le.lines().next().unwrap_or(&le))));
        }
    }

    Err(Error::External(format_ytdlp_error(err_line)))
}

#[allow(clippy::too_many_arguments)]
async fn run_ytdlp_playlist_once(
    ytdlp: &Path,
    url: &str,
    headers: &[(String, String)],
    cookies: &str,
    force_ipv4: bool,
    timeout: Duration,
    phase: Option<&phase::Phase>,
    cancel: &CancellationToken,
) -> std::result::Result<Option<(Vec<u8>, String)>, String> {
    set_step(phase, "yt-dlp", "Loading playlist entries");
    let mut cmd = Command::new(ytdlp);
    cmd.args(["--flat-playlist", "--yes-playlist", "--dump-single-json", "--no-warnings", "--no-progress", "-v"]);
    if is_youtube_mix_url(url) {
        cmd.args(["--playlist-end", "50"]);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    let _run_guard = apply_ytdlp_common(&mut cmd, ytdlp, url, headers, cookies, force_ipv4, false);
    cmd.arg("--").arg(url);

    let mut child = cmd.spawn().map_err(|e| format!("failed to run yt-dlp: {e}"))?;
    let mut group_guard = ProcessGroupGuard(child.id());
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (stdout_bytes, stderr_lines, status) = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            drop(group_guard);
            let _ = child.wait().await;
            return Ok(None);
        }
        res = tokio::time::timeout(timeout, async {
            let out_fut = async {
                let mut buf = Vec::new();
                if let Some(mut s) = stdout {
                    tokio::io::AsyncReadExt::read_to_end(&mut s, &mut buf).await?;
                }
                Ok::<_, std::io::Error>(buf)
            };
            let err_fut = async move {
                let mut lines = Vec::new();
                if let Some(s) = stderr {
                    use tokio::io::AsyncBufReadExt;
                    let mut lr = BufReader::new(s);
                    let mut raw = Vec::new();
                    while lr.read_until(b'\n', &mut raw).await.unwrap_or(0) > 0 {
                        let line = String::from_utf8_lossy(&raw).trim_end_matches(&['\r', '\n'][..]).to_string();
                        raw.clear();
                        if let Some((tool, step)) = extraction_step_from_stderr(&line) {
                            set_step(phase, tool, step);
                        }
                        lines.push(line);
                    }
                }
                lines
            };
            let (out_res, err_lines, wait_res) = tokio::join!(out_fut, err_fut, child.wait());
            let bytes = out_res.map_err(|e| format!("yt-dlp failed: {e}"))?;
            let status = wait_res.map_err(|e| format!("yt-dlp failed: {e}"))?;
            Ok::<_, String>((bytes, err_lines, status))
        }) => match res {
            Ok(inner) => {
                group_guard.0 = None;
                inner?
            }
            Err(_) => {
                drop(group_guard);
                let _ = child.wait().await;
                return Err("yt-dlp timed out while loading playlist".into());
            }
        }
    };
    let stderr_str = stderr_lines.join("\n");
    if !status.success() {
        let line = stderr_lines
            .iter()
            .rfind(|l| l.trim_start().starts_with("ERROR:"))
            .or_else(|| stderr_lines.iter().rfind(|l| !l.trim().is_empty() && !l.starts_with("[debug]")))
            .or_else(|| stderr_lines.iter().rfind(|l| !l.trim().is_empty()))
            .map(|s| s.trim())
            .unwrap_or("yt-dlp failed");
        return Err(format!("{line}\n{stderr_str}"));
    }
    Ok(Some((stdout_bytes, stderr_str)))
}

/// Inspect a playlist via `yt-dlp --flat-playlist --dump-single-json`.
pub async fn inspect_playlist_with_phase(
    client: &Client,
    url: &str,
    cookies: &str,
    headers: &[(String, String)],
    phase: &phase::Phase,
    cancel: &CancellationToken,
) -> engine::Result<Option<PlaylistInfo>> {
    phase.set_stage(phase::EXTRACTING);
    let orig_url = url.trim().to_string();
    let mut target_url = canonical_playlist_url(&orig_url);
    let (ytdlp, _) = match ensure_tools(client, false, phase, cancel).await {
        Ok(t) => t,
        Err(Error::External(m)) if m == "Paused" && cancel.is_cancelled() => return Ok(None),
        Err(e) => return Err(e),
    };
    let force_ipv4 = prefer_ipv4_for_ytdlp(&target_url).await;
    let requested = cookies.trim();
    let mut initial = if !requested.is_empty() {
        requested.to_string()
    } else {
        cached_cookie_for_url(&target_url).unwrap_or_default()
    };
    let mut locked_err: Option<String> = None;
    if !initial.is_empty()
        && !initial.starts_with("file:")
        && let Some(err) = locked_browser_error(&initial)
    {
        locked_err = Some(err);
        initial.clear();
    }
    let timeout = Duration::from_secs(60);
    let first_attempt = run_ytdlp_playlist_once(&ytdlp, &target_url, headers, &initial, force_ipv4, timeout, Some(phase), cancel).await;
    let first_attempt = match first_attempt {
        Err(ref e) if target_url != orig_url && e.to_ascii_lowercase().contains("unviewable") => {
            target_url = orig_url.clone();
            run_ytdlp_playlist_once(&ytdlp, &target_url, headers, &initial, force_ipv4, timeout, Some(phase), cancel).await
        }
        other => other,
    };
    let (raw, resolved) = match first_attempt {
        Ok(Some((bytes, _))) => {
            if !initial.is_empty() {
                cache_cookie_for_url(&target_url, &initial);
            }
            (bytes, (!initial.is_empty()).then_some(initial))
        }
        Ok(None) => return Ok(None),
        Err(first_err) => {
            let mut effective_err = first_err;
            if !initial.is_empty() && !initial.starts_with("file:") && is_keyring_locked_error(&effective_err) {
                mark_browser_locked(&initial, &effective_err);
                evict_cached_cookie(&initial);
                locked_err = Some(effective_err);
                set_step(Some(phase), "yt-dlp", "Keyring locked · trying without cookies");
                match run_ytdlp_playlist_once(&ytdlp, &target_url, headers, "", force_ipv4, timeout, Some(phase), cancel).await {
                    Ok(Some((b2, _))) => {
                        let mut info = parse_playlist_json(&target_url, &b2)?;
                        info.resolved_cookies = None;
                        return Ok(Some(info));
                    }
                    Ok(None) => return Ok(None),
                    Err(e2) => effective_err = e2,
                }
            }
            let err_line = effective_err.lines().next().unwrap_or(&effective_err);
            if is_auth_required_error(err_line) {
                let mut found: Option<(Vec<u8>, Option<String>)> = None;
                for (name, key) in crate::install::cookie_browsers() {
                    if cancel.is_cancelled() {
                        return Ok(None);
                    }
                    if key == initial {
                        continue;
                    }
                    if let Some(be) = locked_browser_error(key) {
                        if locked_err.is_none() {
                            locked_err = Some(be);
                        }
                        continue;
                    }
                    set_step(Some(phase), "yt-dlp", &format!("Reading {name} cookies"));
                    match run_ytdlp_playlist_once(&ytdlp, &target_url, headers, key, force_ipv4, timeout, Some(phase), cancel).await {
                        Ok(Some((b2, _))) => {
                            cache_cookie_for_url(&target_url, key);
                            found = Some((b2, Some(key.to_string())));
                            break;
                        }
                        Ok(None) => return Ok(None),
                        Err(be) if is_keyring_locked_error(&be) => {
                            mark_browser_locked(key, &be);
                            if locked_err.is_none() {
                                locked_err = Some(be);
                            }
                        }
                        Err(be) => {
                            let line = be.lines().next().unwrap_or(&be);
                            if !is_auth_required_error(line) {
                                return Err(Error::External(format_ytdlp_error(line)));
                            }
                        }
                    }
                }
                if let Some((b, c)) = found {
                    (b, c)
                } else if let Some(le) = locked_err {
                    return Err(Error::External(format_ytdlp_error(le.lines().next().unwrap_or(&le))));
                } else {
                    return Err(Error::External(format_ytdlp_error(err_line)));
                }
            } else {
                return Err(Error::External(format_ytdlp_error(err_line)));
            }
        }
    };
    let mut info = parse_playlist_json(&target_url, &raw)?;
    info.resolved_cookies = resolved;
    Ok(Some(info))
}

/// Map known YouTube itags (including VisionOS HLS-only itags like `312`/`617`/`234`)
/// to `(height_cap, prefer_mp4, high_fps)` so `yt-dlp` can transparently fall back to
/// an equivalent DASH stream whenever a client-specific itag isn't exposed (e.g. when
/// browser cookies disable the VisionOS client). Only applied to YouTube URLs.
fn youtube_itag_fallback_spec(raw_id: &str) -> Option<(Option<u32>, bool, bool)> {
    let base = raw_id.split('-').next().unwrap_or(raw_id).trim();
    match base {
        "628" | "315" | "401" | "313" | "266" | "571" | "701" => {
            Some((Some(2160), matches!(base, "401" | "266"), matches!(base, "628" | "315" | "401" | "701")))
        }
        "623" | "308" | "400" | "271" | "264" | "700" => {
            Some((Some(1440), matches!(base, "400" | "264"), matches!(base, "623" | "308" | "400" | "700")))
        }
        "312" | "299" | "137" | "270" | "614" | "616" | "617" | "303" | "399" | "248" | "699" => Some((
            Some(1080),
            matches!(base, "312" | "299" | "137" | "270" | "399"),
            matches!(base, "312" | "299" | "617" | "303" | "399" | "699"),
        )),
        "311" | "298" | "136" | "232" | "609" | "612" | "302" | "398" | "247" | "22" | "698" => Some((
            Some(720),
            matches!(base, "311" | "298" | "136" | "232" | "398" | "22"),
            matches!(base, "311" | "298" | "612" | "302" | "398" | "698"),
        )),
        "231" | "135" | "606" | "244" | "397" | "697" => Some((Some(480), matches!(base, "231" | "135" | "397"), false)),
        "230" | "134" | "18" | "605" | "243" | "396" | "696" => Some((Some(360), matches!(base, "230" | "134" | "18" | "396"), false)),
        "229" | "133" | "604" | "242" | "395" | "695" => Some((Some(240), matches!(base, "229" | "133" | "395"), false)),
        "269" | "160" | "602" | "603" | "278" | "394" | "694" => Some((Some(144), matches!(base, "269" | "160" | "394"), false)),
        "233" | "234" | "139" | "140" | "141" | "249" | "250" | "251" | "599" | "600" => {
            Some((None, matches!(base, "233" | "234" | "139" | "140" | "141" | "599"), false))
        }
        _ => None,
    }
}

/// Split `s` on `sep` only at parenthesis depth 0.
fn split_top_level(s: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, ch) in s.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            c if c == sep && depth == 0 => {
                parts.push(&s[start..i]);
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

/// Strip matching outer `(...)` if they wrap the entire expression.
fn strip_outer_parens(mut s: &str) -> &str {
    loop {
        let t = s.trim();
        if !(t.starts_with('(') && t.ends_with(')')) {
            return t;
        }
        let mut depth = 0usize;
        let mut wraps_all = true;
        for (i, ch) in t.char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 && i + 1 < t.len() {
                        wraps_all = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if wraps_all && depth == 0 {
            s = &t[1..t.len() - 1];
        } else {
            return t;
        }
    }
}

/// Returns `(max_total_tracks, max_audio_tracks)` merged by any alternative in `expr`.
fn format_expr_track_counts(expr: &str) -> (usize, usize) {
    let s = strip_outer_parens(expr);
    if s.is_empty() {
        return (0, 0);
    }
    let alts = split_top_level(s, '/');
    if alts.len() > 1 {
        return alts.into_iter().fold((0, 0), |(mt, ma), alt| {
            let (t, a) = format_expr_track_counts(alt);
            (mt.max(t), ma.max(a))
        });
    }
    let terms = split_top_level(s, '+');
    if terms.len() > 1 {
        return terms.into_iter().fold((0, 0), |(st, sa), term| {
            let (t, a) = format_expr_track_counts(term);
            (st + t, sa + a)
        });
    }
    let lower = s.to_ascii_lowercase();
    let is_audio = lower == "ba"
        || lower == "bestaudio"
        || lower.starts_with("ba[")
        || lower.starts_with("bestaudio[")
        || lower.starts_with("ba*")
        || lower.starts_with("bestaudio*");
    (1, usize::from(is_audio))
}

fn format_expr_has_multiaudio(expr: &str) -> bool {
    let (max_total, max_audio) = format_expr_track_counts(expr);
    max_total >= 3 || max_audio >= 2
}

fn sanitize_lang_filter(lang: &str) -> Option<String> {
    let clean: String = lang
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    (!clean.is_empty()).then_some(clean)
}

/// Extract ordered, deduplicated audio language tags from a pre-extracted stream selection
/// so they can be persisted in `VideoPrefs` and preserved across retries/restarts.
pub fn pre_extract_audio_langs(pre: Option<&PreExtracted>) -> Vec<String> {
    let Some(p) = pre else { return Vec::new() };
    let mut langs = Vec::new();
    let iter: Box<dyn Iterator<Item = &FormatInfo>> = if p.tracks.len() >= 2 {
        Box::new(p.tracks.iter().skip(1))
    } else {
        Box::new(p.single.iter())
    };
    for t in iter {
        if let Some(l) = t.language.as_deref().and_then(sanitize_lang_filter)
            && !langs.iter().any(|existing: &String| existing.eq_ignore_ascii_case(&l))
        {
            langs.push(l);
        }
    }
    langs
}

fn push_lang_combinations<'a>(
    langs: &'a [String],
    size: usize,
    start: usize,
    cur: &mut Vec<&'a str>,
    out: &mut Vec<Vec<&'a str>>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    if cur.len() == size {
        out.push(cur.clone());
        return;
    }
    for i in start..langs.len() {
        if langs.len() - i < size - cur.len() {
            break;
        }
        cur.push(langs[i].as_str());
        push_lang_combinations(langs, size, i + 1, cur, out, limit);
        cur.pop();
        if out.len() >= limit {
            break;
        }
    }
}

/// Build ordered audio selector alternatives for requested languages:
/// - For up to 6 selected languages, emits all `2^n - 1` non-empty subsets in
///   strict descending cardinality order (`n, n-1, ..., 2, 1`).
/// - For 7+ selected languages, reserves slots for all-`n`, every single language
///   (`size = 1`), and pairs (`size = 2`) before filling intermediate sizes up to
///   `MAX_LANG_SUBSETS`, then sorts by descending cardinality — so pairs and
///   individual requested languages are never starved before generic `ba`.
/// - When `want_m4a` is true, each language term prefers `[ext=m4a]` with an
///   in-place fallback to any container (`(ba[language^=L][ext=m4a]/ba[language^=L])`),
///   so a missing M4A track for one language never drops that language from a subset.
fn build_audio_alternatives(langs: &[String], want_m4a: bool) -> Vec<String> {
    const MAX_LANG_SUBSETS: usize = 64;
    let clean: Vec<String> = langs.iter().filter_map(|l| sanitize_lang_filter(l)).collect();
    let mut subsets: Vec<Vec<&str>> = Vec::new();
    let mut cur: Vec<&str> = Vec::new();
    if !clean.is_empty() {
        if clean.len() <= 6 {
            for size in (1..=clean.len()).rev() {
                push_lang_combinations(&clean, size, 0, &mut cur, &mut subsets, usize::MAX);
            }
        } else {
            // Always guarantee full set + every individual language first, then pairs,
            // then largest intermediate subsets within the remaining budget.
            subsets.push(clean.iter().map(String::as_str).collect());
            for l in &clean {
                subsets.push(vec![l.as_str()]);
            }
            let cap = MAX_LANG_SUBSETS.max(subsets.len());
            push_lang_combinations(&clean, 2, 0, &mut cur, &mut subsets, cap);
            for size in (3..clean.len()).rev() {
                if subsets.len() >= cap {
                    break;
                }
                push_lang_combinations(&clean, size, 0, &mut cur, &mut subsets, cap);
            }
            subsets.sort_by(|a, b| b.len().cmp(&a.len()));
        }
    }

    let mut alts: Vec<String> = Vec::with_capacity(subsets.len() + 2);
    let push_unique = |alts: &mut Vec<String>, s: String| {
        if !alts.contains(&s) {
            alts.push(s);
        }
    };
    for sub in subsets {
        let sel = sub
            .iter()
            .map(|l| {
                if want_m4a {
                    format!("(ba[language^={l}][ext=m4a]/ba[language^={l}])")
                } else {
                    format!("ba[language^={l}]")
                }
            })
            .collect::<Vec<_>>()
            .join("+");
        push_unique(&mut alts, sel);
    }
    if want_m4a {
        push_unique(&mut alts, "ba[ext=m4a]".into());
    }
    push_unique(&mut alts, "ba".into());
    alts
}

/// Append a tightly bounded height/fps/container/audio-language fallback selector
/// to bare format IDs (such as `"312+234"`) before passing `-f` to `yt-dlp`.
///
/// - YouTube itag inference runs **only** for YouTube URLs.
/// - Preserves explicitly selected audio language(s) (all selected → descending
///   subsets → individual selected languages → generic audio), high FPS (`fps>30`
///   ahead of 30 FPS even across containers), exact height (`height={h}` before
///   `height<={h}`), and matching container (`ext=mp4` + `ext=m4a`) in priority order.
/// - Never appends an unrestricted `/best` when a height limit is known, so a lower
///   resolution pick cannot silently overshoot into 4K.
fn ytdlp_format_expr_with_fallback(
    url: &str,
    format_expr: &str,
    quality: Quality,
    height_hint: Option<u32>,
    high_fps_hint: bool,
    prefer_mp4_hint: bool,
    audio_langs: &[String],
) -> String {
    let expr = format_expr.trim();
    if expr.is_empty() || expr.contains('/') {
        return expr.to_string();
    }
    let parts: Vec<&str> = expr.split('+').map(str::trim).filter(|s| !s.is_empty()).collect();
    let is_bare_ids = !parts.is_empty()
        && parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
    if !is_bare_ids {
        return expr.to_string();
    }
    let yt_spec = youtube_id(url).and_then(|_| youtube_itag_fallback_spec(parts[0]));
    let audio_only = quality == Quality::Audio || (parts.len() == 1 && matches!(yt_spec, Some((None, _, _))));
    let want_mp4 = prefer_mp4_hint || yt_spec.is_some_and(|(_, mp4, _)| mp4);
    let has_langs = audio_langs.iter().any(|l| sanitize_lang_filter(l).is_some());

    if audio_only {
        let mut chain = vec![expr.to_string()];
        if has_langs {
            chain.extend(build_audio_alternatives(audio_langs, want_mp4));
        } else {
            if want_mp4 {
                chain.push("bestaudio[ext=m4a]".into());
            }
            chain.push("bestaudio".into());
        }
        return chain.join("/");
    }
    let cap = height_hint.filter(|&h| h > 0).or_else(|| yt_spec.and_then(|(h, _, _)| h));
    let high_fps = high_fps_hint || yt_spec.is_some_and(|(_, _, hfr)| hfr);
    if let Some(h) = cap {
        if has_langs {
            // Factor video and audio into `(VIDEO)+(AUDIO)` so even 5-10 selected
            // languages stay compact without multiplying every video tier by every
            // audio subset.
            let mut v_tiers: Vec<String> = Vec::with_capacity(5);
            if high_fps {
                if want_mp4 {
                    v_tiers.push(format!("bv[height={h}][fps>30][ext=mp4]"));
                }
                v_tiers.push(format!("bv[height={h}][fps>30]"));
            }
            if want_mp4 {
                v_tiers.push(format!("bv[height={h}][ext=mp4]"));
            }
            v_tiers.push(format!("bv[height={h}]"));
            v_tiers.push(format!("bv[height<={h}]"));
            let v_group = format!("({})", v_tiers.join("/"));
            let a_group = format!("({})", build_audio_alternatives(audio_langs, want_mp4).join("/"));
            format!("{expr}/{v_group}+{a_group}/best[height<={h}]")
        } else {
            let mut chain = vec![expr.to_string()];
            if high_fps {
                if want_mp4 {
                    chain.push(format!("bestvideo[height={h}][fps>30][ext=mp4]+bestaudio[ext=m4a]"));
                }
                chain.push(format!("bestvideo[height={h}][fps>30]+bestaudio"));
            }
            if want_mp4 {
                chain.push(format!("bestvideo[height={h}][ext=mp4]+bestaudio[ext=m4a]"));
            }
            chain.push(format!("bestvideo[height={h}]+bestaudio"));
            chain.push(format!("bestvideo[height<={h}]+bestaudio"));
            chain.push(format!("best[height<={h}]"));
            chain.join("/")
        }
    } else {
        format!("{expr}/{}", quality.format_expr())
    }
}

#[allow(clippy::too_many_arguments)]
async fn extract_json(
    client: &Client,
    ytdlp: &mut PathBuf,
    url: &str,
    format_expr: &str,
    ytdlp_fallback_expr: &str,
    headers: &[(String, String)],
    cookies: &str,
    skip_innertube: bool,
    phase: &phase::Phase,
    cancel: &CancellationToken,
) -> engine::Result<Option<(Extract, Arc<[u8]>)>> {
    // Tier 1: fast native YouTube VisionOS HLS path on direct download or fresh start.
    if !skip_innertube
        && let Some((mut extract, raw)) = try_youtube_innertube_extract(client, url, cookies, Some(phase), cancel).await
        && select_innertube_format_expr(&mut extract, format_expr)
    {
        return Ok(Some((extract, raw)));
    }
    if cancel.is_cancelled() {
        return Ok(None);
    }
    let Some((extract, raw, _)) = run_ytdlp_json(client, ytdlp, url, Some(ytdlp_fallback_expr), headers, cookies, Some(phase), cancel).await? else {
        return Ok(None);
    };
    Ok(Some((extract, raw)))
}

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

const SDM_DEST_LOCK_MAGIC: &[u8] = b"SDM-DEST-LOCK-v1\n";

fn remove_owned_dest_lock(dest: &Path, allow_legacy_empty: bool) {
    let lock = with_suffix(dest, ".sdm-lock");
    let Ok(bytes) = std::fs::read(&lock) else { return };
    if bytes == SDM_DEST_LOCK_MAGIC || (allow_legacy_empty && bytes.is_empty()) {
        let _ = std::fs::remove_file(&lock);
    }
}

/// Pick and atomically reserve a free destination path in `dir` via a `.sdm-lock`
/// marker so two concurrent downloads with the same title never collide.
fn reserve_unique_dest(dir: &Path, title: &str, ext: &str) -> std::io::Result<PathBuf> {
    let raw = engine::sanitize(title);
    let stem = if raw.is_empty() { "video" } else { raw.as_str() };
    let ext = ext.trim().trim_start_matches('.');
    for n in 0u32.. {
        let name = match (n, ext.is_empty()) {
            (0, true) => stem.to_string(),
            (0, false) => format!("{stem}.{ext}"),
            (_, true) => format!("{stem} ({n})"),
            (_, false) => format!("{stem} ({n}).{ext}"),
        };
        let p = dir.join(&name);
        if p.exists() || with_suffix(&p, ".part").exists() || with_suffix(&p, ".part.json").exists() {
            continue;
        }
        match File::create_new(with_suffix(&p, ".sdm-lock")) {
            Ok(mut f) => {
                let _ = std::io::Write::write_all(&mut f, SDM_DEST_LOCK_MAGIC);
                return Ok(p);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    unreachable!("some name is free")
}

fn cookie_header_from_set_cookie(raw: &str) -> String {
    const ATTRS: &[&str] = &[
        "domain", "path", "expires", "max-age", "samesite", "secure", "httponly", "priority", "partitioned",
    ];
    let mut pairs = Vec::new();
    for part in raw.split(';') {
        let item = part.trim();
        if item.is_empty() {
            continue;
        }
        let Some((name, _)) = item.split_once('=') else { continue };
        if ATTRS.iter().any(|a| name.trim().eq_ignore_ascii_case(a)) {
            continue;
        }
        if !name.trim().is_empty() {
            pairs.push(item);
        }
    }
    pairs.join("; ")
}

fn format_headers_with_cookies(
    extra: &[(String, String)],
    fmt_hdrs: Option<&HashMap<String, String>>,
    fmt_cookies: Option<&str>,
    unauthenticated: bool,
) -> engine::HeaderMap {
    let mut pairs: Vec<(String, String)> = fmt_hdrs
        .into_iter()
        .flat_map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())))
        .collect();
    // Streams produced by unauthenticated API clients (such as YouTube Innertube
    // VisionOS / iOS Producer) must never inherit desktop browser session cookies
    // or browser Referer/Origin headers.
    let strip_browser_auth = unauthenticated && fmt_cookies.is_none_or(|s| s.trim().is_empty());
    // Preserve `Cookie` and `User-Agent` for native Rust HTTP requests (only CLI
    // `--add-header` flags need `filtered_cli_headers`, because yt-dlp takes them separately).
    for (k, v) in extra {
        if strip_browser_auth
            && (k.eq_ignore_ascii_case("cookie") || k.eq_ignore_ascii_case("referer") || k.eq_ignore_ascii_case("origin"))
        {
            continue;
        }
        if !pairs.iter().any(|(ek, _)| ek.eq_ignore_ascii_case(k)) {
            pairs.push((k.clone(), v.clone()));
        }
    }
    // Extractors like TikTok return required auth cookies (e.g. `tt_chain_token`) in a
    // separate `cookies` field on each format object rather than inside `http_headers`.
    if let Some(raw) = fmt_cookies.filter(|s| !s.trim().is_empty())
        && !pairs.iter().any(|(ek, _)| ek.eq_ignore_ascii_case("cookie"))
    {
        let cookie = cookie_header_from_set_cookie(raw);
        if !cookie.is_empty() {
            pairs.push(("Cookie".into(), cookie));
        }
    }
    engine::header_map(pairs)
}

fn format_headers(extra: &[(String, String)], fmt_hdrs: Option<&HashMap<String, String>>) -> engine::HeaderMap {
    format_headers_with_cookies(extra, fmt_hdrs, None, false)
}

/// Remove only the exact temporary track path(s) (both completed and partial)
/// created by SDM for a previous attempt without scanning the directory by
/// filename prefix.
///
/// Checks exclusive ownership first: any track actively locked via `.part.lock`
/// is left completely untouched (preserving `.part`, `.part.json`, `.part.lock`,
/// `.hls.*`, and the track file itself).
fn discard_exact_track_files(paths: &mut Vec<PathBuf>) -> usize {
    let mut removed = 0usize;
    for tp in paths.drain(..) {
        if engine::discard_with(&tp, || {
            let _ = std::fs::remove_file(&tp);
            for suffix in [".hls.json", ".hls.json.tmp", ".hls.pending", ".hls.pending.tmp"] {
                let _ = std::fs::remove_file(with_suffix(&tp, suffix));
            }
        }) {
            removed += 1;
        }
    }
    removed
}

/// Validate that `track_path` is a genuine temporary track file inside `dest`'s
/// directory (never `dest` itself, never path traversal, always starting with
/// `{dest_name}.sdm-`) and return its single-segment filename.
pub fn owned_temp_track_name(dest: &Path, track_path: &Path) -> Option<String> {
    if track_path == dest {
        return None;
    }
    let parent = dest.parent()?;
    if track_path.parent() != Some(parent) {
        return None;
    }
    let dest_name = dest.file_name()?.to_str()?;
    let track_name = track_path.file_name()?.to_str()?;
    validate_temp_track_filename(dest_name, track_name).then(|| track_name.to_string())
}

fn validate_temp_track_filename(dest_name: &str, candidate: &str) -> bool {
    if candidate.is_empty()
        || candidate == dest_name
        || candidate.contains('/')
        || candidate.contains('\\')
        || candidate.contains('\0')
    {
        return false;
    }
    let mut comps = Path::new(candidate).components();
    if !matches!((comps.next(), comps.next()), (Some(std::path::Component::Normal(_)), None)) {
        return false;
    }
    let Some(rest) = candidate.strip_prefix(dest_name).and_then(|s| s.strip_prefix(".sdm-")) else {
        return false;
    };
    rest.starts_with("v.") || rest.starts_with("a.") || rest.starts_with("v-") || rest.starts_with("a-")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct LegacyPartMeta {
    url: String,
    #[serde(default)]
    total: Option<u64>,
    #[serde(default)]
    etag: Option<String>,
    #[serde(default)]
    last_modified: Option<String>,
    #[serde(default)]
    segments: Option<Vec<[u64; 2]>>,
}

fn parse_legacy_track_tag_and_fid<'a>(dest_name: &str, track_name: &'a str) -> Option<(&'a str, Option<&'a str>)> {
    let rest = track_name.strip_prefix(dest_name)?.strip_prefix(".sdm-")?;
    let (tag, after_sep) = if let Some(s) = rest.strip_prefix("v.") {
        ("v", s)
    } else if let Some(s) = rest.strip_prefix("a.") {
        ("a", s)
    } else if let Some(s) = rest.strip_prefix("v-") {
        ("v", s)
    } else if let Some(s) = rest.strip_prefix("a-") {
        ("a", s)
    } else {
        return None;
    };
    if after_sep.is_empty() {
        return None;
    }
    let fid = after_sep
        .rsplit_once('.')
        .and_then(|(f, ext)| (!f.is_empty() && !ext.is_empty()).then_some(f));
    Some((tag, fid))
}

fn sdm_resume_key_matches(
    key: &str,
    expected_tag: &str,
    expected_fid: Option<&str>,
    expected_vid: Option<&str>,
) -> bool {
    let Some(rest) = key.strip_prefix("ytdlp:") else {
        return false;
    };
    // Exact SDM track resume key format: `ytdlp:{vid}:{fid}:{tag}` or `ytdlp:{vid}:{fid}:{tag}:{dup_idx}`.
    let parts: Vec<&str> = rest.split(':').collect();
    let (vid, fid, tag, dup_idx) = match parts.as_slice() {
        [vid, fid, tag] => (*vid, *fid, *tag, None),
        [vid, fid, tag, idx] if !idx.is_empty() && idx.chars().all(|c| c.is_ascii_digit()) => {
            (*vid, *fid, *tag, Some(*idx))
        }
        _ => return false,
    };
    if vid.is_empty() || fid.is_empty() || tag != expected_tag {
        return false;
    }
    if let Some(exp_vid) = expected_vid
        && vid != exp_vid
    {
        return false;
    }
    if let Some(exp_fid) = expected_fid {
        let san_fid = engine::sanitize(fid);
        let fid_matches = match dup_idx {
            Some(idx) => exp_fid == format!("{san_fid}-{idx}") || exp_fid == san_fid,
            None => exp_fid == san_fid,
        };
        if !fid_matches {
            return false;
        }
    }
    true
}

/// True if a legacy temp track (from an older SDM build before `Saved.temp_tracks`)
/// is unlocked AND has corroborating SDM-owned resume metadata whose `ytdlp:` resume
/// key matches this track's tag, format ID, and download identity.
///
/// Generic `.part.json` `url` strings and `.part.lock` files alone are never accepted;
/// ambiguous files are always preserved.
fn has_corroborating_sdm_metadata(
    track_path: &Path,
    dest_name: &str,
    track_name: &str,
    source_url: Option<&str>,
) -> bool {
    if engine::is_locked(track_path) {
        return false;
    }
    let Some((tag, expected_fid)) = parse_legacy_track_tag_and_fid(dest_name, track_name) else {
        return false;
    };
    let expected_vid = source_url.and_then(youtube_id);
    if let Ok(bytes) = std::fs::read(with_suffix(track_path, ".hls.json"))
        && let Ok(st) = serde_json::from_slice::<HlsState>(&bytes)
        && sdm_resume_key_matches(&st.key, tag, expected_fid, expected_vid.as_deref())
    {
        return true;
    }
    if let Ok(bytes) = std::fs::read(with_suffix(track_path, ".part.json"))
        && let Ok(meta) = serde_json::from_slice::<LegacyPartMeta>(&bytes)
        && sdm_resume_key_matches(&meta.url, tag, expected_fid, expected_vid.as_deref())
    {
        return true;
    }
    false
}

/// True if existing recovery metadata (`.hls.json` or `.part.json`) on `track_path`
/// contradicts the expected track identity (`dest_name`, `track_name`, `source_url`).
///
/// Used even for explicitly recorded `owned_track_names` so a stale ownership record
/// can never delete another paused download's partial files.
fn track_metadata_contradicts(
    track_path: &Path,
    dest_name: &str,
    track_name: &str,
    source_url: Option<&str>,
) -> bool {
    let expected_vid = source_url.and_then(youtube_id);
    let parsed_name = parse_legacy_track_tag_and_fid(dest_name, track_name);

    let hls_path = with_suffix(track_path, ".hls.json");
    if hls_path.exists() {
        let Ok(bytes) = std::fs::read(&hls_path) else {
            return true;
        };
        if let Ok(st) = serde_json::from_slice::<HlsState>(&bytes) {
            if st.key.starts_with("ytdlp:") {
                let Some((tag, expected_fid)) = parsed_name else {
                    return true;
                };
                if !sdm_resume_key_matches(&st.key, tag, expected_fid, expected_vid.as_deref()) {
                    return true;
                }
            } else if expected_vid.is_some()
                || source_url.is_some_and(|u| st.key != u && !engine::same_signed_resource(&st.key, u))
            {
                return true;
            }
        } else if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && (v.get("key").is_some() || v.get("url").is_some())
        {
            return true;
        }
    }

    let part_json_path = with_suffix(track_path, ".part.json");
    if part_json_path.exists() {
        let Ok(bytes) = std::fs::read(&part_json_path) else {
            return true;
        };
        if let Ok(meta) = serde_json::from_slice::<LegacyPartMeta>(&bytes) {
            if meta.url.starts_with("ytdlp:") {
                let Some((tag, expected_fid)) = parsed_name else {
                    return true;
                };
                if !sdm_resume_key_matches(&meta.url, tag, expected_fid, expected_vid.as_deref()) {
                    return true;
                }
            } else if expected_vid.is_some()
                || source_url.is_some_and(|u| meta.url != u && !engine::same_signed_resource(&meta.url, u))
            {
                return true;
            }
        } else if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && v.get("url").is_some()
        {
            return true;
        }
    }

    false
}

/// True if destination-level recovery metadata (`dest.hls.json` or `dest.part.json`)
/// contradicts `source_url` (e.g. a reused destination path reclaimed by another download).
pub fn dest_metadata_contradicts(dest: &Path, source_url: Option<&str>) -> bool {
    let expected_vid = source_url.and_then(youtube_id);

    let hls_path = with_suffix(dest, ".hls.json");
    if hls_path.exists() {
        let Ok(bytes) = std::fs::read(&hls_path) else {
            return true;
        };
        if let Ok(st) = serde_json::from_slice::<HlsState>(&bytes) {
            if st.key.starts_with("ytdlp:") {
                if let Some(ref v) = expected_vid
                    && !st.key.starts_with(&format!("ytdlp:{v}:"))
                {
                    return true;
                }
            } else if expected_vid.is_some()
                || source_url.is_some_and(|u| st.key != u && !engine::same_signed_resource(&st.key, u))
            {
                return true;
            }
        } else if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && (v.get("key").is_some() || v.get("url").is_some())
        {
            return true;
        }
    }

    let part_json_path = with_suffix(dest, ".part.json");
    if part_json_path.exists() {
        let Ok(bytes) = std::fs::read(&part_json_path) else {
            return true;
        };
        if let Ok(meta) = serde_json::from_slice::<LegacyPartMeta>(&bytes) {
            if meta.url.starts_with("ytdlp:") {
                if let Some(ref v) = expected_vid
                    && !meta.url.starts_with(&format!("ytdlp:{v}:"))
                {
                    return true;
                }
            } else if expected_vid.is_some()
                || source_url.is_some_and(|u| meta.url != u && !engine::same_signed_resource(&meta.url, u))
            {
                return true;
            }
        } else if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && v.get("url").is_some()
        {
            return true;
        }
    }

    false
}

/// True if any sibling temporary track for `dest` is currently actively locked or
/// carries recovery metadata belonging to a different download, meaning `dest`'s
/// reservation (`.sdm-lock`) and destination-level sidecars must be preserved.
fn dest_has_foreign_or_active_track(dest: &Path, source_url: Option<&str>) -> bool {
    let (Some(parent), Some(dest_name)) = (dest.parent(), dest.file_name().and_then(|s| s.to_str())) else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(parent) else { return false };
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let s = fname.to_string_lossy();
        let mut base = s.as_ref();
        for suf in [
            ".hls.json.tmp",
            ".hls.pending.tmp",
            ".hls.json",
            ".hls.pending",
            ".part.json",
            ".part.lock",
            ".part",
        ] {
            if let Some(stripped) = base.strip_suffix(suf) {
                base = stripped;
                break;
            }
        }
        if validate_temp_track_filename(dest_name, base) {
            let candidate = parent.join(base);
            if candidate != dest && seen.insert(candidate.clone()) {
                if engine::is_locked(&candidate)
                    || track_metadata_contradicts(&candidate, dest_name, base, source_url)
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Distinguishes legacy download records (no recorded `temp_tracks`) from records
/// with an explicitly stored track list (even if every stored entry was invalid and
/// filtered out, so invalid lists never silently fall back to legacy directory scans).
#[derive(Clone, Copy, Debug)]
pub enum TrackOwnership<'a> {
    Legacy,
    Explicit(&'a [String]),
}

/// Remove only the exact unfinished leftovers owned by `dest` and `ownership`.
pub fn cleanup_with_ownership(dest: &Path, ownership: TrackOwnership<'_>, source_url: Option<&str>) {
    let (owned_track_names, allow_legacy_scan): (&[String], bool) = match ownership {
        TrackOwnership::Legacy => (&[], true),
        TrackOwnership::Explicit(names) => (names, false),
    };
    cleanup_owned_inner(dest, owned_track_names, allow_legacy_scan, source_url);
}

/// Remove only the exact unfinished leftovers owned by `dest` and `owned_track_names`.
///
/// - Checks exclusive `.part.lock` ownership BEFORE removing any file; actively locked
///   tracks or destinations (HTTP or native HLS) are preserved untouched.
/// - Checks recovery metadata (`.hls.json` / `.part.json`) for contradictions even when
///   a filename appears in `owned_track_names` or at `dest` itself, preserving files that
///   belong to another download.
/// - `owned_track_names` must be single-segment filenames inside `dest`'s directory
///   matching `{dest_name}.sdm-(v|a)[.-]*`; traversal, absolute paths, unexpected
///   filenames, and `dest` itself are strictly rejected.
/// - Legacy directory scanning runs only when `owned_track_names` is empty and requires
///   corroborating SDM resume keys matching the track tag/format ID (and `source_url`
///   video ID when known); unrelated or ambiguous files are always preserved.
/// - Destination reservation (`.sdm-lock`) and destination-level sidecars are preserved
///   whenever `dest` or any sibling track is active or belongs to another download.
pub fn cleanup_owned_for_url(dest: &Path, owned_track_names: &[String], source_url: Option<&str>) {
    cleanup_owned_inner(dest, owned_track_names, owned_track_names.is_empty(), source_url);
}

fn cleanup_owned_inner(
    dest: &Path,
    owned_track_names: &[String],
    allow_legacy_scan: bool,
    source_url: Option<&str>,
) {
    let dest_is_locked = engine::is_locked(dest);
    let mux_path = dest
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty())
        .map(|ext| with_suffix(dest, &format!(".sdm-mux.{ext}")));
    let mut dest_corroborated = false;
    if !dest_is_locked && !dest_metadata_contradicts(dest, source_url) {
        let expected_vid = source_url.and_then(youtube_id);
        if let Ok(bytes) = std::fs::read(with_suffix(dest, ".hls.json"))
            && let Ok(st) = serde_json::from_slice::<HlsState>(&bytes)
            && expected_vid
                .as_deref()
                .is_none_or(|v| st.key.starts_with(&format!("ytdlp:{v}:")))
        {
            dest_corroborated = true;
        } else if let Ok(bytes) = std::fs::read(with_suffix(dest, ".part.json"))
            && let Ok(meta) = serde_json::from_slice::<LegacyPartMeta>(&bytes)
            && (match expected_vid.as_deref() {
                Some(v) => meta.url.starts_with(&format!("ytdlp:{v}:")),
                None => meta.url.starts_with("ytdlp:"),
            } || source_url.is_some_and(|u| meta.url == u || engine::same_signed_resource(&meta.url, u)))
        {
            dest_corroborated = true;
        } else if mux_path.as_ref().is_some_and(|p| p.exists()) {
            dest_corroborated = true;
        }
    }

    let mut validated: Vec<(PathBuf, String)> = Vec::new();
    let dest_name_opt = dest.file_name().and_then(|s| s.to_str());
    if let (Some(parent), Some(dest_name)) = (dest.parent(), dest_name_opt) {
        for raw in owned_track_names {
            if validate_temp_track_filename(dest_name, raw) {
                let p = parent.join(raw);
                if p != dest && p.parent() == Some(parent) && !validated.iter().any(|(ep, _)| ep == &p) {
                    validated.push((p, raw.clone()));
                }
            }
        }
        if allow_legacy_scan
            && let Ok(entries) = std::fs::read_dir(parent)
        {
            let mut legacy_seen: HashSet<PathBuf> = HashSet::new();
            for entry in entries.flatten() {
                let fname = entry.file_name();
                let s = fname.to_string_lossy();
                let mut base = s.as_ref();
                for suf in [
                    ".hls.json.tmp",
                    ".hls.pending.tmp",
                    ".hls.json",
                    ".hls.pending",
                    ".part.json",
                    ".part.lock",
                    ".part",
                ] {
                    if let Some(stripped) = base.strip_suffix(suf) {
                        base = stripped;
                        break;
                    }
                }
                if validate_temp_track_filename(dest_name, base) {
                    let candidate = parent.join(base);
                    if candidate != dest
                        && legacy_seen.insert(candidate.clone())
                        && has_corroborating_sdm_metadata(&candidate, dest_name, base, source_url)
                    {
                        validated.push((candidate, base.to_string()));
                    }
                }
            }
        }
    }

    let mut removed_tracks = 0usize;
    let mut skipped_protected_track = false;
    if let Some(dest_name) = dest_name_opt {
        for (tp, track_name) in validated {
            let discarded = engine::discard_if(
                &tp,
                || !track_metadata_contradicts(&tp, dest_name, &track_name, source_url),
                || {
                    let _ = std::fs::remove_file(&tp);
                    for suffix in [".hls.json", ".hls.json.tmp", ".hls.pending", ".hls.pending.tmp"] {
                        let _ = std::fs::remove_file(with_suffix(&tp, suffix));
                    }
                },
            );
            if discarded {
                removed_tracks += 1;
            } else {
                skipped_protected_track = true;
            }
        }
    }

    if !dest_is_locked && !skipped_protected_track {
        engine::discard_if(
            dest,
            || !dest_metadata_contradicts(dest, source_url) && !dest_has_foreign_or_active_track(dest, source_url),
            || {
                remove_owned_dest_lock(dest, dest_corroborated || removed_tracks > 0);
                for suffix in [".hls.json", ".hls.json.tmp", ".hls.pending", ".hls.pending.tmp"] {
                    let _ = std::fs::remove_file(with_suffix(dest, suffix));
                }
                if let Some(ref mux) = mux_path {
                    let _ = std::fs::remove_file(mux);
                }
            },
        );
    }
}

/// Remove only the exact unfinished leftovers owned by `dest` and `owned_track_names`.
pub fn cleanup_owned(dest: &Path, owned_track_names: &[String]) {
    cleanup_owned_for_url(dest, owned_track_names, None);
}

/// Remove only the exact unfinished leftovers directly associated with `dest`
/// (and legacy tracks only if corroborated by SDM metadata).
pub fn cleanup(dest: &Path) {
    cleanup_owned_for_url(dest, &[], None);
}

fn escape_ffmeta(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' | '=' | ';' | '#' => {
                out.push('\\');
                out.push(ch);
            }
            '\n' => out.push_str("\\\n"),
            '\r' => {}
            _ => out.push(ch),
        }
    }
    out
}

fn format_ffmetadata(chapters: &[(f64, f64, String)], meta: Option<&(String, Option<String>)>) -> String {
    let mut out = String::from(";FFMETADATA1\n");
    if let Some((title, artist)) = meta {
        if !title.trim().is_empty() {
            out.push_str("title=");
            out.push_str(&escape_ffmeta(title.trim()));
            out.push('\n');
        }
        if let Some(a) = artist.as_deref().filter(|s| !s.trim().is_empty()) {
            out.push_str("artist=");
            out.push_str(&escape_ffmeta(a.trim()));
            out.push('\n');
        }
    }
    for (start, end, title) in chapters {
        let s_ms = (*start * 1000.0).max(0.0).round() as u64;
        let e_ms = (*end * 1000.0).max(s_ms as f64 + 100.0).round() as u64;
        out.push_str("[CHAPTER]\nTIMEBASE=1/1000\nSTART=");
        out.push_str(&s_ms.to_string());
        out.push_str("\nEND=");
        out.push_str(&e_ms.to_string());
        out.push_str("\ntitle=");
        out.push_str(&escape_ffmeta(title));
        out.push('\n');
    }
    out
}

fn normalize_subtitle_lang(raw: &str) -> String {
    let base = raw.trim().split(['-', '_']).next().unwrap_or("").to_ascii_lowercase();
    let mapped = match base.as_str() {
        "ar" => "ara",
        "bg" => "bul",
        "bn" => "ben",
        "ca" => "cat",
        "cs" | "cz" => "ces",
        "da" => "dan",
        "de" => "deu",
        "el" => "ell",
        "en" => "eng",
        "es" => "spa",
        "et" => "est",
        "fa" => "fas",
        "fi" => "fin",
        "fil" => "fil",
        "fr" => "fra",
        "gl" => "glg",
        "gu" => "guj",
        "he" | "iw" => "heb",
        "hi" => "hin",
        "hr" => "hrv",
        "hu" => "hun",
        "id" | "in" => "ind",
        "is" => "isl",
        "it" => "ita",
        "ja" => "jpn",
        "kn" => "kan",
        "ko" => "kor",
        "lt" => "lit",
        "lv" => "lav",
        "mk" => "mkd",
        "ml" => "mal",
        "mr" => "mar",
        "ms" => "msa",
        "nb" | "nn" | "no" => "nor",
        "ne" => "nep",
        "nl" => "nld",
        "pa" => "pan",
        "pl" => "pol",
        "pt" => "por",
        "ro" => "ron",
        "ru" => "rus",
        "sk" => "slk",
        "sl" => "slv",
        "sq" => "sqi",
        "sr" => "srp",
        "sv" => "swe",
        "sw" => "swa",
        "ta" => "tam",
        "te" => "tel",
        "th" => "tha",
        "tl" => "tgl",
        "tr" => "tur",
        "uk" => "ukr",
        "ur" => "urd",
        "vi" => "vie",
        "zh" => "zho",
        _ => "",
    };
    if !mapped.is_empty() {
        mapped.to_string()
    } else if base.len() == 3 && base.bytes().all(|b| b.is_ascii_lowercase()) {
        base
    } else {
        "und".to_string()
    }
}

fn looks_like_mpeg_ts(path: &Path) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    let mut buf = [0u8; 377];
    let n = std::io::Read::read(&mut f, &mut buf).unwrap_or(0);
    n >= 1 && buf[0] == 0x47 && (n < 189 || buf[188] == 0x47)
}

fn container_supports_attached_pic(ext: &str) -> bool {
    matches!(ext, "mp4" | "m4a" | "mov" | "mp3" | "mkv" | "mka")
}

#[derive(Clone, Copy)]
enum MuxInputs<'a> {
    Multi { video: &'a Path, audios: &'a [(PathBuf, String, String)] },
    One { media: &'a Path },
}

async fn mux_and_embed(
    ffmpeg: &Path,
    inputs: MuxInputs<'_>,
    dest: &Path,
    ext: &str,
    sub_files: &[(String, String, Vec<u8>)],
    thumb: Option<(&[u8], &'static str)>,
    chapters: &[(f64, f64, String)],
    metadata: Option<&(String, Option<String>)>,
    has_video: bool,
    faststart: bool,
    cancel: &CancellationToken,
) -> engine::Result<Option<PathBuf>> {
    let mux_tmp = with_suffix(dest, &format!(".sdm-mux.{ext}"));
    let mut guards = Vec::new();
    let mut cmd = Command::new(ffmpeg);
    set_process_group(&mut cmd);
    cmd.args(["-y", "-v", "error"]);

    let mut next_input = match inputs {
        MuxInputs::Multi { video, audios } => {
            cmd.arg("-i").arg(video);
            for (ap, _, _) in audios {
                cmd.arg("-i").arg(ap);
            }
            1 + audios.len()
        }
        MuxInputs::One { media } => {
            cmd.arg("-i").arg(media);
            1
        }
    };

    let mut thumb_input_idx = None;
    let mut thumb_attach_path = None;
    if let Some((t_bytes, mime)) = thumb.filter(|_| container_supports_attached_pic(ext)) {
        let t_ext = if mime == "image/png" { "png" } else { "jpg" };
        let t_path = with_suffix(dest, &format!(".sdm-thumb.{t_ext}"));
        if std::fs::write(&t_path, t_bytes).is_ok() {
            guards.push(TempFileGuard(t_path.clone()));
            if ext == "mkv" || ext == "mka" {
                thumb_attach_path = Some((t_path, mime));
            } else {
                cmd.arg("-i").arg(&t_path);
                thumb_input_idx = Some(next_input);
                next_input += 1;
            }
        }
    }

    let mut sub_inputs = Vec::new();
    for (idx, (lang, s_ext, bytes)) in sub_files.iter().enumerate() {
        let s_path = with_suffix(dest, &format!(".sdm-sub{idx}.{s_ext}"));
        if std::fs::write(&s_path, bytes).is_ok() {
            guards.push(TempFileGuard(s_path.clone()));
            cmd.arg("-i").arg(&s_path);
            sub_inputs.push((next_input, lang.clone()));
            next_input += 1;
        }
    }

    let mut meta_input_idx = None;
    if !chapters.is_empty() || metadata.is_some() {
        let m_path = with_suffix(dest, ".sdm-ffmeta.txt");
        if std::fs::write(&m_path, format_ffmetadata(chapters, metadata)).is_ok() {
            guards.push(TempFileGuard(m_path.clone()));
            cmd.args(["-f", "ffmetadata", "-i"]).arg(&m_path);
            meta_input_idx = Some(next_input);
        }
    }

    match inputs {
        MuxInputs::Multi { audios, .. } => {
            cmd.args(["-map", "0:v:0"]);
            for (a_idx, (_, lang, name)) in audios.iter().enumerate() {
                cmd.args(["-map", &format!("{}:a:0", a_idx + 1)]);
                if !lang.is_empty() && !lang.eq_ignore_ascii_case("und") {
                    let iso_lang = normalize_subtitle_lang(lang);
                    cmd.args([&format!("-metadata:s:a:{a_idx}"), &format!("language={iso_lang}")]);
                }
                if !name.is_empty() && audios.len() >= 2 {
                    cmd.args([&format!("-metadata:s:a:{a_idx}"), &format!("title={name}")]);
                }
                if audios.len() >= 2 {
                    cmd.arg(format!("-disposition:a:{a_idx}")).arg(if a_idx == 0 { "default" } else { "0" });
                }
            }
        }
        MuxInputs::One { .. } => {
            cmd.args(["-map", "0:v?", "-map", "0:a?"]);
        }
    }
    if let Some(ti) = thumb_input_idx {
        cmd.args(["-map", &format!("{ti}:0")]);
        let disp_idx = usize::from(has_video);
        cmd.args([&format!("-disposition:v:{disp_idx}"), "attached_pic"]);
    }
    for (out_s, (si, lang)) in sub_inputs.iter().enumerate() {
        let iso_lang = normalize_subtitle_lang(lang);
        cmd.args(["-map", &format!("{si}:0")]);
        cmd.args([&format!("-metadata:s:s:{out_s}"), &format!("language={iso_lang}")]);
    }
    if let Some(mi) = meta_input_idx {
        let mi_s = mi.to_string();
        cmd.args(["-map_metadata", &mi_s, "-map_chapters", &mi_s]);
    }
    if let Some((ref t_path, mime)) = thumb_attach_path {
        cmd.arg("-attach").arg(t_path);
        cmd.args(["-metadata:s:t", &format!("mimetype={mime}")]);
    }

    cmd.args(["-c:v", "copy", "-c:a", "copy"]);
    if faststart && matches!(ext, "mp4" | "m4a" | "mov") {
        cmd.args(["-movflags", "+faststart"]);
    }
    if !sub_inputs.is_empty() {
        let s_codec = if matches!(ext, "mp4" | "m4a" | "mov") {
            "mov_text"
        } else if ext == "webm" {
            "webvtt"
        } else {
            "copy"
        };
        cmd.args(["-c:s", s_codec]);
    }
    cmd.arg(&mux_tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    set_process_group(&mut cmd);

    let child = cmd.spawn().map_err(|e| Error::External(format!("failed to run ffmpeg: {e}")))?;
    let mut group_guard = ProcessGroupGuard(child.id());
    let out = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            drop(group_guard);
            let _ = std::fs::remove_file(&mux_tmp);
            return Ok(None);
        }
        res = child.wait_with_output() => {
            group_guard.0 = None;
            res.map_err(|e| Error::External(format!("ffmpeg failed: {e}")))?
        }
    };
    if !out.status.success() {
        let _ = std::fs::remove_file(&mux_tmp);
        let msg = String::from_utf8_lossy(&out.stderr);
        let line = msg.lines().next().unwrap_or("ffmpeg merge failed").trim();
        return Err(Error::External(if line.is_empty() { "ffmpeg merge failed".into() } else { line.into() }));
    }
    std::fs::rename(&mux_tmp, dest)?;
    remove_owned_dest_lock(dest, true);
    match inputs {
        MuxInputs::Multi { video, audios } => {
            let _ = std::fs::remove_file(video);
            for (ap, _, _) in audios {
                let _ = std::fs::remove_file(ap);
            }
        }
        MuxInputs::One { media } if media != dest => {
            let _ = std::fs::remove_file(media);
        }
        MuxInputs::One { .. } => {}
    }
    Ok(Some(dest.to_path_buf()))
}

struct HlsSegment {
    url: String,
    secs: f64,
}

struct HlsManifest {
    init_map: Option<String>,
    segments: Vec<HlsSegment>,
    total_secs: f64,
}

struct HlsProbeSegment {
    url: String,
    secs: f64,
    byte_len: Option<u64>,
}

struct HlsProbeManifest {
    init_map: Option<(String, Option<u64>)>,
    segments: Vec<HlsProbeSegment>,
    total_secs: f64,
}

enum HlsProbeParsed {
    Media(HlsProbeManifest),
    Master { best_url: String, bandwidth_bps: Option<u64> },
}

fn parse_attr_value<'a>(attrs: &'a str, key: &str) -> Option<&'a str> {
    let mut i = 0;
    while i < attrs.len() {
        let rest = attrs[i..].trim_start_matches([' ', '\t', ',']);
        i = attrs.len() - rest.len();
        if let Some(after) = rest.strip_prefix(key).and_then(|s| s.strip_prefix('=')) {
            let trimmed = after.trim_start();
            return match trimmed.chars().next() {
                Some(q @ ('"' | '\'')) => trimmed[1..].split(q).next(),
                _ => trimmed.split(',').next().map(str::trim),
            };
        }
        if let Some(comma) = rest.find(',') {
            i += comma + 1;
        } else {
            break;
        }
    }
    None
}

fn parse_extinf_secs(rest: &str) -> f64 {
    rest.split(',')
        .next()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(0.0)
}

fn parse_byterange_len(raw: &str) -> Option<u64> {
    raw.split('@').next()?.trim().parse::<u64>().ok().filter(|&n| n > 0)
}

fn parse_hls_map(rest: &str, base: &engine::Url) -> Option<(String, Option<u64>)> {
    let raw = parse_attr_value(rest, "URI")?;
    let uri = base.join(raw).ok()?.to_string();
    let byte_len = parse_attr_value(rest, "BYTERANGE").and_then(parse_byterange_len);
    Some((uri, byte_len))
}

/// Parse an unencrypted VOD M3U8 playlist. Returns `None` for master playlists,
/// live streams without `#EXT-X-ENDLIST`, encrypted keys, or byte-range segments.
fn parse_hls_manifest(base_url: &str, text: &str) -> Option<HlsManifest> {
    let base = engine::Url::parse(base_url).ok()?;
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    if !lines.next().is_some_and(|l| l.starts_with("#EXTM3U")) {
        return None;
    }
    let mut init_map = None;
    let mut segments = Vec::new();
    let mut has_endlist = false;
    let mut next_secs = 0.0f64;
    let mut total_secs = 0.0f64;
    for line in lines {
        if line.starts_with("#EXT-X-KEY")
            || line.starts_with("#EXT-X-SESSION-KEY")
            || line.starts_with("#EXT-X-STREAM-INF")
            || line.starts_with("#EXT-X-BYTERANGE")
            || line.starts_with("#EXT-X-DISCONTINUITY")
        {
            return None;
        }
        if line.starts_with("#EXT-X-ENDLIST") {
            has_endlist = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            next_secs = parse_extinf_secs(rest);
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            if init_map.is_none() {
                init_map = parse_hls_map(rest, &base).map(|(u, _)| u);
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        total_secs += next_secs;
        segments.push(HlsSegment { url: base.join(line).ok()?.to_string(), secs: std::mem::take(&mut next_secs) });
    }
    (has_endlist && !segments.is_empty()).then_some(HlsManifest { init_map, segments, total_secs })
}

/// Parse any VOD media playlist or master playlist for byte-size probing (supports
/// AES-128 `#EXT-X-KEY`, `#EXT-X-DISCONTINUITY`, `#EXT-X-BYTERANGE`, and master hops).
fn parse_hls_probe_playlist(base_url: &str, text: &str) -> Option<HlsProbeParsed> {
    let base = engine::Url::parse(base_url).ok()?;
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    if !lines.next().is_some_and(|l| l.starts_with("#EXTM3U")) {
        return None;
    }
    let mut init_map = None;
    let mut segments = Vec::new();
    let mut has_endlist = false;
    let mut is_vod = false;
    let mut next_secs = 0.0f64;
    let mut next_byte_len = None;
    let mut total_secs = 0.0f64;
    let mut pending_variant_bw: Option<Option<u64>> = None;
    let mut best_variant: Option<(u64, String, Option<u64>)> = None;

    for line in lines {
        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let bw = parse_attr_value(rest, "BANDWIDTH")
                .or_else(|| parse_attr_value(rest, "AVERAGE-BANDWIDTH"))
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|&b| b > 0);
            pending_variant_bw = Some(bw);
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-PLAYLIST-TYPE:") {
            is_vod = rest.trim().eq_ignore_ascii_case("VOD");
            continue;
        }
        if line.starts_with("#EXT-X-ENDLIST") {
            has_endlist = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            next_byte_len = parse_byterange_len(rest);
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            next_secs = parse_extinf_secs(rest);
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            if init_map.is_none() {
                init_map = parse_hls_map(rest, &base);
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if let Some(bw_opt) = pending_variant_bw.take() {
            if let Ok(u) = base.join(line) {
                let score = bw_opt.unwrap_or(0);
                if best_variant.as_ref().is_none_or(|(best_s, _, _)| score >= *best_s) {
                    best_variant = Some((score, u.to_string(), bw_opt));
                }
            }
            continue;
        }
        total_secs += next_secs;
        segments.push(HlsProbeSegment {
            url: base.join(line).ok()?.to_string(),
            secs: std::mem::take(&mut next_secs),
            byte_len: next_byte_len.take(),
        });
    }

    if let Some((_, best_url, bandwidth_bps)) = best_variant {
        return Some(HlsProbeParsed::Master { best_url, bandwidth_bps });
    }
    ((has_endlist || is_vod) && !segments.is_empty()).then_some(HlsProbeParsed::Media(HlsProbeManifest {
        init_map,
        segments,
        total_secs,
    }))
}

/// YouTube HLS segment URLs carry the source stream's byte length (`clen`).
fn youtube_clen(url: &str) -> Option<u64> {
    if !engine::Url::parse(url).ok()?.host_str()?.ends_with(".googlevideo.com") {
        return None;
    }
    // `sgovp` holds the video source's parameters; `sgoap` holds the audio's.
    let params = url
        .split_once("/sgovp/")
        .or_else(|| url.split_once("/sgoap/"))
        .map_or(url, |(_, rest)| rest);
    let b = params.as_bytes();
    let mut i = 0;
    while i + 5 <= b.len() {
        if &b[i..i + 4] == b"clen" {
            let after = if b[i + 4] == b'=' {
                Some(i + 5)
            } else if i + 7 <= b.len() && b[i + 4..i + 7].eq_ignore_ascii_case(b"%3d") {
                Some(i + 7)
            } else {
                None
            };
            if let Some(start) = after {
                let mut end = start;
                while end < b.len() && b[end].is_ascii_digit() {
                    end += 1;
                }
                if end > start
                    && let Ok(n) = params[start..end].parse::<u64>()
                    && n > 0
                {
                    return Some(n);
                }
            }
        }
        i += 1;
    }
    None
}

async fn fetch_hls_segment(
    client: Client,
    idx: usize,
    url: String,
    mut partial: Vec<u8>,
    headers: engine::HeaderMap,
    limiter: Arc<RateLimiter>,
    stats: Arc<Stats>,
    track_in_flight: bool,
    cancel: CancellationToken,
) -> std::result::Result<(usize, Vec<u8>, bool), Error> {
    let mut attempts = 0u32;
    let mut range_hops = 0u32;
    let mut trickles = 0u32;
    let mut known_total: Option<u64> = None;
    let drop_partial_on_err = |partial: &mut Vec<u8>| {
        if !partial.is_empty() {
            if track_in_flight {
                stats.sub_downloaded(partial.len() as u64);
            }
            partial.clear();
        }
    };
    loop {
        if cancel.is_cancelled() {
            return Ok((idx, partial, false));
        }
        attempts += 1;
        let tail = stats.connections() <= 4;
        let header_wait = Duration::from_secs(if tail { 4 } else { 10 });
        let chunk_wait = Duration::from_secs(if tail { 3 } else { 8 });
        let check_trickle = trickles < 2
            && stats.received() >= 512 * 1024
            && (limiter.rate() == 0 || limiter.rate() >= 256 * 1024);

        let mut req = client.get(&url).headers(headers.clone());
        let mut base_len = partial.len() as u64;
        if base_len > 0 {
            req = req.header("Range", format!("bytes={base_len}-"));
        }

        let resp = match tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok((idx, partial, false)),
            r = tokio::time::timeout(header_wait, req.send()) => r,
        } {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                if attempts >= 5 {
                    drop_partial_on_err(&mut partial);
                    return Err(Error::Network(e));
                }
                let delay = Duration::from_millis(200 * u64::from(attempts));
                tokio::select! {
                    _ = cancel.cancelled() => return Ok((idx, partial, false)),
                    _ = tokio::time::sleep(delay) => continue,
                }
            }
            Err(_) => {
                if attempts >= 5 {
                    drop_partial_on_err(&mut partial);
                    return Err(Error::Stalled);
                }
                let delay = Duration::from_millis(if tail && trickles <= 2 { 50 } else { 200 * u64::from(attempts) });
                tokio::select! {
                    _ = cancel.cancelled() => return Ok((idx, partial, false)),
                    _ = tokio::time::sleep(delay) => continue,
                }
            }
        };

        let status = resp.status();
        let parsed_range = resp
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .and_then(engine::parse_content_range);
        if base_len > 0 && status == engine::StatusCode::RANGE_NOT_SATISFIABLE {
            if let Some(engine::ContentRange::Unsatisfied { total }) = parsed_range {
                if known_total.is_some_and(|k| k != total) {
                    drop_partial_on_err(&mut partial);
                    return Err(Error::FileChanged);
                }
                if total == base_len {
                    return Ok((idx, partial, true));
                }
            }
            drop_partial_on_err(&mut partial);
            if attempts >= 5 {
                return Err(Error::WrongRange);
            }
            continue;
        }
        if !status.is_success() {
            if status.is_client_error() && status.as_u16() != 408 && status.as_u16() != 429 || attempts >= 5 {
                drop_partial_on_err(&mut partial);
                return Err(Error::Http(status));
            }
            let delay = Duration::from_millis(200 * u64::from(attempts));
            tokio::select! {
                _ = cancel.cancelled() => return Ok((idx, partial, false)),
                _ = tokio::time::sleep(delay) => continue,
            }
        }
        let is_partial = status == engine::StatusCode::PARTIAL_CONTENT;
        let expected_total: Option<u64> = if is_partial {
            match parsed_range {
                Some(engine::ContentRange::Satisfied { start, total: Some(t), .. }) if start == base_len => {
                    if known_total.is_some_and(|k| k != t) {
                        drop_partial_on_err(&mut partial);
                        return Err(Error::FileChanged);
                    }
                    known_total = Some(t);
                    Some(t)
                }
                _ => {
                    drop_partial_on_err(&mut partial);
                    if attempts >= 5 {
                        return Err(Error::WrongRange);
                    }
                    continue;
                }
            }
        } else {
            let cl = resp.content_length();
            if let (Some(k), Some(t)) = (known_total, cl)
                && k != t
            {
                drop_partial_on_err(&mut partial);
                return Err(Error::FileChanged);
            }
            if base_len > 0 && status == engine::StatusCode::OK {
                // Server ignored `Range`: reset from 0 cleanly so we never duplicate bytes.
                drop_partial_on_err(&mut partial);
                base_len = 0;
            }
            if let Some(t) = cl {
                known_total = Some(t);
            }
            cl.or(known_total)
        };
        if let Some(len) = resp.content_length() {
            partial.reserve(len.min(8 * 1024 * 1024) as usize);
        }

        let mut resp = resp;
        let mut win: Option<(std::time::Instant, u64)> = None;
        let body_res: std::result::Result<bool, Error> = loop {
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => break Ok(false),
                c = tokio::time::timeout(chunk_wait, resp.chunk()) => c,
            };
            match next {
                Ok(Ok(Some(chunk))) => {
                    let n = chunk.len() as u64;
                    let mut off = 0usize;
                    while off < chunk.len() {
                        let step = limiter.slice_len(chunk.len() - off);
                        let part = &chunk[off..off + step];
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break,
                            _ = limiter.acquire(part.len()) => {}
                        }
                        let sn = part.len() as u64;
                        stats.add_received(sn);
                        if track_in_flight {
                            stats.add_downloaded(sn);
                        }
                        partial.extend_from_slice(part);
                        off += step;
                    }
                    if cancel.is_cancelled() {
                        break Ok(false);
                    }
                    if check_trickle && stats.connections() <= 4 {
                        let (t0, bytes) = win.get_or_insert((std::time::Instant::now(), 0));
                        *bytes += n;
                        let el = t0.elapsed();
                        if el >= Duration::from_millis(1500) {
                            if (*bytes as f64 / el.as_secs_f64()) < 64.0 * 1024.0 {
                                break Err(Error::Stalled);
                            }
                            *t0 = std::time::Instant::now();
                            *bytes = 0;
                        }
                    } else {
                        win = None;
                    }
                }
                Ok(Ok(None)) => break Ok(true),
                Ok(Err(e)) => break Err(Error::Network(e)),
                Err(_) => break Err(Error::Stalled),
            }
        };

        let step_err = match body_res {
            Ok(true) => {
                let got = partial.len() as u64;
                match expected_total {
                    None => return Ok((idx, partial, true)),
                    Some(total) if got == total => return Ok((idx, partial, true)),
                    Some(total) if got < total => {
                        if is_partial && got > base_len && range_hops < 64 {
                            // Server capped a 206 range or closed after partial progress:
                            // continue requesting the remaining bytes from `got`.
                            range_hops += 1;
                            attempts = attempts.saturating_sub(1);
                            continue;
                        }
                        Error::Incomplete { got, total }
                    }
                    Some(_) => {
                        drop_partial_on_err(&mut partial);
                        Error::WrongRange
                    }
                }
            }
            Ok(false) => return Ok((idx, partial, false)),
            Err(e) => e,
        };

        if cancel.is_cancelled() {
            return Ok((idx, partial, false));
        }
        if attempts >= 5 {
            drop_partial_on_err(&mut partial);
            return Err(step_err);
        }
        let fast_tail = matches!(step_err, Error::Stalled) && stats.connections() <= 4;
        if fast_tail {
            trickles += 1;
        }
        let delay = if fast_tail && trickles <= 2 {
            Duration::from_millis(50)
        } else {
            Duration::from_millis(200 * u64::from(attempts))
        };
        tokio::select! {
            _ = cancel.cancelled() => return Ok((idx, partial, false)),
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

#[derive(Serialize, Deserialize)]
struct HlsState {
    key: String,
    total_segs: usize,
    next_seg: usize,
    written: u64,
    init_bytes: u64,
    media_done: u64,
    media_bytes: u64,
    #[serde(default)]
    media_secs: f64,
}

fn save_hls_state(path: &Path, st: &HlsState) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(st).map_err(std::io::Error::other)?;
    let tmp = with_suffix(path, ".tmp");
    let res = (|| -> std::io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_data()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

const HLS_PENDING_MAGIC: &[u8; 8] = b"SDMHLS2\0";

fn save_hls_pending(
    path: &Path,
    pending: &BTreeMap<usize, Vec<u8>>,
    partials: &BTreeMap<usize, Vec<u8>>,
) -> std::io::Result<()> {
    if pending.is_empty() && partials.is_empty() {
        match std::fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    let tmp = with_suffix(path, ".tmp");
    let res = (|| -> std::io::Result<()> {
        let f = File::create(&tmp)?;
        let mut w = BufWriter::with_capacity(256 * 1024, f);
        w.write_all(HLS_PENDING_MAGIC)?;
        w.write_all(&((pending.len() + partials.len()) as u64).to_le_bytes())?;
        for (&idx, bytes) in pending {
            w.write_all(&(idx as u64).to_le_bytes())?;
            w.write_all(&[1u8])?;
            w.write_all(&(bytes.len() as u64).to_le_bytes())?;
            w.write_all(bytes)?;
        }
        for (&idx, bytes) in partials {
            if !bytes.is_empty() {
                w.write_all(&(idx as u64).to_le_bytes())?;
                w.write_all(&[0u8])?;
                w.write_all(&(bytes.len() as u64).to_le_bytes())?;
                w.write_all(bytes)?;
            }
        }
        w.flush()?;
        let file = w.into_inner().map_err(|e| e.into_error())?;
        file.sync_data()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// Stream-load saved HLS pending/partial segments directly from disk without reading
/// the entire `.hls.pending` file into an intermediate buffer (cutting peak RAM in half).
///
/// Validates all record headers and payload lengths against the actual file length using
/// checked arithmetic before seeking or allocating, and preserves duplicate-index semantics.
fn load_hls_pending(path: &Path, min_idx: usize, max_idx: usize) -> (BTreeMap<usize, Vec<u8>>, BTreeMap<usize, Vec<u8>>) {
    let mut pending = BTreeMap::new();
    let mut partials = BTreeMap::new();
    let Ok(f) = File::open(path) else { return (pending, partials) };
    let Ok(file_len) = f.metadata().map(|m| m.len()) else { return (pending, partials) };
    if file_len < 16 {
        return (pending, partials);
    }
    let mut r = StdBufReader::with_capacity(256 * 1024, f);
    let mut file_hdr = [0u8; 16];
    if r.read_exact(&mut file_hdr).is_err() || &file_hdr[..8] != HLS_PENDING_MAGIC {
        return (pending, partials);
    }
    let count = u64::from_le_bytes(file_hdr[8..16].try_into().unwrap());
    // Every record requires at least a 17-byte header; reject absurd counts in O(1).
    if count > (file_len - 16) / 17 {
        return (pending, partials);
    }
    let mut pos: u64 = 16;
    let mut rec_hdr = [0u8; 17];
    for _ in 0..count {
        let Some(after_hdr) = pos.checked_add(17) else {
            return (BTreeMap::new(), BTreeMap::new());
        };
        if after_hdr > file_len || r.read_exact(&mut rec_hdr).is_err() {
            return (BTreeMap::new(), BTreeMap::new());
        }
        let idx_u64 = u64::from_le_bytes(rec_hdr[0..8].try_into().unwrap());
        let complete = rec_hdr[8] != 0;
        let len_u64 = u64::from_le_bytes(rec_hdr[9..17].try_into().unwrap());
        let Some(next_pos) = after_hdr.checked_add(len_u64) else {
            return (BTreeMap::new(), BTreeMap::new());
        };
        if next_pos > file_len {
            return (BTreeMap::new(), BTreeMap::new());
        }

        let in_range = usize::try_from(idx_u64).ok().filter(|&i| i >= min_idx && i < max_idx);
        if let Some(idx) = in_range
            && (complete || len_u64 > 0)
        {
            let Ok(alloc_len) = usize::try_from(len_u64) else {
                return (BTreeMap::new(), BTreeMap::new());
            };
            let mut chunk = vec![0u8; alloc_len];
            if r.read_exact(&mut chunk).is_err() {
                return (BTreeMap::new(), BTreeMap::new());
            }
            if complete {
                pending.insert(idx, chunk);
            } else if !chunk.is_empty() {
                partials.insert(idx, chunk);
            }
        } else if len_u64 > 0 {
            let skipped = match i64::try_from(len_u64) {
                Ok(delta) => r.seek_relative(delta),
                Err(_) => r.seek(SeekFrom::Start(next_pos)).map(|_| ()),
            };
            if skipped.is_err() {
                return (BTreeMap::new(), BTreeMap::new());
            }
        }
        pos = next_pos;
    }
    (pending, partials)
}

/// Compute total saved pending + partial bytes from `.hls.pending` by reading only the
/// 17-byte segment headers and seeking over payloads (zero payload reads or allocations).
///
/// Validates lengths against actual file size with checked arithmetic and preserves the
/// exact duplicate-index and corruption-rollback semantics of [`load_hls_pending`].
fn saved_hls_pending_bytes(path: &Path, min_idx: usize, max_idx: usize) -> u64 {
    let Ok(mut f) = File::open(path) else { return 0 };
    let Ok(file_len) = f.metadata().map(|m| m.len()) else { return 0 };
    if file_len < 16 {
        return 0;
    }
    let mut file_hdr = [0u8; 16];
    if f.read_exact(&mut file_hdr).is_err() || &file_hdr[..8] != HLS_PENDING_MAGIC {
        return 0;
    }
    let count = u64::from_le_bytes(file_hdr[8..16].try_into().unwrap());
    if count > (file_len - 16) / 17 {
        return 0;
    }
    let mut pending_lens: HashMap<usize, u64> = HashMap::new();
    let mut partial_lens: HashMap<usize, u64> = HashMap::new();
    let mut pos: u64 = 16;
    let mut rec_hdr = [0u8; 17];
    for _ in 0..count {
        let Some(after_hdr) = pos.checked_add(17) else { return 0 };
        if after_hdr > file_len || f.read_exact(&mut rec_hdr).is_err() {
            return 0;
        }
        let idx_u64 = u64::from_le_bytes(rec_hdr[0..8].try_into().unwrap());
        let complete = rec_hdr[8] != 0;
        let len_u64 = u64::from_le_bytes(rec_hdr[9..17].try_into().unwrap());
        let Some(next_pos) = after_hdr.checked_add(len_u64) else { return 0 };
        if next_pos > file_len {
            return 0;
        }
        if len_u64 > 0 && f.seek(SeekFrom::Start(next_pos)).is_err() {
            return 0;
        }
        if let Some(idx) = usize::try_from(idx_u64).ok().filter(|&i| i >= min_idx && i < max_idx) {
            if complete {
                pending_lens.insert(idx, len_u64);
            } else if len_u64 > 0 {
                partial_lens.insert(idx, len_u64);
            }
        }
        pos = next_pos;
    }
    let mut total = 0u64;
    for &len in pending_lens.values().chain(partial_lens.values()) {
        total = total.saturating_add(len);
    }
    total
}

/// Shared HLS checkpoint validator used by startup progress restoration,
/// paused-range inspection, and actual HLS resume (`download_hls_track_with_budget`).
///
/// Rejects checkpoints whose `.hls.json` is invalid, whose `total_segs == 0` or
/// `next_seg > total_segs`, or whose `.part` file is missing or shorter than `st.written`.
fn load_resumable_hls_checkpoint(track_path: &Path) -> Option<HlsState> {
    let meta = with_suffix(track_path, ".hls.json");
    let st: HlsState = serde_json::from_slice(&std::fs::read(&meta).ok()?).ok()?;
    if st.total_segs == 0 || st.next_seg > st.total_segs {
        return None;
    }
    let part_len = std::fs::metadata(with_suffix(track_path, ".part")).ok()?.len();
    if part_len < st.written {
        return None;
    }
    Some(st)
}

/// Read verified contiguous downloaded ranges for a paused or completed HLS track on disk.
/// Read verified HLS downloaded ranges ONLY from a resumable `.hls.json` checkpoint
/// (never treating a bare existing file without `.hls.json` as owned/complete).
pub fn saved_partial_hls_ranges(track_path: &Path) -> Option<engine::DownloadedRanges> {
    let st = load_resumable_hls_checkpoint(track_path)?;
    if st.written == 0 {
        return None;
    }
    let mut r = engine::DownloadedRanges::new(None);
    r.mark(0, st.written);
    Some(r)
}

pub fn saved_hls_ranges(track_path: &Path) -> Option<engine::DownloadedRanges> {
    let part_path = with_suffix(track_path, ".part");
    if track_path.is_file() && !part_path.exists() {
        let len = std::fs::metadata(track_path).ok()?.len();
        let mut r = engine::DownloadedRanges::new(Some(len));
        r.mark_complete(len);
        return Some(r);
    }
    saved_partial_hls_ranges(track_path)
}

fn strip_track_sidecar_suffix(name: &str) -> &str {
    for suf in [
        ".hls.json.tmp",
        ".hls.pending.tmp",
        ".hls.json",
        ".hls.pending",
        ".part.json",
        ".part.lock",
        ".part",
    ] {
        if let Some(stripped) = name.strip_suffix(suf) {
            return stripped;
        }
    }
    name
}

/// Single-pass index of `.sdm-(v|a)[.-]*` temporary track base filenames in one folder,
/// keyed by the destination filename so startup reconciliation over many unfinished
/// downloads in the same directory performs at most one `read_dir` pass per folder.
#[derive(Default)]
pub struct DirTrackIndex {
    by_dest: HashMap<String, Vec<(bool, String)>>,
}

impl DirTrackIndex {
    pub fn scan(dir: &Path) -> Self {
        let mut by_dest: HashMap<String, Vec<(bool, String)>> = HashMap::new();
        let Ok(entries) = std::fs::read_dir(dir) else { return Self { by_dest } };
        for entry in entries.flatten() {
            let fname = entry.file_name();
            let s = fname.to_string_lossy();
            let Some(pos) = s.rfind(".sdm-") else { continue };
            if pos == 0 {
                continue;
            }
            let dest_name = &s[..pos];
            let rest = &s[pos + 5..];
            let is_video = rest.starts_with("v-") || rest.starts_with("v.");
            let is_audio = rest.starts_with("a-") || rest.starts_with("a.");
            if !is_video && !is_audio {
                continue;
            }
            let base_name = strip_track_sidecar_suffix(s.as_ref());
            let list = by_dest.entry(dest_name.to_string()).or_default();
            if !list.iter().any(|(_, existing)| existing == base_name) {
                list.push((is_video, base_name.to_string()));
            }
        }
        Self { by_dest }
    }
}

fn collect_paused_tracks_from_candidates(
    dest: &Path,
    parent: &Path,
    candidates: &[(bool, String)],
) -> Vec<(bool, PathBuf, String, engine::DownloadedRanges)> {
    let mut out: Vec<(bool, PathBuf, String, engine::DownloadedRanges)> = Vec::new();
    for (is_video, base_name) in candidates {
        let track_path = parent.join(base_name);
        let ranges = engine::read_downloaded_ranges(&track_path).or_else(|| saved_hls_ranges(&track_path));
        if let Some(r) = ranges
            && r.verified_bytes() > 0
        {
            let ext = track_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or(if *is_video { "mp4" } else { "m4a" })
                .to_ascii_lowercase();
            out.push((*is_video, track_path, ext, r));
        }
    }
    if !out.is_empty() {
        out.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        return out;
    }
    if let Some(r) = engine::read_downloaded_ranges(dest).or_else(|| saved_hls_ranges(dest))
        && r.verified_bytes() > 0
    {
        let ext = dest.extension().and_then(|e| e.to_str()).unwrap_or("mp4").to_ascii_lowercase();
        out.push((true, dest.to_path_buf(), ext, r));
    }
    out
}

/// Discover verified downloaded tracks for a paused `dest` using a pre-scanned [`DirTrackIndex`]
/// (zero additional `read_dir` syscalls).
pub fn discover_paused_tracks_indexed(
    dest: &Path,
    index: &DirTrackIndex,
) -> Vec<(bool, PathBuf, String, engine::DownloadedRanges)> {
    if let (Some(parent), Some(name)) = (dest.parent(), dest.file_name().and_then(|s| s.to_str())) {
        let candidates = index.by_dest.get(name).map(Vec::as_slice).unwrap_or(&[]);
        return collect_paused_tracks_from_candidates(dest, parent, candidates);
    }
    if let Some(r) = engine::read_downloaded_ranges(dest).or_else(|| saved_hls_ranges(dest))
        && r.verified_bytes() > 0
    {
        let ext = dest.extension().and_then(|e| e.to_str()).unwrap_or("mp4").to_ascii_lowercase();
        return vec![(true, dest.to_path_buf(), ext, r)];
    }
    Vec::new()
}

/// Discover verified downloaded tracks for a paused (or partially downloaded) `dest` path.
/// Returns `(is_video, track_path, ext, verified_ranges)` with the video track first.
pub fn discover_paused_tracks(dest: &Path) -> Vec<(bool, PathBuf, String, engine::DownloadedRanges)> {
    if let (Some(parent), Some(name)) = (dest.parent(), dest.file_name().and_then(|s| s.to_str())) {
        let prefix = format!("{name}.sdm-");
        let mut seen: HashSet<String> = HashSet::new();
        let mut candidates: Vec<(bool, String)> = Vec::new();
        if let Ok(entries) = std::fs::read_dir(parent) {
            for entry in entries.flatten() {
                let fname = entry.file_name();
                let s = fname.to_string_lossy();
                if !s.starts_with(&prefix) {
                    continue;
                }
                let rest = &s[prefix.len()..];
                let is_video = rest.starts_with("v-") || rest.starts_with("v.");
                let is_audio = rest.starts_with("a-") || rest.starts_with("a.");
                if !is_video && !is_audio {
                    continue;
                }
                let base_name = strip_track_sidecar_suffix(s.as_ref());
                if seen.insert(base_name.to_string()) {
                    candidates.push((is_video, base_name.to_string()));
                }
            }
        }
        return collect_paused_tracks_from_candidates(dest, parent, &candidates);
    }
    if let Some(r) = engine::read_downloaded_ranges(dest).or_else(|| saved_hls_ranges(dest))
        && r.verified_bytes() > 0
    {
        let ext = dest.extension().and_then(|e| e.to_str()).unwrap_or("mp4").to_ascii_lowercase();
        return vec![(true, dest.to_path_buf(), ext, r)];
    }
    Vec::new()
}

/// Inspect saved HLS partial progress on disk (`hls.json` + header-only `hls.pending`),
/// using the exact same resumability check as [`download_hls_track_with_budget`].
/// Truncated `.part` files (`len < st.written`) reject the entire checkpoint (including
/// `.hls.pending`). Distinguishes reliable `media_done > 0` estimates from unknown totals.
pub fn saved_hls_progress_opt(track_path: &Path) -> Option<(u64, Option<u64>)> {
    let st = load_resumable_hls_checkpoint(track_path)?;
    let extra = saved_hls_pending_bytes(&with_suffix(track_path, ".hls.pending"), st.next_seg, st.total_segs);
    let done = st.written.saturating_add(extra);
    let est = if st.media_done > 0 {
        let media_segs = st.total_segs.saturating_sub(usize::from(st.init_bytes > 0)) as u64;
        Some(
            (st.media_bytes / st.media_done)
                .saturating_mul(media_segs)
                .saturating_add(st.init_bytes)
                .max(done),
        )
    } else {
        None
    };
    Some((done, est))
}

/// Inspect saved HLS partial progress on disk (`hls.json` + header-only `hls.pending`)
/// for startup restore without allocating or reading segment payloads.
pub fn saved_progress(track_path: &Path) -> Option<(u64, u64)> {
    let (done, est) = saved_hls_progress_opt(track_path)?;
    Some((done, est.unwrap_or(done)))
}

/// Inspect a single track's verified progress on disk (completed temp track, HTTP `.part`+`.part.json`,
/// or HLS `.hls.json`+header-only `.hls.pending`). Returns `Some((done, reliable_total))`.
fn single_track_saved_progress(track_path: &Path) -> Option<(u64, Option<u64>)> {
    let part_path = with_suffix(track_path, ".part");
    if track_path.is_file() && !part_path.exists() {
        let len = std::fs::metadata(track_path).ok()?.len();
        return Some((len, (len > 0).then_some(len)));
    }
    if let Some((done, total)) = engine::saved_progress(track_path) {
        return Some((done, (total > 0).then_some(total)));
    }
    if let Some((done, est)) = saved_hls_progress_opt(track_path) {
        return Some((done, est.filter(|&t| t > 0)));
    }
    if let Some(ranges) = engine::read_downloaded_ranges(track_path) {
        let done = ranges.verified_bytes();
        let total = ranges.total.filter(|&t| t > 0 && t >= done);
        if done > 0 || total.is_some() {
            return Some((done, total));
        }
    }
    None
}

/// Resolve validated, unlocked, non-contradicting owned track paths for `dest`.
/// Shared across startup progress restoration, preview availability (`can_preview`),
/// and paused playback resolution (`resolve_preview_tracks_owned`).
///
/// Returns `(tracks, all_tracks_accounted)` where each track is `(is_video, track_path)`.
fn resolve_owned_track_candidates(
    dest: &Path,
    ownership: TrackOwnership<'_>,
    source_url: Option<&str>,
    index: Option<&DirTrackIndex>,
) -> (Vec<(bool, PathBuf)>, bool) {
    let (Some(parent), Some(dest_name)) = (dest.parent(), dest.file_name().and_then(|s| s.to_str())) else {
        return (Vec::new(), false);
    };
    let mut tracks: Vec<(bool, PathBuf)> = Vec::new();
    let mut all_tracks_accounted = true;

    match ownership {
        TrackOwnership::Explicit(names) => {
            if names.is_empty() {
                return (Vec::new(), false);
            }
            let mut seen: HashSet<PathBuf> = HashSet::new();
            for raw in names {
                if !validate_temp_track_filename(dest_name, raw) {
                    all_tracks_accounted = false;
                    continue;
                }
                let Some((tag, _)) = parse_legacy_track_tag_and_fid(dest_name, raw) else {
                    all_tracks_accounted = false;
                    continue;
                };
                let tp = parent.join(raw);
                if tp == dest || tp.parent() != Some(parent) || !seen.insert(tp.clone()) {
                    continue;
                }
                if engine::is_locked(&tp) || track_metadata_contradicts(&tp, dest_name, raw, source_url) {
                    all_tracks_accounted = false;
                    continue;
                }
                tracks.push((tag == "v", tp));
            }
        }
        TrackOwnership::Legacy => {
            let owned_scan;
            let idx = match index {
                Some(i) => i,
                None => {
                    owned_scan = DirTrackIndex::scan(parent);
                    &owned_scan
                }
            };
            if let Some(candidates) = idx.by_dest.get(dest_name) {
                for &(is_video, ref base_name) in candidates {
                    if !validate_temp_track_filename(dest_name, base_name) {
                        continue;
                    }
                    let tp = parent.join(base_name);
                    if tp != dest
                        && !tracks.iter().any(|(_, existing)| existing == &tp)
                        && has_corroborating_sdm_metadata(&tp, dest_name, base_name, source_url)
                    {
                        tracks.push((is_video, tp));
                    }
                }
            }
            // Without an explicit `temp_tracks` list, a single discovered track cannot prove
            // whether a sibling track (e.g. unstarted audio) is still missing.
            if tracks.len() < 2 {
                all_tracks_accounted = false;
            }
        }
    }
    (tracks, all_tracks_accounted)
}

/// Discover verified downloaded tracks for a paused `dest` while enforcing full ownership
/// protections (explicit vs legacy distinction, lock exclusion, and recovery metadata checks).
/// Returns `(is_video, track_path, ext, verified_ranges)` with the video track first.
pub fn discover_owned_paused_tracks_indexed(
    dest: &Path,
    ownership: TrackOwnership<'_>,
    source_url: Option<&str>,
    index: Option<&DirTrackIndex>,
) -> Vec<(bool, PathBuf, String, engine::DownloadedRanges)> {
    // When ownership is Legacy / single-stream and `dest` itself has valid partial recovery
    // metadata (`.part` + `.part.json` or `.part` + `.hls.json`), prefer that active
    // single-stream destination (matching `run_startup_reconcile_with_indexes`) even if
    // obsolete `.sdm-*` tracks from an earlier multi-track attempt remain on disk.
    // Bare completed `dest` files lacking recovery metadata are never accepted here.
    if matches!(ownership, TrackOwnership::Legacy)
        && !engine::is_locked(dest)
        && !dest_metadata_contradicts(dest, source_url)
        && let Some(r) = engine::read_partial_downloaded_ranges(dest).or_else(|| saved_partial_hls_ranges(dest))
        && r.verified_bytes() > 0
    {
        let ext = dest.extension().and_then(|e| e.to_str()).unwrap_or("mp4").to_ascii_lowercase();
        return vec![(true, dest.to_path_buf(), ext, r)];
    }

    let (tracks, _) = resolve_owned_track_candidates(dest, ownership, source_url, index);
    let mut out: Vec<(bool, PathBuf, String, engine::DownloadedRanges)> = Vec::new();
    for (is_video, tp) in tracks {
        let ranges = engine::read_downloaded_ranges(&tp).or_else(|| saved_hls_ranges(&tp));
        if let Some(r) = ranges
            && r.verified_bytes() > 0
        {
            let ext = tp
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or(if is_video { "mp4" } else { "m4a" })
                .to_ascii_lowercase();
            out.push((is_video, tp, ext, r));
        }
    }
    out.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    out
}

/// Aggregate verified progress across all owned temporary tracks (`.sdm-v.*`, `.sdm-a.*`)
/// for a paused multi-track download, including completed temp tracks, HTTP partials, and
/// header-only HLS pending segments.
///
/// Shares [`resolve_owned_track_candidates`] with paused preview discovery so progress
/// restoration, preview availability, and playback always enforce identical ownership rules.
pub fn saved_multi_track_progress_indexed(
    dest: &Path,
    ownership: TrackOwnership<'_>,
    source_url: Option<&str>,
    index: Option<&DirTrackIndex>,
) -> Option<(u64, Option<u64>)> {
    let (tracks, all_tracks_accounted) = resolve_owned_track_candidates(dest, ownership, source_url, index);
    if tracks.is_empty() {
        return None;
    }

    let mut any_found = false;
    let mut sum_done: u64 = 0;
    let mut sum_total: u64 = 0;
    let mut all_totals_reliable = all_tracks_accounted;

    for (_, tp) in &tracks {
        match single_track_saved_progress(tp) {
            Some((d, t_opt)) => {
                any_found = true;
                sum_done = sum_done.saturating_add(d);
                match t_opt {
                    Some(t) if t > 0 => sum_total = sum_total.saturating_add(t),
                    _ => all_totals_reliable = false,
                }
            }
            None => {
                // Recorded track hasn't created files on disk yet: combined total is incomplete.
                all_totals_reliable = false;
            }
        }
    }

    if !any_found {
        return None;
    }
    let combined_total = all_totals_reliable.then_some(sum_total.max(sum_done)).filter(|&t| t > 0);
    Some((sum_done, combined_total))
}

struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Locks in exact download totals and throttles approximate estimate changes so
/// variable-bitrate segmented streams never bounce the displayed total every fragment.
struct TotalStabilizer {
    last_total: u64,
    exact: bool,
    last_approx_at: Option<tokio::time::Instant>,
}

impl TotalStabilizer {
    fn from_stats(stats: &Stats) -> Self {
        match stats.total() {
            Some(t) if t > 0 => Self {
                last_total: t,
                exact: !stats.is_total_approx(),
                last_approx_at: Some(tokio::time::Instant::now()),
            },
            _ => Self { last_total: 0, exact: false, last_approx_at: None },
        }
    }

    fn sync_from_stats(&mut self, stats: &Stats) {
        if !stats.is_total_approx()
            && let Some(t) = stats.total().filter(|&n| n > 0)
        {
            self.last_total = t;
            self.exact = true;
        }
    }

    fn apply(&mut self, stats: &Stats, next_total: u64, approx: bool, live_done: u64) {
        self.sync_from_stats(stats);
        let floor = next_total.max(live_done);
        if floor == 0 {
            return;
        }
        if !approx {
            self.last_total = floor;
            self.exact = true;
            stats.set_total(floor);
            return;
        }
        if self.exact {
            // If an earlier "exact" total turned out smaller than actual downloaded bytes
            // (e.g. yt-dlp reported a single track/segment total before the larger track),
            // allow the real larger total to replace it instead of pinning at 100.0%.
            if floor > self.last_total && (!approx || live_done >= self.last_total) {
                self.last_total = floor;
                if approx {
                    self.exact = false;
                    self.last_approx_at = Some(tokio::time::Instant::now());
                    stats.set_total_approx(floor, true);
                } else {
                    stats.set_total(floor);
                }
            } else if live_done > self.last_total {
                self.last_total = live_done;
                stats.set_total(live_done);
            }
            return;
        }
        let now = tokio::time::Instant::now();
        let allow = self.last_total == 0
            || live_done > self.last_total
            || (self.last_approx_at.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(2))
                && floor.abs_diff(self.last_total).saturating_mul(10) >= self.last_total);
        if allow {
            self.last_total = floor;
            self.last_approx_at = Some(now);
            stats.set_total_approx(floor, true);
        }
    }
}

/// Shared dynamic connection budget for multi-track HLS downloads.
/// When sibling tracks finish, remaining active tracks absorb the freed
/// connection slots up to `max_total` so speed never collapses near the end.
struct TrackBudget {
    max_total: usize,
    active_tracks: std::sync::atomic::AtomicUsize,
    primary_active: std::sync::atomic::AtomicBool,
    changed: tokio::sync::Notify,
}

impl TrackBudget {
    fn new(max_total: usize, track_count: usize) -> Arc<Self> {
        Arc::new(Self {
            max_total: max_total.clamp(1, 32),
            active_tracks: std::sync::atomic::AtomicUsize::new(track_count.max(1)),
            primary_active: std::sync::atomic::AtomicBool::new(true),
            changed: tokio::sync::Notify::new(),
        })
    }

    fn allowed(&self, is_primary: bool, base_cap: usize) -> usize {
        let active = self.active_tracks.load(std::sync::atomic::Ordering::Relaxed).max(1);
        if active == 1 {
            return self.max_total;
        }
        if self.primary_active.load(std::sync::atomic::Ordering::Relaxed) {
            let per_audio = base_cap.min(4).max(1);
            if is_primary {
                let reserved = (active - 1).saturating_mul(4.min(self.max_total / active).max(1));
                self.max_total.saturating_sub(reserved).max(1).min(base_cap)
            } else {
                per_audio.min((self.max_total / active).max(1))
            }
        } else {
            (self.max_total / active).max(1)
        }
    }
}

struct TrackBudgetGuard {
    budget: Arc<TrackBudget>,
    is_primary: bool,
}
impl Drop for TrackBudgetGuard {
    fn drop(&mut self) {
        if self.is_primary {
            self.budget.primary_active.store(false, std::sync::atomic::Ordering::Relaxed);
        }
        self.budget.active_tracks.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        self.budget.changed.notify_waiters();
    }
}

/// Global count of live dedicated `"sdm-hls-writer"` OS threads so graceful shutdown
/// waits for all in-flight HLS writers to flush, sync, and release their exclusive locks.
static ACTIVE_HLS_WRITERS: std::sync::LazyLock<(std::sync::Mutex<usize>, std::sync::Condvar)> =
    std::sync::LazyLock::new(|| (std::sync::Mutex::new(0), std::sync::Condvar::new()));

struct HlsWriterCountGuard;

impl HlsWriterCountGuard {
    fn enter() -> Self {
        let (lock, _) = &*ACTIVE_HLS_WRITERS;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        *count += 1;
        Self
    }
}

impl Drop for HlsWriterCountGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*ACTIVE_HLS_WRITERS;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        *count = count.saturating_sub(1);
        if *count == 0 {
            cvar.notify_all();
        }
    }
}

/// Wait up to `timeout` for all dedicated `"sdm-hls-writer"` OS threads to exit cleanly.
/// Returns `true` if no dedicated writers remain active.
pub fn wait_for_hls_writers(timeout: Duration) -> bool {
    let (lock, cvar) = &*ACTIVE_HLS_WRITERS;
    let deadline = std::time::Instant::now() + timeout;
    let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
    while *count > 0 {
        let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
            return false;
        };
        if rem.is_zero() {
            return false;
        }
        let (next, res) = cvar.wait_timeout(count, rem).unwrap_or_else(|e| e.into_inner());
        count = next;
        if res.timed_out() && *count > 0 {
            return false;
        }
    }
    true
}

/// Maximum queued segment bytes per active HLS writer thread before applying backpressure.
/// Individual segments larger than this budget clamp their permit request to `max_bytes` so
/// they still make forward progress once prior queued chunks drain (never deadlocking).
const HLS_WRITER_MAX_QUEUE_BYTES: usize = 32 * 1024 * 1024;

struct HlsWriteCmd {
    chunk: Vec<u8>,
    next_seg: usize,
    written: u64,
    init_b: u64,
    m_done: u64,
    m_bytes: u64,
    m_secs: f64,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

struct HlsWriterQueue {
    tx: tokio::sync::mpsc::Sender<HlsWriteCmd>,
    byte_sem: Arc<tokio::sync::Semaphore>,
    max_bytes: usize,
    writer_stopped: CancellationToken,
}

struct HlsWriterRx {
    rx: tokio::sync::mpsc::Receiver<HlsWriteCmd>,
    _stop_on_drop: CancelOnDrop,
}

impl HlsWriterRx {
    fn blocking_recv(&mut self) -> Option<HlsWriteCmd> {
        self.rx.blocking_recv()
    }
}

fn hls_writer_channel(max_items: usize, max_bytes: usize) -> (HlsWriterQueue, HlsWriterRx) {
    let max_items = max_items.max(1);
    let max_bytes = max_bytes.clamp(1, u32::MAX as usize);
    let (tx, rx) = tokio::sync::mpsc::channel(max_items);
    let byte_sem = Arc::new(tokio::sync::Semaphore::new(max_bytes));
    let writer_stopped = CancellationToken::new();
    (
        HlsWriterQueue {
            tx,
            byte_sem,
            max_bytes,
            writer_stopped: writer_stopped.clone(),
        },
        HlsWriterRx {
            rx,
            _stop_on_drop: CancelOnDrop(writer_stopped),
        },
    )
}

impl HlsWriterQueue {
    #[allow(clippy::too_many_arguments)]
    async fn send(
        &self,
        chunk: Vec<u8>,
        next_seg: usize,
        written: u64,
        init_b: u64,
        m_done: u64,
        m_bytes: u64,
        m_secs: f64,
    ) -> bool {
        let cost = chunk.len().clamp(1, self.max_bytes) as u32;
        let permit = tokio::select! {
            biased;
            _ = self.writer_stopped.cancelled() => return false,
            res = self.byte_sem.clone().acquire_many_owned(cost) => match res {
                Ok(p) => p,
                Err(_) => return false,
            },
        };
        let cmd = HlsWriteCmd {
            chunk,
            next_seg,
            written,
            init_b,
            m_done,
            m_bytes,
            m_secs,
            _permit: permit,
        };
        tokio::select! {
            biased;
            _ = self.writer_stopped.cancelled() => false,
            res = self.tx.send(cmd) => res.is_ok(),
        }
    }
}

#[cfg(test)]
async fn download_hls_track(
    client: &Client,
    m3u8_url: &str,
    resume_key: Option<&str>,
    track_path: PathBuf,
    conns: usize,
    headers: engine::HeaderMap,
    limiter: Arc<RateLimiter>,
    stats: Arc<Stats>,
    phase: Option<&phase::Phase>,
    cancel: CancellationToken,
) -> engine::Result<Outcome> {
    download_hls_track_with_budget(client, m3u8_url, resume_key, track_path, conns, true, None, headers, limiter, stats, phase, cancel).await
}

#[allow(clippy::too_many_arguments)]
async fn download_hls_track_with_budget(
    client: &Client,
    m3u8_url: &str,
    resume_key: Option<&str>,
    track_path: PathBuf,
    conns: usize,
    is_primary: bool,
    budget: Option<Arc<TrackBudget>>,
    headers: engine::HeaderMap,
    limiter: Arc<RateLimiter>,
    stats: Arc<Stats>,
    phase: Option<&phase::Phase>,
    cancel: CancellationToken,
) -> engine::Result<Outcome> {
    set_step(phase, "HLS", "Loading stream playlist");
    // Acquire exclusive engine lock before touching any partial/state files on disk,
    // sharing it via `Arc` with the dedicated writer thread so `.part.lock` stays held
    // until BOTH the coordinator and writer thread have completely finished (even on abort).
    let active_lock = Arc::new(
        engine::ActiveLock::try_acquire_path(&track_path)?
            .ok_or_else(|| Error::External("download path is already in use".into()))?,
    );
    // Isolate worker teardown from caller's job token so segment failures don't report Paused.
    let cancel = cancel.child_token();
    let resp = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(Outcome::Paused),
        r = tokio::time::timeout(Duration::from_secs(10), client.get(m3u8_url).headers(headers.clone()).send()) => {
            r.map_err(|_| Error::Stalled)?.map_err(Error::Network)?
        }
    };
    if !resp.status().is_success() {
        return Err(Error::Http(resp.status()));
    }
    // Resolve relative segment/init URIs against the final redirected playlist URL.
    let final_m3u8_url = resp.url().to_string();
    let body = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Ok(Outcome::Paused),
        b = resp.text() => b.map_err(Error::Network)?,
    };
    let manifest = parse_hls_manifest(&final_m3u8_url, &body)
        .ok_or_else(|| Error::External("unsupported hls manifest".into()))?;
    let source_len = manifest.segments.first().and_then(|s| youtube_clen(&s.url));
    let mut stabilizer = TotalStabilizer::from_stats(&stats);
    if let Some(len) = source_len {
        stabilizer.apply(&stats, len, false, stats.downloaded());
    }

    let has_init = manifest.init_map.is_some();
    let media_count = manifest.segments.len() as u64;
    let total_media_secs = manifest.total_secs;
    let mut items: Vec<(String, f64)> = Vec::with_capacity(manifest.segments.len() + usize::from(has_init));
    if let Some(m) = manifest.init_map {
        items.push((m, 0.0));
    }
    for s in manifest.segments {
        items.push((s.url, s.secs));
    }

    let part_path = with_suffix(&track_path, ".part");
    let hls_meta_path = with_suffix(&track_path, ".hls.json");
    let hls_pending_path = with_suffix(&track_path, ".hls.pending");
    let key = resume_key.unwrap_or(m3u8_url).to_string();
    let total_items = items.len();
    // YouTube HLS segment URLs (`googlevideo.com/.../file/seg.ts`) ignore `Range` and
    // always return HTTP 200 with full segments, so saving/counting in-flight partials
    // would only inflate progress and snap backward on resume.
    let is_youtube_hls = items
        .first()
        .and_then(|(u, _)| engine::Url::parse(u).ok())
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|h| h.ends_with(".googlevideo.com"));
    let track_in_flight = !is_youtube_hls;

    let saved = resume_key
        .and_then(|_| load_resumable_hls_checkpoint(&track_path))
        .filter(|s| s.key == key && s.total_segs == total_items);

    let (file, mut next_write, mut written_bytes, mut init_bytes, mut media_segs_done, mut media_bytes_done, mut media_secs_done, mut pending, mut partials) =
        if let Some(s) = saved {
            let mut f = OpenOptions::new().write(true).open(&part_path)?;
            f.set_len(s.written)?;
            f.seek(SeekFrom::Start(s.written))?;
            let (pend, part) = load_hls_pending(&hls_pending_path, s.next_seg, total_items);
            let part = if track_in_flight { part } else { BTreeMap::new() };
            (f, s.next_seg, s.written, s.init_bytes, s.media_done, s.media_bytes, s.media_secs, pend, part)
        } else {
            let _ = std::fs::remove_file(&hls_pending_path);
            (File::create(&part_path)?, 0usize, 0u64, 0u64, 0u64, 0u64, 0.0f64, BTreeMap::new(), BTreeMap::new())
        };

    let mut writer = BufWriter::with_capacity(2 * 1024 * 1024, file);
    while let Some(chunk) = pending.remove(&next_write) {
        writer.write_all(&chunk)?;
        let len = chunk.len() as u64;
        written_bytes += len;
        if has_init && next_write == 0 {
            init_bytes = len;
        } else {
            media_segs_done += 1;
            media_bytes_done += len;
            media_secs_done += items[next_write].1;
        }
        next_write += 1;
    }
    if written_bytes > 0 {
        writer.flush()?;
        stats.mark_range(0, written_bytes);
    }

    let map_bytes = |p: &BTreeMap<usize, Vec<u8>>| -> u64 { p.values().map(|v| v.len() as u64).sum() };
    let pending_bytes = map_bytes(&pending);
    let initial_done = written_bytes + pending_bytes + map_bytes(&partials);

    let need_bg_probe = source_len.is_none()
        && (stats.total().is_none() || stats.is_total_approx())
        && (next_write..total_items).filter(|i| !pending.contains_key(i)).count() > 8;
    let _bg_probe_guard = need_bg_probe.then(|| {
        let rem_segs: Vec<HlsProbeSegment> = (next_write..total_items)
            .filter(|i| !pending.contains_key(i))
            .map(|i| HlsProbeSegment { url: items[i].0.clone(), secs: items[i].1, byte_len: None })
            .collect();
        let probe_tok = cancel.child_token();
        let known_base = written_bytes.saturating_add(pending_bytes);
        let rem_secs: f64 = rem_segs.iter().map(|s| s.secs).sum();
        let (cl, hdrs, st, tok) = (client.clone(), headers.clone(), stats.clone(), probe_tok.clone());
        tokio::spawn(async move {
            let opts = HlsSizeOpts {
                duration_hint: None,
                full_head_limit: Some(64),
                sample_head_budget: 32,
                soft_budget: Some(Duration::from_secs(4)),
                concurrency: 4,
            };
            if let Some((rem_sz, approx)) =
                resolve_hls_items_size(&cl, &rem_segs, None, rem_secs, &hdrs, opts, &tok).await
            {
                let total = known_base.saturating_add(rem_sz).max(st.downloaded());
                if approx {
                    if st.total().is_none() || st.is_total_approx() {
                        st.set_total_approx(total, true);
                    }
                } else {
                    st.set_total(total);
                }
            }
        });
        CancelOnDrop(probe_tok)
    });

    let estimate_total = |m_bytes: u64, m_done: u64, m_secs: f64, init_b: u64, live_done: u64| -> u64 {
        if let Some(len) = source_len {
            return len.max(live_done);
        }
        let est = if total_media_secs > 0.0 && m_secs > 0.0 {
            ((m_bytes as f64 / m_secs) * total_media_secs) as u64 + init_b
        } else {
            (m_bytes / m_done.max(1)) * media_count + init_b
        };
        est.max(live_done)
    };
    if let Some(len) = source_len {
        stabilizer.apply(&stats, len, false, initial_done);
    } else if media_segs_done >= 8.min(total_items) as u64 {
        let est = estimate_total(media_bytes_done, media_segs_done, media_secs_done, init_bytes, initial_done);
        stabilizer.apply(&stats, est, true, initial_done);
    }
    stats.set_downloaded(initial_done);

    let base_workers = conns.clamp(1, 32).min(total_items.max(1));
    let current_workers = |budget: &Option<Arc<TrackBudget>>| -> usize {
        budget
            .as_ref()
            .map_or(base_workers, |b| b.allowed(is_primary, base_workers))
            .min(total_items.max(1))
    };
    let mut set: JoinSet<(bool, usize, std::result::Result<(usize, Vec<u8>, bool), Error>)> = JoinSet::new();
    let mut seg_tokens: HashMap<usize, (CancellationToken, tokio::time::Instant)> = HashMap::new();
    let mut hedge_tokens: HashMap<usize, Vec<CancellationToken>> = HashMap::new();
    let mut hedge_meta: HashMap<usize, (usize, tokio::time::Instant)> = HashMap::new();
    let mut active_hedges = 0usize;
    let mut completed_in_run: std::collections::HashSet<usize> = pending.keys().copied().collect();
    let mut pending_bytes = pending_bytes;
    let mut next_enqueue = next_write;
    let mut in_flight = 0usize;

    let persist =
        |next_seg: usize, written: u64, init_b: u64, m_done: u64, m_bytes: u64, m_secs: f64| -> std::io::Result<()> {
            save_hls_state(&hls_meta_path, &HlsState {
                key: key.clone(),
                total_segs: total_items,
                next_seg,
                written,
                init_bytes: init_b,
                media_done: m_done,
                media_bytes: m_bytes,
                media_secs: m_secs,
            })
        };

    // Dedicated OS writer thread + byte-bounded queue so `write_all` + `flush` + `sync_data`
    // never block the HTTP coordinator loop, never saturate Tokio's blocking pool across many
    // active HLS downloads, and bound queued segment memory to `HLS_WRITER_MAX_QUEUE_BYTES`.
    let (write_tx, mut write_rx) =
        hls_writer_channel(base_workers.saturating_mul(8).max(96), HLS_WRITER_MAX_QUEUE_BYTES);
    let writer_stopped = write_tx.writer_stopped.clone();
    let (writer_done_tx, writer_done_rx) = tokio::sync::oneshot::channel::<std::io::Result<()>>();
    let meta_path_w = hls_meta_path.clone();
    let key_w = key.clone();
    let stats_w = stats.clone();
    let writer_lock = Arc::clone(&active_lock);
    let writer_count_guard = HlsWriterCountGuard::enter();
    std::thread::Builder::new()
        .name("sdm-hls-writer".into())
        .spawn(move || {
            let _count_guard = writer_count_guard;
            let _writer_lock = writer_lock;
            let res: std::io::Result<()> = (|| {
                use std::io::Write;
                let mut segs_since_save = 0usize;
                let mut last_save = std::time::Instant::now();
                let mut flushed_initial = false;
                while let Some(cmd) = write_rx.blocking_recv() {
                    let next_seg = cmd.next_seg;
                    let written = cmd.written;
                    let init_b = cmd.init_b;
                    let m_done = cmd.m_done;
                    let m_bytes = cmd.m_bytes;
                    let m_secs = cmd.m_secs;
                    let write_res = writer.write_all(&cmd.chunk);
                    // Free chunk buffer & return byte permits immediately after writing to BufWriter.
                    drop(cmd);
                    write_res?;
                    segs_since_save += 1;
                    if segs_since_save >= 32 || last_save.elapsed() >= Duration::from_secs(5) {
                        writer.flush()?;
                        writer.get_ref().sync_data()?;
                        save_hls_state(&meta_path_w, &HlsState {
                            key: key_w.clone(),
                            total_segs: total_items,
                            next_seg,
                            written,
                            init_bytes: init_b,
                            media_done: m_done,
                            media_bytes: m_bytes,
                            media_secs: m_secs,
                        })?;
                        stats_w.mark_range(0, written);
                        flushed_initial = true;
                        segs_since_save = 0;
                        last_save = std::time::Instant::now();
                    } else if stats_w.is_preview_active()
                        || (!flushed_initial && m_done >= 1 && written >= 128 * 1024)
                    {
                        // Flush userspace buffer to OS page cache without forcing expensive fsync
                        // so preview playback and one-shot thumbnail extraction see completed
                        // segments immediately.
                        writer.flush()?;
                        stats_w.mark_range(0, written);
                        flushed_initial = true;
                    }
                }
                writer.flush()?;
                let file = writer.into_inner().map_err(|e| e.into_error())?;
                file.sync_data()?;
                drop(file);
                Ok(())
            })();
            // Drop `write_rx` (cancelling `writer_stopped`) and release writer's lock ref
            // before signaling completion (coordinator still holds its own `Arc<ActiveLock>`).
            drop(write_rx);
            drop(_writer_lock);
            let _ = writer_done_tx.send(res);
        })?;
    let mut write_tx = Some(write_tx);
    let mut write_err = false;

    if let Some(p) = phase {
        p.clear_detail();
    }
    loop {
        // Never lag `next_enqueue` behind `next_write` (e.g. after draining pre-loaded pending segments on resume),
        // otherwise already-written segments would be re-fetched into `pending` and leak `pending_bytes` forever.
        if next_enqueue < next_write {
            next_enqueue = next_write;
        }
        let workers = current_workers(&budget);
        let max_window = (workers * 8).max(96);
        let max_pending_bytes = ((workers as u64) * 8 * 1024 * 1024).clamp(64 * 1024 * 1024, 256 * 1024 * 1024);
        let min_floor = workers.min(4);
        let highest_pending = pending.last_key_value().map(|(&k, _)| k);
        while in_flight < workers
            && next_enqueue < total_items
            && (in_flight < min_floor
                || next_enqueue == next_write
                || pending_bytes < max_pending_bytes
                || highest_pending.is_some_and(|hi| next_enqueue < hi))
            && next_enqueue.saturating_sub(next_write) < max_window
            && !cancel.is_cancelled()
        {
            let idx = next_enqueue;
            next_enqueue += 1;
            if pending.contains_key(&idx) || completed_in_run.contains(&idx) {
                continue;
            }
            let prefix = partials.remove(&idx).unwrap_or_default();
            let seg_tok = cancel.child_token();
            seg_tokens.insert(idx, (seg_tok.clone(), tokio::time::Instant::now()));
            in_flight += 1;
            let (c, u, h, l, st) = (client.clone(), items[idx].0.clone(), headers.clone(), limiter.clone(), stats.clone());
            set.spawn(async move {
                (false, idx, fetch_hls_segment(c, idx, u, prefix, h, l, st, track_in_flight, seg_tok).await)
            });
        }

        // Proactive hedging:
        // 1) Head-of-line: if `next_write` lags while newer segments behind it already finished,
        //    launch up to 3 fresh `Connection: close` hedges so a double-throttled edge never stalls draining.
        // 2) Tail: once all segments are queued, hedge up to 4 stragglers running >= 1.5s.
        let tail_hedging = next_enqueue >= total_items && !cancel.is_cancelled();
        let hol_hedges_done = hedge_meta.get(&next_write).map_or(0, |m| m.0);
        let previewing = stats.is_preview_active();
        let hol_min_pending = if previewing { 1 } else { 4 };
        let hol_waiting = !cancel.is_cancelled()
            && pending.len() >= hol_min_pending
            && !completed_in_run.contains(&next_write)
            && seg_tokens.contains_key(&next_write)
            && hol_hedges_done < 3;
        if (tail_hedging || hol_waiting) && active_hedges < 4 {
            let now = tokio::time::Instant::now();
            let hol_threshold = if previewing {
                Duration::from_millis(450)
            } else if pending_bytes >= max_pending_bytes / 2 {
                Duration::from_millis(1000)
            } else {
                Duration::from_millis(1500)
            };
            let mut to_hedge: Vec<usize> = Vec::new();
            if hol_waiting {
                let last_at = hedge_meta
                    .get(&next_write)
                    .map(|m| m.1)
                    .or_else(|| seg_tokens.get(&next_write).map(|(_, s)| *s));
                if last_at.is_some_and(|t| now.duration_since(t) >= hol_threshold) {
                    to_hedge.push(next_write);
                }
            }
            if tail_hedging {
                let cap = 4usize.saturating_sub(active_hedges + to_hedge.len());
                for (idx, (_, started)) in &seg_tokens {
                    if to_hedge.len() >= cap + usize::from(!to_hedge.is_empty()) {
                        break;
                    }
                    if !completed_in_run.contains(idx)
                        && !hedge_tokens.contains_key(idx)
                        && !to_hedge.contains(idx)
                        && now.duration_since(*started) >= Duration::from_millis(1500)
                    {
                        to_hedge.push(*idx);
                    }
                }
            }
            for idx in to_hedge {
                let h_tok = cancel.child_token();
                hedge_tokens.entry(idx).or_default().push(h_tok.clone());
                let next_cnt = hedge_meta.get(&idx).map_or(1, |m| m.0 + 1);
                hedge_meta.insert(idx, (next_cnt, now));
                active_hedges += 1;
                let mut h_headers = headers.clone();
                h_headers.insert(engine::CONNECTION, engine::HeaderValue::from_static("close"));
                let (c, u, l) = (client.clone(), items[idx].0.clone(), limiter.clone());
                let scratch = Arc::new(Stats::default());
                scratch.set_connections(1);
                set.spawn(async move {
                    (true, idx, fetch_hls_segment(c, idx, u, Vec::new(), h_headers, l, scratch, false, h_tok).await)
                });
            }
        }
        // Publish connection count only after refilling slots so UI never flickers on every segment finish.
        stats.set_connections((in_flight + active_hedges).min(workers));
        if next_write >= total_items {
            break;
        }
        enum WaitRes<T> {
            Cancelled,
            WriterStopped,
            Joined(Option<T>),
        }
        let need_hedge_tick = (tail_hedging && !seg_tokens.is_empty() && active_hedges < 4) || hol_waiting;
        let budget_notify = budget.as_ref().map(|b| b.changed.notified());
        let res = match (need_hedge_tick, budget_notify) {
            (true, Some(bn)) => tokio::select! {
                biased;
                _ = writer_stopped.cancelled() => WaitRes::WriterStopped,
                _ = cancel.cancelled() => WaitRes::Cancelled,
                next = set.join_next() => WaitRes::Joined(next),
                _ = bn => continue,
                _ = tokio::time::sleep(Duration::from_millis(400)) => continue,
            },
            (true, None) => tokio::select! {
                biased;
                _ = writer_stopped.cancelled() => WaitRes::WriterStopped,
                _ = cancel.cancelled() => WaitRes::Cancelled,
                next = set.join_next() => WaitRes::Joined(next),
                _ = tokio::time::sleep(Duration::from_millis(400)) => continue,
            },
            (false, Some(bn)) => tokio::select! {
                biased;
                _ = writer_stopped.cancelled() => WaitRes::WriterStopped,
                _ = cancel.cancelled() => WaitRes::Cancelled,
                next = set.join_next() => WaitRes::Joined(next),
                _ = bn => continue,
            },
            (false, None) => tokio::select! {
                biased;
                _ = writer_stopped.cancelled() => WaitRes::WriterStopped,
                _ = cancel.cancelled() => WaitRes::Cancelled,
                next = set.join_next() => WaitRes::Joined(next),
            },
        };
        let opt_joined = match res {
            WaitRes::Joined(j) => j,
            WaitRes::WriterStopped => {
                cancel.cancel();
                drop(write_tx.take());
                while set.join_next().await.is_some() {}
                stats.set_connections(0);
                stats.notify_progress();
                let err = match writer_done_rx.await {
                    Ok(Err(e)) => e,
                    _ => std::io::Error::other("disk writer stopped"),
                };
                return Err(err.into());
            }
            WaitRes::Cancelled => {
                // Every worker exits on `cancel.cancelled()` right away and returns its partial buffer.
                while let Some(joined) = set.join_next().await {
                    if let Ok((is_hedge, _, Ok((idx, buf, complete)))) = joined {
                        if idx < next_write || completed_in_run.contains(&idx) {
                            continue;
                        }
                        if complete {
                            completed_in_run.insert(idx);
                            if let Some((pt, _)) = seg_tokens.remove(&idx) {
                                pt.cancel();
                            }
                            if let Some(hts) = hedge_tokens.remove(&idx) {
                                for ht in hts {
                                    ht.cancel();
                                }
                            }
                            hedge_meta.remove(&idx);
                            pending_bytes += buf.len() as u64;
                            pending.insert(idx, buf);
                        } else if track_in_flight && !is_hedge && !buf.is_empty() {
                            partials.insert(idx, buf);
                        }
                    }
                }
                if let Some(tx) = &write_tx {
                    while let Some(chunk) = pending.remove(&next_write) {
                        let len = chunk.len() as u64;
                        pending_bytes = pending_bytes.saturating_sub(len);
                        written_bytes += len;
                        if has_init && next_write == 0 {
                            init_bytes = len;
                        } else {
                            media_segs_done += 1;
                            media_bytes_done += len;
                            media_secs_done += items[next_write].1;
                        }
                        next_write += 1;
                        if !tx
                            .send(
                                chunk,
                                next_write,
                                written_bytes,
                                init_bytes,
                                media_segs_done,
                                media_bytes_done,
                                media_secs_done,
                            )
                            .await
                        {
                            break;
                        }
                    }
                }
                stats.set_downloaded(written_bytes + pending_bytes + map_bytes(&partials));
                stats.set_connections(0);
                drop(write_tx.take());
                match writer_done_rx.await {
                    Ok(Ok(())) => {
                        stats.mark_range(0, written_bytes);
                        stats.notify_progress();
                        persist(
                            next_write,
                            written_bytes,
                            init_bytes,
                            media_segs_done,
                            media_bytes_done,
                            media_secs_done,
                        )?;
                        save_hls_pending(&hls_pending_path, &pending, &partials)?;
                        return Ok(Outcome::Paused);
                    }
                    Ok(Err(e)) => {
                        stats.notify_progress();
                        return Err(e.into());
                    }
                    Err(e) => {
                        stats.notify_progress();
                        return Err(std::io::Error::other(e.to_string()).into());
                    }
                }
            }
        };
        let Some(joined) = opt_joined else { break };
        let (is_hedge, task_idx, seg_res) = joined.map_err(|e| Error::External(e.to_string()))?;
        if !is_hedge {
            in_flight = in_flight.saturating_sub(1);
        } else {
            active_hedges = active_hedges.saturating_sub(1);
        }
        match seg_res {
            Ok((idx, buf, true)) => {
                if idx < next_write || !completed_in_run.insert(idx) {
                    if track_in_flight && !is_hedge && !buf.is_empty() {
                        stats.sub_downloaded(buf.len() as u64);
                    }
                    continue;
                }
                if let Some((pt, _)) = seg_tokens.remove(&idx) {
                    pt.cancel();
                }
                if let Some(hts) = hedge_tokens.remove(&idx) {
                    for ht in hts {
                        ht.cancel();
                    }
                }
                hedge_meta.remove(&idx);
                pending_bytes += buf.len() as u64;
                if is_hedge || !track_in_flight {
                    stats.add_downloaded(buf.len() as u64);
                }
                pending.insert(idx, buf);
                while let Some(chunk) = pending.remove(&next_write) {
                    let len = chunk.len() as u64;
                    pending_bytes = pending_bytes.saturating_sub(len);
                    written_bytes += len;
                    if has_init && next_write == 0 {
                        init_bytes = len;
                    } else {
                        media_segs_done += 1;
                        media_bytes_done += len;
                        media_secs_done += items[next_write].1;
                        let live_done = stats.downloaded();
                        stabilizer.sync_from_stats(&stats);
                        if !stabilizer.exact && (media_segs_done >= 8.min(total_items) as u64 || stats.total().is_none()) {
                            let est = estimate_total(media_bytes_done, media_segs_done, media_secs_done, init_bytes, live_done);
                            stabilizer.apply(&stats, est, true, live_done);
                        } else if live_done > stabilizer.last_total {
                            stabilizer.apply(&stats, live_done, !stabilizer.exact, live_done);
                        }
                    }
                    next_write += 1;
                    if let Some(tx) = &write_tx
                        && !tx.send(
                            chunk,
                            next_write,
                            written_bytes,
                            init_bytes,
                            media_segs_done,
                            media_bytes_done,
                            media_secs_done,
                        ).await
                    {
                        write_err = true;
                        break;
                    }
                }
                if write_err {
                    cancel.cancel();
                    drop(write_tx.take());
                    let err = match writer_done_rx.await {
                        Ok(Err(e)) => e,
                        _ => std::io::Error::other("disk writer stopped"),
                    };
                    return Err(err.into());
                }
                if next_enqueue < next_write {
                    next_enqueue = next_write;
                }
            }
            Ok((idx, buf, false)) => {
                if !is_hedge && track_in_flight && !buf.is_empty() {
                    if idx >= next_write && !completed_in_run.contains(&idx) {
                        partials.insert(idx, buf);
                    } else {
                        stats.sub_downloaded(buf.len() as u64);
                    }
                }
            }
            Err(e) => {
                if is_hedge || completed_in_run.contains(&task_idx) {
                    continue;
                }
                cancel.cancel();
                while let Some(joined) = set.join_next().await {
                    if let Ok((h, _, Ok((idx, buf, complete)))) = joined {
                        if idx < next_write || completed_in_run.contains(&idx) {
                            continue;
                        }
                        if complete {
                            completed_in_run.insert(idx);
                            pending_bytes += buf.len() as u64;
                            pending.insert(idx, buf);
                        } else if track_in_flight && !h && !buf.is_empty() {
                            partials.insert(idx, buf);
                        }
                    }
                }
                stats.set_downloaded(written_bytes + pending_bytes + map_bytes(&partials));
                stats.set_connections(0);
                drop(write_tx.take());
                match writer_done_rx.await {
                    Ok(Ok(())) => {
                        stats.mark_range(0, written_bytes);
                        if let Err(io_err) = persist(
                            next_write,
                            written_bytes,
                            init_bytes,
                            media_segs_done,
                            media_bytes_done,
                            media_secs_done,
                        ) {
                            stats.notify_progress();
                            return Err(io_err.into());
                        }
                        if let Err(io_err) = save_hls_pending(&hls_pending_path, &pending, &partials) {
                            stats.notify_progress();
                            return Err(io_err.into());
                        }
                    }
                    Ok(Err(io_err)) => {
                        stats.notify_progress();
                        return Err(io_err.into());
                    }
                    Err(_) => {}
                }
                stats.notify_progress();
                return Err(e);
            }
        }
    }

    drop(write_tx.take());
    writer_done_rx
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))??;
    let _ = std::fs::remove_file(&hls_meta_path);
    let _ = std::fs::remove_file(&hls_pending_path);
    std::fs::rename(&part_path, &track_path)?;
    stats.set_total(written_bytes);
    stats.set_downloaded(written_bytes);
    stats.set_connections(0);
    stats.mark_complete(written_bytes);
    Ok(Outcome::Done(track_path))
}

#[allow(clippy::too_many_arguments)]
async fn download_track_with_budget(
    client: &Client,
    url: &str,
    protocol: Option<&str>,
    resume_key: Option<String>,
    track_path: PathBuf,
    conns: usize,
    is_primary: bool,
    budget: Option<Arc<TrackBudget>>,
    headers: engine::HeaderMap,
    limiter: Arc<RateLimiter>,
    stats: Arc<Stats>,
    phase: Option<&phase::Phase>,
    cancel: CancellationToken,
) -> engine::Result<Outcome> {
    if track_path.exists() && !with_suffix(&track_path, ".part").exists() {
        let len = std::fs::metadata(&track_path)?.len();
        stats.set_total(len);
        stats.set_progress(len, 0, 0);
        stats.mark_complete(len);
        return Ok(Outcome::Done(track_path));
    }
    if matches!(protocol, Some("m3u8" | "m3u8_native")) {
        return download_hls_track_with_budget(client, url, resume_key.as_deref(), track_path, conns, is_primary, budget, headers, limiter, stats, phase, cancel).await;
    }
    let req = engine::Request {
        filename: None,
        connections: conns,
        headers,
        limiter: Some(limiter),
        key: resume_key,
        ..engine::Request::new(url, Target::File(track_path))
    };
    engine::download(client, &req, &stats, &cancel).await
}

async fn download_track(
    client: &Client,
    url: &str,
    protocol: Option<&str>,
    resume_key: Option<String>,
    track_path: PathBuf,
    conns: usize,
    headers: engine::HeaderMap,
    limiter: Arc<RateLimiter>,
    stats: Arc<Stats>,
    phase: Option<&phase::Phase>,
    cancel: CancellationToken,
) -> engine::Result<Outcome> {
    download_track_with_budget(client, url, protocol, resume_key, track_path, conns, true, None, headers, limiter, stats, phase, cancel).await
}

fn parse_num(s: &str) -> Option<u64> {
    let t = s.trim();
    t.parse::<u64>().ok().or_else(|| t.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0).map(|v| v as u64))
}

/// Maps yt-dlp `[Fixup...]` post-processor log lines to concise, specific UI labels.
fn fixup_status_label(line: &str) -> String {
    if line.starts_with("[FixupM3u8]") {
        let container = ["MKV", "MOV", "M4A", "MP4"]
            .into_iter()
            .find(|c| line.contains(&format!("in {c} container")))
            .unwrap_or("MP4");
        return format!("Converting stream to {container}");
    }
    if line.starts_with("[FixupM4a]") {
        return "Fixing audio container".into();
    }
    if line.starts_with("[FixupTimestamp]") {
        return "Fixing timestamps".into();
    }
    if line.starts_with("[FixupDuration]") || line.starts_with("[FixupForceDuration]") {
        return "Fixing video duration".into();
    }
    if line.starts_with("[FixupDuplicateMoov]") {
        return "Fixing duplicate metadata".into();
    }
    if line.starts_with("[FixupStretched]") {
        return "Fixing aspect ratio".into();
    }
    "Packaging video".into()
}

fn parse_progress_line(line: &str) -> Option<(&str, u64, u64, bool)> {
    let rest = line.strip_prefix("SDM_PROG:")?;
    let mut parts = rest.split(':');
    let fmt = parts.next()?.trim();
    let done = parse_num(parts.next()?)?;
    let total = parts.next().and_then(parse_num).unwrap_or(0);
    let est = parts.next().and_then(parse_num).unwrap_or(0);
    Some((fmt, done, total.max(est), total == 0 && est > 0))
}

async fn run_subprocess(
    client: &Client,
    ytdlp: &Path,
    ffmpeg: Option<&Path>,
    url: &str,
    raw_json: &[u8],
    known_track_sizes: HashMap<String, (u64, bool)>,
    hls_bg_probes: Vec<(String, String, engine::HeaderMap)>,
    conns: usize,
    format_expr: &str,
    headers: &[(String, String)],
    cookies: &str,
    dest: &Path,
    ext: &str,
    limiter: Arc<RateLimiter>,
    stats: Arc<Stats>,
    phase: Arc<phase::Phase>,
    base_received: u64,
    cancel: &CancellationToken,
) -> engine::Result<Outcome> {
    set_backend(&phase, phase::BACKEND_YTDLP);
    phase.set_step("yt-dlp", "Starting download");
    // `yt-dlp -o` treats `%` as template syntax unless doubled.
    let out_tmpl: OsString = dest.to_string_lossy().replace('%', "%%").into();
    let info_path = with_suffix(dest, ".sdm-info.json");
    let has_info_file = std::fs::write(&info_path, raw_json).is_ok();
    let _info_guard = has_info_file.then(|| TempFileGuard(info_path.clone()));
    let _ext_guard = limiter.register_external();
    let force_ipv4 = prefer_ipv4_for_ytdlp(url).await;

    let (bg_tx, mut bg_rx) = tokio::sync::mpsc::unbounded_channel::<(String, u64, bool)>();
    let bg_tok = cancel.child_token();
    let _bg_guard = CancelOnDrop(bg_tok.clone());
    for (fid, m3u8_url, h) in hls_bg_probes {
        let (cl, tx, tok) = (client.clone(), bg_tx.clone(), bg_tok.clone());
        tokio::spawn(async move {
            let opts = HlsSizeOpts {
                duration_hint: None,
                full_head_limit: Some(64),
                sample_head_budget: 32,
                soft_budget: Some(Duration::from_secs(4)),
                concurrency: 16,
            };
            if let Some((sz, approx)) =
                probe_hls_stream_size_with_opts(&cl, &m3u8_url, h, opts, &fid, Some(&tx), &tok).await
            {
                let _ = tx.send((fid, sz, approx));
            }
        });
    }
    drop(bg_tx);

    let mut printed_path: Option<PathBuf> = None;
    let mut track_sizes = known_track_sizes;
    let mut stabilizer = TotalStabilizer::from_stats(&stats);
    let mut current_fmt = String::new();
    let mut finished_bytes = 0u64;
    let mut cur_done = 0u64;
    let mut cum_received = base_received;
    let mut bg_open = true;
    let mut in_postprocess = false;

    let status = 'respawn: loop {
        let active_global = limiter.rate();
        let active_rate = limiter.subprocess_rate();
        // `yt-dlp --limit-rate` applies per fragment worker, so keep -N 1 when capped.
        let active_conns = if active_rate > 0 { 1 } else { conns.clamp(1, 32) };
        let mut cmd = Command::new(ytdlp);
        cmd.args([
            "--newline",
            "--no-playlist",
            "--no-warnings",
            "--no-quiet",
            "--no-simulate",
            "--no-mtime",
            "-N",
            &active_conns.to_string(),
            "-f",
            format_expr,
            "--print",
            "after_move:SDM_FILE:%(filepath)s",
            "--progress-template",
            "download:SDM_PROG:%(info.format_id|?)s:%(progress.downloaded_bytes|0)s:%(progress.total_bytes|0)s:%(progress.total_bytes_estimate|0)s",
        ]);
        if let Some(ff) = ffmpeg {
            cmd.arg("--ffmpeg-location").arg(ff);
        }
        if active_rate > 0 {
            cmd.args(["--limit-rate", &active_rate.to_string()]);
        }
        let _run_guard = apply_ytdlp_common(&mut cmd, ytdlp, url, headers, cookies, force_ipv4, true);
        if format_expr_has_multiaudio(format_expr) {
            cmd.arg("--audio-multistreams");
        }
        cmd.arg("-o").arg(&out_tmpl);
        if has_info_file {
            cmd.arg("--load-info-json").arg(&info_path);
        } else {
            cmd.arg("--").arg(url);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| Error::External(format!("failed to run yt-dlp: {e}")))?;
        let mut group_guard = ProcessGroupGuard(child.id());
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");

        let err_task = tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut reader = BufReader::new(stderr);
            let mut raw = Vec::new();
            let mut last = String::new();
            while reader.read_until(b'\n', &mut raw).await.unwrap_or(0) > 0 {
                let line = String::from_utf8_lossy(&raw).trim().to_string();
                raw.clear();
                if !line.is_empty() {
                    last = line;
                }
            }
            last
        });

        let mut stdout_reader = BufReader::new(stdout);
        let mut line_buf = Vec::new();
        let mut synced_child_done = false;
        let mut raw_done = 0u64;
        let mut pending_restart_at: Option<tokio::time::Instant> = None;
        let mut share_check = tokio::time::interval(Duration::from_secs(2));
        share_check.tick().await;
        let mut restart = false;

        loop {
            line_buf.clear();
            let global_changed = limiter.rate() != active_global;
            let rate_changed = limiter.subprocess_rate() != active_rate;
            if !in_postprocess && rate_changed {
                let wait = if global_changed { Duration::from_millis(350) } else { Duration::from_millis(1500) };
                let deadline = tokio::time::Instant::now() + wait;
                pending_restart_at = Some(pending_restart_at.map_or(deadline, |cur| cur.min(deadline)));
            } else {
                pending_restart_at = None;
            }
            let restart_sleep = async {
                match pending_restart_at {
                    Some(t) => tokio::time::sleep_until(t).await,
                    None => std::future::pending::<()>().await,
                }
            };
            let check_shares = !in_postprocess && active_global > 0 && pending_restart_at.is_none();

            enum Ev<T> {
                Cancel,
                Restart,
                RateChanged,
                ShareTick,
                Bg(Option<(String, u64, bool)>),
                Line(T),
            }
            let ev = tokio::select! {
                biased;
                _ = cancel.cancelled() => Ev::Cancel,
                _ = restart_sleep, if pending_restart_at.is_some() => Ev::Restart,
                _ = limiter.wait_change(), if !in_postprocess => Ev::RateChanged,
                _ = share_check.tick(), if check_shares => Ev::ShareTick,
                bg = bg_rx.recv(), if bg_open => Ev::Bg(bg),
                r = stdout_reader.read_until(b'\n', &mut line_buf) => Ev::Line(r),
            };
            match ev {
                Ev::Cancel => {
                    err_task.abort();
                    drop(group_guard);
                    let _ = child.wait().await;
                    return Ok(Outcome::Paused);
                }
                Ev::Restart => {
                    if !in_postprocess && limiter.subprocess_rate() != active_rate {
                        restart = true;
                        break;
                    }
                    pending_restart_at = None;
                    continue;
                }
                Ev::RateChanged => {
                    // Re-evaluate `global_changed` / `rate_changed` at top of loop.
                    continue;
                }
                Ev::ShareTick => {
                    // Re-evaluate whether a concurrent in-process download became idle.
                    continue;
                }
                Ev::Bg(bg) => {
                    match bg {
                        Some((fid, sz, approx)) => {
                            let keep_existing = track_sizes.get(&fid).is_some_and(|&(cur_sz, cur_ap)| !cur_ap && cur_sz >= sz);
                            if !keep_existing {
                                track_sizes.insert(fid, (sz, approx));
                            }
                            let total_done = finished_bytes + cur_done;
                            let cur_key = if track_sizes.contains_key(&current_fmt) { current_fmt.as_str() } else { "" };
                            if let Some(&(cur_sz, cur_ap)) = track_sizes.get(cur_key) {
                                let rem: u64 = track_sizes
                                    .iter()
                                    .filter(|(k, _)| k.as_str() != cur_key)
                                    .map(|(_, (s, _))| *s)
                                    .sum();
                                let sum = finished_bytes + cur_sz.max(cur_done) + rem;
                                stabilizer.apply(&stats, sum, cur_ap, total_done);
                            } else if track_sizes.len() == 1 {
                                let &(sz0, ap0) = track_sizes.values().next().unwrap();
                                stabilizer.apply(&stats, finished_bytes + sz0.max(cur_done), ap0, total_done);
                            }
                        }
                        None => bg_open = false,
                    }
                    continue;
                }
                Ev::Line(read_res) => match read_res {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let raw = String::from_utf8_lossy(&line_buf);
                        let l = raw.trim_end_matches(['\r', '\n']);
                        if let Some(p) = l.strip_prefix("SDM_FILE:") {
                            let trimmed = p.trim();
                            if !trimmed.is_empty() {
                                printed_path = Some(PathBuf::from(trimmed));
                            }
                        } else if l.starts_with("[Merger]") {
                            in_postprocess = true;
                            set_stage(&phase, phase::MERGING);
                            phase.set_step("ffmpeg", "Merging video & audio");
                            stats.set_progress(finished_bytes + cur_done, cum_received, 0);
                        } else if l.starts_with("[ExtractAudio]") {
                            in_postprocess = true;
                            set_stage(&phase, phase::MERGING);
                            phase.set_step("ffmpeg", "Extracting audio");
                            stats.set_progress(finished_bytes + cur_done, cum_received, 0);
                        } else if l.starts_with("[Fixup") {
                            in_postprocess = true;
                            set_stage(&phase, phase::MERGING);
                            phase.set_step("ffmpeg", fixup_status_label(l));
                            stats.set_progress(finished_bytes + cur_done, cum_received, 0);
                        } else if let Some((fmt, done, cur_total, cur_approx)) = parse_progress_line(l) {
                            phase.clear_detail();
                            if !current_fmt.is_empty() && fmt != current_fmt {
                                track_sizes.remove(&current_fmt);
                                finished_bytes += cur_done;
                                cur_done = 0;
                                raw_done = 0;
                                synced_child_done = true;
                            }
                            if fmt != current_fmt {
                                current_fmt = fmt.to_string();
                            }
                            if !synced_child_done {
                                // Seed from the resumed on-disk offset without spiking speed.
                                synced_child_done = true;
                                raw_done = done;
                                if done > cur_done {
                                    cur_done = done;
                                }
                            } else if done > raw_done {
                                cum_received += done - raw_done;
                                raw_done = done;
                                if done > cur_done {
                                    cur_done = done;
                                }
                            }
                            let total_done = finished_bytes + cur_done;
                            let cur_key = if track_sizes.contains_key(&current_fmt) { current_fmt.as_str() } else { "" };
                            let known = track_sizes.get(cur_key).copied();
                            let rem: u64 = track_sizes
                                .iter()
                                .filter(|(k, _)| k.as_str() != cur_key)
                                .map(|(_, (s, _))| *s)
                                .sum();
                            if let Some((known_sz, known_approx)) = known {
                                if !cur_approx && cur_total > 0 {
                                    track_sizes.insert(cur_key.to_string(), (cur_total, false));
                                    stabilizer.apply(&stats, finished_bytes + cur_total.max(cur_done) + rem, false, total_done);
                                } else if !known_approx {
                                    stabilizer.apply(&stats, finished_bytes + known_sz.max(cur_done) + rem, false, total_done);
                                } else if !bg_open && cur_total > 0 && cur_done >= (known_sz / 4).max(4 * 1024 * 1024) {
                                    let all_approx = rem > 0 || cur_approx;
                                    stabilizer.apply(&stats, finished_bytes + cur_total.max(cur_done) + rem, all_approx, total_done);
                                } else {
                                    stabilizer.apply(&stats, finished_bytes + known_sz.max(cur_done) + rem, true, total_done);
                                }
                            } else if cur_total > 0 && (!cur_approx || !bg_open || cur_done >= 8 * 1024 * 1024) {
                                let any_approx = cur_approx || rem > 0;
                                stabilizer.apply(&stats, finished_bytes + cur_total.max(cur_done) + rem, any_approx, total_done);
                            }
                            stats.set_progress(total_done, cum_received, active_conns);
                        }
                    }
                },
            }
        }

        if restart {
            err_task.abort();
            drop(group_guard);
            let _ = child.wait().await;
            let next_rate = limiter.subprocess_rate();
            let next_conns = if next_rate > 0 { 1 } else { conns.clamp(1, 32) };
            stats.set_progress(finished_bytes + cur_done, cum_received, next_conns);
            continue 'respawn;
        }

        let exit_status = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                err_task.abort();
                drop(group_guard);
                let _ = child.wait().await;
                return Ok(Outcome::Paused);
            }
            s = child.wait() => {
                group_guard.0 = None;
                s.map_err(|e| Error::External(format!("yt-dlp wait failed: {e}")))?
            }
        };
        set_stage(&phase, phase::IDLE);
        let last_err = err_task.await.unwrap_or_default();
        break 'respawn (exit_status, last_err);
    };
    let (status, last_err) = status;
    if !status.success() {
        let clean = last_err.trim().strip_prefix("ERROR:").unwrap_or(last_err.trim()).trim();
        return Err(Error::External(if clean.is_empty() { "yt-dlp failed".into() } else { clean.to_string() }));
    }

    let final_path = if let Some(p) = printed_path.filter(|p| p.exists()) {
        p
    } else if dest.exists() {
        dest.to_path_buf()
    } else {
        // Fallback if ffmpeg/yt-dlp switched container (e.g. mkv for incompatible codecs).
        ["mkv", "mp4", "webm", "m4a", ext]
            .into_iter()
            .map(|e| dest.with_extension(e))
            .find(|p| p.exists())
            .unwrap_or_else(|| dest.to_path_buf())
    };
    remove_owned_dest_lock(dest, true);
    if let Ok(m) = std::fs::metadata(&final_path) {
        let len = m.len();
        stats.set_total(len);
        stats.set_progress(len, cum_received, 0);
    }
    Ok(Outcome::Done(final_path))
}

fn seed_track_stats(path: &Path, stats: &Stats) {
    if path.exists() && !with_suffix(path, ".part").exists() {
        if let Ok(m) = std::fs::metadata(path) {
            stats.set_total(m.len());
            stats.set_downloaded(m.len());
        }
    } else if let Some((done, est)) = engine::saved_progress(path).or_else(|| saved_progress(path)) {
        if est > 0 && stats.total().is_none() {
            stats.set_total_approx(est, true);
        }
        stats.set_downloaded(done);
    }
}

struct ProgressPoller {
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl ProgressPoller {
    fn start(target: Arc<Stats>, sources: Vec<Arc<Stats>>) -> Self {
        let stop = CancellationToken::new();
        let tok = stop.clone();
        let initial_floor = target.downloaded();
        let task = tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_millis(100));
            let mut activated = false;
            let mut floor = initial_floor;
            loop {
                tokio::select! {
                    _ = tok.cancelled() => break,
                    _ = iv.tick() => {
                        let done: u64 = sources.iter().map(|s| s.downloaded()).sum();
                        let recv: u64 = sources.iter().map(|s| s.received()).sum();
                        let conns: usize = sources.iter().map(|s| s.connections()).sum();
                        if done > 0 || recv > 0 {
                            activated = true;
                        }
                        if done >= floor {
                            floor = 0;
                        }
                        // Hold `floor` while sibling tracks are still probing saved `.part` progress
                        // (`recv == 0`), so a fast completed track cannot briefly drop combined MB.
                        let shown_done = if done < floor && recv == 0 { floor } else { done };
                        if sources.iter().all(|s| s.total().is_some()) {
                            let total: u64 = sources.iter().filter_map(|s| s.total()).sum();
                            let approx = sources.iter().any(|s| s.is_total_approx());
                            target.set_total_approx(total.max(shown_done), approx);
                        }
                        if activated {
                            target.set_progress(shown_done, recv, conns);
                        }
                    }
                }
            }
        });
        Self { stop, task }
    }

    async fn finish(self) {
        self.stop.cancel();
        let _ = self.task.await;
    }
}

/// Download a video/audio page URL via the hybrid `yt-dlp` + `engine` + `ffmpeg` pipeline.
pub async fn download(
    client: &Client,
    url: &str,
    target: Target,
    conns: usize,
    opts: VideoDownloadOpts,
    headers: Vec<(String, String)>,
    limiter: Arc<RateLimiter>,
    stats: Arc<Stats>,
    phase: Arc<phase::Phase>,
    cancel: CancellationToken,
) -> engine::Result<Outcome> {
    let (ytdlp, ffmpeg) = match ensure_tools(client, true, &phase, &cancel).await {
        Ok(t) => t,
        Err(Error::External(m)) if m == "Paused" && cancel.is_cancelled() => return Ok(Outcome::Paused),
        Err(e) => return Err(e),
    };
    download_with_tools(client, &ytdlp, ffmpeg.as_deref(), url, target, conns, opts, headers, limiter, stats, phase, cancel).await
}

fn is_native_unsupported(e: &Error) -> bool {
    matches!(e, Error::External(m) if m == "unsupported hls manifest")
}

fn is_url_expiry(e: &Error) -> bool {
    matches!(e, Error::LinkExpired) || matches!(e, Error::Http(s) if matches!(s.as_u16(), 403 | 404 | 410))
}

fn is_http_403(e: &Error) -> bool {
    matches!(e, Error::LinkExpired) || matches!(e, Error::Http(s) if s.as_u16() == 403)
}

fn is_loopback_url(url: &str) -> bool {
    engine::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|h| h == "localhost" || h == "127.0.0.1" || h == "::1" || h == "[::1]")
}

fn is_url_past_expiry(url: &str) -> bool {
    let Ok(parsed) = engine::Url::parse(url) else {
        return false;
    };
    let Some((_, val)) = parsed.query_pairs().find(|(k, _)| k == "expire") else {
        return false;
    };
    let Ok(exp) = val.parse::<u64>() else {
        return false;
    };
    let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
        return false;
    };
    now.as_secs() >= exp.saturating_sub(5)
}

#[allow(clippy::too_many_arguments)]
fn unique_track_path_and_key(
    dest: &Path,
    prefix: &str,
    fid: &str,
    f_ext: &str,
    idx: usize,
    base_key: Option<String>,
    used_paths: &mut HashSet<PathBuf>,
    used_keys: &mut HashSet<String>,
) -> (PathBuf, Option<String>) {
    let mut path = with_suffix(dest, &format!(".sdm-{prefix}.{fid}.{f_ext}"));
    if !used_paths.insert(path.clone()) {
        path = with_suffix(dest, &format!(".sdm-{prefix}.{fid}-{idx}.{f_ext}"));
        let mut n = idx + 1;
        while !used_paths.insert(path.clone()) {
            path = with_suffix(dest, &format!(".sdm-{prefix}.{fid}-{n}.{f_ext}"));
            n += 1;
        }
    }
    let key = base_key.map(|k| {
        if used_keys.insert(k.clone()) {
            k
        } else {
            let mut candidate = format!("{k}:{idx}");
            let mut n = idx + 1;
            while !used_keys.insert(candidate.clone()) {
                candidate = format!("{k}:{n}");
                n += 1;
            }
            candidate
        }
    });
    (path, key)
}

/// Wait out the site's post-extraction cooldown (YouTube TV client rejects googlevideo requests
/// in the first ~4-5s after extraction with 403) before retrying the same extracted URLs.
fn cooldown_delay(urls: &[&str], extracted_at: Option<std::time::Instant>) -> Option<Duration> {
    if urls.iter().any(|u| is_url_past_expiry(u)) {
        return None;
    }
    if urls.iter().any(|u| is_loopback_url(u)) {
        return Some(Duration::from_millis(25));
    }
    let target = Duration::from_millis(5500);
    let wait = match extracted_at {
        Some(t) => target.saturating_sub(t.elapsed()).max(Duration::from_millis(500)),
        None => Duration::from_secs(5),
    };
    Some(wait)
}

async fn wait_cooldown(wait: Duration, phase: &phase::Phase, cancel: &CancellationToken) -> bool {
    set_stage(phase, phase::EXTRACTING);
    let deadline = std::time::Instant::now() + wait;
    loop {
        let rem = deadline.saturating_duration_since(std::time::Instant::now());
        if rem.is_zero() {
            return true;
        }
        let secs = rem.as_secs() + u64::from(rem.subsec_millis() > 0);
        phase.set_step("SDM", format!("Site cooldown · retrying in {secs}s"));
        let step = rem.min(Duration::from_millis(500));
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                set_stage(phase, phase::IDLE);
                return false;
            }
            _ = tokio::time::sleep(step) => {}
        }
    }
}

fn remove_track_sidecars(path: &Path) {
    for ext in [".part", ".part.json", ".hls.json", ".hls.json.tmp", ".hls.pending", ".hls.pending.tmp"] {
        let _ = std::fs::remove_file(with_suffix(path, ext));
    }
}

fn track_meta_url(path: &Path) -> Option<String> {
    let bytes = std::fs::read(with_suffix(path, ".part.json")).ok()?;
    serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()?
        .get("url")?
        .as_str()
        .map(str::to_string)
}

fn hls_meta_key(path: &Path) -> Option<String> {
    let bytes = std::fs::read(with_suffix(path, ".hls.json")).ok()?;
    serde_json::from_slice::<HlsState>(&bytes).ok().map(|s| s.key)
}

/// Migrate pre-Y3 `.sdm-v.{ext}` / `.sdm-a.{ext}` track files to format-scoped paths
/// when the resume key (or exact byte length for completed tracks) matches and yields more progress.
fn adopt_legacy_track(new_path: &Path, legacy_path: &Path, expected_key: Option<&str>, exact_size: Option<u64>) {
    if new_path == legacy_path || (new_path.exists() && !with_suffix(new_path, ".part").exists()) {
        return;
    }
    let new_done = engine::saved_progress(new_path)
        .or_else(|| saved_progress(new_path))
        .map(|(d, _)| d)
        .unwrap_or(0);

    let leg_part = with_suffix(legacy_path, ".part");
    let leg_meta = with_suffix(legacy_path, ".part.json");
    if let Some(key) = expected_key {
        if leg_part.exists() && leg_meta.exists() && track_meta_url(legacy_path).as_deref() == Some(key) {
            let leg_done = engine::saved_progress(legacy_path).map(|(d, _)| d).unwrap_or(0);
            if leg_done > new_done {
                remove_track_sidecars(new_path);
                if std::fs::rename(&leg_part, with_suffix(new_path, ".part")).is_ok() {
                    let _ = std::fs::rename(&leg_meta, with_suffix(new_path, ".part.json"));
                }
            }
            return;
        }
        let leg_hls = with_suffix(legacy_path, ".hls.json");
        if leg_part.exists() && leg_hls.exists() && hls_meta_key(legacy_path).as_deref() == Some(key) {
            let leg_done = saved_progress(legacy_path).map(|(d, _)| d).unwrap_or(0);
            if leg_done > new_done {
                remove_track_sidecars(new_path);
                if std::fs::rename(&leg_part, with_suffix(new_path, ".part")).is_ok() {
                    let _ = std::fs::rename(&leg_hls, with_suffix(new_path, ".hls.json"));
                    let leg_pend = with_suffix(legacy_path, ".hls.pending");
                    if leg_pend.exists() {
                        let _ = std::fs::rename(leg_pend, with_suffix(new_path, ".hls.pending"));
                    }
                }
            }
            return;
        }
    }

    if legacy_path.exists() && !leg_part.exists() && !with_suffix(legacy_path, ".hls.json").exists() {
        if let Some(expected_sz) = exact_size {
            if std::fs::metadata(legacy_path).is_ok_and(|m| m.len() == expected_sz) {
                remove_track_sidecars(new_path);
                let _ = std::fs::rename(legacy_path, new_path);
            }
        }
    }
}

async fn download_with_tools(
    client: &Client,
    ytdlp: &Path,
    mut ffmpeg: Option<&Path>,
    url: &str,
    target: Target,
    conns: usize,
    opts: VideoDownloadOpts,
    headers: Vec<(String, String)>,
    limiter: Arc<RateLimiter>,
    stats: Arc<Stats>,
    phase: Arc<phase::Phase>,
    cancel: CancellationToken,
) -> engine::Result<Outcome> {
    let mut ytdlp_bin = ytdlp.to_path_buf();
    let prefs = &opts.prefs;
    let cookies = prefs.cookies.as_deref().unwrap_or("").trim().to_string();
    let fmt_expr = opts.format_expr.as_deref().unwrap_or(opts.quality.format_expr());
    let pre_primary = opts
        .pre_extract
        .as_deref()
        .and_then(|p| p.tracks.first().or(p.single.as_ref()));
    let pre_height_hint = pre_primary.and_then(|t| t.height);
    let pre_high_fps = pre_primary.and_then(|t| t.fps).is_some_and(|f| f >= 48.0);
    let pre_prefer_mp4 = opts.pre_extract.as_deref().is_some_and(|p| p.ext.eq_ignore_ascii_case("mp4"));
    let pre_audio_langs: Vec<String> = if !prefs.audio_langs.is_empty() {
        prefs.audio_langs.clone()
    } else {
        pre_extract_audio_langs(opts.pre_extract.as_deref())
    };
    let ytdlp_fmt_expr = ytdlp_format_expr_with_fallback(
        url,
        fmt_expr,
        opts.quality,
        pre_height_hint,
        pre_high_fps,
        pre_prefer_mp4,
        &pre_audio_langs,
    );
    let mut pre = opts.pre_extract.clone();
    let mut reserved_dest: Option<PathBuf> = match target {
        Target::File(ref p) => {
            if let Some(dir) = p.parent() {
                std::fs::create_dir_all(dir)?;
            }
            Some(p.clone())
        }
        Target::Dir(ref d) => {
            std::fs::create_dir_all(d)?;
            None
        }
    };

    // Fetch subtitles & thumbnail once in parallel while media downloads so post-processing adds 0ms wait.
    let mut sub_task = (!prefs.subtitles.is_empty()).then(|| {
        let c = client.clone();
        let h = headers.clone();
        let subs = prefs.subtitles.clone();
        let tok = cancel.clone();
        tokio::spawn(async move { fetch_subtitles_parallel(&c, &h, &subs, &tok).await })
    });
    let mut thumb_task = (prefs.embed_thumbnail && opts.thumbnail.is_none())
        .then(|| prefs.thumbnail_url.clone())
        .flatten()
        .map(|u| {
            let c = client.clone();
            tokio::spawn(async move { fetch_thumbnail(&c, &u).await.map(Arc::new) })
        });

    let resolve_extras = |sub_task: Option<tokio::task::JoinHandle<Vec<(String, String, Vec<u8>)>>>,
                          thumb_task: Option<tokio::task::JoinHandle<Option<Arc<ThumbData>>>>,
                          cached_thumb: Option<Arc<ThumbData>>| async move {
        let sub_files = match sub_task {
            Some(t) => t.await.unwrap_or_default(),
            None => Vec::new(),
        };
        let thumb_data = match (cached_thumb, thumb_task) {
            (Some(t), _) => Some(t),
            (None, Some(t)) => t.await.ok().flatten(),
            (None, None) => None,
        };
        (sub_files, thumb_data)
    };

    let mut chapters_owned: Vec<(f64, f64, String)> = if prefs.embed_chapters { prefs.chapters.clone() } else { Vec::new() };
    let mut meta_owned: Option<(String, Option<String>)> = prefs.embed_metadata.clone();
    let mut lazy_needs_mkv = false;
    let mut prior_received = 0u64;
    let mut refreshes_left = 1u8;
    let mut cooldown_retried = false;
    let mut skip_innertube = false;
    let mut extracted_at: Option<std::time::Instant> = None;
    let mut last_track_paths: Vec<PathBuf> = Vec::new();

    let (extract_id, ext, dest, raw_json, known_track_sizes, hls_bg_probes, base_received) = loop {
        let (extract_id, title, raw_ext, tracks, single_opt, raw_json) = if let Some(cached) = pre.take() {
            (cached.id.clone(), cached.title.clone(), cached.ext.clone(), cached.tracks.clone(), cached.single.clone(), cached.raw_json.clone())
        } else {
            cooldown_retried = false;
            set_stage(&phase, phase::EXTRACTING);
            let Some((extract, raw_json)) =
                extract_json(client, &mut ytdlp_bin, url, fmt_expr, &ytdlp_fmt_expr, &headers, &cookies, skip_innertube, &phase, &cancel).await?
            else {
                set_stage(&phase, phase::IDLE);
                return Ok(Outcome::Paused);
            };
            extracted_at = Some(std::time::Instant::now());
            let ext = extract.ext.clone().unwrap_or_else(|| if opts.quality == Quality::Audio { "m4a".into() } else { "mp4".into() });
            if let Some(u) = extract.thumbnail.clone().filter(|s| s.starts_with("http://") || s.starts_with("https://")) {
                stats.set_thumb_url(u.clone());
                if prefs.embed_thumbnail && opts.thumbnail.is_none() && thumb_task.is_none() {
                    let c = client.clone();
                    thumb_task = Some(tokio::spawn(async move { fetch_thumbnail(&c, &u).await.map(Arc::new) }));
                }
            }
            let title = extract.title.clone().unwrap_or_else(|| engine::name_from_url(url));
            if prefs.embed_chapters && chapters_owned.is_empty() {
                let (_, raw_ch) = build_chapters(&extract);
                if !raw_ch.is_empty() {
                    chapters_owned = raw_ch;
                }
            }
            if meta_owned.is_none() && (prefs.embed_thumbnail || prefs.embed_subtitles || prefs.embed_chapters) {
                let artist = extract.channel.clone().or_else(|| extract.uploader.clone()).filter(|s| !s.trim().is_empty());
                meta_owned = Some((title.clone(), artist));
            }
            if prefs.embed_subtitles && prefs.subtitles.is_empty() && sub_task.is_none() {
                let avail = build_subtitles(&extract);
                if let Some(sub) = avail
                    .iter()
                    .find(|s| s.lang.eq_ignore_ascii_case("en"))
                    .or_else(|| avail.iter().find(|s| s.lang.to_ascii_lowercase().starts_with("en-")))
                {
                    let picked = sub
                        .srt_url
                        .as_ref()
                        .map(|u| ("srt", u))
                        .or_else(|| sub.vtt_url.as_ref().map(|u| ("vtt", u)));
                    if let Some((sext, surl)) = picked {
                        if sext != "vtt" {
                            lazy_needs_mkv = true;
                        }
                        let c = client.clone();
                        let h = headers.clone();
                        let dl = vec![SubtitleDownload { lang: sub.lang.clone(), ext: sext.to_string(), url: surl.clone() }];
                        let tok = cancel.clone();
                        sub_task = Some(tokio::spawn(async move { fetch_subtitles_parallel(&c, &h, &dl, &tok).await }));
                    }
                }
            }
            let tracks = extract.requested_formats.clone().unwrap_or_default();
            let fallback_fid = extract.formats.as_deref().and_then(|fs| fs.first()).and_then(|f| f.format_id.clone());
            let single = (tracks.is_empty()).then(|| FormatInfo {
                format_id: fallback_fid,
                url: extract.url.clone(),
                ext: Some(ext.clone()),
                protocol: extract.protocol.clone(),
                filesize: extract.filesize,
                filesize_approx: extract.filesize_approx,
                vcodec: None,
                acodec: None,
                width: None,
                height: None,
                fps: None,
                tbr: None,
                abr: None,
                format_note: None,
                http_headers: extract.http_headers.clone(),
                cookies: extract.cookies.clone(),
                unauthenticated: extract.unauthenticated,
                language: None,
                language_preference: None,
            });
            (extract.id, title, ext, tracks, single, raw_json)
        };

        let needs_mkv = raw_ext == "webm"
            && (prefs.embed_thumbnail
                || (prefs.embed_subtitles && (lazy_needs_mkv || prefs.subtitles.iter().any(|s| s.ext != "vtt"))));
        let ext = if needs_mkv { "mkv".to_string() } else { raw_ext.clone() };

        let dest = match (&target, &reserved_dest) {
            (Target::Dir(d), Some(old_p))
                if !old_p.exists()
                    && !with_suffix(old_p, ".part").exists()
                    && old_p.extension().and_then(|s| s.to_str()).is_none_or(|e| !e.eq_ignore_ascii_case(&ext)) =>
            {
                // Release only our exact lock file and exact temp track files created
                // in the prior attempt (never scanning the folder by filename prefix)
                // before reserving the updated container path (e.g. `.mp4` -> `.mkv`).
                remove_owned_dest_lock(old_p, true);
                discard_exact_track_files(&mut last_track_paths);
                let stem_title = prefs.filename_stem.as_deref().filter(|s| !s.is_empty()).unwrap_or(&title);
                let picked = reserve_unique_dest(d, stem_title, &ext)?;
                reserved_dest = Some(picked.clone());
                picked
            }
            (_, Some(p)) => p.clone(),
            (Target::Dir(d), None) => {
                let stem_title = prefs.filename_stem.as_deref().filter(|s| !s.is_empty()).unwrap_or(&title);
                let picked = reserve_unique_dest(d, stem_title, &ext)?;
                reserved_dest = Some(picked.clone());
                picked
            }
            (Target::File(_), None) => unreachable!(),
        };

        let fmt_effective_size = |f: &FormatInfo| -> (Option<(u64, bool)>, bool) {
            let mut sz = f.size_hint();
            let mut skip_native = false;
            if matches!(f.protocol.as_deref(), Some("m3u8" | "m3u8_native"))
                && let Some(u) = f.url.as_deref()
                && let Some((sub_only, cached_sz)) = cached_hls_meta(u)
            {
                skip_native = sub_only;
                if sz.is_none_or(|(_, ap)| ap)
                    && let Some(cs) = cached_sz
                {
                    sz = Some(cs);
                }
            }
            (sz, skip_native)
        };
        let mut skip_native_hls = false;
        let (est_total, est_approx) = if tracks.len() >= 2 {
            let mut sum = 0u64;
            let mut approx = false;
            let mut all_known = true;
            for t in &tracks {
                let (sz, sub) = fmt_effective_size(t);
                skip_native_hls |= sub;
                match sz {
                    Some((v, ap)) => {
                        sum += v;
                        approx |= ap;
                    }
                    None => all_known = false,
                }
            }
            if all_known { (Some(sum), approx) } else { (None, false) }
        } else if let Some(s) = &single_opt {
            let (sz, sub0) = fmt_effective_size(s);
            skip_native_hls = sub0;
            sz.map(|(v, ap)| (Some(v), ap)).unwrap_or((None, false))
        } else {
            (None, false)
        };
        let mut known_track_sizes: HashMap<String, (u64, bool)> = HashMap::new();
        let mut hls_bg_probes: Vec<(String, String, engine::HeaderMap)> = Vec::new();
        for (idx, t) in tracks.iter().enumerate() {
            let key = format!("{idx}:{}", t.format_id.as_deref().unwrap_or_default());
            let (sz_opt, _) = fmt_effective_size(t);
            if let Some((sz, ap)) = sz_opt {
                known_track_sizes.insert(key.clone(), (sz, ap));
            }
            if matches!(t.protocol.as_deref(), Some("m3u8" | "m3u8_native"))
                && sz_opt.is_none_or(|(_, ap)| ap)
                && let Some(u) = t.url.as_deref()
            {
                hls_bg_probes.push((
                    key,
                    u.to_string(),
                    format_headers_with_cookies(&headers, t.http_headers.as_ref(), t.cookies.as_deref(), t.unauthenticated),
                ));
            }
        }
        if tracks.is_empty()
            && let Some(ref s) = single_opt
        {
            let key = s.format_id.clone().unwrap_or_default();
            let (sz_opt, _) = fmt_effective_size(s);
            if let Some((sz, ap)) = sz_opt {
                known_track_sizes.insert(key.clone(), (sz, ap));
            }
            if matches!(s.protocol.as_deref(), Some("m3u8" | "m3u8_native"))
                && sz_opt.is_none_or(|(_, ap)| ap)
                && let Some(u) = s.url.as_deref()
            {
                hls_bg_probes.push((
                    key,
                    u.to_string(),
                    format_headers_with_cookies(&headers, s.http_headers.as_ref(), s.cookies.as_deref(), s.unauthenticated),
                ));
            }
        }

        let filename = dest.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "video.mp4".into());
        stats.set_info(Info { path: dest.clone(), filename, total: est_total });
        if let Some(t) = est_total {
            stats.set_total_approx(t, est_approx);
        }
        set_stage(&phase, phase::IDLE);

        let make_key = |fmt: &FormatInfo, tag: &str| {
            extract_id
                .as_deref()
                .zip(fmt.format_id.as_deref())
                .map(|(vid, fid)| format!("ytdlp:{vid}:{fid}:{tag}"))
        };

        // Tier 1 / Tier 2: direct HTTP/HTTPS and unencrypted VOD HLS track(s) run natively in Rust.
        if !skip_native_hls && tracks.len() >= 2 && tracks.iter().all(|t| t.is_http_or_hls()) {
            let is_hls = tracks.iter().any(|t| matches!(t.protocol.as_deref(), Some("m3u8" | "m3u8_native")));
            set_backend(&phase, if is_hls { phase::BACKEND_SDM_HLS } else { phase::BACKEND_SDM });

            let mut track_paths: Vec<PathBuf> = Vec::with_capacity(tracks.len());
            let mut track_stats: Vec<Arc<Stats>> = Vec::with_capacity(tracks.len());
            let mut set: tokio::task::JoinSet<(usize, engine::Result<Outcome>)> = tokio::task::JoinSet::new();
            let attempt_cancel = cancel.child_token();
            let v_conns = conns.clamp(1, 32);
            let a_conns = v_conns.min(4);
            let budget = TrackBudget::new(v_conns, tracks.len());

            let mut used_paths: HashSet<PathBuf> = HashSet::with_capacity(tracks.len());
            let mut used_keys: HashSet<String> = HashSet::with_capacity(tracks.len());
            let mut planned: Vec<(PathBuf, Option<String>, usize)> = Vec::with_capacity(tracks.len());
            for (idx, fmt) in tracks.iter().enumerate() {
                let is_video = idx == 0;
                let fid = engine::sanitize(fmt.format_id.as_deref().unwrap_or(if is_video { "v" } else { "a" }));
                let f_ext = fmt.ext.as_deref().unwrap_or(if is_video { "mp4" } else { "m4a" });
                let prefix = if is_video { "v" } else { "a" };
                let (t_path, t_key) = unique_track_path_and_key(
                    &dest,
                    prefix,
                    &fid,
                    f_ext,
                    idx,
                    make_key(fmt, prefix),
                    &mut used_paths,
                    &mut used_keys,
                );
                planned.push((t_path, t_key, idx));
            }
            // Discard any stale temp tracks from a previous failed attempt whose
            // path is no longer reused by this attempt (e.g. format-ID fallback
            // `312+234` -> `299+140` within the same container).
            if !last_track_paths.is_empty() {
                let mut stale: Vec<PathBuf> = last_track_paths.drain(..).filter(|p| !used_paths.contains(p)).collect();
                discard_exact_track_files(&mut stale);
            }
            let mut track_handles: Vec<engine::TrackHandle> = Vec::with_capacity(planned.len());
            for (t_path, t_key, idx) in planned {
                let fmt = &tracks[idx];
                let is_video = idx == 0;
                let f_ext = fmt.ext.as_deref().unwrap_or(if is_video { "mp4" } else { "m4a" });
                let prefix = if is_video { "v" } else { "a" };
                if tracks.len() == 2 {
                    adopt_legacy_track(&t_path, &with_suffix(&dest, &format!(".sdm-{prefix}.{f_ext}")), t_key.as_deref(), fmt.filesize);
                }
                let st = Arc::new(Stats::default());
                if let Some((sz, ap)) = fmt.size_hint() {
                    st.set_total_approx(sz, ap);
                }
                seed_track_stats(&t_path, &st);
                track_handles.push(engine::TrackHandle {
                    is_video,
                    is_hls: matches!(fmt.protocol.as_deref(), Some("m3u8" | "m3u8_native")),
                    path: t_path.clone(),
                    ext: f_ext.to_ascii_lowercase(),
                    lang: fmt.language.clone(),
                    stats: st.clone(),
                });
                track_paths.push(t_path.clone());
                track_stats.push(st.clone());

                let c = client.clone();
                let u = fmt.url.clone().unwrap_or_default();
                let proto = fmt.protocol.clone();
                let hdrs = format_headers_with_cookies(&headers, fmt.http_headers.as_ref(), fmt.cookies.as_deref(), fmt.unauthenticated);
                let lim = limiter.clone();
                let ph = phase.clone();
                let tok = attempt_cancel.clone();
                let tc = if is_video { v_conns } else { a_conns };
                let bud = budget.clone();
                set.spawn(async move {
                    let _guard = TrackBudgetGuard { budget: bud.clone(), is_primary: is_video };
                    let res = download_track_with_budget(&c, &u, proto.as_deref(), t_key, t_path, tc, is_video, Some(bud), hdrs, lim, st, Some(&ph), tok).await;
                    (idx, res)
                });
            }
            stats.set_tracks(track_handles);

            let poller = ProgressPoller::start(stats.clone(), track_stats.clone());
            let mut results: Vec<Option<engine::Result<Outcome>>> = (0..tracks.len()).map(|_| None).collect();
            let mut first_err: Option<Error> = None;
            let mut first_io_err: Option<Error> = None;
            while let Some(joined) = set.join_next().await {
                match joined {
                    Ok((idx, Err(e))) => {
                        if matches!(&e, Error::Io(_) | Error::DiskFull { .. }) {
                            if first_io_err.is_none() {
                                first_io_err = Some(e);
                            }
                        } else if first_err.is_none() {
                            first_err = Some(e);
                        }
                        // Cancel sibling tracks immediately so they flush resumable state
                        // instead of delaying failure recovery until siblings finish.
                        attempt_cancel.cancel();
                        results[idx] = Some(Ok(Outcome::Paused));
                    }
                    Ok((idx, Ok(out))) => {
                        results[idx] = Some(Ok(out));
                    }
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(Error::External(format!("track task failed: {e}")));
                            attempt_cancel.cancel();
                        }
                    }
                }
            }
            poller.finish().await;
            let iter_recv: u64 = track_stats.iter().map(|s| s.received()).sum();
            prior_received += iter_recv;
            let sum_done: u64 = track_stats.iter().map(|s| s.downloaded()).sum();
            if sum_done > 0 || prior_received > 0 {
                stats.set_progress(sum_done, prior_received, 0);
            } else {
                stats.set_connections(0);
            }

            // Disk and checkpoint persistence failures always take precedence over user
            // cancellation and earlier network errors so lost checkpoints never report Paused.
            if let Some(io_err) = first_io_err {
                return Err(io_err);
            }
            if cancel.is_cancelled() {
                return Ok(Outcome::Paused);
            }
            if let Some(e) = first_err {
                let urls: Vec<&str> = tracks.iter().map(|t| t.url.as_deref().unwrap_or("")).collect();
                if is_http_403(&e) && !cooldown_retried {
                    if let Some(wait) = cooldown_delay(&urls, extracted_at) {
                        cooldown_retried = true;
                        if !wait_cooldown(wait, &phase, &cancel).await {
                            return Ok(Outcome::Paused);
                        }
                        pre = Some(Arc::new(PreExtracted {
                            id: extract_id,
                            title,
                            ext: raw_ext,
                            tracks,
                            single: single_opt,
                            raw_json,
                        }));
                        continue;
                    }
                }
                if is_url_expiry(&e) && refreshes_left > 0 {
                    refreshes_left -= 1;
                    skip_innertube = true;
                    last_track_paths = track_paths;
                    continue;
                }
                if is_native_unsupported(&e) {
                    discard_exact_track_files(&mut track_paths);
                    break (extract_id, ext, dest, raw_json, known_track_sizes, hls_bg_probes, prior_received);
                }
                return Err(e);
            }
            let mut done_paths = Vec::with_capacity(results.len());
            for r in results {
                match r {
                    Some(Ok(Outcome::Done(p))) => done_paths.push(p),
                    _ => return Ok(Outcome::Paused),
                }
            }
            let vp = done_paths[0].clone();
            let audio_inputs: Vec<(PathBuf, String, String)> = done_paths
                .into_iter()
                .skip(1)
                .zip(tracks.iter().skip(1))
                .map(|(p, fmt)| {
                    let lang = fmt.language.clone().unwrap_or_default();
                    let name = clean_audio_name(fmt.format_note.as_deref(), if lang.is_empty() { "und" } else { &lang });
                    (p, lang, name)
                })
                .collect();
            let owned_ff;
            if ffmpeg.is_none() {
                let (_, ff) = ensure_tools(client, true, &phase, &cancel).await?;
                owned_ff = ff;
                ffmpeg = owned_ff.as_deref();
            }
            set_stage(&phase, phase::MERGING);
            let ff = ffmpeg.ok_or_else(|| Error::External("ffmpeg not found".into()))?;
            let (sub_files, thumb_data) = resolve_extras(sub_task, thumb_task, opts.thumbnail.clone()).await;
            return finish_mux(
                ff,
                MuxInputs::Multi { video: &vp, audios: &audio_inputs },
                &dest,
                &ext,
                &sub_files,
                thumb_data.as_deref(),
                prefs,
                &chapters_owned,
                meta_owned.as_ref(),
                true,
                false,
                true,
                prior_received,
                &stats,
                &phase,
                &cancel,
            )
            .await;
        } else if !skip_native_hls && tracks.is_empty() && single_opt.as_ref().is_some_and(FormatInfo::is_http_or_hls) {
            discard_exact_track_files(&mut last_track_paths);
            let s = single_opt.as_ref().unwrap();
            let is_hls = matches!(s.protocol.as_deref(), Some("m3u8" | "m3u8_native"));
            set_backend(&phase, if is_hls { phase::BACKEND_SDM_HLS } else { phase::BACKEND_SDM });
            let sub = Arc::new(Stats::default());
            if let Some(sz) = est_total {
                sub.set_total_approx(sz, est_approx);
            }
            seed_track_stats(&dest, &sub);
            let single_key = extract_id
                .as_deref()
                .map(|id| format!("ytdlp:{id}:single:{}", s.format_id.as_deref().unwrap_or(fmt_expr)));
            let has_video = s.has_video() || !matches!(ext.as_str(), "m4a" | "mp3" | "opus" | "aac" | "ogg");
            stats.set_tracks(vec![engine::TrackHandle {
                is_video: has_video,
                is_hls,
                path: dest.clone(),
                ext: ext.to_ascii_lowercase(),
                lang: None,
                stats: sub.clone(),
            }]);
            let poller = ProgressPoller::start(stats.clone(), vec![sub.clone()]);
            let res = download_track(
                client,
                s.url.as_deref().unwrap(),
                s.protocol.as_deref(),
                single_key,
                dest.clone(),
                conns.clamp(1, 32),
                format_headers_with_cookies(&headers, s.http_headers.as_ref(), s.cookies.as_deref(), s.unauthenticated),
                limiter.clone(),
                sub.clone(),
                Some(&phase),
                cancel.clone(),
            )
            .await;
            poller.finish().await;
            prior_received += sub.received();
            let sub_done = sub.downloaded();
            if sub_done > 0 || prior_received > 0 {
                stats.set_progress(sub_done, prior_received, 0);
            } else {
                stats.set_connections(0);
            }

            match res {
                Ok(Outcome::Done(p)) => {
                    remove_owned_dest_lock(&dest, true);
                    if let Some(t) = sub.total() {
                        stats.set_total_approx(t, sub.is_total_approx());
                    }
                    let (sub_files, thumb_data) = resolve_extras(sub_task, thumb_task, opts.thumbnail.clone()).await;
                    let has_video = s.has_video() || !matches!(ext.as_str(), "m4a" | "mp3" | "opus" | "aac" | "ogg");
                    return postprocess_single_media(
                        client,
                        ffmpeg,
                        &p,
                        &ext,
                        has_video,
                        &sub_files,
                        thumb_data,
                        prefs,
                        &chapters_owned,
                        meta_owned.as_ref(),
                        prior_received,
                        &stats,
                        &phase,
                        &cancel,
                    )
                    .await;
                }
                Ok(Outcome::Paused) => return Ok(Outcome::Paused),
                Err(e) => {
                    let urls = [single_opt.as_ref().and_then(|s| s.url.as_deref()).unwrap_or("")];
                    if is_http_403(&e) && !cooldown_retried {
                        if let Some(wait) = cooldown_delay(&urls, extracted_at) {
                            cooldown_retried = true;
                            if !wait_cooldown(wait, &phase, &cancel).await {
                                return Ok(Outcome::Paused);
                            }
                            pre = Some(Arc::new(PreExtracted {
                                id: extract_id,
                                title,
                                ext: raw_ext,
                                tracks,
                                single: single_opt,
                                raw_json,
                            }));
                            continue;
                        }
                    }
                    if is_url_expiry(&e) && refreshes_left > 0 {
                        refreshes_left -= 1;
                        skip_innertube = true;
                        continue;
                    }
                    if is_native_unsupported(&e) {
                        break (extract_id, ext, dest, raw_json, known_track_sizes, hls_bg_probes, prior_received);
                    }
                    return Err(e);
                }
            }
        } else {
            break (extract_id, ext, dest, raw_json, known_track_sizes, hls_bg_probes, prior_received);
        }
    };
    discard_exact_track_files(&mut last_track_paths);
    let _ = extract_id;

    // Tier 3: fallback to `yt-dlp` subprocess for protocols the native engine doesn't handle (e.g. encrypted HLS).
    let out = run_subprocess(
        client,
        &ytdlp_bin,
        ffmpeg,
        url,
        &raw_json,
        known_track_sizes,
        hls_bg_probes,
        conns,
        &ytdlp_fmt_expr,
        &headers,
        &cookies,
        &dest,
        &ext,
        limiter,
        stats.clone(),
        phase.clone(),
        base_received,
        &cancel,
    )
    .await;
    match out {
        Ok(Outcome::Done(final_p)) => {
            let (sub_files, thumb_data) = resolve_extras(sub_task, thumb_task, opts.thumbnail.clone()).await;
            let final_ext = final_p
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or(&ext)
                .to_string();
            let has_video = !matches!(final_ext.as_str(), "m4a" | "mp3" | "opus" | "aac" | "ogg");
            postprocess_single_media(
                client,
                ffmpeg,
                &final_p,
                &final_ext,
                has_video,
                &sub_files,
                thumb_data,
                prefs,
                &chapters_owned,
                meta_owned.as_ref(),
                base_received,
                &stats,
                &phase,
                &cancel,
            )
            .await
        }
        other => other,
    }
}

#[allow(clippy::too_many_arguments)]
async fn finish_mux(
    ffmpeg: &Path,
    inputs: MuxInputs<'_>,
    dest: &Path,
    ext: &str,
    sub_files: &[(String, String, Vec<u8>)],
    thumb_data: Option<&ThumbData>,
    prefs: &VideoPrefs,
    chapters_arg: &[(f64, f64, String)],
    meta_arg: Option<&(String, Option<String>)>,
    has_video: bool,
    faststart: bool,
    require_mux: bool,
    received: u64,
    stats: &Stats,
    phase: &phase::Phase,
    cancel: &CancellationToken,
) -> engine::Result<Outcome> {
    let has_thumb = prefs.embed_thumbnail && thumb_data.is_some() && container_supports_attached_pic(ext);
    let has_sub_embed = prefs.embed_subtitles && !sub_files.is_empty();
    let has_embeds = has_thumb || has_sub_embed || !chapters_arg.is_empty() || meta_arg.is_some();
    let is_two_track = matches!(inputs, MuxInputs::Multi { .. });
    let step_label = if is_two_track {
        "Merging video & audio".to_string()
    } else if faststart && matches!(ext, "mp4" | "m4a" | "mov") && require_mux {
        format!("Converting stream to {}", ext.to_ascii_uppercase())
    } else if has_sub_embed && !chapters_arg.is_empty() {
        "Embedding subtitles & chapters".to_string()
    } else if has_sub_embed {
        "Embedding subtitles".to_string()
    } else if !chapters_arg.is_empty() {
        "Embedding chapters".to_string()
    } else if has_thumb || meta_arg.is_some() {
        "Embedding metadata".to_string()
    } else {
        "Packaging video".to_string()
    };
    set_stage(phase, phase::MERGING);
    phase.set_step("ffmpeg", step_label);
    let embed_subs: &[(String, String, Vec<u8>)] = if has_sub_embed { sub_files } else { &[] };
    let thumb_slice = thumb_data.filter(|_| has_thumb).map(|t| (t.encoded.as_slice(), t.mime));

    let res = mux_and_embed(
        ffmpeg,
        inputs,
        dest,
        ext,
        embed_subs,
        thumb_slice,
        chapters_arg,
        meta_arg,
        has_video,
        faststart,
        cancel,
    )
    .await;

    let mut subs_embedded = has_sub_embed;
    let res = match res {
        Ok(v) => Ok(v),
        Err(_) if require_mux && has_embeds => {
            subs_embedded = false;
            mux_and_embed(ffmpeg, inputs, dest, ext, &[], None, &[], None, has_video, faststart, cancel).await
        }
        Err(e) => {
            if require_mux {
                return Err(e);
            }
            // Optional post-processing failed on an already complete file: keep it and save subtitles alongside.
            save_subtitles_beside(dest, sub_files);
            set_stage(phase, phase::IDLE);
            return Ok(Outcome::Done(dest.to_path_buf()));
        }
    };
    match res? {
        Some(final_p) => {
            if !subs_embedded {
                save_subtitles_beside(&final_p, sub_files);
            }
            if let Ok(m) = std::fs::metadata(&final_p) {
                let len = m.len();
                stats.set_total(len);
                stats.set_progress(len, received, 0);
            }
            set_stage(phase, phase::IDLE);
            Ok(Outcome::Done(final_p))
        }
        None => {
            set_stage(phase, phase::IDLE);
            Ok(Outcome::Paused)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn postprocess_single_media(
    client: &Client,
    mut ffmpeg: Option<&Path>,
    media_path: &Path,
    ext: &str,
    has_video: bool,
    sub_files: &[(String, String, Vec<u8>)],
    thumb_data: Option<Arc<ThumbData>>,
    prefs: &VideoPrefs,
    chapters_arg: &[(f64, f64, String)],
    meta_arg: Option<&(String, Option<String>)>,
    received: u64,
    stats: &Stats,
    phase: &phase::Phase,
    cancel: &CancellationToken,
) -> engine::Result<Outcome> {
    let has_thumb = prefs.embed_thumbnail && thumb_data.is_some() && container_supports_attached_pic(ext);
    let has_sub_embed = prefs.embed_subtitles && !sub_files.is_empty();
    let remux_ts = matches!(ext, "mp4" | "m4a" | "mov") && looks_like_mpeg_ts(media_path);
    let has_embeds = has_thumb || has_sub_embed || !chapters_arg.is_empty() || meta_arg.is_some();
    if remux_ts || has_embeds {
        let owned_ff;
        if ffmpeg.is_none() {
            match ensure_tools(client, true, phase, cancel).await {
                Ok((_, ff)) => {
                    owned_ff = ff;
                    ffmpeg = owned_ff.as_deref();
                }
                Err(e) if cancel.is_cancelled() => return Err(e),
                Err(_) => {}
            }
        }
        if let Some(ff) = ffmpeg {
            return finish_mux(
                ff,
                MuxInputs::One { media: media_path },
                media_path,
                ext,
                sub_files,
                thumb_data.as_deref(),
                prefs,
                chapters_arg,
                meta_arg,
                has_video,
                remux_ts,
                remux_ts,
                received,
                stats,
                phase,
                cancel,
            )
            .await;
        }
    }
    // Reaching here means nothing was embedded, so keep the subtitles as files.
    save_subtitles_beside(media_path, sub_files);
    Ok(Outcome::Done(media_path.to_path_buf()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_video_and_direct_urls() {
        assert!(is_video_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(is_video_url("https://youtu.be/dQw4w9WgXcQ"));
        assert!(is_video_url("https://music.youtube.com/watch?v=abc"));
        assert!(is_video_url("https://vimeo.com/123456"));
        assert!(is_video_url("https://x.com/user/status/123456"));
        assert!(is_video_url("https://www.reddit.com/r/rust/comments/abc123/post/"));
        assert!(is_video_url("https://www.tiktok.com/@user/video/123"));
        assert!(is_video_url("https://www.instagram.com/reel/abc/"));
        assert!(is_video_url("https://cdn.example.com/hls/123/master.m3u8"));
        assert!(is_video_url("https://cdn.example.com/dash/manifest.mpd?token=abc"));
        assert!(is_stream_manifest_url("https://cdn.example.com/hls/123/master.m3u8"));
        assert!(should_apply_title_hint("master", "https://cdn.example.com/hls/123/master.m3u8"));
        assert!(should_apply_title_hint("abc123", "https://cdn.example.com/abc123.mp4?stream=true"));
        assert!(!should_apply_title_hint("Bigg Boss 20", "https://cdn.example.com/hls/123/master.m3u8"));

        assert!(!is_video_url("https://example.com/movie.mp4"));
        assert!(!is_video_url("https://pub-123.r2.dev/file.mkv"));
        assert!(!is_video_url("https://x.com/user"));
        assert!(!is_video_url("not a url"));

        let (domains, names) = parse_extractor_list(
            "PornHub\nPornHubPlaylist\nXVideos\n24tv.ua\nabc.net.au:iview\nNewFutureSite\ngeneric\nDropbox\nGo\nTwitter\n",
        );
        let idx = ExtractorIndex { stamp: "t".into(), domains, names };
        assert!(matches_extractor_index(&idx, "www.pornhub.com", "/view_video.php", true));
        assert!(matches_extractor_index(&idx, "www.xvideos.com", "/video123/clip", false));
        assert!(matches_extractor_index(&idx, "24tv.ua", "/news/1", false));
        assert!(matches_extractor_index(&idx, "iview.abc.net.au", "/show/foo", false));
        assert!(matches_extractor_index(&idx, "newfuturesite.io", "/watch/42", false));
        assert!(!matches_extractor_index(&idx, "www.pornhub.com", "/", false));
        assert!(!matches_extractor_index(&idx, "www.dropbox.com", "/s/abc/file", false));
        assert!(!matches_extractor_index(&idx, "go.dev", "/dl/go.tar.gz", false));
        assert!(!matches_extractor_index(&idx, "x.com", "/user", false));
    }

    #[test]
    fn youtube_id_and_dedupe_normalization() {
        assert_eq!(youtube_id("https://youtu.be/O7cwFYAQvEU").as_deref(), Some("O7cwFYAQvEU"));
        assert_eq!(youtube_id("https://www.youtube.com/watch?v=O7cwFYAQvEU&t=30").as_deref(), Some("O7cwFYAQvEU"));
        assert_eq!(youtube_id("https://www.youtube.com/shorts/abc123").as_deref(), Some("abc123"));
        assert_eq!(
            dedupe_key("https://youtu.be/O7cwFYAQvEU?si=xyz"),
            dedupe_key("https://www.youtube.com/watch?v=O7cwFYAQvEU&t=45")
        );
    }

    #[test]
    fn parses_ytdlp_progress_lines() {
        assert_eq!(parse_progress_line("SDM_PROG:616:1024:4096:0"), Some(("616", 1024, 4096, false)));
        assert_eq!(parse_progress_line("SDM_PROG:616:1024:0:8192.75"), Some(("616", 1024, 8192, true)));
        assert_eq!(parse_progress_line("other output"), None);
    }

    #[test]
    fn quality_format_mapping() {
        assert_eq!(Quality::from_i32(0), Quality::Best);
        assert_eq!(Quality::from_i32(99), Quality::Best);
        assert_eq!(Quality::from_i32(1), Quality::P1080);
        assert_eq!(Quality::from_i32(4), Quality::Audio);
        assert_eq!(Quality::Audio.format_expr(), "ba/b");
    }

    #[test]
    fn parses_hls_vod_manifests() {
        let m = "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:5.0,\nseg0.ts\n#EXTINF:6.5,\nhttps://cdn.example.com/seg1.ts\n#EXT-X-ENDLIST\n";
        let parsed = parse_hls_manifest("https://example.com/dir/index.m3u8", m).unwrap();
        assert_eq!(parsed.init_map.as_deref(), Some("https://example.com/dir/init.mp4"));
        let urls: Vec<&str> = parsed.segments.iter().map(|s| s.url.as_str()).collect();
        assert_eq!(urls, vec![
            "https://example.com/dir/seg0.ts",
            "https://cdn.example.com/seg1.ts"
        ]);
        assert!((parsed.total_secs - 11.5).abs() < 1e-6);
        assert!(parse_hls_manifest("https://example.com/live.m3u8", "#EXTM3U\n#EXTINF:5,\nseg.ts\n").is_none());
        assert!(parse_hls_manifest("https://example.com/enc.m3u8", "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128\n#EXTINF:5,\nseg.ts\n#EXT-X-ENDLIST\n").is_none());
    }

    #[cfg(unix)]
    fn write_exec(path: &Path, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, script).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hybrid_multi_stream_hls_and_subprocess_fallback() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let root = std::env::temp_dir().join(format!("sdm-ytdlp-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let srv = testkit::serve(testkit::Cfg::new(600_000));
        let json = format!(
            r#"{{"title":"My Cool: Video?","ext":"mp4","requested_formats":[{{"url":"{}","ext":"mp4","protocol":"https","filesize":600000}},{{"url":"{}","ext":"m4a","protocol":"https","filesize":600000}}]}}"#,
            srv.url("video"),
            srv.url("audio"),
        );

        let fake_yt = root.join("yt-dlp");
        let fake_ff = root.join("ffmpeg");
        write_exec(
            &fake_yt,
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"--dump-single-json\" ]; then\n  printf '%s' '{json}'\n  exit 0\nfi\nexit 1\n"
            ),
        );
        write_exec(
            &fake_ff,
            "#!/bin/sh\nout=\"\"\nfor a in \"$@\"; do out=\"$a\"; done\ncat \"$5\" \"$7\" > \"$out\"\n",
        );

        let dl = root.join("dl");
        let client = engine::client().unwrap();
        let stats = Arc::new(Stats::default());
        let phase = Arc::new(phase::Phase::idle());
        let out = download_with_tools(
            &client,
            &fake_yt,
            Some(&fake_ff),
            "https://www.youtube.com/watch?v=test",
            Target::Dir(dl.clone()),
            4,
            VideoDownloadOpts::default(),
            Vec::new(),
            RateLimiter::new(0),
            stats.clone(),
            phase.clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let Outcome::Done(path) = out else { panic!("expected Done") };
        assert_eq!(phase.stage(), phase::IDLE);
        assert_eq!(phase.backend_label(), Some("SDM"));
        assert_eq!(path.file_name().unwrap(), "My Cool_ Video_.mp4");
        let got = std::fs::read(&path).unwrap();
        let part = testkit::expected(600_000);
        assert_eq!(got.len(), 1_200_000);
        assert_eq!(&got[..600_000], part.as_slice());
        assert_eq!(&got[600_000..], part.as_slice());
        assert!(srv.hits() >= 2, "engine must download both tracks directly");
        assert_eq!(std::fs::read_dir(&dl).unwrap().count(), 1);

        // Local mock HLS server: `/vod.m3u8` (unencrypted VOD) and `/enc.m3u8` (encrypted -> Tier 3 fallback).
        let hls_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hls_addr = hls_listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = hls_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let Ok(n) = s.read(&mut buf).await else { return };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.split_whitespace().nth(1).unwrap_or("/");
                    let body: Vec<u8> = match path {
                        "/vod.m3u8" => b"#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-MAP:URI=\"/init\"\n#EXTINF:5.0,\n/seg0\n#EXTINF:5.0,\n/seg1\n#EXT-X-ENDLIST\n".to_vec(),
                        "/enc.m3u8" => b"#EXTM3U\n#EXT-X-KEY:METHOD=AES-128\n#EXTINF:5.0,\n/seg0\n#EXT-X-ENDLIST\n".to_vec(),
                        "/init" => b"INIT".to_vec(),
                        "/seg0" => b"SEG0".to_vec(),
                        "/seg1" => b"SEG1".to_vec(),
                        _ => b"".to_vec(),
                    };
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = s.write_all(head.as_bytes()).await;
                    let _ = s.write_all(&body).await;
                });
            }
        });

        // Native Rust HLS VOD + HTTPS audio merged via ffmpeg (zero subprocess download).
        let native_hls_json = format!(
            r#"{{"title":"Native HLS","ext":"webm","requested_formats":[{{"format_id":"616","url":"http://{hls_addr}/vod.m3u8","ext":"mp4","protocol":"m3u8_native"}},{{"format_id":"251","url":"{}","ext":"webm","protocol":"https","filesize":600000}}]}}"#,
            srv.url("hls_audio"),
        );
        let fake_yt_native = root.join("yt-dlp-native");
        write_exec(
            &fake_yt_native,
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"--dump-single-json\" ]; then\n  printf '%s' '{native_hls_json}'\n  exit 0\nfi\nexit 99\n"
            ),
        );
        let stats_hls = Arc::new(Stats::default());
        let phase_hls = Arc::new(phase::Phase::idle());
        let out_hls = download_with_tools(
            &client,
            &fake_yt_native,
            Some(&fake_ff),
            "https://www.youtube.com/watch?v=native_hls",
            Target::Dir(dl.clone()),
            8,
            VideoDownloadOpts::default(),
            Vec::new(),
            RateLimiter::new(0),
            stats_hls.clone(),
            phase_hls.clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let Outcome::Done(path_hls) = out_hls else { panic!("expected Done") };
        assert_eq!(phase_hls.backend_label(), Some("HLS"));
        let got_hls = std::fs::read(&path_hls).unwrap();
        assert_eq!(&got_hls[..12], b"INITSEG0SEG1");
        assert_eq!(&got_hls[12..], part.as_slice());

        // Tier 3 fallback test (encrypted HLS -> yt-dlp subprocess with --load-info-json, -N, float estimate & multi-track progress).
        let enc_json = format!(
            r#"{{"title":"Stream Clip","ext":"webm","requested_formats":[{{"format_id":"616","url":"http://{hls_addr}/enc.m3u8","protocol":"m3u8_native"}},{{"format_id":"251","url":"http://{hls_addr}/init","protocol":"https","filesize":5}}]}}"#
        );
        let fake_yt_hls = root.join("yt-dlp-hls");
        write_exec(
            &fake_yt_hls,
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"--dump-single-json\" ]; then\n  printf '%s' '{enc_json}'\n  exit 0\nfi\nout=\"\"; info=\"\"; conc=\"\"\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    -o) out=\"$2\"; shift 2;;\n    --load-info-json) info=\"$2\"; shift 2;;\n    -N) conc=\"$2\"; shift 2;;\n    *) shift;;\n  esac\ndone\n[ -n \"$info\" ] && [ -f \"$info\" ] || exit 2\n[ \"$conc\" = \"16\" ] || exit 3\nprintf 'SDM_PROG:616:4:0:8.5\\n'\nprintf 'SDM_PROG:616:8:8:0\\n'\nprintf 'SDM_PROG:251:5:5:0\\n'\nprintf '[Merger] Merging formats into \"%s\"\\n' \"$out\"\nprintf 'hello-hls!' > \"$out\"\n"
            ),
        );
        let stats2 = Arc::new(Stats::default());
        let phase2 = Arc::new(phase::Phase::idle());
        let out2 = download_with_tools(
            &client,
            &fake_yt_hls,
            Some(&fake_ff),
            "https://www.youtube.com/watch?v=hls",
            Target::Dir(dl.clone()),
            16,
            VideoDownloadOpts { quality: Quality::P720, ..Default::default() },
            Vec::new(),
            RateLimiter::new(0),
            stats2.clone(),
            phase2.clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let Outcome::Done(path2) = out2 else { panic!("expected Done") };
        assert_eq!(phase2.backend_label(), Some("yt-dlp"));
        assert_eq!(std::fs::read(&path2).unwrap(), b"hello-hls!");
        assert_eq!(stats2.downloaded(), 10);
        assert_eq!(stats2.total(), Some(10));
        assert!(!path2.with_extension("webm.sdm-info.json").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hls_pause_and_resume_skips_completed_segments() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let root = std::env::temp_dir().join(format!("sdm-hls-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let seg0_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seg0_hits_srv = seg0_hits.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let seg0_hits = seg0_hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let Ok(n) = s.read(&mut buf).await else { return };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.split_whitespace().nth(1).unwrap_or("/");
                    if path == "/seg1_pause" {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        return;
                    }
                    let (status, body): (&str, Vec<u8>) = match path {
                        "/m1.m3u8" => ("200 OK", b"#EXTM3U\n#EXTINF:5.0,\n/seg0\n#EXTINF:5.0,\n/seg1_pause\n#EXT-X-ENDLIST\n".to_vec()),
                        "/m2.m3u8" => ("200 OK", b"#EXTM3U\n#EXTINF:5.0,\n/seg0\n#EXTINF:5.0,\n/seg1_ok\n#EXT-X-ENDLIST\n".to_vec()),
                        "/seg0" => {
                            let h = seg0_hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            if h == 0 { ("200 OK", b"FIRST_SEG".to_vec()) } else { ("404 Not Found", Vec::new()) }
                        }
                        "/seg1_ok" => ("200 OK", b"_SECOND_SEG".to_vec()),
                        _ => ("404 Not Found", Vec::new()),
                    };
                    let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = s.write_all(head.as_bytes()).await;
                    let _ = s.write_all(&body).await;
                });
            }
        });

        let client = engine::client().unwrap();
        let track = root.join("video.mp4");
        let stats = Arc::new(Stats::default());
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        let st2 = stats.clone();
        tokio::spawn(async move {
            // Wait until seg0 finished join_next (in_flight dropped from 2 -> 1) while seg1 is stalled.
            while st2.downloaded() == 0 || st2.connections() > 1 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            c2.cancel();
        });

        let paused = download_hls_track(
            &client,
            &format!("http://{addr}/m1.m3u8"),
            Some("ytdlp:vid1:616:v"),
            track.clone(),
            1,
            engine::HeaderMap::new(),
            RateLimiter::new(0),
            stats.clone(),
            None,
            cancel,
        )
        .await
        .unwrap();
        assert!(matches!(paused, Outcome::Paused));
        assert!(with_suffix(&track, ".part").exists());
        assert!(with_suffix(&track, ".hls.json").exists());

        // Resume with a rotated manifest URL (`/m2.m3u8`) and same stable key; `/seg0` must NOT be fetched again!
        let stats_res = Arc::new(Stats::default());
        let done = download_hls_track(
            &client,
            &format!("http://{addr}/m2.m3u8"),
            Some("ytdlp:vid1:616:v"),
            track.clone(),
            1,
            engine::HeaderMap::new(),
            RateLimiter::new(0),
            stats_res,
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(matches!(done, Outcome::Done(_)));
        assert_eq!(std::fs::read(&track).unwrap(), b"FIRST_SEG_SECOND_SEG");
        assert_eq!(seg0_hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(!with_suffix(&track, ".hls.json").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_youtube_clen_from_hls_urls() {
        let video_seg = "https://rr1---sn-abc.googlevideo.com/videoplayback/id/123/itag/616/sgovp/clen%3D46144391%3Bdur%3D242.700%3Bgir%3Dyes/rqh/1";
        assert_eq!(youtube_clen(video_seg), Some(46_144_391));

        let both_params = "https://rr1---sn-abc.googlevideo.com/videoplayback/sgoap/clen%3D12345/sgovp/clen%3D999999%3Bdur%3D10/x";
        assert_eq!(youtube_clen(both_params), Some(999_999));

        assert_eq!(youtube_clen("https://example.com/sgovp/clen%3D46144391"), None);
    }

    #[test]
    fn parses_video_inspection_formats_subtitles_and_chapters() {
        let json = br#"{
            "id": "O7cwFYAQvEU",
            "title": "Sample Video",
            "channel": "WIRED",
            "extractor_key": "Youtube",
            "duration": 243,
            "upload_date": "20180925",
            "view_count": 15627453,
            "like_count": 411000,
            "description": "Full description text.",
            "thumbnail": "https://i.ytimg.com/vi/O7cwFYAQvEU/maxresdefault.jpg",
            "subtitles": {
                "en": [{"ext": "srt", "name": "English", "url": "https://example.com/en.srt"}, {"ext": "vtt", "name": "English", "url": "https://example.com/en.vtt"}],
                "ja": [{"ext": "vtt", "name": "Japanese", "url": "https://example.com/ja.vtt"}],
                "live_chat": [{"ext": "json", "url": "https://example.com/chat"}]
            },
            "automatic_captions": {
                "fr": [{"ext": "srt", "name": "French (auto)", "url": "https://example.com/fr.srt"}]
            },
            "chapters": [
                {"start_time": 0, "title": "Intro"},
                {"start_time": 75, "title": "Middle"}
            ],
            "formats": [
                {"format_id": "sb0", "protocol": "mhtml", "url": "https://example.com/sb"},
                {"format_id": "140", "ext": "m4a", "acodec": "mp4a.40.2", "vcodec": "none", "abr": 128, "filesize": 3000000, "protocol": "https", "url": "https://example.com/140"},
                {"format_id": "251", "ext": "webm", "acodec": "opus", "vcodec": "none", "abr": 160, "filesize": 3200000, "protocol": "https", "url": "https://example.com/251"},
                {"format_id": "137", "ext": "mp4", "vcodec": "avc1.640028", "acodec": "none", "width": 1920, "height": 1080, "fps": 24, "tbr": 1022, "filesize": 30000000, "protocol": "https", "url": "https://example.com/137"},
                {"format_id": "616", "ext": "mp4", "vcodec": "vp09.00.40.08", "acodec": "none", "width": 1920, "height": 1080, "fps": 24, "tbr": 3116, "format_note": "Premium", "protocol": "m3u8_native", "url": "https://example.com/616.m3u8"}
            ]
        }"#;
        let info = parse_inspection("https://www.youtube.com/watch?v=O7cwFYAQvEU&list=PL1", json).unwrap();
        assert_eq!(info.title, "Sample Video");
        assert_eq!(info.artist.as_deref(), Some("WIRED"));
        assert_eq!(info.duration, "4:03");
        assert!(!info.playlist_note.is_empty());

        // Top quality should be 1080p (Premium HLS picked as best quality), followed by Audio only.
        assert_eq!(info.qualities[0].format_expr, "616+251");
        assert_eq!(info.qualities[0].label, "1080p");
        assert_eq!(info.qualities[0].proto, "HLS");
        assert!(!info.qualities[0].size.contains("kbps"));
        assert!(info.qualities[0].size.starts_with('~'));
        assert_eq!(info.qualities[1].format_expr, "251");
        assert_eq!(info.qualities[1].label, "Audio only");
        assert!(info.qualities.iter().all(|q| !q.size.contains("kbps")));

        // Only manual subtitles (`en`, `ja`) must appear — never `automatic_captions` (`fr`) or `live_chat`.
        let sub_langs: Vec<&str> = info.subtitles.iter().map(|s| s.lang.as_str()).collect();
        assert_eq!(sub_langs, vec!["en", "ja"]);
        assert_eq!(info.chapters.len(), 2);
        assert_eq!(info.chapters[1].time, "1:15");
        assert_eq!(info.chapters_raw[0].1, 75.0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hls_pause_preserves_pending_and_resume_never_drops_progress() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let root = std::env::temp_dir().join(format!("sdm-hls-pending-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let seg1_slow = Arc::new(AtomicBool::new(true));
        let manifest_delay = Arc::new(AtomicBool::new(false));
        let seg2_hits = Arc::new(AtomicUsize::new(0));
        let seg3_hits = Arc::new(AtomicUsize::new(0));
        let seg1_range_hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let (s1s, md, s2h, s3h, s1rh) = (
            seg1_slow.clone(),
            manifest_delay.clone(),
            seg2_hits.clone(),
            seg3_hits.clone(),
            seg1_range_hits.clone(),
        );
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let (s1s, md, s2h, s3h, s1rh) = (s1s.clone(), md.clone(), s2h.clone(), s3h.clone(), s1rh.clone());
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let Ok(n) = s.read(&mut buf).await else { return };
                    let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    let path = req.split_whitespace().nth(1).unwrap_or("/");
                    if path == "/m.m3u8" && md.load(SeqCst) {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                    if path == "/seg1" && s1s.load(SeqCst) {
                        // Stream first 4 bytes of `/seg1` then stall mid-segment so Pause hits in-flight partial.
                        let head = "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\n";
                        let _ = s.write_all(head.as_bytes()).await;
                        let _ = s.write_all(b"SEG1").await;
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        return;
                    }
                    if path == "/seg1"
                        && let Some(start) = req
                            .lines()
                            .find_map(|l| l.strip_prefix("range: bytes="))
                            .and_then(|r| r.split('-').next()?.trim().parse::<usize>().ok())
                    {
                        s1rh.fetch_add(1, SeqCst);
                        let full = b"SEG1111";
                        let slice = &full[start.min(full.len())..];
                        let head = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            start,
                            full.len() - 1,
                            full.len(),
                            slice.len()
                        );
                        let _ = s.write_all(head.as_bytes()).await;
                        let _ = s.write_all(slice).await;
                        return;
                    }
                    let body: Vec<u8> = match path {
                        "/m.m3u8" => b"#EXTM3U\n#EXT-X-MAP:URI=\"/init\"\n#EXTINF:3.0,\n/seg0\n#EXTINF:3.0,\n/seg1\n#EXTINF:3.0,\n/seg2\n#EXTINF:3.0,\n/seg3\n#EXT-X-ENDLIST\n".to_vec(),
                        "/init" => b"INIT".to_vec(),
                        "/seg0" => b"SEG0000".to_vec(),
                        "/seg1" => b"SEG1111".to_vec(),
                        "/seg2" => { s2h.fetch_add(1, SeqCst); b"SEG2222".to_vec() }
                        "/seg3" => { s3h.fetch_add(1, SeqCst); b"SEG3333".to_vec() }
                        _ => Vec::new(),
                    };
                    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = s.write_all(head.as_bytes()).await;
                    let _ = s.write_all(&body).await;
                });
            }
        });

        let client = engine::client().unwrap();
        let track = root.join("episode.mp4");
        let stats = Arc::new(Stats::default());
        let cancel = CancellationToken::new();
        let expected_before_pause = (b"INIT".len() + b"SEG0000".len() + b"SEG1".len() + b"SEG2222".len() + b"SEG3333".len()) as u64;

        let c2 = cancel.clone();
        let st2 = stats.clone();
        tokio::spawn(async move {
            while st2.downloaded() < expected_before_pause {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            c2.cancel();
        });

        let paused = download_hls_track(
            &client,
            &format!("http://{addr}/m.m3u8"),
            Some("ytdlp:xbuupjq:single:hls-1080"),
            track.clone(),
            5,
            engine::HeaderMap::new(),
            RateLimiter::new(0),
            stats.clone(),
            None,
            cancel,
        )
        .await
        .unwrap();
        assert!(matches!(paused, Outcome::Paused));
        assert_eq!(stats.downloaded(), expected_before_pause, "pause must preserve both pending AND in-flight partial bytes");
        assert!(with_suffix(&track, ".hls.pending").exists());

        // Simulate Resume: seed target `Stats` with paused total/done and delay `/m.m3u8` like real Dailymotion.
        seg1_slow.store(false, SeqCst);
        manifest_delay.store(true, SeqCst);
        let parent_stats = Arc::new(Stats::default());
        parent_stats.set_downloaded(expected_before_pause);
        let sub = Arc::new(Stats::default());
        let poller = ProgressPoller::start(parent_stats.clone(), vec![sub.clone()]);

        let min_seen = Arc::new(std::sync::atomic::AtomicU64::new(expected_before_pause));
        let stop_watch = CancellationToken::new();
        let (ps_w, ms_w, sw_w) = (parent_stats.clone(), min_seen.clone(), stop_watch.clone());
        let watcher = tokio::spawn(async move {
            while !sw_w.is_cancelled() {
                let cur = ps_w.downloaded();
                let mut m = ms_w.load(SeqCst);
                while cur < m {
                    match ms_w.compare_exchange_weak(m, cur, SeqCst, SeqCst) {
                        Ok(_) => break,
                        Err(x) => m = x,
                    }
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        });

        let done = download_hls_track(
            &client,
            &format!("http://{addr}/m.m3u8"),
            Some("ytdlp:xbuupjq:single:hls-1080"),
            track.clone(),
            5,
            engine::HeaderMap::new(),
            RateLimiter::new(0),
            sub.clone(),
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        stop_watch.cancel();
        let _ = watcher.await;
        poller.finish().await;

        assert!(matches!(done, Outcome::Done(_)));
        assert!(min_seen.load(SeqCst) >= expected_before_pause, "resume dipped to {} (< {expected_before_pause})", min_seen.load(SeqCst));
        assert_eq!(seg1_range_hits.load(SeqCst), 1, "in-flight /seg1 partial must resume via HTTP Range 206");
        assert_eq!(seg2_hits.load(SeqCst), 1, "buffered seg2 must not be re-fetched");
        assert_eq!(seg3_hits.load(SeqCst), 1, "buffered seg3 must not be re-fetched");
        assert_eq!(std::fs::read(&track).unwrap(), b"INITSEG0000SEG1111SEG2222SEG3333");
        assert!(!with_suffix(&track, ".hls.pending").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn embeds_chapters_thumbnail_and_subtitles_with_ffmpeg() {
        let Some(ff) = find_tool("ffmpeg") else { return };
        let root = std::env::temp_dir().join(format!("sdm-embed-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let src = root.join("src.mp4");
        let st = std::process::Command::new(&ff)
            .args([
                "-y", "-v", "error",
                "-f", "lavfi", "-i", "color=c=blue:s=64x64:d=2",
                "-f", "lavfi", "-i", "anullsrc=r=44100:cl=stereo:d=2",
                "-c:v", "libx264", "-c:a", "aac",
            ])
            .arg(&src)
            .status()
            .unwrap();
        if !st.success() {
            let _ = std::fs::remove_dir_all(&root);
            return;
        }

        // Minimal 1x1 PNG thumbnail.
        let mut png_bytes = Vec::new();
        image::DynamicImage::new_rgba8(8, 8)
            .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();
        let subs = vec![("en".into(), "srt".into(), b"1\n00:00:00,000 --> 00:00:01,500\nHello world\n".to_vec())];
        let chapters = vec![(0.0, 1.0, "Part 1".into()), (1.0, 2.0, "Part 2".into())];
        let meta = ("Test Title".into(), Some("Test Artist".into()));
        let dest = root.join("out.mp4");

        let out = mux_and_embed(
            &ff,
            MuxInputs::One { media: &src },
            &dest,
            "mp4",
            &subs,
            Some((&png_bytes, "image/png")),
            &chapters,
            Some(&meta),
            true,
            true,
            &CancellationToken::new(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(out, dest);
        assert!(dest.exists());

        // Inspect resulting file with ffprobe if present.
        if let Some(fp) = find_tool("ffprobe") {
            let probe = std::process::Command::new(fp)
                .args(["-v", "error", "-show_streams", "-show_chapters", "-show_format", "-of", "json"])
                .arg(&dest)
                .output()
                .unwrap();
            assert!(probe.status.success());
            let txt = String::from_utf8_lossy(&probe.stdout);
            assert!(txt.contains("\"attached_pic\": 1"), "missing embedded thumbnail: {txt}");
            assert!(txt.contains("\"codec_name\": \"mov_text\""), "missing embedded subtitle: {txt}");
            assert!(txt.contains("\"language\": \"eng\""), "2-letter subtitle tag should normalize to ISO 639-2: {txt}");
            assert!(txt.contains("Part 1") && txt.contains("Part 2"), "missing chapters: {txt}");
            assert!(txt.contains("Test Title") && txt.contains("Test Artist"), "missing metadata tags: {txt}");
        }

        // Verify MPEG-TS disguised as .mp4 is remuxed automatically even with no embeds requested.
        let ts_mp4 = root.join("ts.mp4");
        let st_ts = std::process::Command::new(&ff)
            .args([
                "-y", "-v", "error",
                "-f", "lavfi", "-i", "color=c=red:s=64x64:d=1",
                "-f", "mpegts", "-c:v", "libx264",
            ])
            .arg(&ts_mp4)
            .status()
            .unwrap();
        if st_ts.success() {
            assert!(looks_like_mpeg_ts(&ts_mp4), "fixture must start as MPEG-TS");
            let fallback_prefs = VideoPrefs { embed_subtitles: true, ..VideoPrefs::default() };
            let bad_sub = vec![("en".into(), "srt".into(), b"not valid srt".to_vec())];
            let phase = phase::Phase::new(phase::IDLE);
            let client = engine::client().unwrap();
            let res = postprocess_single_media(
                &client,
                Some(&ff),
                &ts_mp4,
                "mp4",
                true,
                &bad_sub,
                None,
                &fallback_prefs,
                &[],
                None,
                0,
                &Stats::default(),
                &phase,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            assert!(matches!(res, Outcome::Done(_)));
            assert!(!looks_like_mpeg_ts(&ts_mp4), "output .mp4 must be remuxed out of MPEG-TS");
            assert!(root.join("ts.en.srt").exists(), "fallback remux must keep sidecar subtitles when embed fails");
        }

        // Verify two-track merge also keeps completed media and sidecar subtitles when an optional embed fails.
        let two_dest = root.join("two.mp4");
        let fallback_prefs = VideoPrefs { embed_subtitles: true, ..VideoPrefs::default() };
        let bad_sub = vec![("en".into(), "srt".into(), b"not valid srt".to_vec())];
        let phase = phase::Phase::new(phase::IDLE);
        let v_in = root.join("two_v.mp4");
        let a_in = root.join("two_a.mp4");
        std::fs::copy(&dest, &v_in).unwrap();
        std::fs::copy(&dest, &a_in).unwrap();
        let two_audios = vec![(a_in, String::new(), String::new())];
        let two_res = finish_mux(
            &ff,
            MuxInputs::Multi { video: &v_in, audios: &two_audios },
            &two_dest,
            "mp4",
            &bad_sub,
            None,
            &fallback_prefs,
            &[],
            None,
            true,
            false,
            true,
            0,
            &Stats::default(),
            &phase,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(matches!(two_res, Outcome::Done(_)));
        assert!(two_dest.exists());
        assert!(root.join("two.en.srt").exists(), "two-track fallback must keep sidecar subtitles");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[ignore = "live network smoke test against Dailymotion HLS"]
    #[tokio::test]
    async fn live_dailymotion_xbuupjq_pause_and_resume_preserves_progress() {
        let url = "https://www.dailymotion.com/video/xbuupjq";
        let root = std::env::temp_dir().join(format!("sdm-live-xbuupjq-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let client = engine::client().unwrap();
        let limiter = RateLimiter::new(0);

        // 1. Run until >= 12 MB downloaded across 32 HLS connections, then pause.
        let stats1 = Arc::new(Stats::default());
        let phase1 = Arc::new(phase::Phase::idle());
        let cancel1 = CancellationToken::new();
        let s1 = stats1.clone();
        let p1 = phase1.clone();
        let c1 = cancel1.clone();
        let cl1 = client.clone();
        let l1 = limiter.clone();
        let r1 = root.clone();
        let h1 = tokio::spawn(async move {
            download(&cl1, url, Target::Dir(r1), 32, VideoDownloadOpts::default(), Vec::new(), l1, s1, p1, c1).await
        });

        let mut peak_before_pause = 0u64;
        for _ in 0..600 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let d = stats1.downloaded();
            peak_before_pause = peak_before_pause.max(d);
            if d >= 25 * 1024 * 1024 && stats1.total().is_some() {
                break;
            }
        }
        assert!(
            peak_before_pause >= 25 * 1024 * 1024 && stats1.total().is_some(),
            "did not reach 25 MB + total estimate in time (peak={peak_before_pause}, total={:?})",
            stats1.total()
        );
        cancel1.cancel();
        let res1 = h1.await.unwrap().unwrap();
        assert!(matches!(res1, Outcome::Paused), "expected Paused, got {res1:?}");

        let paused_done = stats1.downloaded();
        let paused_total = stats1.total().unwrap_or(0);
        let target_path = stats1.info().expect("info should be set").path.clone();
        println!("LIVE RUN 1: peak_before_pause={peak_before_pause}, paused_done={paused_done}, paused_total={paused_total}, path={}", target_path.display());
        assert!(paused_done >= peak_before_pause, "PAUSE DROPPED PROGRESS: peak={peak_before_pause}, paused_done={paused_done}");
        assert!(paused_total > paused_done);

        // Also check saved_progress matches paused_done closely (no missing in-flight partials).
        let (disk_done, _disk_est) = saved_progress(&target_path).expect("saved_progress must exist");
        println!("DISK SAVED: disk_done={disk_done}");
        assert!(disk_done >= peak_before_pause, "disk saved_progress dropped: disk_done={disk_done} < peak={peak_before_pause}");

        // 2. Resume with same Target::File and fresh Stats pre-seeded like Ctl::start.
        let stats2 = Arc::new(Stats::default());
        stats2.set_info(Info {
            path: target_path.clone(),
            filename: target_path.file_name().unwrap().to_string_lossy().into_owned(),
            total: Some(paused_total),
        });
        stats2.set_total_approx(paused_total, true);
        stats2.set_downloaded(paused_done);

        let phase2 = Arc::new(phase::Phase::idle());
        let cancel2 = CancellationToken::new();
        let min_seen = Arc::new(std::sync::atomic::AtomicU64::new(u64::MAX));
        let stop_watch = CancellationToken::new();
        let w = tokio::spawn({
            let s = stats2.clone();
            let m = min_seen.clone();
            let sw = stop_watch.clone();
            async move {
                loop {
                    m.fetch_min(s.downloaded(), std::sync::atomic::Ordering::SeqCst);
                    tokio::select! {
                        _ = sw.cancelled() => break,
                        _ = tokio::time::sleep(Duration::from_millis(10)) => {}
                    }
                }
            }
        });

        let s2 = stats2.clone();
        let p2 = phase2.clone();
        let c2 = cancel2.clone();
        let cl2 = client.clone();
        let l2 = limiter.clone();
        let tp2 = target_path.clone();
        let h2 = tokio::spawn(async move {
            download(&cl2, url, Target::File(tp2), 32, VideoDownloadOpts::default(), Vec::new(), l2, s2, p2, c2).await
        });

        let mut resumed_peak = paused_done;
        for _ in 0..300 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let d = stats2.downloaded();
            resumed_peak = resumed_peak.max(d);
            if d >= paused_done + 6 * 1024 * 1024 {
                break;
            }
        }
        cancel2.cancel();
        let res2 = h2.await.unwrap().unwrap();
        stop_watch.cancel();
        let _ = w.await;
        assert!(matches!(res2, Outcome::Paused));
        let paused2_done = stats2.downloaded();
        let min_d = min_seen.load(std::sync::atomic::Ordering::SeqCst);
        println!("LIVE RUN 2: min_seen={min_d}, resumed_peak={resumed_peak}, paused2_done={paused2_done}");
        assert!(min_d >= paused_done, "RESUME DROPPED BELOW PAUSED: min_seen={min_d} < paused_done={paused_done}");
        assert!(paused2_done >= resumed_peak, "2ND PAUSE DROPPED: paused2_done={paused2_done} < resumed_peak={resumed_peak}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn auth_error_detection_and_netscape_cookies() {
        assert!(is_auth_required_error(
            "[youtube] dB6sowSVcZw: Sign in to confirm you're not a bot. Use --cookies-from-browser or --cookies"
        ));
        assert!(!is_auth_required_error("HTTP Error 404: Not Found"));
        let formatted = format_ytdlp_error("ERROR: Sign in to confirm you’re not a bot. See https://github.com/yt-dlp/yt-dlp/wiki/FAQ");
        assert!(!formatted.contains("https://github.com"), "should hide raw wiki links: {formatted}");
        assert!(formatted.to_ascii_lowercase().contains("browser"));
        assert!(is_auth_required_error(&formatted));

        assert_eq!(normalize_subtitle_lang("en"), "eng");
        assert_eq!(normalize_subtitle_lang("en-US"), "eng");
        assert_eq!(normalize_subtitle_lang("ne"), "nep");
        assert_eq!(normalize_subtitle_lang("zh-Hans"), "zho");
        assert_eq!(normalize_subtitle_lang("bg"), "bul");
        assert_eq!(normalize_subtitle_lang("sk"), "slk");
        assert_eq!(normalize_subtitle_lang("hr"), "hrv");
        assert_eq!(normalize_subtitle_lang("mr"), "mar");
        assert_eq!(normalize_subtitle_lang("ml"), "mal");
        assert_eq!(normalize_subtitle_lang("tl"), "tgl");
        assert_eq!(normalize_subtitle_lang("sw"), "swa");
        assert!(!container_supports_attached_pic("opus"));
        assert!(container_supports_attached_pic("mp4"));

        let hdrs = vec![("Cookie".into(), "SID=abc123; HSID=xyz".into())];
        #[cfg(unix)]
        let tmp_mode_before = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(std::env::temp_dir()).unwrap().permissions().mode() & 0o7777
        };
        let guard = temp_netscape_cookies("https://www.youtube.com/watch?v=dQw4w9WgXcQ", &hdrs).unwrap();
        let txt = std::fs::read_to_string(&*guard).unwrap();
        assert!(txt.contains(".www.youtube.com\tTRUE\t/\tTRUE\t0\tSID\tabc123"));
        assert!(txt.contains("HSID\txyz"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&*guard).unwrap().permissions().mode() & 0o777, 0o600);
            let tmp_mode_after = std::fs::metadata(std::env::temp_dir()).unwrap().permissions().mode() & 0o7777;
            assert_eq!(tmp_mode_after, tmp_mode_before, "temp cookie file must not change temp_dir permissions");
        }
        let p = guard.to_path_buf();
        drop(guard);
        assert!(!p.exists());

        let locked = "[org.freedesktop.Secret.Error.IsLocked] ('Object `/org/freedesktop/secrets/collection/login/1` is locked.',)";
        assert!(is_keyring_locked_error(locked));
        let msg = format_ytdlp_error(locked);
        assert!(msg.to_ascii_lowercase().contains("keyring"), "should explain locked keyring cleanly: {msg}");
        assert!(!msg.contains("org.freedesktop"), "should hide raw dbus error: {msg}");
        assert!(!stale_ytdlp_signal("WARNING: No supported javascript runtime found"));

        cache_cookie_for_url("https://youtu.be/dQw4w9WgXcQ", "firefox");
        assert_eq!(cached_cookie_for_url("https://www.youtube.com/watch?v=abc").as_deref(), Some("firefox"));
        evict_cached_cookie("firefox");
        assert_eq!(cached_cookie_for_url("https://www.youtube.com/watch?v=abc"), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn debug_cookies_line_does_not_trigger_auth_sweep_and_rate_limit_forces_single_worker() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("sdm-yt-debug-rate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // 1. Non-auth 404 with `--cookies` printed in `-v` debug config must not be treated as auth error.
        let calls = root.join("calls");
        let mut yt_dbg = root.join("yt-dbg");
        std::fs::write(
            &yt_dbg,
            format!(
                "#!/bin/sh\nprintf '1' >> \"{}\"\necho '[debug] Command-line config: [\"--cookies\", \"/tmp/c.txt\"]' >&2\necho 'ERROR: HTTP Error 404: Not Found' >&2\nexit 1\n",
                calls.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&yt_dbg, std::fs::Permissions::from_mode(0o755)).unwrap();

        let client = engine::client().unwrap();
        let cancel = CancellationToken::new();
        let Err(err) = run_ytdlp_json(
            &client,
            &mut yt_dbg,
            "https://example.com/v1",
            None,
            &[("Cookie".into(), "a=1".into())],
            "",
            None,
            &cancel,
        )
        .await
        else {
            panic!("expected 404 error");
        };
        assert!(err.to_string().contains("404"), "expected clean 404 error, got: {err}");
        assert_eq!(std::fs::read_to_string(&calls).unwrap_or_default().len(), 1, "must not sweep browser cookies on 404");

        // 2. Rate-limited subprocess fallback must clamp `-N` to 1.
        let args_log = root.join("sub-args");
        let out_file = root.join("out.mp4");
        let yt_sub = root.join("yt-sub");
        std::fs::write(
            &yt_sub,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\nprintf 'ok' > \"{}\"\nprintf 'SDM_FILE:{}\\n'\n",
                args_log.display(),
                out_file.display(),
                out_file.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&yt_sub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cl = engine::client().unwrap();
        let res = run_subprocess(
            &cl,
            &yt_sub,
            None,
            "https://example.com/hls.m3u8",
            br#"{"id":"s1","title":"Sub","ext":"mp4"}"#,
            HashMap::new(),
            Vec::new(),
            8,
            "best",
            &[],
            "",
            &out_file,
            "mp4",
            RateLimiter::new(204_800),
            Arc::new(Stats::default()),
            Arc::new(phase::Phase::new(phase::IDLE)),
            0,
            &cancel,
        )
        .await
        .unwrap();
        assert!(matches!(res, Outcome::Done(_)));
        let args_txt = std::fs::read_to_string(&args_log).unwrap();
        assert!(args_txt.lines().any(|l| l == "--limit-rate"), "missing --limit-rate: {args_txt}");
        let n_val = args_txt.lines().skip_while(|l| *l != "-N").nth(1);
        assert_eq!(n_val, Some("1"), "rate-limited subprocess must use -N 1, got args:\n{args_txt}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn keyring_locked_fallback_skips_browser_cookies() {
        let root = std::env::temp_dir().join(format!("sdm-keyring-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let mut yt_ok = root.join("yt-ok");
        std::fs::write(
            &yt_ok,
            r#"#!/bin/sh
case " $* " in
  *" --cookies-from-browser "*)
    echo "[org.freedesktop.Secret.Error.IsLocked] ('Object '/org/freedesktop/secrets/collection/login/1' is locked.',)" >&2
    exit 1
    ;;
esac
printf '{"id":"k1","title":"Recovered","ext":"mp4"}'
"#,
        )
        .unwrap();
        let mut yt_auth = root.join("yt-auth");
        std::fs::write(
            &yt_auth,
            r#"#!/bin/sh
case " $* " in
  *" --cookies-from-browser "*)
    echo "[org.freedesktop.Secret.Error.IsLocked] ('Object '/org/freedesktop/secrets/collection/login/1' is locked.',)" >&2
    exit 1
    ;;
esac
echo "ERROR: [youtube] k1: Sign in to confirm you're not a bot." >&2
exit 1
"#,
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&yt_ok, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&yt_auth, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let client = engine::client().unwrap();
        let cancel = CancellationToken::new();
        let phase = phase::Phase::new(phase::EXTRACTING);
        let res = run_ytdlp_json(&client, &mut yt_ok, "https://youtu.be/k1", None, &[], "chrome", Some(&phase), &cancel)
            .await
            .unwrap()
            .expect("should recover anonymously when keyring is locked");
        assert_eq!(res.0.id.as_deref(), Some("k1"));

        let Err(err) = run_ytdlp_json(&client, &mut yt_auth, "https://youtu.be/k1", None, &[], "chrome", None, &cancel).await else {
            panic!("expected error when fallback hits auth check");
        };
        assert!(
            matches!(err, Error::External(ref m) if m.to_ascii_lowercase().contains("keyring")),
            "auth failure after locked keyring should explain keyring cleanly: {err:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hung_ytdlp_extraction_times_out_and_cleans_process_group() {
        let root = std::env::temp_dir().join(format!("sdm-yt-timeout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let yt_hung = root.join("yt-hung");
        std::fs::write(&yt_hung, "#!/bin/sh\nsleep 30\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&yt_hung, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let cancel = CancellationToken::new();
        let phase = phase::Phase::new(phase::EXTRACTING);
        let t0 = std::time::Instant::now();
        let res = run_ytdlp_json_once_with_timeout(
            &yt_hung,
            "http://127.0.0.1/vid",
            None,
            &[],
            "",
            false,
            Duration::from_millis(150),
            Some(&phase),
            &cancel,
        )
        .await;
        assert!(t0.elapsed() < Duration::from_secs(3), "timed out prompt must return quickly: {:?}", t0.elapsed());
        let Err(msg) = res else {
            panic!("expected timeout error from hung script");
        };
        assert!(msg.contains("timed out"), "unexpected error: {msg}");
        assert_eq!(extraction_step_from_stderr("[youtube] rknT9TsPxG4: Downloading webpage"), Some(("yt-dlp", "Fetching video page")));
        assert_eq!(extraction_step_from_stderr("[youtube] [jsc:deno] Solving JS challenges using deno"), Some(("deno", "Solving stream signature")));
        assert_eq!(extraction_step_from_stderr("[youtube] [jsc:node] Solving JS challenges using node"), Some(("yt-dlp", "Solving stream signature")));
        assert!(phase.status_text().is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn two_track_resume_never_dips_when_one_track_already_done() {
        let target = Arc::new(Stats::default());
        target.set_total(1000);
        target.set_downloaded(700);

        let sv = Arc::new(Stats::default());
        let sa = Arc::new(Stats::default());
        sv.set_total(900);
        sa.set_total(100);

        let poller = ProgressPoller::start(target.clone(), vec![sv.clone(), sa.clone()]);
        // Audio track finishes immediately while video track is still probing (`sv.downloaded == 0`).
        sa.set_progress(100, 0, 0);
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(
            target.downloaded() >= 700,
            "staggered 2-track resume must never dip below floor (got {})",
            target.downloaded()
        );

        // Video track restores 600 saved bytes and begins downloading new bytes.
        sv.set_progress(600, 0, 4);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(target.downloaded(), 700);

        sv.set_progress(650, 50, 4);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(target.downloaded(), 750);

        poller.finish().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn two_track_expiry_and_failure_preserve_partials_and_resume() {
        let root = std::env::temp_dir().join(format!("sdm-ytdlp-expiry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dl = root.join("dl");
        std::fs::create_dir_all(&dl).unwrap();

        let v_size = 400_000u64;
        let a_size = 40_000u64;
        let srv_v_slow = testkit::serve(testkit::Cfg {
            bps: 120_000,
            slow_first_only: true,
            ..testkit::Cfg::new(v_size)
        });
        let srv_v_fast = testkit::serve(testkit::Cfg::new(v_size));
        let srv_v_403 = testkit::serve(testkit::Cfg {
            require: Some(("x-fresh".into(), "yes".into())),
            ..testkit::Cfg::new(v_size)
        });
        let srv_a = testkit::serve(testkit::Cfg::new(a_size));

        // Fake ffmpeg that concatenates video + audio bytes so we verify exact reassembly.
        let fake_ff = root.join("ffmpeg");
        std::fs::write(
            &fake_ff,
            "#!/bin/sh\nin1=\"\"; in2=\"\"\nfor a in \"$@\"; do :; done\nwhile [ $# -gt 1 ]; do\n  if [ \"$1\" = \"-i\" ]; then\n    if [ -z \"$in1\" ]; then in1=\"$2\"; else in2=\"$2\"; fi\n    shift 2\n  else\n    shift\n  fi\ndone\nout=\"$1\"\ncat \"$in1\" \"$in2\" > \"$out\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_ff, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let write_yt = |name: &str, v_url: &str| {
            let p = root.join(name);
            let json = format!(
                r#"{{"id":"exp1","title":"Expiry Clip","ext":"mp4","requested_formats":[{{"format_id":"137","url":"{v_url}","ext":"mp4","protocol":"https","filesize":{v_size}}},{{"format_id":"140","url":"{}","ext":"m4a","protocol":"https","filesize":{a_size}}}]}}"#,
                srv_a.url("audio"),
            );
            std::fs::write(
                &p,
                format!("#!/bin/sh\nif [ \"$1\" = \"--dump-single-json\" ]; then\n  printf '%s' '{json}'\n  exit 0\nfi\nexit 99\n"),
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            (p, json)
        };

        let (yt_slow, _) = write_yt("yt-slow", &srv_v_slow.url("video"));
        let (yt_403, json_403) = write_yt("yt-403", &srv_v_403.url("video"));
        let (yt_fresh, _) = write_yt("yt-fresh", &srv_v_fast.url("video"));

        let client = engine::client().unwrap();
        let dest = dl.join("Expiry Clip.mp4");
        let v_part = with_suffix(&dest, ".sdm-v.137.mp4.part");
        let a_done = with_suffix(&dest, ".sdm-a.140.m4a");

        // 1. Download partial video (~120 KB/s) + completed audio (40 KB), then pause.
        let cancel = CancellationToken::new();
        let st1 = Arc::new(Stats::default());
        let ph1 = Arc::new(phase::Phase::idle());
        let fut = tokio::spawn({
            let cl = client.clone();
            let ff1 = fake_ff.clone();
            let d = dest.clone();
            let s = st1.clone();
            let p = ph1.clone();
            let c = cancel.clone();
            async move {
                download_with_tools(
                    &cl,
                    &yt_slow,
                    Some(&ff1),
                    "https://www.youtube.com/watch?v=exp1",
                    Target::File(d),
                    1,
                    VideoDownloadOpts::default(),
                    Vec::new(),
                    RateLimiter::new(0),
                    s,
                    p,
                    c,
                )
                .await
            }
        });
        for _ in 0..80 {
            if a_done.exists() && st1.downloaded() > a_size + 32_768 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        cancel.cancel();
        assert!(matches!(fut.await.unwrap().unwrap(), Outcome::Paused));
        assert!(a_done.exists(), "audio track should be finished on disk");
        assert!(v_part.exists(), "video partial should be present on disk");
        let saved_v = engine::saved_progress(&with_suffix(&dest, ".sdm-v.137.mp4")).expect("saved video progress").0;
        assert!(saved_v > 0 && saved_v < v_size);

        // 2. A fresh-extraction failure (403 on video track) must preserve BOTH tracks cleanly (no cleanup wipe!).
        let err_res = download_with_tools(
            &client,
            &yt_403,
            Some(&fake_ff),
            "https://www.youtube.com/watch?v=exp1",
            Target::File(dest.clone()),
            4,
            VideoDownloadOpts::default(),
            Vec::new(),
            RateLimiter::new(0),
            Arc::new(Stats::default()),
            Arc::new(phase::Phase::idle()),
            CancellationToken::new(),
        )
        .await;
        assert!(matches!(err_res, Err(Error::Http(s)) if s.as_u16() == 403));
        assert!(a_done.exists(), "finished audio track must NOT be deleted on failure");
        assert!(v_part.exists(), "partial video track must NOT be deleted on failure");
        assert_eq!(engine::saved_progress(&with_suffix(&dest, ".sdm-v.137.mp4")).unwrap().0, saved_v);

        // 3. Stale `pre_extract` returning 403 discards expired URLs, re-extracts fresh ones, skips finished audio, and completes.
        let extract_stale: Extract = serde_json::from_str(&json_403).unwrap();
        let stale_pre = Arc::new(PreExtracted {
            id: extract_stale.id,
            title: "Expiry Clip".into(),
            ext: "mp4".into(),
            tracks: extract_stale.requested_formats.unwrap(),
            single: None,
            raw_json: Arc::<[u8]>::from(json_403.into_bytes()),
        });
        let audio_hits_before = srv_a.hits();
        let done_res = download_with_tools(
            &client,
            &yt_fresh,
            Some(&fake_ff),
            "https://www.youtube.com/watch?v=exp1",
            Target::File(dest.clone()),
            4,
            VideoDownloadOpts { pre_extract: Some(stale_pre), ..Default::default() },
            Vec::new(),
            RateLimiter::new(0),
            Arc::new(Stats::default()),
            Arc::new(phase::Phase::idle()),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(matches!(done_res, Outcome::Done(ref p) if p == &dest));
        assert_eq!(srv_a.hits(), audio_hits_before, "completed audio track must not be re-fetched");
        let mut expected_bytes = testkit::expected(v_size);
        expected_bytes.extend_from_slice(&testkit::expected(a_size));
        assert_eq!(std::fs::read(&dest).unwrap(), expected_bytes);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn hls_failure_keeps_parent_cancel_uncancelled_and_surfaces_error() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        assert!(stale_ytdlp_signal("Usage: yt-dlp [OPTIONS]\n\nyt-dlp: error: no such option: --js-runtimes"));

        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = l.accept().await else { break };
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("GET /vod.m3u8") {
                        let m3u8 = format!("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nhttp://{addr}/seg0\n#EXT-X-ENDLIST\n");
                        let h = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", m3u8.len());
                        let _ = s.write_all(h.as_bytes()).await;
                        let _ = s.write_all(m3u8.as_bytes()).await;
                    } else {
                        let _ = s.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    }
                });
            }
        });

        let root = std::env::temp_dir().join(format!("sdm-hls-y1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let parent_cancel = CancellationToken::new();
        let res = download_hls_track(
            &engine::client().unwrap(),
            &format!("http://{addr}/vod.m3u8"),
            None,
            root.join("track.mp4"),
            4,
            engine::HeaderMap::new(),
            RateLimiter::new(0),
            Arc::new(Stats::default()),
            None,
            parent_cancel.clone(),
        )
        .await;
        assert!(matches!(res, Err(Error::Http(s)) if s.as_u16() == 403));
        assert!(!parent_cancel.is_cancelled(), "HLS failure must not cancel caller token");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn adopts_legacy_track_partial_and_retries_after_cooldown() {
        let root = std::env::temp_dir().join(format!("sdm-adopt-cool-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dl = root.join("dl");
        std::fs::create_dir_all(&dl).unwrap();

        // 1a. Adopt matching legacy partial (.sdm-v.mp4 -> .sdm-v.401.mp4) when it has more progress.
        let dest = dl.join("Clip.mp4");
        let leg_v = with_suffix(&dest, ".sdm-v.mp4");
        let new_v = with_suffix(&dest, ".sdm-v.401.mp4");
        std::fs::write(with_suffix(&leg_v, ".part"), vec![1u8; 4096]).unwrap();
        std::fs::write(
            with_suffix(&leg_v, ".part.json"),
            r#"{"url":"ytdlp:vid1:401:v","total":4096,"segments":[[2048,4096]]}"#,
        )
        .unwrap();
        std::fs::write(with_suffix(&new_v, ".part"), vec![2u8; 4096]).unwrap();
        std::fs::write(
            with_suffix(&new_v, ".part.json"),
            r#"{"url":"ytdlp:vid1:401:v","total":4096,"segments":[[512,4096]]}"#,
        )
        .unwrap();
        adopt_legacy_track(&new_v, &leg_v, Some("ytdlp:vid1:401:v"), Some(4096));
        assert!(!with_suffix(&leg_v, ".part").exists());
        assert_eq!(engine::saved_progress(&new_v).unwrap().0, 2048);

        // 1b. Do not adopt when legacy resume key belongs to a different format id.
        let oth_v = with_suffix(&dest, ".sdm-v.137.mp4");
        std::fs::write(with_suffix(&leg_v, ".part"), vec![3u8; 4096]).unwrap();
        std::fs::write(
            with_suffix(&leg_v, ".part.json"),
            r#"{"url":"ytdlp:vid1:401:v","total":4096,"segments":[[2048,4096]]}"#,
        )
        .unwrap();
        adopt_legacy_track(&oth_v, &leg_v, Some("ytdlp:vid1:137:v"), Some(4096));
        assert!(with_suffix(&leg_v, ".part").exists(), "mismatched format must not be adopted");
        assert!(!with_suffix(&oth_v, ".part").exists());

        // 1c. Adopt completed legacy audio only on exact filesize match.
        let leg_a = with_suffix(&dest, ".sdm-a.m4a");
        let new_a = with_suffix(&dest, ".sdm-a.140.m4a");
        std::fs::write(&leg_a, vec![7u8; 1234]).unwrap();
        adopt_legacy_track(&new_a, &leg_a, Some("ytdlp:vid1:140:a"), Some(9999));
        assert!(leg_a.exists() && !new_a.exists());
        adopt_legacy_track(&new_a, &leg_a, Some("ytdlp:vid1:140:a"), Some(1234));
        assert!(!leg_a.exists() && new_a.exists());

        // 2. Cooldown retry turns an initial 403 into 200 on the exact same extracted URLs.
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn({
            let hits = hits.clone();
            async move {
                loop {
                    let Ok((mut s, _)) = listener.accept().await else { break };
                    let hits = hits.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let n = s.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        if req.contains("/video") && hits.fetch_add(1, Ordering::SeqCst) == 0 {
                            let _ = s.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        } else {
                            let body = vec![0x42u8; 8192];
                            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: none\r\nConnection: close\r\n\r\n", body.len());
                            let _ = s.write_all(head.as_bytes()).await;
                            let _ = s.write_all(&body).await;
                        }
                    });
                }
            }
        });

        let fake_ff = root.join("ffmpeg");
        std::fs::write(&fake_ff, "#!/bin/sh\nout=\"\"\nfor a in \"$@\"; do out=\"$a\"; done\nprintf 'muxed' > \"$out\"\n").unwrap();
        let yt_once = root.join("yt-once");
        let ext_cnt = root.join("ext-cnt");
        let json = format!(
            r#"{{"id":"c1","title":"Cooldown Clip","ext":"mp4","requested_formats":[{{"format_id":"401","url":"http://{addr}/video","ext":"mp4","protocol":"https","filesize":8192}},{{"format_id":"140","url":"http://{addr}/audio","ext":"m4a","protocol":"https","filesize":8192}}]}}"#
        );
        std::fs::write(
            &yt_once,
            format!("#!/bin/sh\nprintf '1' >> \"{}\"\nif [ \"$1\" = \"--dump-single-json\" ]; then\n  printf '%s' '{json}'\n  exit 0\nfi\nexit 99\n", ext_cnt.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_ff, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::set_permissions(&yt_once, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let res = download_with_tools(
            &engine::client().unwrap(),
            &yt_once,
            Some(&fake_ff),
            "https://www.youtube.com/watch?v=c1",
            Target::Dir(dl.clone()),
            1,
            VideoDownloadOpts { format_expr: Some("401+140".into()), ..Default::default() },
            Vec::new(),
            RateLimiter::new(0),
            Arc::new(Stats::default()),
            Arc::new(phase::Phase::idle()),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(matches!(res, Outcome::Done(_)), "cooldown retry should succeed without failing");
        assert_eq!(std::fs::read(&ext_cnt).unwrap().len(), 1, "should reuse same URLs without re-extracting");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[ignore = "live repro for YouTube 403 cooldown on retry + pause/resume"]
    #[tokio::test]
    async fn live_youtube_retry_with_format() {
        let url = "https://youtu.be/rknT9TsPxG4";
        let root = std::env::temp_dir().join(format!("sdm-live-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let client = engine::client().unwrap();
        let dest = root.join("Another Indian trash smartphone_.mp4");
        let opts = VideoDownloadOpts {
            format_expr: Some("401+140".into()),
            ..Default::default()
        };

        // 1. Fresh Retry (pre_extract: None) must overcome initial 403 cooldown and make progress, then pause cleanly.
        let cancel1 = CancellationToken::new();
        let st1 = Arc::new(Stats::default());
        let ph1 = Arc::new(phase::Phase::idle());
        let h1 = tokio::spawn({
            let cl = client.clone();
            let d = dest.clone();
            let o = opts.clone();
            let s = st1.clone();
            let p = ph1.clone();
            let c = cancel1.clone();
            async move {
                download(&cl, url, Target::File(d), 16, o, Vec::new(), RateLimiter::new(0), s, p, c).await
            }
        });
        for _ in 0..200 {
            if st1.downloaded() > 2 * 1024 * 1024 || h1.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        cancel1.cancel();
        let r1 = h1.await.unwrap().expect("attempt 1 should not error with 403");
        println!("RETRY STEP 1: outcome={r1:?}, downloaded={}", st1.downloaded());
        assert!(st1.downloaded() > 0, "must download partial bytes without 403 failure");

        // 2. Second Retry/Resume adopts/keeps partial progress and advances without 403 failure.
        let prev = st1.downloaded();
        let cancel2 = CancellationToken::new();
        let st2 = Arc::new(Stats::default());
        let ph2 = Arc::new(phase::Phase::idle());
        let h2 = tokio::spawn({
            let cl = client.clone();
            let d = dest.clone();
            let o = opts.clone();
            let s = st2.clone();
            let p = ph2.clone();
            let c = cancel2.clone();
            async move {
                download(&cl, url, Target::File(d), 16, o, Vec::new(), RateLimiter::new(0), s, p, c).await
            }
        });
        for _ in 0..200 {
            if st2.downloaded() > prev + 1024 * 1024 || h2.is_finished() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        cancel2.cancel();
        let r2 = h2.await.unwrap().expect("attempt 2 resume should not error with 403");
        println!("RETRY STEP 2: outcome={r2:?}, downloaded={} (prev={prev})", st2.downloaded());
        assert!(st2.downloaded() >= prev, "resume must keep and continue partial progress");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[ignore = "live network smoke test for YouTube bot-check recovery & download"]
    #[tokio::test]
    async fn live_youtube_bot_recovery_and_download() {
        let url = "https://youtu.be/dB6sowSVcZw";
        let root = std::env::temp_dir().join(format!("sdm-live-yt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let client = engine::client().unwrap();
        let cancel = CancellationToken::new();

        // Start with empty cookies (zero user setup) to verify automatic recovery on Linux.
        let info = inspect(&client, url, "", &[], &cancel).await.unwrap().expect("inspection completed");
        println!(
            "LIVE YT INSPECT: title={:?}, qualities={}, resolved_cookies={:?}",
            info.title,
            info.qualities.len(),
            info.resolved_cookies
        );
        assert!(info.qualities.len() >= 3, "expected real resolutions beyond storyboard: {}", info.qualities.len());

        // Pick the smallest non-storyboard option (audio-only) to download end-to-end quickly.
        let chosen = info
            .qualities
            .iter()
            .rev()
            .find(|q| q.pre_extract.is_some())
            .expect("must have pre-extracted format");
        println!("LIVE YT DOWNLOAD PICK: {} ({}) size={}", chosen.label, chosen.detail, chosen.size);

        let stats = Arc::new(Stats::default());
        let phase = Arc::new(phase::Phase::idle());
        let opts = VideoDownloadOpts {
            quality: Quality::Audio,
            format_expr: Some(chosen.format_expr.clone()),
            pre_extract: chosen.pre_extract.clone(),
            prefs: VideoPrefs { cookies: info.resolved_cookies.clone(), ..Default::default() },
            ..Default::default()
        };
        let outcome = download(&client, url, Target::Dir(root.clone()), 16, opts, Vec::new(), RateLimiter::new(0), stats.clone(), phase, cancel)
            .await
            .unwrap();
        match outcome {
            Outcome::Done(path) => {
                let len = std::fs::metadata(&path).unwrap().len();
                println!("LIVE YT DONE: path={}, bytes={len}", path.display());
                assert!(len > 100 * 1024, "downloaded file too small: {len}");
            }
            other => panic!("expected Outcome::Done, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn size_estimation_english_detection_and_clean_status_text() {
        for tag in ["en", "EN", "en-US", "en-GB", "en_orig", "eng", "en-live"] {
            assert!(is_english_lang(tag), "expected English for {tag:?}");
        }
        for tag in ["", "es", "fr", "ja", "eo", "english-ish", "de-AT"] {
            assert!(!is_english_lang(tag), "did not expect English for {tag:?}");
        }

        let ph = phase::Phase::new(phase::EXTRACTING);
        ph.set_step("yt-dlp", "Fetching video metadata");
        let txt = ph.status_text().unwrap();
        assert!(txt.starts_with("Fetching video metadata"));
        assert!(!txt.contains('['));
        assert!(!txt.contains("yt-dlp"));

        let missing_size_json = r#"{
            "title": "Unknown Size Clip",
            "webpage_url": "https://example.com/clip",
            "extractor_key": "Generic",
            "formats": [
                {"format_id": "v1", "ext": "mp4", "vcodec": "avc1", "acodec": "mp4a", "width": 1280, "height": 720, "protocol": "https", "url": "https://example.com/v1.mp4"}
            ]
        }"#;
        let info = parse_inspection("https://example.com/clip", missing_size_json.as_bytes()).unwrap();
        assert_eq!(info.qualities[0].size, "Size unknown");
    }

    #[tokio::test]
    async fn enrich_inspection_sizes_probes_hls_clen_and_generic_head() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let yt_playlist = {
            let mut s = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:5\n");
            s.push_str("#EXTINF:5.0,\nhttps://rr1---sn-test.googlevideo.com/seg0/clen%3D12000000/range/0-999\n");
            for i in 1..40 {
                s.push_str(&format!("#EXTINF:5.0,\nhttps://rr1---sn-test.googlevideo.com/seg{i}/clen%3D12000000\n"));
            }
            s.push_str("#EXT-X-ENDLIST\n");
            s
        };
        let vod_playlist = {
            let mut s = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
            for i in 0..10 {
                s.push_str(&format!("#EXTINF:2.0,\nhttp://{addr}/seg{i}.ts\n"));
            }
            s.push_str("#EXT-X-ENDLIST\n");
            s
        };

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let yt = yt_playlist.clone();
                let vod = vod_playlist.clone();
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 4096];
                    let n = sock.read(&mut req_buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");
                    let resp = if method == "GET" && path == "/yt.m3u8" {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{yt}",
                            yt.len()
                        )
                    } else if method == "GET" && path == "/vod.m3u8" {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{vod}",
                            vod.len()
                        )
                    } else if method == "HEAD" && path.starts_with("/seg") {
                        "HTTP/1.1 200 OK\r\nContent-Length: 500000\r\nConnection: close\r\n\r\n".to_string()
                    } else {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let json = format!(
            r#"{{
                "title": "HLS Size Probe",
                "webpage_url": "https://example.com/watch",
                "extractor_key": "Test",
                "duration": 20,
                "formats": [
                    {{"format_id": "140", "ext": "m4a", "acodec": "mp4a.40.2", "vcodec": "none", "abr": 128, "filesize": 1000000, "protocol": "https", "url": "http://{addr}/audio.m4a"}},
                    {{"format_id": "yt_hls", "ext": "mp4", "vcodec": "avc1", "acodec": "none", "width": 1920, "height": 1080, "fps": 30, "tbr": 3000, "protocol": "m3u8_native", "url": "http://{addr}/yt.m3u8"}},
                    {{"format_id": "vod_hls", "ext": "mp4", "vcodec": "vp09", "acodec": "none", "width": 1280, "height": 720, "fps": 30, "tbr": 1000, "protocol": "m3u8", "url": "http://{addr}/vod.m3u8"}}
                ]
            }}"#
        );
        let mut info = parse_inspection("https://example.com/watch", json.as_bytes()).unwrap();
        let client = engine::client().unwrap();
        let cancel = CancellationToken::new();
        enrich_inspection_sizes(&client, &[], &mut info, &cancel).await;

        assert_eq!(info.qualities[0].format_expr, "yt_hls+140");
        assert_eq!(info.qualities[0].size, crate::format::fmt_size(12_000_000 + 1_000_000));
        assert_eq!(info.qualities[1].format_expr, "vod_hls+140");
        assert_eq!(info.qualities[1].size, crate::format::fmt_size(5_000_000 + 1_000_000));
        srv.abort();
    }

    #[tokio::test]
    async fn probe_hls_handles_aes128_byterange_discontinuity_and_master_playlists() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let aes_pl = {
            let mut s = String::from(
                "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-KEY:METHOD=AES-128,URI=\"http://127.0.0.1/key\",IV=0x0\n",
            );
            for i in 0..6 {
                s.push_str(&format!("#EXTINF:10.0,\nhttp://{addr}/aes/seg{i}.ts\n"));
            }
            s.push_str("#EXT-X-DISCONTINUITY\n#EXTINF:5.0,\n");
            s.push_str(&format!("http://{addr}/aes/seg6.ts\n#EXT-X-ENDLIST\n"));
            s
        };
        let byterange_pl = format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"http://{addr}/range.mp4\",BYTERANGE=\"500@0\"\n#EXT-X-BYTERANGE:1000000@500\n#EXTINF:4.0,\nhttp://{addr}/range.mp4\n#EXT-X-BYTERANGE:2000000@1000500\n#EXTINF:4.0,\nhttp://{addr}/range.mp4\n#EXT-X-ENDLIST\n"
        );
        let master_pl = format!(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000\nhttp://{addr}/low.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2400000\nhttp://{addr}/high.m3u8\n"
        );
        let high_pl = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXTINF:6.0,\nhttp://{addr}/hi0.ts\n#EXTINF:6.0,\nhttp://{addr}/hi1.ts\n#EXT-X-ENDLIST\n"
        );

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let aes_pl = aes_pl.clone();
                let byterange_pl = byterange_pl.clone();
                let master_pl = master_pl.clone();
                let high_pl = high_pl.clone();
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 4096];
                    let n = sock.read(&mut req_buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf_slice(&req_buf, n));
                    let mut parts = req.lines().next().unwrap_or("").split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");
                    let resp = match (method, path) {
                        ("GET", "/aes/master.m3u8") => format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{aes_pl}",
                            aes_pl.len()
                        ),
                        ("GET", "/range.m3u8") => format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{byterange_pl}",
                            byterange_pl.len()
                        ),
                        ("GET", "/master.m3u8") => format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{master_pl}",
                            master_pl.len()
                        ),
                        ("GET", "/high.m3u8") => format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{high_pl}",
                            high_pl.len()
                        ),
                        ("HEAD", p) if p.starts_with("/aes/seg") => {
                            let len = if p.ends_with("seg6.ts") { 1_000_000 } else { 2_000_000 };
                            format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n")
                        }
                        ("HEAD", p) if p == "/hi0.ts" || p == "/hi1.ts" => {
                            "HTTP/1.1 200 OK\r\nContent-Length: 3500000\r\nConnection: close\r\n\r\n".to_string()
                        }
                        _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        fn buf_slice(b: &[u8], n: usize) -> &[u8] {
            &b[..n.min(b.len())]
        }

        let json = format!(
            r#"{{
                "title": "AES Clip",
                "webpage_url": "https://example.com/aes",
                "extractor_key": "Generic",
                "duration": 65,
                "url": "http://{addr}/aes/master.m3u8",
                "ext": "mp4",
                "protocol": "m3u8_native",
                "formats": [
                    {{"format_id": "0", "url": "http://{addr}/aes/master.m3u8", "ext": "mp4", "protocol": "m3u8_native"}}
                ]
            }}"#
        );
        let mut info = parse_inspection("https://example.com/aes", json.as_bytes()).unwrap();
        let client = engine::client().unwrap();
        let cancel = CancellationToken::new();
        enrich_inspection_sizes(&client, &[], &mut info, &cancel).await;
        // Exact sum: 6 * 2_000_000 + 1_000_000 = 13_000_000
        assert_eq!(info.qualities[0].size, crate::format::fmt_size(13_000_000));

        // 0-RTT ByteRange exact sum: 500 + 1_000_000 + 2_000_000 = 3_000_500
        let br_sz = probe_hls_stream_size(&client, &format!("http://{addr}/range.m3u8"), engine::HeaderMap::new(), &cancel).await;
        assert_eq!(br_sz, Some((3_000_500, false)));

        // Master playlist follows highest bandwidth variant and sums segments: 2 * 3_500_000 = 7_000_000
        let m_sz = probe_hls_stream_size(&client, &format!("http://{addr}/master.m3u8"), engine::HeaderMap::new(), &cancel).await;
        assert_eq!(m_sz, Some((7_000_000, false)));

        srv.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn aes128_subprocess_download_locks_exact_total_without_fluctuation() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let root = std::env::temp_dir().join(format!("sdm-hls-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let pl = format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-KEY:METHOD=AES-128,URI=\"http://{addr}/key\"\n#EXTINF:10.0,\nhttp://{addr}/seg0.ts\n#EXTINF:10.0,\nhttp://{addr}/seg1.ts\n#EXT-X-ENDLIST\n"
        );
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let pl = pl.clone();
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 4096];
                    let n = sock.read(&mut req_buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    let mut parts = req.lines().next().unwrap_or("").split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");
                    let resp = match (method, path) {
                        ("GET", "/master.m3u8") => format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{pl}",
                            pl.len()
                        ),
                        ("HEAD", "/seg0.ts" | "/seg1.ts") => {
                            "HTTP/1.1 200 OK\r\nContent-Length: 5000000\r\nConnection: close\r\n\r\n".to_string()
                        }
                        _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let fake_yt = root.join("yt-dlp");
        let json = format!(
            r#"{{"title":"Locked Size Clip","ext":"mp4","url":"http://{addr}/master.m3u8","protocol":"m3u8_native","formats":[{{"format_id":"0","url":"http://{addr}/master.m3u8","ext":"mp4","protocol":"m3u8_native"}}]}}"#
        );
        write_exec(
            &fake_yt,
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"--dump-single-json\" ]; then\n  printf '%s' '{json}'\n  exit 0\nfi\nout=\"\"\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    -o) out=\"$2\"; shift 2;;\n    *) shift;;\n  esac\ndone\nsleep 0.25\nprintf 'SDM_PROG:0:100000:0:4000000\\n'\nsleep 0.05\nprintf 'SDM_PROG:0:250000:0:14500000\\n'\nsleep 0.05\nprintf 'SDM_PROG:0:500000:0:7200000\\n'\nsleep 0.05\nprintf '0123456789' > \"$out\"\n"
            ),
        );

        let dl = root.join("dl");
        std::fs::create_dir_all(&dl).unwrap();
        let client = engine::client().unwrap();
        let stats = Arc::new(Stats::default());
        let phase = Arc::new(phase::Phase::idle());

        let observed = Arc::new(std::sync::Mutex::new(Vec::<(u64, bool)>::new()));
        let obs_clone = observed.clone();
        let st_poll = stats.clone();
        let stop_poll = CancellationToken::new();
        let stop_clone = stop_poll.clone();
        let poll = tokio::spawn(async move {
            while !stop_clone.is_cancelled() {
                if let Some(t) = st_poll.total() {
                    let entry = (t, st_poll.is_total_approx());
                    let mut g = obs_clone.lock().unwrap();
                    if g.last().copied() != Some(entry) {
                        g.push(entry);
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });

        let out = download_with_tools(
            &client,
            &fake_yt,
            None,
            "https://example.com/watch",
            Target::Dir(dl),
            8,
            VideoDownloadOpts::default(),
            Vec::new(),
            RateLimiter::new(0),
            stats.clone(),
            phase,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        stop_poll.cancel();
        let _ = poll.await;
        assert!(matches!(out, Outcome::Done(_)));

        let snap = observed.lock().unwrap().clone();
        // Exact 10_000_000 resolved in background must NOT be overwritten by noisy 4M/14.5M/7.2M yt-dlp estimates!
        assert!(snap.iter().any(|&(t, ap)| t == 10_000_000 && !ap), "expected exact locked 10MB total, got {snap:?}");
        assert!(!snap.iter().any(|&(t, _)| t == 4_000_000 || t == 14_500_000 || t == 7_200_000), "noisy yt-dlp estimates leaked into total: {snap:?}");

        srv.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn progressive_anchor_probe_prevents_early_small_estimate_on_large_hls() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let root = std::env::temp_dir().join(format!("sdm-hls-anchor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut pl = format!("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-KEY:METHOD=AES-128,URI=\"http://{addr}/key\"\n");
        for i in 0..20 {
            pl.push_str(&format!("#EXTINF:10.0,\nhttp://{addr}/seg{i}.ts\n"));
        }
        pl.push_str("#EXT-X-ENDLIST\n");

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let pl = pl.clone();
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 4096];
                    let n = sock.read(&mut req_buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    let mut parts = req.lines().next().unwrap_or("").split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");
                    if method == "GET" && path == "/big.m3u8" {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{pl}",
                            pl.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if method == "HEAD" && path.starts_with("/seg") {
                        // Delay non-anchor seg1 slightly so anchor (~50MB) vs final exact (50MB) arrive in two stages.
                        if path == "/seg1.ts" {
                            tokio::time::sleep(Duration::from_millis(160)).await;
                        }
                        let _ = sock
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2500000\r\nConnection: close\r\n\r\n")
                            .await;
                    } else {
                        let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    }
                });
            }
        });

        let fake_yt = root.join("yt-dlp");
        let json = format!(
            r#"{{"title":"Anchor Clip","ext":"mp4","url":"http://{addr}/big.m3u8","protocol":"m3u8_native","formats":[{{"format_id":"0","url":"http://{addr}/big.m3u8","ext":"mp4","protocol":"m3u8_native"}}]}}"#
        );
        write_exec(
            &fake_yt,
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"--dump-single-json\" ]; then\n  printf '%s' '{json}'\n  exit 0\nfi\nout=\"\"\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    -o) out=\"$2\"; shift 2;;\n    *) shift;;\n  esac\ndone\nprintf 'SDM_PROG:0:50000:0:4500000\\n'\nsleep 0.28\nprintf '0123456789' > \"$out\"\n"
            ),
        );

        let dl = root.join("dl");
        std::fs::create_dir_all(&dl).unwrap();
        let client = engine::client().unwrap();
        let stats = Arc::new(Stats::default());
        let phase = Arc::new(phase::Phase::idle());

        let observed = Arc::new(std::sync::Mutex::new(Vec::<(u64, bool)>::new()));
        let obs_clone = observed.clone();
        let st_poll = stats.clone();
        let stop_poll = CancellationToken::new();
        let stop_clone = stop_poll.clone();
        let poll = tokio::spawn(async move {
            while !stop_clone.is_cancelled() {
                if let Some(t) = st_poll.total() {
                    let entry = (t, st_poll.is_total_approx());
                    let mut g = obs_clone.lock().unwrap();
                    if g.last().copied() != Some(entry) {
                        g.push(entry);
                    }
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        });

        let out = download_with_tools(
            &client,
            &fake_yt,
            None,
            "https://example.com/big",
            Target::Dir(dl),
            8,
            VideoDownloadOpts::default(),
            Vec::new(),
            RateLimiter::new(0),
            stats.clone(),
            phase,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        stop_poll.cancel();
        let _ = poll.await;
        assert!(matches!(out, Outcome::Done(_)));

        let snap = observed.lock().unwrap().clone();
        assert!(!snap.iter().any(|&(t, _)| t == 4_500_000), "early noisy yt-dlp 4.5MB leaked before 1-RTT anchor: {snap:?}");
        assert!(snap.iter().any(|&(t, ap)| t == 50_000_000 && !ap), "expected final exact 50MB lock, got {snap:?}");

        srv.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn deduplicates_hls_mirrors_muxed_and_low_fps_variants() {
        let json = r#"{
            "title": "Dedup Check",
            "webpage_url": "https://example.com/watch",
            "extractor_key": "YouTube",
            "duration": 200,
            "formats": [
                {"format_id": "234", "ext": "mp4", "acodec": "mp4a.40.2", "vcodec": "none", "abr": 130, "protocol": "m3u8_native", "url": "https://example.com/234.m3u8"},
                {"format_id": "140", "ext": "m4a", "acodec": "mp4a.40.2", "vcodec": "none", "abr": 128, "filesize": 3200000, "protocol": "https", "url": "https://example.com/140.m4a"},
                {"format_id": "270", "ext": "mp4", "vcodec": "avc1.640028", "acodec": "none", "width": 1920, "height": 1080, "fps": 25, "tbr": 2500, "protocol": "m3u8_native", "url": "https://example.com/270.m3u8"},
                {"format_id": "137", "ext": "mp4", "vcodec": "avc1.640028", "acodec": "none", "width": 1920, "height": 1080, "fps": 25, "tbr": 2200, "filesize": 55000000, "protocol": "https", "url": "https://example.com/137.mp4"},
                {"format_id": "248", "ext": "webm", "vcodec": "vp09.00.40.08", "acodec": "none", "width": 1920, "height": 1080, "fps": 25, "tbr": 1800, "filesize": 45000000, "protocol": "https", "url": "https://example.com/248.webm"},
                {"format_id": "616", "ext": "mp4", "vcodec": "vp09.00.40.08", "acodec": "none", "width": 1920, "height": 1080, "fps": 25, "tbr": 3200, "format_note": "1080p Premium", "protocol": "m3u8_native", "url": "https://example.com/616.m3u8"},
                {"format_id": "160", "ext": "mp4", "vcodec": "avc1.4d400c", "acodec": "none", "width": 256, "height": 144, "fps": 25, "tbr": 110, "filesize": 2800000, "protocol": "https", "url": "https://example.com/160.mp4"},
                {"format_id": "160-low", "ext": "mp4", "vcodec": "avc1.4d400c", "acodec": "none", "width": 256, "height": 144, "fps": 13, "tbr": 90, "filesize": 2400000, "protocol": "https", "url": "https://example.com/160-low.mp4"},
                {"format_id": "229", "ext": "mp4", "vcodec": "avc1.4d400c", "acodec": "none", "width": 256, "height": 144, "fps": 25, "tbr": 120, "protocol": "m3u8_native", "url": "https://example.com/229.m3u8"}
            ]
        }"#;
        let info = parse_inspection("https://example.com/watch", json.as_bytes()).unwrap();
        let exprs: Vec<&str> = info.qualities.iter().map(|q| q.format_expr.as_str()).collect();
        assert_eq!(exprs, vec!["616+140", "160+140", "140"]);
        assert_eq!(info.qualities[0].label, "1080p");
        assert_eq!(info.qualities[1].label, "144p");
        assert_eq!(info.qualities[2].label, "Audio only");
    }

    #[test]
    fn non_16_9_videos_use_standard_quality_tier_labels() {
        let json = r#"{
            "id": "uw",
            "title": "Ultrawide & Portrait",
            "webpage_url": "https://www.youtube.com/watch?v=uw",
            "extractor_key": "YouTube",
            "duration": 489,
            "formats": [
                {"format_id": "251", "ext": "webm", "acodec": "opus", "vcodec": "none", "abr": 128, "filesize": 7800000, "protocol": "https", "url": "https://example.com/251.webm"},
                {"format_id": "313", "ext": "webm", "vcodec": "vp09.00.50.08", "acodec": "none", "width": 3840, "height": 1920, "fps": 30, "tbr": 7743, "filesize": 473000000, "format_note": "2160p", "protocol": "https", "url": "https://example.com/313.webm"},
                {"format_id": "620", "ext": "mp4", "vcodec": "vp09.00.50.08", "acodec": "none", "width": 2560, "height": 1280, "fps": 30, "tbr": 7048, "protocol": "m3u8_native", "url": "https://example.com/620.m3u8"},
                {"format_id": "137", "ext": "mp4", "vcodec": "avc1.640028", "acodec": "none", "width": 1920, "height": 960, "fps": 30, "tbr": 1955, "filesize": 119000000, "format_note": "1080p60", "protocol": "https", "url": "https://example.com/137.mp4"},
                {"format_id": "short", "ext": "mp4", "vcodec": "avc1.640028", "acodec": "none", "width": 720, "height": 1280, "fps": 30, "tbr": 1200, "protocol": "https", "url": "https://example.com/short.mp4"}
            ]
        }"#;
        let info = parse_inspection("https://www.youtube.com/watch?v=uw", json.as_bytes()).unwrap();
        let labels: Vec<&str> = info.qualities.iter().map(|q| q.label.as_str()).collect();
        let details: Vec<&str> = info.qualities.iter().map(|q| q.detail.as_str()).collect();
        assert_eq!(labels, vec!["2160p", "1440p", "1080p", "720p", "Audio only"]);
        assert!(details[0].starts_with("3840×1920"));
        assert!(details[1].starts_with("2560×1280"));
        assert!(details[2].starts_with("1920×960"));
        assert!(details[3].starts_with("720×1280"));

        // HLS master playlists (including VisionOS YouTube fast-path) must leave
        // `format_note` unset on video variants so `quality_tier` computes standard
        // 16:9-normalized tiers (2160p/1440p/1080p/720p) instead of raw height (1920p/1280p/960p/640p).
        let m3u8 = "\
#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"https://example.com/itag/234/a.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=18000000,RESOLUTION=3840x1920,FRAME-RATE=60.000,CODECS=\"vp09.00.51.08\",AUDIO=\"a\"
https://example.com/itag/628/v.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=9000000,RESOLUTION=2560x1280,FRAME-RATE=60.000,CODECS=\"vp09.00.50.08\",AUDIO=\"a\"
https://example.com/itag/623/v.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1920x960,FRAME-RATE=60.000,CODECS=\"avc1.64002a\",AUDIO=\"a\"
https://example.com/itag/312/v.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x640,FRAME-RATE=60.000,CODECS=\"avc1.4d4020\",AUDIO=\"a\"
https://example.com/itag/311/v.m3u8
";
        let parsed = parse_hls_master("https://example.com/master.m3u8", m3u8).unwrap();
        let mut fmts = parsed.variants;
        fmts.extend(parsed.audios);
        let synth = Extract {
            id: Some("uw".into()),
            title: Some("Ultrawide HLS".into()),
            ext: Some("mp4".into()),
            filesize: None,
            filesize_approx: None,
            url: None,
            protocol: Some("m3u8_native".into()),
            http_headers: None,
            cookies: None,
            unauthenticated: false,
            requested_formats: None,
            uploader: None,
            channel: None,
            duration: Some(600.0),
            duration_string: None,
            thumbnail: None,
            extractor_key: Some("YouTube".into()),
            is_live: None,
            was_live: None,
            subtitles: None,
            chapters: None,
            formats: Some(fmts),
        };
        let hls_q = build_qualities("https://www.youtube.com/watch?v=uw", &synth, Arc::<[u8]>::from(&b"{}"[..]));
        let hls_labels: Vec<&str> = hls_q.iter().map(|q| q.label.as_str()).collect();
        assert_eq!(hls_labels, vec!["2160p", "1440p", "1080p", "720p", "Audio only"]);

        // 3:2 4K videos (3000×2000) carry `qualityLabel: "2160p"` in adaptiveFormats while
        // the HLS master only reports `RESOLUTION=3000x2000`. Both the Innertube HLS fast-path
        // and build_qualities sibling-dimension lookup must label them `2160p`.
        let data_32 = serde_json::json!({
            "videoDetails": { "title": "3x2 4K", "lengthSeconds": "171" },
            "streamingData": {
                "adaptiveFormats": [
                    { "mimeType": "video/webm; codecs=\"vp09.00.50.08\"", "width": 3000, "height": 2000, "fps": 25, "qualityLabel": "2160p", "contentLength": "250924886" },
                    { "mimeType": "video/webm; codecs=\"vp09.00.50.08\"", "width": 2160, "height": 1440, "fps": 25, "qualityLabel": "1440p", "contentLength": "94151966" },
                    { "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"", "averageBitrate": 130000, "contentLength": "2768240" }
                ]
            }
        });
        let m3u8_32 = "\
#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"234\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"https://example.com/itag/234/a.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=13596000,RESOLUTION=3000x2000,FRAME-RATE=25.000,CODECS=\"vp09.00.50.08\",AUDIO=\"234\"
https://example.com/itag/625/v.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=7984000,RESOLUTION=2160x1440,FRAME-RATE=25.000,CODECS=\"vp09.00.50.08\",AUDIO=\"234\"
https://example.com/itag/620/v.m3u8
";
        let (_, raw_32) = innertube_hls_to_extract_json("vid3x24k", "UA", &data_32, "https://example.com/master.m3u8", m3u8_32).unwrap();
        let info_32 = parse_inspection("https://www.youtube.com/watch?v=vid3x24k", &raw_32).unwrap();
        let labels_32: Vec<&str> = info_32.qualities.iter().map(|q| q.label.as_str()).collect();
        assert_eq!(labels_32, vec!["2160p", "1440p", "Audio only"]);
        assert!(info_32.qualities[0].detail.starts_with("3000×2000"));

        // Sibling fallback in build_qualities when an HLS format has no `format_note` but a
        // direct format with identical (width, height) declares `2160p`.
        let json_32_sibling = r#"{
            "id": "sib",
            "title": "Sibling Tier",
            "webpage_url": "https://www.youtube.com/watch?v=sib",
            "extractor_key": "YouTube",
            "duration": 171,
            "formats": [
                {"format_id": "140", "ext": "m4a", "acodec": "mp4a.40.2", "vcodec": "none", "abr": 128, "protocol": "https", "url": "https://example.com/140.m4a"},
                {"format_id": "625", "ext": "mp4", "vcodec": "vp09.00.50.08", "acodec": "none", "width": 3000, "height": 2000, "fps": 25, "tbr": 13596, "protocol": "m3u8_native", "url": "https://example.com/625.m3u8"},
                {"format_id": "401", "ext": "mp4", "vcodec": "av01.0.12M.08", "acodec": "none", "width": 3000, "height": 2000, "fps": 25, "tbr": 7269, "format_note": "2160p", "protocol": "https", "url": "https://example.com/401.mp4"}
            ]
        }"#;
        let info_sib = parse_inspection("https://www.youtube.com/watch?v=sib", json_32_sibling.as_bytes()).unwrap();
        let labels_sib: Vec<&str> = info_sib.qualities.iter().map(|q| q.label.as_str()).collect();
        assert_eq!(labels_sib, vec!["2160p", "Audio only"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ytdlp_subprocess_uses_isolated_tmp_dir_and_cleans_up_after_exit_and_timeout() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("sdm-yt-tmp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let ok_script = root.join("yt-dlp-ok");
        std::fs::write(
            &ok_script,
            "#!/bin/sh\nmkdir -p \"$TMPDIR/_MEI_test\"\necho 'data' > \"$TMPDIR/_MEI_test/x\"\nprintf '{\"title\":\"OK\",\"TMP\":\"%s\"}\n' \"$TMPDIR\"\n",
        )
        .unwrap();
        let mut p1 = std::fs::metadata(&ok_script).unwrap().permissions();
        p1.set_mode(0o755);
        std::fs::set_permissions(&ok_script, p1).unwrap();

        let cancel = CancellationToken::new();
        let (_ext, raw, _) = run_ytdlp_json_once_with_timeout(
            &ok_script,
            "https://127.0.0.1/ok",
            None,
            &[],
            "",
            false,
            Duration::from_secs(5),
            None,
            &cancel,
        )
        .await
        .unwrap()
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        let used_tmp = parsed["TMP"].as_str().unwrap();
        let expected_base = root.join(".tmp");
        assert!(used_tmp.starts_with(expected_base.to_str().unwrap()), "expected TMPDIR under {expected_base:?}, got {used_tmp}");
        let leftover: Vec<_> = std::fs::read_dir(&expected_base).unwrap().flatten().collect();
        assert!(leftover.is_empty(), "run dir must be removed on completion: {leftover:?}");

        let hang_script = root.join("yt-dlp-hang");
        std::fs::write(&hang_script, "#!/bin/sh\nmkdir -p \"$TMPDIR/_MEI_hang\"\nsleep 10\n").unwrap();
        let mut p2 = std::fs::metadata(&hang_script).unwrap().permissions();
        p2.set_mode(0o755);
        std::fs::set_permissions(&hang_script, p2).unwrap();

        let Err(err) = run_ytdlp_json_once_with_timeout(
            &hang_script,
            "https://127.0.0.1/hang",
            None,
            &[],
            "",
            false,
            Duration::from_millis(120),
            None,
            &cancel,
        )
        .await
        else {
            panic!("expected timeout error");
        };
        assert!(err.contains("timed out"), "{err}");
        let leftover_after_timeout: Vec<_> = std::fs::read_dir(&expected_base).unwrap().flatten().collect();
        assert!(leftover_after_timeout.is_empty(), "run dir must be removed on timeout: {leftover_after_timeout:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn twitter_direct_mp4_dedupes_hls_and_probes_exact_head_size() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("");
                    let resp = if path.ends_with("/vid/avc1/1920x1080/AdR.mp4") {
                        "HTTP/1.1 200 OK\r\nContent-Length: 10554336\r\nConnection: close\r\n\r\n"
                    } else if path.ends_with("/vid/avc1/1280x720/nL6L.mp4") {
                        "HTTP/1.1 200 OK\r\nContent-Length: 2411724\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let json = format!(
            r#"{{
                "title": "Twitter Forge",
                "webpage_url": "https://x.com/user/status/1/video/1",
                "extractor_key": "Twitter",
                "duration": 47.226,
                "formats": [
                    {{"format_id": "hls-audio-128000-Audio", "ext": "mp4", "vcodec": "none", "tbr": 128, "protocol": "m3u8_native", "url": "http://{addr}/audio.m3u8"}},
                    {{"format_id": "http-10368", "ext": "mp4", "width": 1920, "height": 1080, "tbr": 10368, "filesize_approx": 61204896, "protocol": "https", "url": "http://{addr}/vid/avc1/1920x1080/AdR.mp4"}},
                    {{"format_id": "hls-1771", "ext": "mp4", "width": 1920, "height": 1080, "vcodec": "avc1.640032", "acodec": "none", "tbr": 1771.4, "protocol": "m3u8_native", "url": "http://{addr}/pl/1080.m3u8"}},
                    {{"format_id": "http-2176", "ext": "mp4", "width": 1280, "height": 720, "tbr": 2176, "filesize_approx": 12845472, "protocol": "https", "url": "http://{addr}/vid/avc1/1280x720/nL6L.mp4"}},
                    {{"format_id": "hls-458", "ext": "mp4", "width": 1280, "height": 720, "vcodec": "avc1.64001f", "acodec": "none", "tbr": 458, "protocol": "m3u8_native", "url": "http://{addr}/pl/720.m3u8"}}
                ]
            }}"#
        );
        let mut info = parse_inspection("https://x.com/user/status/1/video/1", json.as_bytes()).unwrap();
        let client = engine::client().unwrap();
        let cancel = CancellationToken::new();
        enrich_inspection_sizes(&client, &[], &mut info, &cancel).await;

        let exprs: Vec<&str> = info.qualities.iter().map(|q| q.format_expr.as_str()).collect();
        assert_eq!(exprs, vec!["http-10368", "http-2176", "hls-audio-128000-Audio"]);
        assert_eq!(info.qualities[0].label, "1080p");
        assert_eq!(info.qualities[0].size, crate::format::fmt_size(10_554_336));
        assert_eq!(info.qualities[1].label, "720p");
        assert_eq!(info.qualities[1].size, crate::format::fmt_size(2_411_724));
        srv.abort();
    }

    #[test]
    fn quick_preview_parsers_handle_twitter_reddit_oembed_and_opengraph() {
        assert_eq!(
            twitter_status_id("https://x.com/zeroxtlt/status/2129259504483119604/video/1").as_deref(),
            Some("2129259504483119604")
        );
        assert_eq!(
            twitter_status_id("https://twitter.com/i/statuses/987654321?s=20").as_deref(),
            Some("987654321")
        );
        assert_eq!(twitter_status_id("https://example.com/status/123"), None);

        let syn = br#"{
            "text": "Introducing Forge &amp; Rust\nMore details",
            "user": {"name": "Thomas"},
            "video": {"poster": "https://pbs.twimg.com/thumb.jpg"}
        }"#;
        let (t, img) = parse_twitter_syndication_preview(syn);
        assert_eq!(t.as_deref(), Some("Thomas - Introducing Forge & Rust"));
        assert_eq!(img.as_deref(), Some("https://pbs.twimg.com/thumb.jpg"));

        let fx = br#"{
            "tweet": {
                "text": "Fx video post",
                "author": {"name": "Alice"},
                "media": {"videos": [{"thumbnail_url": "https://pbs.twimg.com/fx.jpg"}]}
            }
        }"#;
        let (t, img) = parse_fxtwitter_preview(fx);
        assert_eq!(t.as_deref(), Some("Alice - Fx video post"));
        assert_eq!(img.as_deref(), Some("https://pbs.twimg.com/fx.jpg"));

        let oembed = br#"{"title":"Episode 6 &quot;Live&quot;","thumbnail_url":"https://s1.dmcdn.net/v/123/x720"}"#;
        let (t, img) = parse_oembed_preview(oembed);
        assert_eq!(t.as_deref(), Some("Episode 6 \"Live\""));
        assert_eq!(img.as_deref(), Some("https://s1.dmcdn.net/v/123/x720"));

        let reddit = br#"[{"data":{"children":[{"data":{
            "title":"Cool clip &amp; more",
            "thumbnail":"self",
            "preview":{"images":[{"source":{"url":"https://preview.redd.it/clip.jpg?width=640&amp;auto=webp"}}]}
        }}]}}]"#;
        let (t, img) = parse_reddit_json_preview(reddit);
        assert_eq!(t.as_deref(), Some("Cool clip & more"));
        assert_eq!(img.as_deref(), Some("https://preview.redd.it/clip.jpg?width=640&auto=webp"));

        let reddit_sentinel = br#"[{"data":{"children":[{"data":{"title":"Text post","thumbnail":"default"}}]}}]"#;
        assert_eq!(parse_reddit_json_preview(reddit_sentinel), (Some("Text post".into()), None));

        // OpenGraph reversed attributes, single quotes, relative URL, and <title> fallback.
        let html = r#"
            <html><head>
              <meta content='/assets/poster.jpg?v=1' property='og:image'>
              <TITLE>Fallback &amp; Title</TITLE>
            </head><body></body></html>
        "#;
        let (t, img) = parse_html_head_preview("https://cdn.example.com/watch/42", html);
        assert_eq!(t.as_deref(), Some("Fallback & Title"));
        assert_eq!(img.as_deref(), Some("https://cdn.example.com/assets/poster.jpg?v=1"));
    }

    #[tokio::test]
    async fn quick_preview_fetches_opengraph_title_and_thumbnail_from_local_server() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1x1 PNG.
        let png_bytes: Vec<u8> = vec![
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01,
            0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41,
            0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49,
            0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let png = png_bytes.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.lines().next().unwrap_or("").split_whitespace().nth(1).unwrap_or("");
                    if path == "/thumb.png" {
                        let hdr = format!("HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", png.len());
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&png).await;
                    } else {
                        let body = "<html><head><meta property=\"og:title\" content=\"Demo Clip\"><meta property=\"og:image\" content=\"/thumb.png\"></head><body>hello</body></html>";
                        let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let client = engine::client().unwrap();
        let cancel = CancellationToken::new();
        let (title, thumb) = quick_preview(&client, &format!("http://{addr}/watch/123"), &cancel).await;
        assert_eq!(title.as_deref(), Some("Demo Clip"));
        let thumb = thumb.expect("thumbnail decoded");
        assert_eq!((thumb.width, thumb.height), (1, 1));
        srv.abort();
    }

    #[tokio::test]
    async fn calculating_sizes_carries_tbr_and_updates_progressively() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let mut parts = req.lines().next().unwrap_or("").split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");
                    let resp = if method == "HEAD" && path == "/known.mp4" {
                        "HTTP/1.1 200 OK\r\nContent-Length: 10485760\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    };
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let json = format!(
            r#"{{
                "title": "Mirror TBR & Calculating Test",
                "webpage_url": "https://example.com/v",
                "extractor_key": "Test",
                "duration": 100,
                "formats": [
                    {{"format_id": "1080p", "ext": "mp4", "height": 1080, "protocol": "https", "url": "http://{addr}/known.mp4"}},
                    {{"format_id": "hls-2000", "ext": "mp4", "height": 1080, "tbr": 2000.0, "protocol": "m3u8_native", "url": "http://{addr}/hls.m3u8"}},
                    {{"format_id": "720p", "ext": "mp4", "height": 720, "protocol": "https", "url": "http://{addr}/missing.mp4"}}
                ]
            }}"#
        );
        let mut info = parse_inspection("https://example.com/v", json.as_bytes()).unwrap();
        mark_calculating_sizes(&mut info);
        // 1080p carries ~tbr estimate from its deduplicated HLS mirror; 720p has no tbr so shows Calculating…
        assert!(info.qualities[0].size.starts_with('~'), "got {}", info.qualities[0].size);
        assert_eq!(info.qualities[1].size, CALCULATING_SIZE);

        let client = engine::client().unwrap();
        let cancel = CancellationToken::new();
        let mut seen_updates = Vec::new();
        let dur = info.duration_secs;
        probe_inspection_sizes(&client, &[], &mut info.qualities, dur, &cancel, |u| seen_updates.extend(u)).await;
        assert_eq!(info.qualities[0].size, "10.00 MB");
        assert_eq!(info.qualities[1].size, "Size unknown");
        assert!(!seen_updates.is_empty());
        srv.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn aborts_ytdlp_redirect_loop_immediately() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("sdm-loop-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-ytdlp.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nwhile true; do\n  echo '[Reddit] Extracting URL: https://www.reddit.com/r/x/comments/1/p/' >&2\n  echo '[generic] Extracting URL: https://www.reddit.com/gallery/1' >&2\n  sleep 0.02\ndone\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let t0 = std::time::Instant::now();
        let cancel = CancellationToken::new();
        let err = run_ytdlp_json_once_with_timeout(
            &script,
            "https://www.reddit.com/r/x/comments/1/p/",
            None,
            &[],
            "",
            false,
            Duration::from_secs(10),
            None,
            &cancel,
        )
        .await
        .err()
        .expect("redirect loop should return Err");
        assert!(t0.elapsed() < Duration::from_secs(2), "loop abort took too long: {:?}", t0.elapsed());
        assert!(err.contains("No downloadable video found"), "unexpected err: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_subtitle_hints_dedups_and_ranks() {
        use crate::ipc::SubtitleHint;
        let mut subs = vec![VideoSubtitleEntry {
            lang: "es".into(),
            name: "Spanish".into(),
            exts: "SRT".into(),
            srt_url: Some("https://cdn.example.com/es.srt".into()),
            vtt_url: None,
        }];
        merge_subtitle_hints(
            &mut subs,
            &[
                SubtitleHint {
                    url: "https://cdn.example.com/es.srt".into(),
                    lang: Some("es".into()),
                    name: Some("Spanish".into()),
                    ext: Some("srt".into()),
                },
                SubtitleHint {
                    url: "https://cdn.example.com/es.vtt".into(),
                    lang: Some("es".into()),
                    name: Some("Spanish".into()),
                    ext: Some("vtt".into()),
                },
                SubtitleHint {
                    url: "https://cdn.example.com/en.vtt".into(),
                    lang: Some("en".into()),
                    name: Some("English".into()),
                    ext: Some("vtt".into()),
                },
                SubtitleHint {
                    url: "javascript:alert(1)".into(),
                    lang: Some("fr".into()),
                    name: None,
                    ext: Some("vtt".into()),
                },
            ],
        );
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0].lang, "en");
        assert_eq!(subs[0].exts, "VTT");
        assert_eq!(subs[1].lang, "es");
        assert_eq!(subs[1].exts, "SRT / VTT");
    }

    #[tokio::test]
    async fn postprocess_single_media_embeds_webvtt_into_mp4() {
        let Some(ff) = find_tool("ffmpeg") else {
            return;
        };
        let root = std::env::temp_dir().join(format!("sdm-vtt-mux-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let dest = root.join("video.mp4");
        let make_st = std::process::Command::new(&ff)
            .args([
                "-y", "-v", "error", "-f", "lavfi", "-i", "color=c=black:s=64x64:d=1",
                "-c:v", "libx264",
            ])
            .arg(&dest)
            .status()
            .unwrap();
        if !make_st.success() {
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        let vtt = b"WEBVTT\n\n00:00:00.000 --> 00:00:00.900\nHello SDM\n".to_vec();
        let prefs = VideoPrefs { embed_subtitles: true, ..VideoPrefs::default() };
        let phase = phase::Phase::new(phase::IDLE);
        let client = engine::client().unwrap();
        let res = postprocess_single_media(
            &client,
            Some(&ff),
            &dest,
            "mp4",
            true,
            &[("en".into(), "vtt".into(), vtt)],
            None,
            &prefs,
            &[],
            None,
            0,
            &Stats::default(),
            &phase,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(matches!(res, Outcome::Done(_)));
        assert!(!root.join("video.en.vtt").exists(), "embedded VTT must not fall back to sidecar");
        let probe = std::process::Command::new(&ff)
            .args(["-v", "error", "-i"])
            .arg(&dest)
            .args(["-map", "0:s:0", "-f", "srt", "-"])
            .output()
            .unwrap();
        assert!(probe.status.success(), "output MP4 must contain embedded subtitle stream");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fixup_status_labels_are_specific() {
        assert_eq!(
            fixup_status_label("[FixupM3u8] Fixing MPEG-TS in MP4 container of \"video.mp4\""),
            "Converting stream to MP4"
        );
        assert_eq!(
            fixup_status_label("[FixupM3u8] Fixing MPEG-TS in MKV container of \"video.mkv\""),
            "Converting stream to MKV"
        );
        assert_eq!(
            fixup_status_label("[FixupM4a] Correcting container of \"audio.m4a\""),
            "Fixing audio container"
        );
        assert_eq!(
            fixup_status_label("[FixupTimestamp] Fixing timestamps in \"video.mp4\""),
            "Fixing timestamps"
        );
        assert_eq!(
            fixup_status_label("[FixupDuration] Fixing duration in \"video.mp4\""),
            "Fixing video duration"
        );
        assert_eq!(
            fixup_status_label("[FixupDuplicateMoov] Fixing duplicate MOOV atoms in \"video.mp4\""),
            "Fixing duplicate metadata"
        );
        assert_eq!(
            fixup_status_label("[FixupStretched] Fixing aspect ratio in \"video.mp4\""),
            "Fixing aspect ratio"
        );
        assert_eq!(fixup_status_label("[FixupUnknown] Doing something"), "Packaging video");
    }

    #[test]
    fn parses_hls_master_multi_audio_qualities_and_subtitles() {
        let master = "\
#EXTM3U
#EXT-X-VERSION:4
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Hindi\",LANGUAGE=\"hi\",DEFAULT=YES,AUTOSELECT=YES,URI=\"audio/hi/index.m3u8\"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=NO,AUTOSELECT=YES,URI=\"audio/en/index.m3u8\"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"Tamil\",LANGUAGE=\"ta\",DEFAULT=NO,URI=\"audio/ta/index.m3u8\"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"subs/en.m3u8\"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"Spanish\",LANGUAGE=\"es\",DEFAULT=NO,URI=\"subs/es.vtt\"
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,FRAME-RATE=24.0,CODECS=\"avc1.640028,mp4a.40.2\",AUDIO=\"aud\",SUBTITLES=\"subs\"
video/1080p/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720,FRAME-RATE=24.0,CODECS=\"avc1.4d401f,mp4a.40.2\",AUDIO=\"aud\",SUBTITLES=\"subs\"
video/720p/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=854x480,CODECS=\"avc1.4d401e,mp4a.40.2\",AUDIO=\"aud\",SUBTITLES=\"subs\"
video/480p/index.m3u8
";
        let parsed = parse_hls_master("https://cdn.example.com/hls/abc/master.m3u8", master).unwrap();
        assert_eq!(parsed.variants.len(), 3);
        assert_eq!(parsed.audios.len(), 3);
        assert_eq!(parsed.subtitles.len(), 2);
        assert_eq!(parsed.variants[0].height, Some(1080));
        assert_eq!(parsed.audios[0].language.as_deref(), Some("hi"));
        assert_eq!(parsed.audios[0].language_preference, Some(10));
        assert_eq!(parsed.subtitles[0].url, "https://cdn.example.com/hls/abc/subs/en.m3u8");
        assert_eq!(parsed.subtitles[1].url, "https://cdn.example.com/hls/abc/subs/es.vtt");

        let mut formats = parsed.variants;
        formats.extend(parsed.audios);
        let synth = Extract {
            id: None,
            title: Some("Movie".into()),
            ext: Some("mp4".into()),
            filesize: None,
            filesize_approx: None,
            url: None,
            protocol: Some("m3u8_native".into()),
            http_headers: None,
            cookies: None,
            unauthenticated: false,
            requested_formats: None,
            uploader: None,
            channel: None,
            duration: Some(6000.0),
            duration_string: None,
            thumbnail: None,
            extractor_key: None,
            is_live: None,
            was_live: None,
            subtitles: None,
            chapters: None,
            formats: Some(formats),
        };
        let audios = build_audio_tracks(&synth);
        assert_eq!(audios.len(), 3);
        assert_eq!(audios[0].lang, "hi");
        assert!(audios[0].is_default);
        let qualities = build_qualities("https://cdn.example.com/hls/abc/master.m3u8", &synth, Arc::<[u8]>::from(&b"{}"[..]));
        assert!(qualities.len() >= 6, "expected 3 video + 3 language audio-only rows, got {}", qualities.len());

        let (pre, expr, ext) = apply_selected_audio(&qualities[0], &audios[..2]);
        assert_eq!(pre.as_ref().unwrap().tracks.len(), 3);
        assert_eq!(ext, "mp4");
        assert_eq!(expr.matches('+').count(), 2);
    }

    #[test]
    fn stitch_webvtt_segments_strips_duplicate_headers() {
        let s1 = b"\xef\xbb\xbfWEBVTT\n\n00:00:01.000 --> 00:00:03.000\nFirst line\n".to_vec();
        let s2 = b"WEBVTT\r\nX-TIMESTAMP-MAP=MPEGTS:0,LOCAL:00:00:00.000\r\n\r\n00:00:04.000 --> 00:00:06.000\nSecond line\n".to_vec();
        let stitched = String::from_utf8(stitch_webvtt_segments(&[s1, s2])).unwrap();
        assert_eq!(stitched.matches("WEBVTT").count(), 1);
        assert!(stitched.contains("First line"));
        assert!(stitched.contains("Second line"));
    }

    #[tokio::test]
    async fn mux_and_embed_multi_audio_tracks_with_ffmpeg() {
        let Some(ff) = find_tool("ffmpeg") else { return };
        let root = std::env::temp_dir().join(format!("sdm-multiaudio-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let v = root.join("v.mp4");
        let a1 = root.join("a1.m4a");
        let a2 = root.join("a2.m4a");
        let dest = root.join("out.mp4");
        let ok_v = std::process::Command::new(&ff)
            .args(["-y", "-v", "error", "-f", "lavfi", "-i", "color=c=black:s=64x64:d=1", "-c:v", "libx264"])
            .arg(&v)
            .status()
            .unwrap()
            .success();
        let ok_a1 = std::process::Command::new(&ff)
            .args(["-y", "-v", "error", "-f", "lavfi", "-i", "anullsrc=r=44100:cl=stereo:d=1", "-c:a", "aac"])
            .arg(&a1)
            .status()
            .unwrap()
            .success();
        let ok_a2 = std::process::Command::new(&ff)
            .args(["-y", "-v", "error", "-f", "lavfi", "-i", "anullsrc=r=44100:cl=stereo:d=1", "-c:a", "aac"])
            .arg(&a2)
            .status()
            .unwrap()
            .success();
        if !(ok_v && ok_a1 && ok_a2) {
            let _ = std::fs::remove_dir_all(&root);
            return;
        }

        let audios = vec![
            (a1.clone(), "hi".into(), "Hindi".into()),
            (a2.clone(), "en".into(), "English".into()),
        ];
        let out = mux_and_embed(
            &ff,
            MuxInputs::Multi { video: &v, audios: &audios },
            &dest,
            "mp4",
            &[],
            None,
            &[],
            None,
            true,
            false,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(out, Some(dest.clone()));
        assert!(!v.exists() && !a1.exists() && !a2.exists(), "temp tracks must be cleaned up");

        if let Some(ffprobe) = find_tool("ffprobe") {
            let probe = std::process::Command::new(&ffprobe)
                .args(["-v", "error", "-select_streams", "a", "-show_entries", "stream_tags=language", "-of", "csv=p=0"])
                .arg(&dest)
                .output()
                .unwrap();
            let txt = String::from_utf8_lossy(&probe.stdout);
            assert!(txt.contains("hin") && txt.contains("eng"), "expected hin and eng audio streams, got: {txt}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn build_subtitles_accepts_hls_m3u8_playlists() {
        let json = r#"{
            "id": "x",
            "title": "HLS Sub",
            "subtitles": {
                "en": [{ "ext": "m3u8", "name": "English", "url": "https://cdn.example.com/sub/en.m3u8" }],
                "hi": [{ "ext": "vtt", "url": "https://cdn.example.com/sub/hi.vtt" }]
            }
        }"#;
        let info = parse_inspection("https://cdn.example.com/master.m3u8", json.as_bytes()).unwrap();
        assert_eq!(info.subtitles.len(), 2);
        assert_eq!(info.subtitles[0].lang, "en");
        assert_eq!(info.subtitles[0].vtt_url.as_deref(), Some("https://cdn.example.com/sub/en.m3u8"));
        assert_eq!(info.subtitles[1].lang, "hi");
        assert_eq!(info.subtitles[1].name, "Hindi");
    }

    #[test]
    fn track_budget_expands_as_siblings_finish() {
        let bud = TrackBudget::new(32, 4);
        assert_eq!(bud.allowed(true, 32), 20);
        assert_eq!(bud.allowed(false, 4), 4);
        bud.primary_active.store(false, std::sync::atomic::Ordering::Relaxed);
        bud.active_tracks.store(2, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(bud.allowed(false, 4), 16);
        bud.active_tracks.store(1, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(bud.allowed(false, 4), 32);
    }

    #[tokio::test]
    async fn hls_tail_hedge_beats_stalled_primary() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let hits = Arc::new(AtomicUsize::new(0));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let h_srv = hits.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = l.accept().await else { break };
                let h = h_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.contains("GET /m.m3u8") {
                        let body = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\n/seg0.ts\n#EXT-X-ENDLIST\n";
                        let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                        let _ = sock.write_all(hdr.as_bytes()).await;
                    } else if req.contains("GET /seg0.ts") {
                        let attempt = h.fetch_add(1, SeqCst);
                        if attempt == 0 {
                            // First attempt stalls for 5s; hedge should beat it in ~1.5s.
                            tokio::time::sleep(Duration::from_secs(5)).await;
                        }
                        let body = b"FAST_HEDGE_OK";
                        let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                    }
                });
            }
        });

        let root = std::env::temp_dir().join(format!("sdm-hedge-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let dest = root.join("track.mp4");
        let t0 = std::time::Instant::now();
        let res = download_hls_track(
            &engine::client().unwrap(),
            &format!("http://{addr}/m.m3u8"),
            None,
            dest.clone(),
            4,
            engine::HeaderMap::new(),
            RateLimiter::new(0),
            Arc::new(Stats::default()),
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(matches!(res, Outcome::Done(_)));
        assert!(hits.load(SeqCst) >= 2, "expected hedge request to fire");
        assert!(t0.elapsed() < Duration::from_secs(3), "hedge should complete before 5s stall: {:?}", t0.elapsed());
        assert_eq!(std::fs::read(&dest).unwrap(), b"FAST_HEDGE_OK");
        let _ = std::fs::remove_dir_all(&root);
        srv.abort();
    }

    #[tokio::test]
    async fn hls_head_of_line_hedge_prevents_connection_collapse() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let seg0_hits = Arc::new(AtomicUsize::new(0));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let h_srv = seg0_hits.clone();
        let srv = tokio::spawn(async move {
            let mut playlist = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
            for i in 0..32 {
                playlist.push_str(&format!("#EXTINF:2.0,\n/seg{i}.ts\n"));
            }
            playlist.push_str("#EXT-X-ENDLIST\n");
            loop {
                let Ok((mut sock, _)) = l.accept().await else { break };
                let h = h_srv.clone();
                let pl = playlist.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.contains("GET /m.m3u8") {
                        let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{pl}", pl.len());
                        let _ = sock.write_all(hdr.as_bytes()).await;
                    } else if req.contains("GET /seg0.ts") {
                        if h.fetch_add(1, SeqCst) == 0 {
                            tokio::time::sleep(Duration::from_secs(6)).await;
                        }
                        let body = b"SEG0";
                        let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                    } else if req.contains("GET /seg") {
                        let body = b"SEGN";
                        let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                    }
                });
            }
        });

        let root = std::env::temp_dir().join(format!("sdm-hol-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let dest = root.join("track.mp4");
        let t0 = std::time::Instant::now();
        let res = download_hls_track(
            &engine::client().unwrap(),
            &format!("http://{addr}/m.m3u8"),
            None,
            dest.clone(),
            8,
            engine::HeaderMap::new(),
            RateLimiter::new(0),
            Arc::new(Stats::default()),
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(matches!(res, Outcome::Done(_)));
        assert!(seg0_hits.load(SeqCst) >= 2, "expected head-of-line hedge on seg0");
        assert!(t0.elapsed() < Duration::from_secs(3), "head-of-line hedge should finish well before 6s stall: {:?}", t0.elapsed());
        let data = std::fs::read(&dest).unwrap();
        assert_eq!(data.len(), 32 * 4);
        assert!(data.starts_with(b"SEG0SEGN"));
        let _ = std::fs::remove_dir_all(&root);
        srv.abort();
    }

    #[tokio::test]
    async fn hls_resume_with_oversized_pending_buffer_does_not_repause() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let pl = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\n/seg0.ts\n#EXTINF:2.0,\n/seg1.ts\n#EXTINF:2.0,\n/seg2.ts\n#EXT-X-ENDLIST\n";
            loop {
                let Ok((mut sock, _)) = l.accept().await else { break };
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.contains("GET /m.m3u8") {
                        let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{pl}", pl.len());
                        let _ = sock.write_all(hdr.as_bytes()).await;
                    } else if req.contains("GET /seg1.ts") {
                        let body = b"SEG1";
                        let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                    }
                });
            }
        });

        let root = std::env::temp_dir().join(format!("sdm-big-pending-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let track = root.join("video.mp4");
        let part = with_suffix(&track, ".part");
        let meta = with_suffix(&track, ".hls.json");
        let pend_path = with_suffix(&track, ".hls.pending");

        // Pre-populate seg 0 written, seg 1 missing (next_write = 1), seg 2 buffered at 33 MiB (> 32 MiB cap).
        std::fs::write(&part, b"SEG0").unwrap();
        save_hls_state(&meta, &HlsState {
            key: "rk-big-pending".into(),
            total_segs: 3,
            next_seg: 1,
            written: 4,
            init_bytes: 0,
            media_done: 1,
            media_bytes: 4,
            media_secs: 2.0,
        })
        .unwrap();
        let big_seg2 = vec![b'X'; 33 * 1024 * 1024];
        let mut pend = BTreeMap::new();
        pend.insert(2usize, big_seg2);
        save_hls_pending(&pend_path, &pend, &BTreeMap::new()).unwrap();

        let res = download_hls_track(
            &engine::client().unwrap(),
            &format!("http://{addr}/m.m3u8"),
            Some("rk-big-pending"),
            track.clone(),
            4,
            engine::HeaderMap::new(),
            RateLimiter::new(0),
            Arc::new(Stats::default()),
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(matches!(res, Outcome::Done(_)), "oversized pending resume must complete, not re-pause: {res:?}");
        let out_meta = std::fs::metadata(&track).unwrap();
        assert_eq!(out_meta.len(), 8 + 33 * 1024 * 1024);
        let _ = std::fs::remove_dir_all(&root);
        srv.abort();
    }

    #[tokio::test]
    async fn hls_resume_after_pending_drain_never_refetches_or_collapses_to_one_conn() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let req_counts: Arc<Vec<AtomicUsize>> = Arc::new((0..12).map(|_| AtomicUsize::new(0)).collect());
        let active_tail = Arc::new(AtomicUsize::new(0));
        let max_tail_conc = Arc::new(AtomicUsize::new(0));
        let counts_srv = req_counts.clone();
        let active_srv = active_tail.clone();
        let max_srv = max_tail_conc.clone();

        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let mut pl = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
            for i in 0..12 {
                pl.push_str(&format!("#EXTINF:2.0,\n/seg{i}.ts\n"));
            }
            pl.push_str("#EXT-X-ENDLIST\n");
            loop {
                let Ok((mut sock, _)) = l.accept().await else { break };
                let pl = pl.clone();
                let counts = counts_srv.clone();
                let active = active_srv.clone();
                let max_c = max_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.contains("GET /m.m3u8") {
                        let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{pl}", pl.len());
                        let _ = sock.write_all(hdr.as_bytes()).await;
                    } else if let Some(rest) = req.split("GET /seg").nth(1)
                        && let Some(num) = rest.split(".ts").next()
                        && let Ok(idx) = num.parse::<usize>()
                        && idx < 12
                    {
                        counts[idx].fetch_add(1, Ordering::Relaxed);
                        if idx >= 5 {
                            let cur = active.fetch_add(1, Ordering::Relaxed) + 1;
                            max_c.fetch_max(cur, Ordering::Relaxed);
                            tokio::time::sleep(Duration::from_millis(80)).await;
                        }
                        let body = format!("SEG{idx:02}");
                        let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(body.as_bytes()).await;
                        if idx >= 5 {
                            active.fetch_sub(1, Ordering::Relaxed);
                        }
                    }
                });
            }
        });

        let root = std::env::temp_dir().join(format!("sdm-resume-norefetch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let track = root.join("video.mp4");
        let part = with_suffix(&track, ".part");
        let meta = with_suffix(&track, ".hls.json");
        let pend_path = with_suffix(&track, ".hls.pending");

        // Pre-populate seg 0 written, seg 1 missing (next_write = 1), segs 2..5 pre-buffered (> 64 MiB total).
        std::fs::write(&part, b"SEG00").unwrap();
        save_hls_state(&meta, &HlsState {
            key: "rk-norefetch".into(),
            total_segs: 12,
            next_seg: 1,
            written: 5,
            init_bytes: 0,
            media_done: 1,
            media_bytes: 5,
            media_secs: 2.0,
        })
        .unwrap();
        let mut pend = BTreeMap::new();
        pend.insert(2usize, vec![b'A'; 33 * 1024 * 1024]);
        pend.insert(3usize, vec![b'B'; 33 * 1024 * 1024]);
        pend.insert(4usize, b"SEG04".to_vec());
        save_hls_pending(&pend_path, &pend, &BTreeMap::new()).unwrap();

        let res = download_hls_track(
            &engine::client().unwrap(),
            &format!("http://{addr}/m.m3u8"),
            Some("rk-norefetch"),
            track.clone(),
            8,
            engine::HeaderMap::new(),
            RateLimiter::new(0),
            Arc::new(Stats::default()),
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(matches!(res, Outcome::Done(_)), "resumed HLS download must complete: {res:?}");
        for i in 2..=4 {
            assert_eq!(req_counts[i].load(Ordering::Relaxed), 0, "pre-buffered segment {i} must never be re-fetched");
        }
        assert_eq!(req_counts[1].load(Ordering::Relaxed), 1, "gap segment 1 should be fetched once");
        for i in 5..12 {
            assert_eq!(req_counts[i].load(Ordering::Relaxed), 1, "remaining segment {i} should be fetched once");
        }
        assert!(
            max_tail_conc.load(Ordering::Relaxed) >= 4,
            "remaining segments must download concurrently, not collapse to 1 connection (got peak {})",
            max_tail_conc.load(Ordering::Relaxed)
        );
        let out_meta = std::fs::metadata(&track).unwrap();
        assert_eq!(out_meta.len(), 5 + 5 + 33 * 1024 * 1024 + 33 * 1024 * 1024 + 5 + 7 * 5);
        assert!(!pend_path.exists());
        let _ = std::fs::remove_dir_all(&root);
        srv.abort();
    }

    #[test]
    fn innertube_extract_parses_formats_audio_subtitles_chapters_and_selects_expr() {
        assert_eq!(
            extract_json_string_field(r#"var x = {"VISITOR_DATA": "Cgt123_abc"};"#, "VISITOR_DATA").as_deref(),
            Some("Cgt123_abc")
        );
        assert_eq!(
            parse_innertube_mime(r#"video/mp4; codecs="avc1.640028""#),
            ("mp4".into(), "avc1.640028".into(), "none".into())
        );
        assert_eq!(
            parse_innertube_mime(r#"audio/mp4; codecs="mp4a.40.2""#),
            ("m4a".into(), "none".into(), "mp4a.40.2".into())
        );
        assert_eq!(
            parse_innertube_mime(r#"video/mp4; codecs="avc1.42001E, mp4a.40.2""#),
            ("mp4".into(), "avc1.42001E".into(), "mp4a.40.2".into())
        );

        let payload = serde_json::json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": {
                "videoId": "VlyLyBqNvVE",
                "title": "Sample Concert",
                "author": "Studio Channel",
                "lengthSeconds": "300",
                "isLive": false,
                "isLiveContent": false,
                "shortDescription": "0:00 Intro\n1:30 Main Song\n4:00 Encore",
                "thumbnail": {
                    "thumbnails": [
                        { "url": "https://i.ytimg.com/vi/VlyLyBqNvVE/hqdefault.jpg", "width": 480 },
                        { "url": "https://i.ytimg.com/vi/VlyLyBqNvVE/maxresdefault.jpg", "width": 1280 }
                    ]
                }
            },
            "streamingData": {
                "adaptiveFormats": [
                    {
                        "itag": 299,
                        "url": "https://rr1.googlevideo.com/videoplayback?itag=299&clen=50000000",
                        "mimeType": "video/mp4; codecs=\"avc1.64002a\"",
                        "width": 1920, "height": 1080, "fps": 60,
                        "bitrate": 3500000, "contentLength": "50000000",
                        "qualityLabel": "1080p60"
                    },
                    {
                        "itag": 140,
                        "url": "https://rr1.googlevideo.com/videoplayback?itag=140&clen=5000000",
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "bitrate": 129000, "contentLength": "5000000",
                        "audioTrack": { "id": "hi.4", "displayName": "Hindi original", "audioIsDefault": true }
                    },
                    {
                        "itag": 1400,
                        "url": "https://rr1.googlevideo.com/videoplayback?itag=1400&clen=4900000",
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "bitrate": 128000, "contentLength": "4900000",
                        "audioTrack": { "id": "en.4", "displayName": "English", "audioIsDefault": false }
                    }
                ],
                "formats": []
            },
            "captions": {
                "playerCaptionsTracklistRenderer": {
                    "captionTracks": [
                        { "baseUrl": "https://www.youtube.com/api/timedtext?v=VlyLyBqNvVE&lang=en", "languageCode": "en", "name": { "simpleText": "English" } },
                        { "baseUrl": "https://www.youtube.com/api/timedtext?v=VlyLyBqNvVE&lang=en&kind=asr", "languageCode": "en-asr", "kind": "asr", "name": { "simpleText": "English (auto)" } }
                    ]
                }
            }
        });

        let hls_master = "\
#EXTM3U
#EXT-X-MEDIA:URI=\"https://manifest.googlevideo.com/api/manifest/hls_playlist/id/abc/itag/233/playlist/index.m3u8\",TYPE=AUDIO,GROUP-ID=\"233\",NAME=\"Hindi original\",LANGUAGE=\"hi\",DEFAULT=YES
#EXT-X-MEDIA:URI=\"https://manifest.googlevideo.com/api/manifest/hls_playlist/id/abc/itag/234/playlist/index.m3u8\",TYPE=AUDIO,GROUP-ID=\"234\",NAME=\"Hindi original\",LANGUAGE=\"hi\",DEFAULT=YES
#EXT-X-MEDIA:URI=\"https://manifest.googlevideo.com/api/manifest/hls_playlist/id/abc/itag/2340/playlist/index.m3u8\",TYPE=AUDIO,GROUP-ID=\"234\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=NO
#EXT-X-STREAM-INF:BANDWIDTH=3500000,CODECS=\"avc1.64002a,mp4a.40.2\",RESOLUTION=1920x1080,FRAME-RATE=60,AUDIO=\"234\"
https://manifest.googlevideo.com/api/manifest/hls_playlist/id/abc/itag/270/playlist/index.m3u8
";

        let (mut extract, raw) = innertube_hls_to_extract_json(
            "VlyLyBqNvVE",
            "TestVision/1.0",
            &payload,
            "https://manifest.googlevideo.com/api/manifest/hls_variant/master.m3u8",
            hls_master,
        )
        .unwrap();
        let info = parse_inspection("https://youtu.be/VlyLyBqNvVE", &raw).unwrap();
        assert_eq!(info.title, "Sample Concert");
        assert_eq!(info.extractor, "Youtube");
        assert_eq!(info.thumbnail_url.as_deref(), Some("https://i.ytimg.com/vi/VlyLyBqNvVE/maxresdefault.jpg"));
        assert!(info.qualities.iter().any(|q| q.label.contains("1080p") && q.format_expr == "270+234"));
        assert_eq!(info.audio_tracks.len(), 2);
        assert_eq!(info.subtitles.len(), 1, "manual subtitles kept, ASR skipped");
        assert_eq!(
            info.subtitles[0].vtt_url.as_deref(),
            Some("https://www.youtube.com/api/timedtext?v=VlyLyBqNvVE&lang=en&fmt=vtt")
        );
        assert_eq!(info.chapters.len(), 3);
        assert_eq!(info.chapters[1].title, "Main Song");

        // Format selection for direct download / refresh path.
        assert!(select_innertube_format_expr(&mut extract, "270+234"));
        let reqs = extract.requested_formats.as_ref().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].protocol.as_deref(), Some("m3u8_native"));
        assert_eq!(reqs[0].http_headers.as_ref().and_then(|h| h.get("User-Agent")).map(String::as_str), Some("TestVision/1.0"));
        assert!(select_innertube_format_expr(&mut extract, Quality::Best.format_expr()));
        assert_eq!(extract.requested_formats.as_ref().unwrap()[0].format_id.as_deref(), Some("270"));
        assert!(select_innertube_format_expr(&mut extract, Quality::Audio.format_expr()));
        assert!(extract.url.as_deref().unwrap().contains("/itag/234/"));
    }

    #[tokio::test]
    async fn innertube_player_client_fallback_and_auth_block() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = l.accept().await else { break };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.starts_with("GET /home") {
                        let body = r#"<html><script>ytcfg.set({"VISITOR_DATA":"VIS_TEST_1"});</script></html>"#;
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nSet-Cookie: YSC=abc123; Path=/\r\nSet-Cookie: VISITOR_INFO1_LIVE=xyz; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if req.contains("age_vid_001") {
                        let body = r#"{"playabilityStatus":{"status":"LOGIN_REQUIRED","reason":"Sign in to confirm your age"}}"#;
                        let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if req.contains("VISIONOS") {
                        let body = r#"{"playabilityStatus":{"status":"ERROR","reason":"client blocked"}}"#;
                        let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else {
                        let body = r#"{"playabilityStatus":{"status":"OK"},"videoDetails":{"videoId":"ok_vid_0001","title":"Fallback Hit","lengthSeconds":"60"},"streamingData":{"hlsManifestUrl":"https://manifest.googlevideo.com/api/manifest/hls_variant/master.m3u8"}}"#;
                        let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let client = engine::client().unwrap();
        let cancel = CancellationToken::new();
        let session = fetch_innertube_session_from(&client, &format!("http://{addr}/home"), &cancel).await.unwrap();
        assert_eq!(session.visitor, "VIS_TEST_1");
        assert!(session.cookie.contains("YSC=abc123"));

        // VISIONOS fails -> falls back to IOS_PRODUCER cleanly.
        let out = fetch_innertube_player_from(
            &client,
            &format!("http://{addr}/player"),
            "ok_vid_0001",
            &session,
            INNERTUBE_CLIENTS,
            &cancel,
        )
        .await;
        match out {
            InnertubeOutcome::Ok(ua, data) => {
                assert_eq!(ua, INNERTUBE_CLIENTS[1].user_agent);
                assert_eq!(data.pointer("/videoDetails/title").and_then(|v| v.as_str()), Some("Fallback Hit"));
            }
            _ => panic!("expected IOS_PRODUCER fallback to succeed"),
        }

        // Age-gated video returns AuthBlocked immediately.
        let blocked = fetch_innertube_player_from(
            &client,
            &format!("http://{addr}/player"),
            "age_vid_001",
            &session,
            INNERTUBE_CLIENTS,
            &cancel,
        )
        .await;
        assert!(matches!(blocked, InnertubeOutcome::AuthBlocked));
        srv.abort();
    }

    #[test]
    fn deno_escalation_triggers_on_degraded_360p_youtube_and_skips_good_hd() {
        let hd_json = serde_json::json!({
            "id": "VlyLyBqNvVE",
            "title": "HD",
            "formats": [{
                "format_id": "137", "url": "https://example.invalid/v.mp4",
                "ext": "mp4", "protocol": "https", "vcodec": "avc1", "acodec": "none", "height": 1080
            }]
        });
        let hd_ext: Extract = serde_json::from_value(hd_json).unwrap();
        let hd_res = Ok(Some((hd_ext, Arc::<[u8]>::from(&[][..]), "WARNING: [youtube] No supported JavaScript runtime could be found.".to_string())));
        assert!(!should_escalate_to_deno("https://youtu.be/VlyLyBqNvVE", &hd_res));

        let low_json = serde_json::json!({
            "id": "VlyLyBqNvVE",
            "title": "Low",
            "formats": [{
                "format_id": "18", "url": "https://example.invalid/v360.mp4",
                "ext": "mp4", "protocol": "https", "vcodec": "avc1", "acodec": "mp4a", "height": 360
            }]
        });
        let low_ext: Extract = serde_json::from_value(low_json).unwrap();
        let low_res = Ok(Some((low_ext, Arc::<[u8]>::from(&[][..]), "WARNING: [youtube] No supported JavaScript runtime could be found.".to_string())));
        assert_eq!(should_escalate_to_deno("https://youtu.be/VlyLyBqNvVE", &low_res), detect_js_runtime().is_some());
    }

    #[tokio::test]
    #[ignore = "live YouTube fast-path speed test"]
    async fn live_youtube_innertube_inspect_speed() {
        let client = engine::client().unwrap();
        let phase = phase::Phase::new(phase::EXTRACTING);
        let cancel = CancellationToken::new();
        // Warm session first so we measure both cold/warm cleanly.
        let t0 = std::time::Instant::now();
        let info = inspect_with_phase(&client, "https://youtu.be/VlyLyBqNvVE", "", &[], &phase, &cancel)
            .await
            .unwrap()
            .unwrap();
        let dt1 = t0.elapsed().as_secs_f64();
        let t1 = std::time::Instant::now();
        let info2 = inspect_with_phase(&client, "https://youtu.be/aqz-KE-bpKQ", "", &[], &phase, &cancel)
            .await
            .unwrap()
            .unwrap();
        let dt2 = t1.elapsed().as_secs_f64();
        println!(
            "1st (VlyLyBqNvVE): {:.2}s | {} qualities (top={:?}, size={:?}) | {} audio | {} subs",
            dt1,
            info.qualities.len(),
            info.qualities.first().map(|q| &q.label),
            info.qualities.first().map(|q| &q.size),
            info.audio_tracks.len(),
            info.subtitles.len()
        );
        println!(
            "2nd (aqz-KE-bpKQ): {:.2}s | {} qualities (top={:?}, size={:?}) | {} audio | {} subs",
            dt2,
            info2.qualities.len(),
            info2.qualities.first().map(|q| &q.label),
            info2.qualities.first().map(|q| &q.size),
            info2.audio_tracks.len(),
            info2.subtitles.len()
        );
        assert!(info.qualities.iter().any(|q| q.label.contains("2160p") || q.label.contains("1080p")));
        assert!(info2.qualities.iter().any(|q| q.label.contains("2160p") || q.label.contains("1080p")));

        // End-to-end live download of N--EfYqRz7g (previously hit 403 past 10 MB on ANDROID_VR direct HTTPS).
        let t2 = std::time::Instant::now();
        let info3 = inspect_with_phase(&client, "https://www.youtube.com/watch?v=N--EfYqRz7g", "", &[], &phase, &cancel)
            .await
            .unwrap()
            .unwrap();
        let dt3 = t2.elapsed().as_secs_f64();
        let best = info3.qualities.first().unwrap();
        println!(
            "3rd (N--EfYqRz7g): inspect {:.2}s | top={:?} ({}, {}) | pre_extract={}",
            dt3,
            best.label,
            best.size,
            best.proto,
            best.pre_extract.is_some()
        );
        let dir = std::env::temp_dir().join(format!("sdm-yt-live-dl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stats = Arc::new(Stats::default());
        let dl_phase = Arc::new(phase::Phase::new(phase::IDLE));
        let t_dl = std::time::Instant::now();
        let out = download(
            &client,
            "https://www.youtube.com/watch?v=N--EfYqRz7g",
            Target::Dir(dir.clone()),
            16,
            VideoDownloadOpts {
                quality: Quality::Best,
                format_expr: Some(best.format_expr.clone()),
                pre_extract: best.pre_extract.clone(),
                thumbnail: None,
                prefs: VideoPrefs::default(),
            },
            Vec::new(),
            RateLimiter::new(0),
            stats.clone(),
            dl_phase,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let dl_dt = t_dl.elapsed().as_secs_f64();
        let Outcome::Done(path) = out else { panic!("expected Done, got {out:?}") };
        let sz = std::fs::metadata(&path).unwrap().len();
        println!("N--EfYqRz7g downloaded cleanly in {:.2}s -> {} ({:.2} MiB)", dl_dt, path.display(), sz as f64 / 1_048_576.0);
        assert!(sz > 10 * 1024 * 1024, "must download full > 10 MiB video without 403 cap (got {sz})");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_audio_hls_tracks_get_unique_format_ids_and_temp_paths() {
        let data = serde_json::json!({
            "videoDetails": { "title": "Multi Audio Video", "lengthSeconds": "600" },
            "streamingData": { "adaptiveFormats": [] }
        });
        let m3u8 = "\
#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"234\",NAME=\"Hindi original\",LANGUAGE=\"hi\",DEFAULT=YES,URI=\"https://example.com/itag/234/lang/hi/a.m3u8\"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"234\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=NO,URI=\"https://example.com/itag/234/lang/en/a.m3u8\"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"234\",NAME=\"Tamil\",LANGUAGE=\"ta\",DEFAULT=NO,URI=\"https://example.com/itag/234/lang/ta/a.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1920x960,FRAME-RATE=60.000,CODECS=\"vp09.00.50.08\",AUDIO=\"234\"
https://example.com/itag/617/v.m3u8
";
        let (mut ext, raw) = innertube_hls_to_extract_json("vid12345678", "UA", &data, "https://example.com/master.m3u8", m3u8).unwrap();
        let info = parse_inspection("https://www.youtube.com/watch?v=vid12345678", &raw).unwrap();
        let a_ids: Vec<&str> = info.audio_tracks.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(a_ids.len(), 3);
        let uniq: HashSet<&str> = a_ids.iter().copied().collect();
        assert_eq!(uniq.len(), 3, "every audio language must get a unique format_id: {a_ids:?}");
        assert!(a_ids.iter().all(|id| id.starts_with("234-")), "expected 234-N IDs, got {a_ids:?}");

        let (pre, expr, _) = apply_selected_audio(&info.qualities[0], &info.audio_tracks);
        let pre = pre.unwrap();
        assert_eq!(pre.tracks.len(), 4);
        assert!(select_innertube_format_expr(&mut ext, &expr));
        let resolved = ext.requested_formats.unwrap();
        assert_eq!(resolved.len(), 4);
        let audio_urls: HashSet<&str> = resolved[1..].iter().filter_map(|f| f.url.as_deref()).collect();
        assert_eq!(audio_urls.len(), 3, "format_expr {expr} must resolve all 3 distinct audio playlists");

        // Even if duplicate format_ids arrive from an external extractor or legacy saved item,
        // `unique_track_path_and_key` must never hand two concurrent tracks the same temp file.
        let dest = PathBuf::from("/tmp/Multi Audio Video.mkv");
        let mut used_paths = HashSet::new();
        let mut used_keys = HashSet::new();
        let mut got_paths = Vec::new();
        let mut got_keys = Vec::new();
        for idx in 1..=3 {
            let (p, k) = unique_track_path_and_key(
                &dest,
                "a",
                "234",
                "m4a",
                idx,
                Some("ytdlp:vid12345678:234:a".into()),
                &mut used_paths,
                &mut used_keys,
            );
            got_paths.push(p);
            got_keys.push(k.unwrap());
        }
        assert_eq!(got_paths.iter().collect::<HashSet<_>>().len(), 3);
        assert_eq!(got_keys.iter().collect::<HashSet<_>>().len(), 3);
    }

    #[tokio::test]
    async fn hls_playlist_redirect_resolves_relative_segments_against_final_url() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let pl = "#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:2.0,\nseg0.ts\n#EXTINF:2.0,\nseg1.ts\n#EXT-X-ENDLIST\n";
        let seg0 = b"AAAA1111";
        let seg1 = b"BBBB2222";

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let mut parts = req.lines().next().unwrap_or("").split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");
                    let resp = match (method, path) {
                        ("GET", "/start.m3u8") => format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://{addr}/cdn/v2/playlist.m3u8\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                        .into_bytes(),
                        ("GET", "/cdn/v2/playlist.m3u8") => format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{pl}",
                            pl.len()
                        )
                        .into_bytes(),
                        ("HEAD", "/cdn/v2/seg0.ts") => {
                            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", seg0.len()).into_bytes()
                        }
                        ("HEAD", "/cdn/v2/seg1.ts") => {
                            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", seg1.len()).into_bytes()
                        }
                        ("GET", "/cdn/v2/seg0.ts") => {
                            let mut r = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", seg0.len()).into_bytes();
                            r.extend_from_slice(seg0);
                            r
                        }
                        ("GET", "/cdn/v2/seg1.ts") => {
                            let mut r = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", seg1.len()).into_bytes();
                            r.extend_from_slice(seg1);
                            r
                        }
                        _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
                    };
                    let _ = sock.write_all(&resp).await;
                });
            }
        });

        let client = engine::client().unwrap();
        let url = format!("http://{addr}/start.m3u8");
        let cancel = CancellationToken::new();

        let probed = probe_hls_stream_size(&client, &url, engine::HeaderMap::new(), &cancel).await;
        assert_eq!(probed, Some(((seg0.len() + seg1.len()) as u64, false)));

        let tmp = std::env::temp_dir().join(format!("sdm-hls-redir-{}.ts", std::process::id()));
        let _ = std::fs::remove_file(&tmp);
        let stats = Arc::new(Stats::default());
        let out = download_hls_track_with_budget(
            &client,
            &url,
            None,
            tmp.clone(),
            2,
            true,
            None,
            engine::HeaderMap::new(),
            RateLimiter::new(0),
            stats,
            None,
            cancel,
        )
        .await
        .unwrap();
        assert!(matches!(out, Outcome::Done(_)));
        assert_eq!(std::fs::read(&tmp).unwrap(), b"AAAA1111BBBB2222");

        let _ = std::fs::remove_file(&tmp);
        srv.abort();
    }

    #[tokio::test]
    async fn hls_segment_resume_rejects_misaligned_206_and_retries_cleanly() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let hits = hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    let hit = hits.fetch_add(1, Ordering::SeqCst);
                    if hit == 0 && req.contains("range: bytes=4-") {
                        // Misaligned 206 starting at 0 instead of 4: must NOT be appended onto partial!
                        let _ = sock
                            .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-9/10\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789")
                            .await;
                    } else {
                        let _ = sock
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789")
                            .await;
                    }
                });
            }
        });

        let client = engine::client().unwrap();
        let stats = Arc::new(Stats::default());
        stats.set_downloaded(4);
        let (idx, data, complete) = fetch_hls_segment(
            client,
            0,
            format!("http://{addr}/seg0.ts"),
            b"0123".to_vec(),
            engine::HeaderMap::new(),
            RateLimiter::new(0),
            stats,
            true,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(idx, 0);
        assert!(complete);
        assert_eq!(data, b"0123456789", "misaligned 206 must be discarded and retried from byte 0");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        srv.abort();
    }

    #[tokio::test]
    async fn adaptive_hls_size_probe_caps_head_requests_and_preserves_accuracy() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let n = 200usize;
        // Mildly varying segment sizes around 100 KB so true total is known exactly.
        let seg_lens: Vec<u64> = (0..n).map(|i| 90_000 + ((i as u64 % 5) * 5_000)).collect();
        let exact_total: u64 = seg_lens.iter().sum();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let head_count = Arc::new(AtomicUsize::new(0));
        let head_srv = head_count.clone();
        let lens_srv = Arc::new(seg_lens);

        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let head_srv = head_srv.clone();
                let lens = lens_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let mut parts = req.lines().next().unwrap_or("").split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");
                    if method == "HEAD"
                        && let Some(idx) = path.strip_prefix("/s").and_then(|s| s.strip_suffix(".ts")).and_then(|s| s.parse::<usize>().ok())
                        && let Some(&len) = lens.get(idx)
                    {
                        head_srv.fetch_add(1, Ordering::SeqCst);
                        let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n");
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else {
                        let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    }
                });
            }
        });

        let segments: Vec<HlsProbeSegment> = (0..n)
            .map(|i| HlsProbeSegment { url: format!("http://{addr}/s{i}.ts"), secs: 4.0, byte_len: None })
            .collect();
        let client = engine::client().unwrap();
        let opts = HlsSizeOpts {
            duration_hint: None,
            full_head_limit: Some(64),
            sample_head_budget: 24,
            soft_budget: Some(Duration::from_secs(4)),
            concurrency: 8,
        };
        let (est, approx) = resolve_hls_items_size(&client, &segments, None, n as f64 * 4.0, &engine::HeaderMap::new(), opts, &CancellationToken::new())
            .await
            .unwrap();
        let heads = head_count.load(Ordering::SeqCst);
        assert!(approx, "large playlist beyond full_head_limit should return an approximate estimate");
        assert!(heads <= 31, "expected adaptive HEAD budget <= 31 (7 anchors + <= 24 samples), got {heads}");
        let err_pct = (est as f64 - exact_total as f64).abs() / exact_total as f64;
        assert!(err_pct < 0.10, "estimate {est} too far from exact {exact_total} ({:.1}%)", err_pct * 100.0);
        srv.abort();
    }

    #[tokio::test]
    async fn hls_segment_resume_continues_after_capped_206_and_never_truncates() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Case 1: Server caps 206 at bytes 4-6/10, then serves bytes 7-9/10 on continuation.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let hits = hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    hits.fetch_add(1, Ordering::SeqCst);
                    if req.contains("range: bytes=4-") {
                        let _ = sock
                            .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-6/10\r\nContent-Length: 3\r\nConnection: close\r\n\r\n456")
                            .await;
                    } else if req.contains("range: bytes=7-") {
                        let _ = sock
                            .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 7-9/10\r\nContent-Length: 3\r\nConnection: close\r\n\r\n789")
                            .await;
                    } else {
                        let _ = sock.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    }
                });
            }
        });

        let client = engine::client().unwrap();
        let stats = Arc::new(Stats::default());
        stats.set_downloaded(4);
        let (idx, data, complete) = fetch_hls_segment(
            client.clone(),
            0,
            format!("http://{addr}/seg0.ts"),
            b"0123".to_vec(),
            engine::HeaderMap::new(),
            RateLimiter::new(0),
            stats,
            true,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(idx, 0);
        assert!(complete);
        assert_eq!(data, b"0123456789", "capped 206 must continue fetching remaining bytes instead of truncating");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        srv.abort();

        // Case 2: Server returns bytes 4-6/10 and then fails on bytes 7-: must error, never report 7 bytes complete.
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let srv2 = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener2.accept().await else { break };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    if req.contains("range: bytes=4-") {
                        let _ = sock
                            .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-6/10\r\nContent-Length: 3\r\nConnection: close\r\n\r\n456")
                            .await;
                    } else {
                        let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    }
                });
            }
        });

        let stats2 = Arc::new(Stats::default());
        stats2.set_downloaded(4);
        let res = fetch_hls_segment(
            client,
            0,
            format!("http://{addr2}/seg0.ts"),
            b"0123".to_vec(),
            engine::HeaderMap::new(),
            RateLimiter::new(0),
            stats2,
            true,
            CancellationToken::new(),
        )
        .await;
        assert!(res.is_err(), "truncated 206 without remaining bytes must fail, got {res:?}");
        srv2.abort();
    }

    #[tokio::test]
    async fn hls_segment_rejects_inconsistent_416_total_after_larger_206() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Server initially advertises 10 bytes (bytes 4-6/10 -> partial reaches 7 bytes),
        // then responds to bytes=7- with 416 bytes */7. Must reject with FileChanged!
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    if req.contains("range: bytes=4-") {
                        let _ = sock
                            .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-6/10\r\nContent-Length: 3\r\nConnection: close\r\n\r\n456")
                            .await;
                    } else if req.contains("range: bytes=7-") {
                        let _ = sock
                            .write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */7\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    } else {
                        let _ = sock.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    }
                });
            }
        });

        let client = engine::client().unwrap();
        let stats = Arc::new(Stats::default());
        stats.set_downloaded(4);
        let err = fetch_hls_segment(
            client,
            0,
            format!("http://{addr}/seg0.ts"),
            b"0123".to_vec(),
            engine::HeaderMap::new(),
            RateLimiter::new(0),
            stats,
            true,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, Error::FileChanged), "conflicting 416 total must fail with FileChanged, got {err:?}");
        srv.abort();
    }

    #[tokio::test]
    async fn hls_segment_rejects_short_chunked_200_after_known_total() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Server initially advertises 10 bytes (bytes 4-6/10 -> partial reaches 7 bytes),
        // then ignores Range on bytes=7- and sends a chunked 200 OK (no Content-Length) with only 7 bytes.
        // Must NOT report 7 bytes complete!
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                    if req.contains("range: bytes=4-") {
                        let _ = sock
                            .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 4-6/10\r\nContent-Length: 3\r\nConnection: close\r\n\r\n456")
                            .await;
                    } else {
                        let _ = sock
                            .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n7\r\n0123456\r\n0\r\n\r\n")
                            .await;
                    }
                });
            }
        });

        let client = engine::client().unwrap();
        let stats = Arc::new(Stats::default());
        stats.set_downloaded(4);
        let err = fetch_hls_segment(
            client,
            0,
            format!("http://{addr}/seg0.ts"),
            b"0123".to_vec(),
            engine::HeaderMap::new(),
            RateLimiter::new(0),
            stats,
            true,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, Error::Incomplete { got: 7, total: 10 }),
            "short chunked 200 after known total 10 must fail with Incomplete, got {err:?}"
        );
        srv.abort();
    }

    #[test]
    fn youtube_clen_parses_sgoap_audio_segment() {
        let audio_seg = "https://rr3---sn-abc.googlevideo.com/videoplayback/id/123/itag/233/sgoap/clen%3D3871021%3Bdur%3D634.694%3Bgir%3Dyes%3Bitag%3D139%3Blmt%3D1796627076326410/file/seg.ts";
        assert_eq!(youtube_clen(audio_seg), Some(3_871_021));
    }

    #[test]
    fn format_headers_preserves_cookie_user_agent_and_strips_set_cookie_attrs() {
        let extra = vec![
            ("Cookie".to_string(), "ttwid=abc; tt_chain_token=xyz".to_string()),
            ("User-Agent".to_string(), "Mozilla/5.0 Test".to_string()),
        ];
        let hm = format_headers(&extra, None);
        assert_eq!(hm.get("cookie").and_then(|v| v.to_str().ok()), Some("ttwid=abc; tt_chain_token=xyz"));
        assert_eq!(hm.get("user-agent").and_then(|v| v.to_str().ok()), Some("Mozilla/5.0 Test"));

        let raw_cookies = "ttwid=1%7Cabc; Domain=.tiktok.com; Path=/; Secure; Expires=1829337000; tt_chain_token=\"tok\"; Domain=.tiktok.com; Path=/; HttpOnly";
        let hm2 = format_headers_with_cookies(&[], None, Some(raw_cookies), false);
        assert_eq!(
            hm2.get("cookie").and_then(|v| v.to_str().ok()),
            Some("ttwid=1%7Cabc; tt_chain_token=\"tok\"")
        );
    }

    #[tokio::test]
    async fn fetch_hls_segment_without_in_flight_keeps_received_live_and_downloaded_zero() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789")
                .await;
        });

        let client = engine::client().unwrap();
        let stats = Arc::new(Stats::default());
        let (idx, data, complete) = fetch_hls_segment(
            client,
            0,
            format!("http://{addr}/seg0.ts"),
            Vec::new(),
            engine::HeaderMap::new(),
            RateLimiter::new(0),
            stats.clone(),
            false,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(idx, 0);
        assert!(complete);
        assert_eq!(data, b"0123456789");
        assert_eq!(stats.received(), 10, "live speed counter must still count incoming bytes");
        assert_eq!(stats.downloaded(), 0, "unresumable in-flight bytes must not inflate downloaded before completion");
        srv.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn subprocess_reapplies_speed_limit_live_without_progress_spike() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("sdm-ytdlp-live-limit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("mock-ytdlp");
        let log = dir.join("invocations.log");
        let dest = dir.join("video.mp4");
        std::fs::write(&dest, vec![0u8; 64]).unwrap();

        let body = format!(
            r#"#!/bin/sh
echo "$*" >> "{log}"
case "$*" in
  *"--limit-rate 1048576"*)
    echo "SDM_PROG:0:100000000:200000000:0"
    echo "SDM_PROG:0:100500000:200000000:0"
    sleep 10
    ;;
  *)
    count=$(wc -l < "{log}")
    if [ "$count" -eq 1 ]; then
      echo "SDM_PROG:0:100000000:200000000:0"
      echo "SDM_PROG:0:101000000:200000000:0"
      sleep 10
    else
      echo "SDM_PROG:0:100500000:200000000:0"
      echo "SDM_PROG:0:200000000:200000000:0"
      echo "SDM_FILE:{dest}"
    fi
    ;;
esac
"#,
            log = log.display(),
            dest = dest.display()
        );
        std::fs::write(&script, body).unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let limiter = RateLimiter::new(0);
        let stats = Arc::new(Stats::default());
        let phase = Arc::new(phase::Phase::new(phase::IDLE));
        let cancel = CancellationToken::new();
        let client = engine::client().unwrap();

        let lim_bg = limiter.clone();
        let stats_bg = stats.clone();
        let driver = tokio::spawn(async move {
            for _ in 0..50 {
                if stats_bg.downloaded() >= 101_000_000 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(stats_bg.received(), 1_000_000, "initial resumed offset must not spike received");
            lim_bg.set_rate(1 << 20);
            for _ in 0..100 {
                if stats_bg.connections() == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
            lim_bg.set_rate(0);
        });

        let out = run_subprocess(
            &client,
            &script,
            None,
            "https://example.com/master.m3u8",
            b"{}",
            HashMap::new(),
            Vec::new(),
            32,
            "bv*+ba/b",
            &[],
            "",
            &dest,
            "mp4",
            limiter,
            stats.clone(),
            phase,
            0,
            &cancel,
        )
        .await
        .expect("run_subprocess should finish cleanly after live limit changes");
        driver.await.unwrap();

        assert!(matches!(out, Outcome::Done(p) if p == dest));
        let lines: Vec<String> = std::fs::read_to_string(&log).unwrap().lines().map(str::to_string).collect();
        assert_eq!(lines.len(), 3, "expected 3 invocations (unlimited -> 1M -> unlimited), got {lines:?}");
        assert!(lines[0].contains("-N 32") && !lines[0].contains("--limit-rate"), "run 0: {}", lines[0]);
        assert!(lines[1].contains("-N 1") && lines[1].contains("--limit-rate 1048576"), "run 1: {}", lines[1]);
        assert!(lines[2].contains("-N 32") && !lines[2].contains("--limit-rate"), "run 2: {}", lines[2]);
        assert!(stats.received() < 105_000_000, "resumed offsets must never spike received (got {})", stats.received());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn playlist_url_detection_and_canonicalization() {
        assert!(is_playlist_url("https://www.youtube.com/playlist?list=PL12345"));
        assert!(is_playlist_url("https://music.youtube.com/playlist?list=PLabc"));
        assert!(is_playlist_url("https://soundcloud.com/artist/sets/album-name"));
        assert!(is_playlist_url("https://www.dailymotion.com/playlist/x12345"));
        assert!(is_playlist_url("https://vimeo.com/showcase/123456"));
        assert!(is_playlist_url("https://www.bilibili.com/list/123"));
        assert!(!is_playlist_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(!is_playlist_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PL12345"));
        assert!(!is_playlist_url("https://example.com/playlist?list=123"));

        assert!(has_playlist_context("https://www.youtube.com/playlist?list=PL12345"));
        assert!(has_playlist_context("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PL12345"));
        assert!(has_playlist_context("https://youtu.be/dQw4w9WgXcQ?list=PL12345"));
        assert!(!has_playlist_context("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));

        assert_eq!(
            canonical_playlist_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PL12345&index=2"),
            "https://www.youtube.com/playlist?list=PL12345"
        );
        assert_eq!(
            canonical_playlist_url("https://www.youtube.com/watch?v=v1t4MTqdfyI&list=RDv1t4MTqdfyI&start_radio=1"),
            "https://www.youtube.com/watch?v=v1t4MTqdfyI&list=RDv1t4MTqdfyI&start_radio=1"
        );
        assert!(is_youtube_mix_url("https://www.youtube.com/watch?v=v1t4MTqdfyI&list=RDv1t4MTqdfyI&start_radio=1"));
        assert!(!is_youtube_mix_url("https://www.youtube.com/playlist?list=PL12345"));
        assert_eq!(
            canonical_playlist_url("https://soundcloud.com/artist/sets/album-name"),
            "https://soundcloud.com/artist/sets/album-name"
        );
    }

    #[test]
    fn playlist_naming_and_flat_json_parsing() {
        assert_eq!(sanitize_folder_name("My Playlist: Vol 1/2?"), "My Playlist_ Vol 1_2_");
        assert_eq!(sanitize_folder_name("///"), "Playlist");
        assert_eq!(playlist_item_stem(1, "First Video: Intro?"), "1. First Video_ Intro_");
        assert_eq!(playlist_item_stem(10, "Tenth Video"), "10. Tenth Video");
        assert_eq!(playlist_plain_stem("First Video: Intro?"), "First Video_ Intro_");
        assert_eq!(playlist_plain_stem("///"), "video");

        let raw = br#"{
            "_type": "playlist",
            "id": "PLtest",
            "title": "Demo Playlist",
            "extractor_key": "YoutubeTab",
            "webpage_url": "https://www.youtube.com/playlist?list=PLtest",
            "entries": [
                {
                    "_type": "url",
                    "ie_key": "Youtube",
                    "id": "aaaaaaaaaaa",
                    "url": "aaaaaaaaaaa",
                    "title": "First Video",
                    "duration": 65.0,
                    "thumbnails": [{"url": "https://i.ytimg.com/vi/aaaaaaaaaaa/hqdefault.jpg"}]
                },
                {
                    "_type": "url",
                    "ie_key": "Youtube",
                    "id": "bbbbbbbbbbb",
                    "url": "https://www.youtube.com/watch?v=bbbbbbbbbbb",
                    "title": "[Deleted video]",
                    "availability": "private"
                },
                {
                    "_type": "playlist",
                    "entries": [
                        {
                            "_type": "url",
                            "ie_key": "Youtube",
                            "id": "ccccccccccc",
                            "url": "https://www.youtube.com/watch?v=ccccccccccc",
                            "title": "Second Video",
                            "duration": 125.0
                        }
                    ]
                }
            ]
        }"#;
        let pl = parse_playlist_json("https://www.youtube.com/playlist?list=PLtest", raw).unwrap();
        assert_eq!(pl.title, "Demo Playlist");
        assert_eq!(pl.extractor, "Youtube");
        assert_eq!(pl.entries.len(), 2);
        assert_eq!(pl.entries[0].index, 1);
        assert_eq!(pl.entries[0].url, "https://www.youtube.com/watch?v=aaaaaaaaaaa");
        assert_eq!(pl.entries[0].duration, "1:05");
        assert_eq!(pl.entries[0].thumbnail_url.as_deref(), Some("https://i.ytimg.com/vi/aaaaaaaaaaa/hqdefault.jpg"));
        assert_eq!(pl.entries[1].index, 2);
        assert_eq!(pl.entries[1].title, "Second Video");
        assert_eq!(pl.entries[1].duration, "2:05");
    }

    #[test]
    fn playlist_quality_specs_cover_all_options() {
        assert_eq!(playlist_quality_spec(0).1, "bv*+ba/b");
        assert!(playlist_quality_spec(1).1.contains("height<=1080"));
        assert!(playlist_quality_spec(2).1.contains("height<=720"));
        assert!(playlist_quality_spec(3).1.contains("height<=480"));
        assert!(playlist_quality_spec(4).1.contains("height<=360"));
        assert_eq!(playlist_quality_spec(5), (Quality::Audio as i32, "ba/b"));
    }

    #[tokio::test]
    #[ignore = "live 10-video playlist download smoke test"]
    async fn live_playlist_10_videos_download() {
        let playlist_url = "https://www.youtube.com/playlist?list=PL6B3937A5D230E335";
        let client = engine::client().expect("http client");
        let phase = Arc::new(phase::Phase::new(phase::EXTRACTING));
        let cancel = CancellationToken::new();

        let t0 = std::time::Instant::now();
        let pl = inspect_playlist_with_phase(&client, playlist_url, "", &[], &phase, &cancel)
            .await
            .expect("inspect_playlist ok")
            .expect("inspect_playlist some");
        eprintln!(
            "[PLAYLIST] title={:?} extractor={} total_entries={} took={:.2}s",
            pl.title,
            pl.extractor,
            pl.entries.len(),
            t0.elapsed().as_secs_f64()
        );
        assert!(pl.entries.len() >= 10, "expected >= 10 entries, got {}", pl.entries.len());

        let base_dir = std::env::temp_dir().join(format!("sdm-live-playlist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base_dir);
        let dir = base_dir.join(sanitize_folder_name(&pl.title));
        std::fs::create_dir_all(&dir).expect("create playlist dir");
        eprintln!("[PLAYLIST] target_dir={}", dir.display());

        let selected: Vec<PlaylistEntry> = pl.entries.into_iter().take(10).collect();
        for e in &selected {
            eprintln!("  [ENTRY] #{}: {} ({}) {}", e.index, e.title, e.duration, e.url);
        }

        // Use 480p preset (index 3) for decent video+audio files with fast completion.
        let (q_i32, fmt_expr) = playlist_quality_spec(3);
        let sem = Arc::new(tokio::sync::Semaphore::new(4));
        let limiter = RateLimiter::new(0);
        let mut states = Vec::new();
        let mut handles = Vec::new();

        for entry in selected.iter().cloned() {
            let stem = playlist_item_stem(entry.index, &entry.title);
            let st = Arc::new(Stats::default());
            let ph = Arc::new(phase::Phase::new(phase::EXTRACTING));
            states.push((entry.index, stem.clone(), st.clone(), ph.clone()));

            let c = client.clone();
            let d = dir.clone();
            let lim = limiter.clone();
            let tok = cancel.clone();
            let s_permit = sem.clone();
            let cookies = pl.resolved_cookies.clone();
            handles.push(tokio::spawn(async move {
                let _permit = s_permit.acquire_owned().await.unwrap();
                let prefs = VideoPrefs {
                    subtitles: Vec::new(),
                    embed_subtitles: false,
                    embed_thumbnail: true,
                    thumbnail_url: entry.thumbnail_url,
                    embed_chapters: false,
                    chapters: Vec::new(),
                    embed_metadata: None,
                    cookies,
                    filename_stem: Some(stem),
                    audio_langs: Vec::new(),
                };
                let opts = VideoDownloadOpts {
                    quality: Quality::from_i32(q_i32),
                    format_expr: Some(fmt_expr.to_string()),
                    pre_extract: None,
                    thumbnail: None,
                    prefs,
                };
                download(&c, &entry.url, Target::Dir(d), 16, opts, Vec::new(), lim, st, ph, tok).await
            }));
        }

        let monitor_stop = CancellationToken::new();
        let m_stop = monitor_stop.clone();
        let m_states = states.clone();
        let monitor = tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(3));
            let mut tick = 0u64;
            loop {
                tokio::select! {
                    _ = m_stop.cancelled() => break,
                    _ = iv.tick() => {
                        tick += 1;
                        let mut parts = Vec::new();
                        for (idx, _stem, st, ph) in &m_states {
                            let done = st.downloaded();
                            let tot = st.total().unwrap_or(0);
                            let conns = st.connections();
                            let status = ph.status_text().unwrap_or_default();
                            if done > 0 || tot > 0 || !status.is_empty() {
                                let pct = if tot > 0 { format!("{:.0}%", (done as f64 / tot as f64) * 100.0) } else { "?".into() };
                                if !status.is_empty() && done == 0 {
                                    parts.push(format!("#{idx}[{status}]"));
                                } else {
                                    parts.push(format!("#{idx}[{pct} {}/{}MB c={conns}]", done / 1_000_000, tot / 1_000_000));
                                }
                            }
                        }
                        eprintln!("[T+{:03}s] {}", tick * 3, parts.join(" "));
                    }
                }
            }
        });

        let mut failures = Vec::new();
        let mut done_files = Vec::new();
        for (idx, h) in handles.into_iter().enumerate() {
            let entry = &selected[idx];
            match h.await.expect("join") {
                Ok(Outcome::Done(path)) => {
                    let sz = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    let fname = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                    eprintln!("[DONE] #{}: {} ({:.2} MB)", entry.index, fname, sz as f64 / 1_048_576.0);
                    done_files.push((entry.index, path, sz));
                }
                Ok(Outcome::Paused) => failures.push(format!("#{}: unexpectedly paused", entry.index)),
                Err(e) => {
                    eprintln!("[FAIL] #{}: {e}", entry.index);
                    failures.push(format!("#{}: {e}", entry.index));
                }
            }
        }
        monitor_stop.cancel();
        let _ = monitor.await;

        assert!(failures.is_empty(), "playlist failures: {failures:#?}");
        assert_eq!(done_files.len(), 10);
        for (idx, path, sz) in &done_files {
            assert!(*sz > 100_000, "file #{idx} too small: {sz} bytes");
            let fname = path.file_name().unwrap().to_string_lossy();
            assert!(fname.starts_with(&format!("{idx}. ")), "bad numbering for #{idx}: {fname}");
            assert!(path.parent() == Some(dir.as_path()), "wrong parent dir for #{idx}: {}", path.display());
            // Ensure no leftover temp/lock files
            assert!(!with_suffix(path, ".sdm-lock").exists(), "leftover lock for #{idx}");
        }
        let leftover: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".sdm-") || n.ends_with(".part") || n.ends_with(".json"))
            .collect();
        assert!(leftover.is_empty(), "leftover temp files: {leftover:?}");
        eprintln!("[SUCCESS] All 10 files completed cleanly in {:.1}s", t0.elapsed().as_secs_f64());

        // Keep path printed for ffprobe verification, then clean up separately.
        eprintln!("[CLEANUP_DIR] {}", base_dir.display());
    }

    #[test]
    fn ytdlp_format_fallback_and_innertube_cookie_isolation() {
        let yt_url = "https://www.youtube.com/watch?v=eK5YupgKt1E";
        let other_url = "https://vimeo.com/123456789";

        // YouTube 1080p60 VisionOS AVC prefers 1080p60 (MP4 then any container, e.g. WebM) ahead of 1080p30, never overshooting via unrestricted /best.
        assert_eq!(
            ytdlp_format_expr_with_fallback(yt_url, "312+234", Quality::Best, None, false, false, &[]),
            "312+234/bestvideo[height=1080][fps>30][ext=mp4]+bestaudio[ext=m4a]/bestvideo[height=1080][fps>30]+bestaudio/bestvideo[height=1080][ext=mp4]+bestaudio[ext=m4a]/bestvideo[height=1080]+bestaudio/bestvideo[height<=1080]+bestaudio/best[height<=1080]"
        );
        // Selected 3-language multi-audio (`en+es+fr`) cascades through size-2 subsets (`en+es`, `en+fr`, `es+fr`) before size-1 (`en`, `es`, `fr`) and generic `ba`, so missing `fr` still downloads BOTH `en` and `es`!
        let tri = ytdlp_format_expr_with_fallback(
            yt_url,
            "312+234-0+234-1+234-2",
            Quality::Best,
            Some(1080),
            true,
            true,
            &["en".into(), "es".into(), "fr".into()],
        );
        let en_t = "(ba[language^=en][ext=m4a]/ba[language^=en])";
        let es_t = "(ba[language^=es][ext=m4a]/ba[language^=es])";
        let fr_t = "(ba[language^=fr][ext=m4a]/ba[language^=fr])";
        let pos_all3 = tri.find(&format!("{en_t}+{es_t}+{fr_t}/")).unwrap();
        let pos_en_es = tri.find(&format!("{en_t}+{es_t}/")).unwrap();
        let pos_es_only = tri.find(&format!("/{es_t}/")).unwrap();
        let pos_generic = tri.find("/ba[ext=m4a]/ba)").unwrap();
        assert!(
            pos_all3 < pos_en_es && pos_en_es < pos_es_only && pos_es_only < pos_generic,
            "expected all-3 -> size-2 subset (en+es) -> single (es) -> generic order in {tri}"
        );
        assert!(format_expr_has_multiaudio(&tri));
        assert!(!format_expr_has_multiaudio("312+234/bestvideo+bestaudio"));

        // 5 selected languages must include ALL 31 non-empty subsets (never exhausting before pairs or singles),
        // and 7 selected languages must still guarantee all pairs and every single language before generic `ba`.
        let five = ytdlp_format_expr_with_fallback(
            yt_url,
            "312+234-0+234-1+234-2+234-3+234-4",
            Quality::Best,
            Some(1080),
            true,
            true,
            &["en".into(), "es".into(), "fr".into(), "pt".into(), "ja".into()],
        );
        let ja_t = "(ba[language^=ja][ext=m4a]/ba[language^=ja])";
        let five_pair = five.find(&format!("/{en_t}+{es_t}/")).unwrap();
        let five_ja = five.find(&format!("/{ja_t}/")).unwrap();
        let five_gen = five.find("/ba[ext=m4a]/ba)").unwrap();
        assert!(five_pair < five_ja && five_ja < five_gen, "5-lang must try en+es pair and ja single before generic");
        assert!(format_expr_has_multiaudio(&five));

        let seven = ytdlp_format_expr_with_fallback(
            yt_url,
            "312+234-0+234-1+234-2+234-3+234-4+234-5+234-6",
            Quality::Best,
            Some(1080),
            true,
            true,
            &["en".into(), "es".into(), "fr".into(), "pt".into(), "ja".into(), "ko".into(), "hi".into()],
        );
        let hi_t = "(ba[language^=hi][ext=m4a]/ba[language^=hi])";
        let seven_pair = seven.find(&format!("/{en_t}+{es_t}/")).unwrap();
        let seven_hi = seven.find(&format!("/{hi_t}/")).unwrap();
        let seven_gen = seven.find("/ba[ext=m4a]/ba)").unwrap();
        assert!(seven_pair < seven_hi && seven_hi < seven_gen, "7-lang must still reserve pairs and all singles before generic");

        // Audio-only multi-language must also trigger `--audio-multistreams`.
        let aud_multi = ytdlp_format_expr_with_fallback(
            yt_url,
            "234-0+234-1",
            Quality::Audio,
            None,
            false,
            true,
            &["en".into(), "es".into()],
        );
        assert!(format_expr_has_multiaudio(&aud_multi));

        // Stats::set_info must allow updating the destination path when fallback switches containers (e.g. .mp4 -> .mkv).
        let st = Stats::default();
        st.set_info(Info { path: PathBuf::from("/tmp/Video.mp4"), filename: "Video.mp4".into(), total: Some(100) });
        assert_eq!(st.info().unwrap().filename, "Video.mp4");
        st.set_info(Info { path: PathBuf::from("/tmp/Video.mkv"), filename: "Video.mkv".into(), total: Some(200) });
        assert_eq!(st.info().unwrap().path, PathBuf::from("/tmp/Video.mkv"));
        assert_eq!(st.info().unwrap().filename, "Video.mkv");

        // Exact track discard removes BOTH completed temp tracks and partial/HLS files while leaving unrelated sibling files untouched.
        let tmp = tempfile::tempdir().unwrap();
        let track_done = tmp.path().join("Video.mp4.sdm-a-234.m4a");
        let track_partial = tmp.path().join("Video.mp4.sdm-v-312.mp4");
        let track_part = with_suffix(&track_partial, ".part");
        let track_hls = with_suffix(&track_partial, ".hls.json");
        let unrelated = tmp.path().join("Video.mp4.backup.part");
        std::fs::write(&track_done, b"completed-audio").unwrap();
        std::fs::write(&track_part, b"123").unwrap();
        std::fs::write(&track_hls, b"{}").unwrap();
        std::fs::write(&unrelated, b"keep").unwrap();
        let mut tracked = vec![track_done.clone(), track_partial];
        discard_exact_track_files(&mut tracked);
        assert!(!track_done.exists(), "completed temp track must be removed so it cannot be reused by a later download");
        assert!(!track_part.exists());
        assert!(!track_hls.exists());
        assert!(unrelated.exists(), "unrelated sibling file must not be touched");
        // YouTube 2160p60 VP9 keeps MKV/high-FPS preference without overshooting.
        assert_eq!(
            ytdlp_format_expr_with_fallback(yt_url, "628+234", Quality::Best, None, false, false, &[]),
            "628+234/bestvideo[height=2160][fps>30]+bestaudio/bestvideo[height=2160]+bestaudio/bestvideo[height<=2160]+bestaudio/best[height<=2160]"
        );
        // Multi-language suffixed VisionOS itags (`-0`) map cleanly.
        assert_eq!(
            ytdlp_format_expr_with_fallback(yt_url, "312-0+234-0", Quality::Best, None, false, false, &[]),
            "312-0+234-0/bestvideo[height=1080][fps>30][ext=mp4]+bestaudio[ext=m4a]/bestvideo[height=1080][fps>30]+bestaudio/bestvideo[height=1080][ext=mp4]+bestaudio[ext=m4a]/bestvideo[height=1080]+bestaudio/bestvideo[height<=1080]+bestaudio/best[height<=1080]"
        );
        // Audio-only VisionOS itags preserve selected language and never fall back to video via `/best`.
        assert_eq!(
            ytdlp_format_expr_with_fallback(yt_url, "234-1", Quality::Best, None, false, false, &["es".into()]),
            "234-1/(ba[language^=es][ext=m4a]/ba[language^=es])/ba[ext=m4a]/ba"
        );
        // Non-YouTube URLs MUST NOT apply YouTube itag assumptions to numeric IDs like "312+234" or "234"!
        assert_eq!(
            ytdlp_format_expr_with_fallback(other_url, "312+234", Quality::Best, None, false, false, &[]),
            format!("312+234/{}", Quality::Best.format_expr())
        );
        assert_eq!(
            ytdlp_format_expr_with_fallback(other_url, "234", Quality::Best, None, false, false, &[]),
            format!("234/{}", Quality::Best.format_expr())
        );
        // Non-YouTube URL with explicit height_hint/fps/mp4 from pre_extract stays bounded to that height.
        assert_eq!(
            ytdlp_format_expr_with_fallback(other_url, "hls-1080+aud-1", Quality::Best, Some(1080), false, true, &[]),
            "hls-1080+aud-1/bestvideo[height=1080][ext=mp4]+bestaudio[ext=m4a]/bestvideo[height=1080]+bestaudio/bestvideo[height<=1080]+bestaudio/best[height<=1080]"
        );
        assert_eq!(
            ytdlp_format_expr_with_fallback(yt_url, "bv[height<=720]+ba/b", Quality::Best, None, false, false, &[]),
            "bv[height<=720]+ba/b"
        );

        // Verify cookie isolation against BOTH actual production INNERTUBE_CLIENTS (VisionOS Safari UA and iOS Producer UA).
        let browser_headers = vec![
            ("Cookie".to_string(), "LOGIN_INFO=secret; SID=abc".to_string()),
            ("Referer".to_string(), "https://www.youtube.com/".to_string()),
            ("Origin".to_string(), "https://www.youtube.com".to_string()),
            ("User-Agent".to_string(), "Mozilla/5.0 Chrome/157".to_string()),
        ];
        let sample_player = serde_json::json!({
            "videoDetails": { "videoId": "eK5YupgKt1E", "title": "Test", "lengthSeconds": "86" }
        });
        let sample_hls = "#EXTM3U\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"https://manifest.googlevideo.com/api/manifest/hls_playlist/itag/234/index.m3u8\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1920x1080,FRAME-RATE=60.000,CODECS=\"avc1.64002a\",AUDIO=\"a\"\n\
            https://manifest.googlevideo.com/api/manifest/hls_playlist/itag/312/index.m3u8\n";

        for client in INNERTUBE_CLIENTS {
            let (extract, _) = innertube_hls_to_extract_json(
                "eK5YupgKt1E",
                client.user_agent,
                &sample_player,
                "https://manifest.googlevideo.com/api/manifest/hls_variant/master.m3u8",
                sample_hls,
            )
            .expect("innertube extract");
            let formats = extract.formats.as_deref().expect("formats");
            assert!(!formats.is_empty());
            for f in formats {
                assert!(f.unauthenticated, "client {} format must be flagged unauthenticated", client.name);
                let merged = format_headers_with_cookies(&browser_headers, f.http_headers.as_ref(), f.cookies.as_deref(), f.unauthenticated);
                assert!(merged.get("cookie").is_none(), "client {} must not receive browser Cookie", client.name);
                assert!(merged.get("referer").is_none(), "client {} must not receive browser Referer", client.name);
                assert!(merged.get("origin").is_none(), "client {} must not receive browser Origin", client.name);
                assert_eq!(merged.get("user-agent").and_then(|v| v.to_str().ok()), Some(client.user_agent));
            }
        }

        // Normal authenticated web/DASH formats (`unauthenticated = false`) still inherit browser cookies.
        let mut web_hdrs = HashMap::new();
        web_hdrs.insert("User-Agent".to_string(), "Mozilla/5.0".to_string());
        let merged_web = format_headers_with_cookies(&browser_headers, Some(&web_hdrs), None, false);
        assert_eq!(
            merged_web.get("cookie").and_then(|v| v.to_str().ok()),
            Some("LOGIN_INFO=secret; SID=abc")
        );
    }

    #[test]
    fn cleanup_owned_deletes_only_owned_tracks_and_preserves_unrelated_files() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside.tmp");
        let sub = tmp.path().join("downloads");
        std::fs::create_dir_all(&sub).unwrap();
        let dest = sub.join("clip.mp4");
        let dest_part = with_suffix(&dest, ".part");
        let owned_v = sub.join("clip.mp4.sdm-v.299.mp4");
        let owned_v_part = with_suffix(&owned_v, ".part");
        let owned_v_hls = with_suffix(&owned_v, ".hls.json");
        let owned_a = sub.join("clip.mp4.sdm-a.140.m4a");
        let mux_tmp = sub.join("clip.mp4.sdm-mux.mp4");
        let sdm_lock = with_suffix(&dest, ".sdm-lock");

        // Unrelated user files & completed destination protection.
        let backup_part = sub.join("clip.mp4.backup.part");
        let sdm_notes = sub.join("clip.mp4.sdm-notes.txt");
        let ambiguous_sdm_v = sub.join("clip.mp4.sdm-v.user.mp4");

        std::fs::write(&outside, b"keep-outside").unwrap();
        std::fs::write(&dest, b"completed-final-video").unwrap();
        std::fs::write(&dest_part, b"part").unwrap();
        std::fs::write(&owned_v_part, b"vpart").unwrap();
        std::fs::write(&owned_v_hls, b"{}").unwrap();
        std::fs::write(&owned_a, b"completed-audio").unwrap();
        std::fs::write(&mux_tmp, b"mux").unwrap();
        std::fs::write(&sdm_lock, SDM_DEST_LOCK_MAGIC).unwrap();
        std::fs::write(&backup_part, b"user-backup").unwrap();
        std::fs::write(&sdm_notes, b"user-notes").unwrap();
        std::fs::write(&ambiguous_sdm_v, b"user-file").unwrap();

        // Validation rejects final `dest`, path traversal, absolute paths, and non-SDM names.
        assert!(owned_temp_track_name(&dest, &dest).is_none(), "single-stream dest must never be tracked as temp");
        assert!(owned_temp_track_name(&dest, &outside).is_none());
        assert!(owned_temp_track_name(&dest, &sdm_notes).is_none());
        assert_eq!(owned_temp_track_name(&dest, &owned_v).as_deref(), Some("clip.mp4.sdm-v.299.mp4"));

        // Even if traversal/dest/unrelated names are injected into owned_track_names, they are rejected!
        cleanup_owned(
            &dest,
            &[
                "clip.mp4.sdm-v.299.mp4".into(),
                "clip.mp4.sdm-a.140.m4a".into(),
                "clip.mp4".into(),
                "../outside.tmp".into(),
                outside.to_string_lossy().into_owned(),
                "clip.mp4.sdm-notes.txt".into(),
                "clip.mp4.backup.part".into(),
            ],
        );

        assert!(!dest_part.exists());
        assert!(!owned_v_part.exists());
        assert!(!owned_v_hls.exists());
        assert!(!owned_a.exists());
        assert!(!mux_tmp.exists());
        assert!(!sdm_lock.exists());
        assert!(dest.exists(), "completed destination file must NEVER be deleted by cleanup_owned");
        assert!(outside.exists(), "path traversal target must NEVER be deleted");
        assert!(backup_part.exists(), "unrelated clip.mp4.backup.part must never be deleted");
        assert!(sdm_notes.exists(), "unrelated clip.mp4.sdm-notes.txt must never be deleted");
        assert!(ambiguous_sdm_v.exists(), "untracked ambiguous file must never be deleted");

        // Legacy upgrade fallback:
        // 1. Unlocked dot-separated track WITH matching SDM `.hls.json` resume key IS cleaned.
        // 2. Ambiguous file without metadata is preserved.
        // 3. Matching track with generic/foreign `.part.json` `url` is preserved.
        // 4. Matching track with another video's SDM resume key is preserved.
        // 5. Track with an actively held OS `.part.lock` (even with SDM magic + matching key)
        //    has ALL its files preserved.
        // 6. Foreign empty `.sdm-lock` (when no corroborated leftovers exist) is preserved.
        let yt_url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
        let legacy_v = sub.join("clip.mp4.sdm-v.312.mp4");
        let legacy_v_part = with_suffix(&legacy_v, ".part");
        let legacy_v_hls = with_suffix(&legacy_v, ".hls.json");
        std::fs::write(&legacy_v_part, b"legacy-hls").unwrap();
        let hls_state = HlsState {
            key: "ytdlp:dQw4w9WgXcQ:312:v".into(),
            total_segs: 10,
            next_seg: 1,
            written: 10,
            init_bytes: 0,
            media_done: 1,
            media_bytes: 10,
            media_secs: 2.0,
        };
        std::fs::write(&legacy_v_hls, serde_json::to_vec(&hls_state).unwrap()).unwrap();

        // Generic unrelated `.part.json` (only has a plain `"url"` string).
        let foreign_meta_track = sub.join("clip.mp4.sdm-v.400.mp4");
        let foreign_meta_part = with_suffix(&foreign_meta_track, ".part");
        let foreign_meta_json = with_suffix(&foreign_meta_track, ".part.json");
        std::fs::write(&foreign_meta_part, b"other-tool-part").unwrap();
        std::fs::write(&foreign_meta_json, b"{\"url\":\"https://example.com/other.mp4\"}").unwrap();

        // Another YouTube video's track (different video ID in SDM resume key).
        let other_vid_track = sub.join("clip.mp4.sdm-v.401.mp4");
        let other_vid_part = with_suffix(&other_vid_track, ".part");
        let other_vid_json = with_suffix(&other_vid_track, ".part.json");
        std::fs::write(&other_vid_part, b"other-yt-part").unwrap();
        std::fs::write(&other_vid_json, b"{\"url\":\"ytdlp:OTHERVID123:401:v\"}").unwrap();

        // Track with ONLY an SDM `.part.lock` (even unlocked) and no corroborating resume key.
        let lock_only_track = sub.join("clip.mp4.sdm-a.251.webm");
        let lock_only_part = with_suffix(&lock_only_track, ".part");
        let lock_only_lock = with_suffix(&lock_only_track, ".part.lock");
        std::fs::write(&lock_only_part, b"lock-only-part").unwrap();
        std::fs::write(&lock_only_lock, b"SDM-LOCK-v1\n").unwrap();

        // Actively locked track (OS exclusive lock held) with matching SDM metadata.
        let active_track = sub.join("clip.mp4.sdm-a.234.m4a");
        let active_part = with_suffix(&active_track, ".part");
        let active_json = with_suffix(&active_track, ".part.json");
        let active_lock_path = with_suffix(&active_track, ".part.lock");
        std::fs::write(&active_part, b"active-audio-data").unwrap();
        std::fs::write(&active_json, b"{\"url\":\"ytdlp:dQw4w9WgXcQ:234:a\"}").unwrap();
        let mut active_lock_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&active_lock_path)
            .unwrap();
        std::io::Write::write_all(&mut active_lock_file, b"SDM-LOCK-v1\n").unwrap();
        std::io::Write::flush(&mut active_lock_file).unwrap();
        active_lock_file.try_lock().unwrap();

        // Unrelated non-empty `.sdm-lock` (without SDM magic) must also be preserved.
        std::fs::write(&sdm_lock, b"not-an-sdm-lock").unwrap();

        cleanup_owned_for_url(&dest, &[], Some(yt_url));
        assert!(!legacy_v_part.exists(), "legacy track with matching SDM .hls.json must be cleaned");
        assert!(!legacy_v_hls.exists());
        assert!(ambiguous_sdm_v.exists(), "ambiguous file without SDM metadata must be preserved");
        assert!(foreign_meta_part.exists(), "track with generic .part.json must be preserved");
        assert!(foreign_meta_json.exists(), "generic .part.json must be preserved");
        assert!(other_vid_part.exists(), "track belonging to another video ID must be preserved");
        assert!(other_vid_json.exists());
        assert!(lock_only_part.exists(), "track with only .part.lock and no matching resume key must be preserved");
        assert!(lock_only_lock.exists());
        assert!(active_part.exists(), "actively locked track .part must NEVER be deleted");
        assert!(active_json.exists(), "actively locked track .part.json must NEVER be deleted");
        assert!(active_lock_path.exists(), "actively locked track .part.lock must NEVER be deleted");
        assert!(sdm_lock.exists(), "foreign .sdm-lock must not be deleted");

        // Even explicit owned_track_names must NEVER delete an actively locked track!
        cleanup_owned_for_url(&dest, &["clip.mp4.sdm-a.234.m4a".into()], Some(yt_url));
        assert!(active_part.exists(), "explicit cleanup must still respect active OS lock");
        assert!(active_json.exists());
        assert!(active_lock_path.exists());
        drop(active_lock_file);

        // Foreign empty `.sdm-lock` with NO corroborated SDM leftovers must be preserved.
        let fresh_dest = sub.join("foreign.mp4");
        let fresh_empty_lock = with_suffix(&fresh_dest, ".sdm-lock");
        std::fs::write(&fresh_empty_lock, b"").unwrap();
        cleanup_owned_for_url(&fresh_dest, &[], Some(yt_url));
        assert!(
            fresh_empty_lock.exists(),
            "foreign empty .sdm-lock without corroborating SDM leftovers must be preserved"
        );

        // An invalid non-empty `owned_track_names` list (where every supplied name is
        // rejected) must NOT fall back to legacy directory scanning.
        let invalid_guard_track = sub.join("clip.mp4.sdm-v.616.mp4");
        let invalid_guard_part = with_suffix(&invalid_guard_track, ".part");
        let invalid_guard_json = with_suffix(&invalid_guard_track, ".part.json");
        std::fs::write(&invalid_guard_part, b"keep-on-invalid-list").unwrap();
        std::fs::write(&invalid_guard_json, b"{\"url\":\"ytdlp:dQw4w9WgXcQ:616:v\"}").unwrap();
        cleanup_owned_for_url(&dest, &["../outside.tmp".into(), "clip.mp4".into()], Some(yt_url));
        assert!(
            invalid_guard_part.exists() && invalid_guard_json.exists(),
            "rejected owned_track_names must never trigger legacy directory scan"
        );
    }

    #[tokio::test]
    async fn cleanup_preserves_real_concurrent_and_paused_engine_downloads() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let body: Vec<u8> = (0..(512 * 1024)).map(|i| (i % 251) as u8).collect();
        let body_srv = Arc::new(body.clone());
        let gate = Arc::new(tokio::sync::Notify::new());
        let gate_srv = gate.clone();
        let first_chunk_sent = Arc::new(tokio::sync::Notify::new());
        let first_chunk_srv = first_chunk_sent.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let body = body_srv.clone();
                let gate = gate_srv.clone();
                let sent = first_chunk_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let is_head = first_line.starts_with("HEAD ");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    if is_head {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nETag: \"live\"\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                        return;
                    }
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes 0-{}/{}\r\nContent-Length: {}\r\nETag: \"live\"\r\nConnection: close\r\n\r\n",
                        body.len() - 1,
                        body.len(),
                        body.len()
                    );
                    if s.write_all(hdr.as_bytes()).await.is_ok() {
                        let split = 128 * 1024;
                        let _ = s.write_all(&body[..split]).await;
                        let _ = s.flush().await;
                        sent.notify_one();
                        if path.starts_with("/active") {
                            gate.notified().await;
                        } else {
                            tokio::time::sleep(Duration::from_secs(10)).await;
                        }
                        let _ = s.write_all(&body[split..]).await;
                    }
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("clip.mp4");
        let yt_url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
        let client = engine::client().unwrap();

        // 1. Real concurrent active engine::download() on a matching `.sdm-v.*` track path.
        let active_track = tmp.path().join("clip.mp4.sdm-v.312.mp4");
        let active_req = engine::Request {
            connections: 1,
            key: Some("ytdlp:dQw4w9WgXcQ:312:v".into()),
            ..engine::Request::new(format!("http://{addr}/active.mp4"), Target::File(active_track.clone()))
        };
        let active_stats = Arc::new(Stats::default());
        let active_cancel = CancellationToken::new();
        let active_client = client.clone();
        let active_task = tokio::spawn(async move {
            engine::download(&active_client, &active_req, &active_stats, &active_cancel).await
        });

        first_chunk_sent.notified().await;
        // Give engine a moment to flush initial bytes onto `.part`.
        tokio::time::sleep(Duration::from_millis(40)).await;

        assert!(with_suffix(&active_track, ".part").exists());
        assert!(with_suffix(&active_track, ".part.json").exists());
        assert!(with_suffix(&active_track, ".part.lock").exists());

        // 2. Real independent paused engine::download() on another `.sdm-v.*` track path.
        let paused_track = tmp.path().join("clip.mp4.sdm-v.299.mp4");
        let paused_req = engine::Request {
            connections: 1,
            ..engine::Request::new(format!("http://{addr}/paused.mp4"), Target::File(paused_track.clone()))
        };
        let paused_stats = Arc::new(Stats::default());
        let paused_cancel = CancellationToken::new();
        let paused_client = client.clone();
        let paused_cancel_clone = paused_cancel.clone();
        let paused_task = tokio::spawn(async move {
            engine::download(&paused_client, &paused_req, &paused_stats, &paused_cancel_clone).await
        });
        first_chunk_sent.notified().await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        paused_cancel.cancel();
        assert!(matches!(paused_task.await.unwrap(), Ok(Outcome::Paused)));
        assert!(with_suffix(&paused_track, ".part").exists());
        assert!(with_suffix(&paused_track, ".part.json").exists());

        // Run cleanup in all four modes: legacy empty list, explicit active ownership,
        // explicit paused HTTP ownership, and invalid list.
        cleanup_owned_for_url(&dest, &[], Some(yt_url));
        cleanup_owned_for_url(&dest, &["clip.mp4.sdm-v.312.mp4".into()], Some(yt_url));
        cleanup_owned_for_url(&dest, &["clip.mp4.sdm-v.299.mp4".into()], Some(yt_url));
        cleanup_owned_for_url(&dest, &["../evil.mp4".into()], Some(yt_url));

        // Active download files and independent paused download files MUST all survive!
        assert!(with_suffix(&active_track, ".part").exists(), "active download .part must survive cleanup");
        assert!(with_suffix(&active_track, ".part.json").exists(), "active download .part.json must survive cleanup");
        assert!(with_suffix(&active_track, ".part.lock").exists(), "active download .part.lock must survive cleanup");
        assert!(with_suffix(&paused_track, ".part").exists(), "independent paused .part must survive cleanup");
        assert!(with_suffix(&paused_track, ".part.json").exists(), "independent paused .part.json must survive cleanup");

        // Release active download and verify it completes byte-exact.
        gate.notify_waiters();
        let Outcome::Done(finished) = active_task.await.unwrap().expect("active download should finish cleanly") else {
            panic!("expected Done");
        };
        assert_eq!(std::fs::read(&finished).unwrap(), body);

        srv.abort();
    }

    #[tokio::test]
    async fn cleanup_protects_active_hls_and_contradictory_explicit_and_reused_dest_metadata() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let seg0: Vec<u8> = vec![0x11; 128 * 1024];
        let seg1: Vec<u8> = vec![0x22; 128 * 1024];
        let mut expected_hls = seg0.clone();
        expected_hls.extend_from_slice(&seg1);

        let seg0_srv = Arc::new(seg0.clone());
        let seg1_srv = Arc::new(seg1.clone());
        let seg0_sent = Arc::new(tokio::sync::Notify::new());
        let seg0_sent_srv = seg0_sent.clone();
        let release_seg1_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release_seg1_flag_srv = release_seg1_flag.clone();
        let release_seg1 = Arc::new(tokio::sync::Notify::new());
        let release_seg1_srv = release_seg1.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let seg0 = seg0_srv.clone();
                let seg1 = seg1_srv.clone();
                let sent = seg0_sent_srv.clone();
                let gate = release_seg1_srv.clone();
                let flag = release_seg1_flag_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.split_whitespace().nth(1).unwrap_or("/");
                    if path == "/playlist.m3u8" {
                        let body = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:5\n#EXTINF:5.0,\n/seg0.ts\n#EXTINF:5.0,\n/seg1.ts\n#EXT-X-ENDLIST\n";
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                        let _ = s.write_all(body.as_bytes()).await;
                    } else if path == "/seg0.ts" {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            seg0.len()
                        );
                        if s.write_all(hdr.as_bytes()).await.is_ok() && s.write_all(&seg0).await.is_ok() {
                            let _ = s.flush().await;
                            sent.notify_one();
                        }
                    } else if path == "/seg1.ts" {
                        while !flag.load(std::sync::atomic::Ordering::Acquire) {
                            gate.notified().await;
                        }
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            seg1.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                        let _ = s.write_all(&seg1).await;
                    }
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("clip.mp4");
        let dest_lock = with_suffix(&dest, ".sdm-lock");
        std::fs::write(&dest_lock, SDM_DEST_LOCK_MAGIC).unwrap();

        let track_a = tmp.path().join("clip.mp4.sdm-v.312.mp4");
        let url_a = "https://www.youtube.com/watch?v=123456789ab";
        let url_b = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
        let client = engine::client().unwrap();

        // 1. Start a real active native HLS download for video A (`123456789ab`).
        let stats = Arc::new(Stats::default());
        let cancel = CancellationToken::new();
        let hls_client = client.clone();
        let hls_track = track_a.clone();
        let hls_stats = stats.clone();
        let hls_cancel = cancel.clone();
        let hls_task = tokio::spawn(async move {
            download_hls_track(
                &hls_client,
                &format!("http://{addr}/playlist.m3u8"),
                Some("ytdlp:123456789ab:312:v"),
                hls_track,
                2,
                engine::HeaderMap::new(),
                RateLimiter::new(0),
                hls_stats,
                None,
                hls_cancel,
            )
            .await
        });

        seg0_sent.notified().await;
        tokio::time::sleep(Duration::from_millis(60)).await;

        assert!(engine::is_locked(&track_a), "active native HLS track must hold engine::ActiveLock");
        assert!(with_suffix(&track_a, ".part").exists());

        // Cleanup with stale explicit ownership (even matching video A or different video B)
        // must preserve BOTH the active HLS partial AND `dest.sdm-lock`!
        cleanup_owned_for_url(&dest, &["clip.mp4.sdm-v.312.mp4".into()], Some(url_a));
        cleanup_owned_for_url(&dest, &["clip.mp4.sdm-v.312.mp4".into()], Some(url_b));
        cleanup_owned_for_url(&dest, &[], Some(url_b));
        assert!(with_suffix(&track_a, ".part").exists(), "active HLS .part must survive stale cleanup");
        assert!(dest_lock.exists(), "destination .sdm-lock must survive while HLS track is active");

        // Pause the HLS download so it writes `.hls.json` (`ytdlp:123456789ab:312:v`) and releases lock.
        cancel.cancel();
        assert!(matches!(hls_task.await.unwrap(), Ok(Outcome::Paused)));
        assert!(!engine::is_locked(&track_a), "lock must be released after HLS pause");
        assert!(with_suffix(&track_a, ".part").exists());
        assert!(with_suffix(&track_a, ".hls.json").exists());

        // 2. Contradictory ownership (both legacy AND explicit): cleanup for DIFFERENT video B
        // MUST preserve video A's paused HLS files AND `dest.sdm-lock`!
        cleanup_owned_for_url(&dest, &[], Some(url_b));
        assert!(with_suffix(&track_a, ".part").exists(), "paused HLS .part must survive mismatched legacy cleanup");
        assert!(with_suffix(&track_a, ".hls.json").exists(), "paused HLS .hls.json must survive mismatched legacy cleanup");
        assert!(dest_lock.exists(), "dest .sdm-lock must survive mismatched legacy cleanup");

        cleanup_owned_for_url(&dest, &["clip.mp4.sdm-v.312.mp4".into()], Some(url_b));
        assert!(with_suffix(&track_a, ".part").exists(), "paused HLS .part must survive contradictory explicit cleanup");
        assert!(with_suffix(&track_a, ".hls.json").exists(), "paused HLS .hls.json must survive contradictory explicit cleanup");
        assert!(dest_lock.exists(), "dest .sdm-lock must survive when sibling track belongs to another video");

        // 3. Reused destination protection: another download owns `reused.mp4.part` + `.part.json`
        // (and `.hls.json`) for video A; cleanup for video B (e.g. old container path after switch)
        // MUST preserve all of video A's destination-level recovery files and `.sdm-lock`!
        let reused_dest = tmp.path().join("reused.mp4");
        let reused_part = with_suffix(&reused_dest, ".part");
        let reused_json = with_suffix(&reused_dest, ".part.json");
        let reused_hls = with_suffix(&reused_dest, ".hls.json");
        let reused_lock = with_suffix(&reused_dest, ".sdm-lock");
        std::fs::write(&reused_part, b"other-download-partial").unwrap();
        std::fs::write(&reused_json, b"{\"url\":\"ytdlp:123456789ab:single:18\"}").unwrap();
        std::fs::write(
            &reused_hls,
            serde_json::to_vec(&HlsState {
                key: "ytdlp:123456789ab:single:312".into(),
                total_segs: 2,
                next_seg: 1,
                written: 100,
                init_bytes: 0,
                media_done: 1,
                media_bytes: 100,
                media_secs: 5.0,
            })
            .unwrap(),
        )
        .unwrap();
        std::fs::write(&reused_lock, SDM_DEST_LOCK_MAGIC).unwrap();

        cleanup_owned_for_url(&reused_dest, &[], Some(url_b));
        assert!(reused_part.exists(), "reused destination .part belonging to another video must be preserved");
        assert!(reused_json.exists(), "reused destination .part.json belonging to another video must be preserved");
        assert!(reused_hls.exists(), "reused destination .hls.json belonging to another video must be preserved");
        assert!(reused_lock.exists(), "reused destination .sdm-lock belonging to another video must be preserved");

        // Matching video A cleanup DOES clean video A's paused destination-level recovery files.
        cleanup_owned_for_url(&reused_dest, &[], Some(url_a));
        assert!(!reused_part.exists(), "matching video A cleanup should remove its own .part");
        assert!(!reused_json.exists());
        assert!(!reused_hls.exists());
        assert!(!reused_lock.exists());

        // Resume video A's paused HLS download and confirm it completes byte-exact.
        release_seg1_flag.store(true, std::sync::atomic::Ordering::Release);
        release_seg1.notify_waiters();
        let Outcome::Done(done_path) = download_hls_track(
            &client,
            &format!("http://{addr}/playlist.m3u8"),
            Some("ytdlp:123456789ab:312:v"),
            track_a.clone(),
            2,
            engine::HeaderMap::new(),
            RateLimiter::new(0),
            Arc::new(Stats::default()),
            None,
            CancellationToken::new(),
        )
        .await
        .expect("resumed HLS track should finish cleanly") else {
            panic!("expected Done");
        };
        assert_eq!(std::fs::read(&done_path).unwrap(), expected_hls);
        assert!(!engine::is_locked(&track_a));

        srv.abort();
    }

    #[tokio::test]
    async fn multi_track_joinset_preserves_original_track_order_when_audio_finishes_first_in_reverse() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let Some(ffmpeg) = crate::preview::find_in_path("ffmpeg") else { return };
        let tmp = tempfile::tempdir().unwrap();
        let v_src = tmp.path().join("src_v.mp4");
        let a_en = tmp.path().join("src_en.m4a");
        let a_es = tmp.path().join("src_es.m4a");
        let a_fr = tmp.path().join("src_fr.m4a");
        assert!(std::process::Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=160x90:rate=15:duration=1", "-c:v", "libx264", "-preset", "ultrafast"])
            .arg(&v_src)
            .status()
            .is_ok_and(|s| s.success()));
        for (dst, freq) in [(&a_en, "440"), (&a_es, "550"), (&a_fr, "660")] {
            assert!(std::process::Command::new(&ffmpeg)
                .args(["-v", "error", "-y", "-f", "lavfi", "-i", &format!("sine=frequency={freq}:duration=1"), "-c:a", "aac"])
                .arg(dst)
                .status()
                .is_ok_and(|s| s.success()));
        }
        let v_bytes = Arc::new(std::fs::read(&v_src).unwrap());
        let en_bytes = Arc::new(std::fs::read(&a_en).unwrap());
        let es_bytes = Arc::new(std::fs::read(&a_es).unwrap());
        let fr_bytes = Arc::new(std::fs::read(&a_fr).unwrap());

        // Serve in REVERSE completion order: fr (0 ms) -> es (40 ms) -> en (80 ms) -> video (140 ms).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (vb, enb, esb, frb) = (v_bytes.clone(), en_bytes.clone(), es_bytes.clone(), fr_bytes.clone());
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let (vb, enb, esb, frb) = (vb.clone(), enb.clone(), esb.clone(), frb.clone());
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.split_whitespace().nth(1).unwrap_or("/");
                    let (delay_ms, data): (u64, Arc<Vec<u8>>) = match path {
                        "/fr.m4a" => (0, frb),
                        "/es.m4a" => (40, esb),
                        "/en.m4a" => (80, enb),
                        _ => (140, vb),
                    };
                    if delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len()
                    );
                    if s.write_all(hdr.as_bytes()).await.is_ok() {
                        let _ = s.write_all(&data).await;
                    }
                });
            }
        });

        let make_fmt = |fid: &str, url: String, ext: &str, vcodec: &str, acodec: &str, lang: Option<&str>, len: usize| FormatInfo {
            format_id: Some(fid.into()),
            url: Some(url),
            ext: Some(ext.into()),
            protocol: Some("https".into()),
            filesize: Some(len as u64),
            filesize_approx: None,
            vcodec: Some(vcodec.into()),
            acodec: Some(acodec.into()),
            width: (vcodec != "none").then_some(160),
            height: (vcodec != "none").then_some(90),
            fps: (vcodec != "none").then_some(15.0),
            tbr: None,
            abr: None,
            format_note: lang.map(str::to_string),
            http_headers: None,
            cookies: None,
            unauthenticated: false,
            language: lang.map(str::to_string),
            language_preference: None,
        };
        let pre = Arc::new(PreExtracted {
            id: Some("revorder".into()),
            title: "ReverseOrder".into(),
            ext: "mp4".into(),
            tracks: vec![
                make_fmt("299", format!("http://{addr}/v.mp4"), "mp4", "avc1", "none", None, v_bytes.len()),
                make_fmt("140-en", format!("http://{addr}/en.m4a"), "m4a", "none", "mp4a", Some("en"), en_bytes.len()),
                make_fmt("140-es", format!("http://{addr}/es.m4a"), "m4a", "none", "mp4a", Some("es"), es_bytes.len()),
                make_fmt("140-fr", format!("http://{addr}/fr.m4a"), "m4a", "none", "mp4a", Some("fr"), fr_bytes.len()),
            ],
            single: None,
            raw_json: Arc::<[u8]>::from(&b"{}"[..]),
        });

        let dest = tmp.path().join("ReverseOrder.mp4");
        let opts = VideoDownloadOpts {
            quality: Quality::Best,
            format_expr: Some("299+140-en+140-es+140-fr".into()),
            pre_extract: Some(pre),
            thumbnail: None,
            prefs: VideoPrefs::default(),
        };
        let client = engine::client().unwrap();
        let Outcome::Done(out_path) = download(
            &client,
            &format!("http://{addr}/watch"),
            Target::File(dest),
            1,
            opts,
            Vec::new(),
            RateLimiter::new(0),
            Arc::new(Stats::default()),
            Arc::new(phase::Phase::new(phase::IDLE)),
            CancellationToken::new(),
        )
        .await
        .expect("reverse-completion multi-track download should succeed") else {
            panic!("expected Done");
        };
        srv.abort();

        // Verify with ffprobe that stream 0 is video and audio streams are in exact original order: eng, spa, fra!
        if let Some(ffprobe) = crate::preview::find_in_path("ffprobe") {
            let probe = std::process::Command::new(&ffprobe)
                .args(["-v", "error", "-show_entries", "stream=codec_type:stream_tags=language", "-of", "json"])
                .arg(&out_path)
                .output()
                .unwrap();
            assert!(probe.status.success());
            let v: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
            let streams = v["streams"].as_array().unwrap();
            assert_eq!(streams.len(), 4);
            assert_eq!(streams[0]["codec_type"].as_str(), Some("video"));
            let langs: Vec<&str> = streams[1..]
                .iter()
                .map(|s| s["tags"]["language"].as_str().unwrap_or(""))
                .collect();
            assert_eq!(langs, vec!["eng", "spa", "fra"], "audio track order must match original selection despite reverse completion");
        }
    }

    #[tokio::test]
    async fn multi_track_failure_cancels_slow_sibling_immediately_in_both_directions() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for video_fails_first in [true, false] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut s, _)) = listener.accept().await else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let n = s.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req.split_whitespace().nth(1).unwrap_or("/");
                        let fail_this = (video_fails_first && path.starts_with("/v"))
                            || (!video_fails_first && path.starts_with("/a"));
                        if fail_this {
                            // Delay failure slightly so the sibling begins transferring resumable
                            // bytes before the error triggers immediate cancellation (vs 2.5s stall).
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            let _ = s.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        } else {
                            // Slow sibling: streams 32 KiB resumable data then stalls for 2.5s.
                            let body = vec![0x42u8; 256 * 1024];
                            let hdr = format!(
                                "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes 0-{}/{}\r\nContent-Length: {}\r\nETag: \"sib\"\r\nConnection: close\r\n\r\n",
                                body.len() - 1,
                                body.len(),
                                body.len(),
                            );
                            if s.write_all(hdr.as_bytes()).await.is_ok() {
                                let _ = s.write_all(&body[..32 * 1024]).await;
                                tokio::time::sleep(Duration::from_millis(2500)).await;
                                let _ = s.write_all(&body[32 * 1024..]).await;
                            }
                        }
                    });
                }
            });

            let tmp = tempfile::tempdir().unwrap();
            let dest = tmp.path().join("FastFail.mp4");
            let pre = Arc::new(PreExtracted {
                id: Some("vid123".into()),
                title: "FastFail".into(),
                ext: "mp4".into(),
                tracks: vec![
                    FormatInfo {
                        format_id: Some("299".into()),
                        url: Some(format!("http://{addr}/v.mp4")),
                        ext: Some("mp4".into()),
                        protocol: Some("https".into()),
                        filesize: Some(256 * 1024),
                        filesize_approx: None,
                        vcodec: Some("avc1".into()),
                        acodec: Some("none".into()),
                        width: Some(1920),
                        height: Some(1080),
                        fps: Some(60.0),
                        tbr: None,
                        abr: None,
                        format_note: None,
                        http_headers: None,
                        cookies: None,
                        unauthenticated: false,
                        language: None,
                        language_preference: None,
                    },
                    FormatInfo {
                        format_id: Some("140".into()),
                        url: Some(format!("http://{addr}/a.m4a")),
                        ext: Some("m4a".into()),
                        protocol: Some("https".into()),
                        filesize: Some(256 * 1024),
                        filesize_approx: None,
                        vcodec: Some("none".into()),
                        acodec: Some("mp4a".into()),
                        width: None,
                        height: None,
                        fps: None,
                        tbr: None,
                        abr: None,
                        format_note: None,
                        http_headers: None,
                        cookies: None,
                        unauthenticated: false,
                        language: Some("en".into()),
                        language_preference: None,
                    },
                ],
                single: None,
                raw_json: Arc::<[u8]>::from(&b"{}"[..]),
            });

            let client = engine::client().unwrap();
            let stats = Arc::new(Stats::default());
            let phase = Arc::new(phase::Phase::new(phase::IDLE));
            let cancel = CancellationToken::new();
            let opts = VideoDownloadOpts {
                quality: Quality::Best,
                format_expr: Some("299+140".into()),
                pre_extract: Some(pre),
                thumbnail: None,
                prefs: VideoPrefs::default(),
            };
            let dummy_ytdlp = PathBuf::from("yt-dlp-unused");
            let t0 = std::time::Instant::now();
            let res = download_with_tools(
                &client,
                &dummy_ytdlp,
                None,
                &format!("http://{addr}/watch"),
                Target::File(dest.clone()),
                2,
                opts,
                Vec::new(),
                RateLimiter::new(0),
                stats,
                phase,
                cancel,
            )
            .await;
            let elapsed = t0.elapsed();
            srv.abort();
            let err = res.expect_err("failing track must return error immediately");
            assert!(
                matches!(err, Error::Http(s) if s == engine::StatusCode::BAD_REQUEST),
                "expected preserved original HTTP 400 error, got {err}"
            );
            assert!(
                elapsed < Duration::from_millis(600),
                "video_fails_first={video_fails_first}: waited {elapsed:?} for slow 2.5s sibling instead of cancelling immediately"
            );
            // Verify the cancelled sibling flushed its resumable `.part` + `.part.json`.
            let sibling_track = if video_fails_first {
                tmp.path().join("FastFail.mp4.sdm-a.140.m4a")
            } else {
                tmp.path().join("FastFail.mp4.sdm-v.299.mp4")
            };
            assert!(
                with_suffix(&sibling_track, ".part").exists() && with_suffix(&sibling_track, ".part.json").exists(),
                "cancelled sibling track must preserve resumable partial files"
            );
        }
    }

    fn write_synthetic_hls_pending(path: &Path, seg_count: usize, seg_size: usize) {
        let f = File::create(path).unwrap();
        let mut w = BufWriter::with_capacity(256 * 1024, f);
        w.write_all(HLS_PENDING_MAGIC).unwrap();
        w.write_all(&(seg_count as u64).to_le_bytes()).unwrap();
        let chunk = vec![0xABu8; seg_size];
        for i in 0..seg_count {
            w.write_all(&((i + 1) as u64).to_le_bytes()).unwrap();
            w.write_all(&[1u8]).unwrap();
            w.write_all(&(seg_size as u64).to_le_bytes()).unwrap();
            w.write_all(&chunk).unwrap();
        }
        w.flush().unwrap();
    }

    fn peak_rss_mib() -> f64 {
        let Ok(s) = std::fs::read_to_string("/proc/self/status") else { return 0.0 };
        for line in s.lines() {
            if let Some(rest) = line.strip_prefix("VmHWM:") {
                if let Some(kb) = rest.split_whitespace().next().and_then(|v| v.parse::<f64>().ok()) {
                    return kb / 1024.0;
                }
            }
        }
        0.0
    }

    #[test]
    #[ignore = "manual benchmark"]
    fn bench_batch2_hls_progress() {
        let tmp = tempfile::tempdir().unwrap();
        let track = tmp.path().join("video.mp4.sdm-v.312.mp4");
        let part = with_suffix(&track, ".part");
        let pending = with_suffix(&track, ".hls.pending");
        let meta = with_suffix(&track, ".hls.json");
        File::create(&part).unwrap().set_len(1024 * 1024).unwrap();
        write_synthetic_hls_pending(&pending, 64, 1024 * 1024); // 64 MiB
        save_hls_state(
            &meta,
            &HlsState {
                key: "ytdlp:bench:312:v".into(),
                total_segs: 128,
                next_seg: 1,
                written: 1024 * 1024,
                init_bytes: 0,
                media_done: 1,
                media_bytes: 1024 * 1024,
                media_secs: 5.0,
            },
        )
        .unwrap();
        let t0 = std::time::Instant::now();
        let (done, est) = saved_progress(&track).unwrap();
        let dt = t0.elapsed();
        assert_eq!(done, 65 * 1024 * 1024);
        assert!(est >= done);
        eprintln!(
            "[BENCH hls_progress 64MiB] time={:.3}ms peak_rss={:.2}MiB done={done}",
            dt.as_secs_f64() * 1000.0,
            peak_rss_mib()
        );
    }

    #[test]
    #[ignore = "manual benchmark"]
    fn bench_batch2_hls_load() {
        let tmp = tempfile::tempdir().unwrap();
        let pending = tmp.path().join("video.mp4.sdm-v.312.mp4.hls.pending");
        write_synthetic_hls_pending(&pending, 64, 1024 * 1024); // 64 MiB
        let t0 = std::time::Instant::now();
        let (pend, part) = load_hls_pending(&pending, 1, 128);
        let dt = t0.elapsed();
        assert_eq!(pend.len(), 64);
        assert!(part.is_empty());
        eprintln!(
            "[BENCH hls_load 64MiB] time={:.3}ms peak_rss={:.2}MiB segs={}",
            dt.as_secs_f64() * 1000.0,
            peak_rss_mib(),
            pend.len()
        );
    }

    #[test]
    fn hls_pending_header_only_and_streaming_load_match_duplicates_and_reject_corrupt() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("track.hls.pending");

        // Build a valid `.hls.pending` exercising:
        // - out-of-range indices (0 < min=1, 10 >= max=10, u64::MAX)
        // - duplicate complete idx=2 (100 bytes then overwritten by 250 bytes)
        // - duplicate partial idx=3 (40 bytes overwritten by 90 bytes, then 0-byte partial ignored)
        // - same idx=4 present in both pending (complete=1, 60 bytes) and partials (complete=0, 30 bytes)
        let records: &[(u64, u8, &[u8])] = &[
            (0, 1, &[0x01; 50]),         // < min_idx (skipped)
            (10, 1, &[0x02; 70]),        // >= max_idx (skipped)
            (u64::MAX, 1, &[0x03; 10]),  // > usize / >= max_idx (skipped)
            (2, 1, &[0x10; 100]),        // complete idx=2 (first)
            (2, 1, &[0x20; 250]),        // complete idx=2 (overwrites -> 250)
            (3, 0, &[0x30; 40]),         // partial idx=3 (first)
            (3, 0, &[0x40; 90]),         // partial idx=3 (overwrites -> 90)
            (3, 0, &[]),                 // empty partial idx=3 (must NOT overwrite 90)
            (4, 1, &[0x50; 60]),         // complete idx=4 -> 60
            (4, 0, &[0x60; 30]),         // partial idx=4 -> 30
        ];
        {
            let mut f = File::create(&path).unwrap();
            f.write_all(HLS_PENDING_MAGIC).unwrap();
            f.write_all(&(records.len() as u64).to_le_bytes()).unwrap();
            for &(idx, complete, data) in records {
                f.write_all(&idx.to_le_bytes()).unwrap();
                f.write_all(&[complete]).unwrap();
                f.write_all(&(data.len() as u64).to_le_bytes()).unwrap();
                f.write_all(data).unwrap();
            }
        }

        let (pend, part) = load_hls_pending(&path, 1, 10);
        assert_eq!(pend.len(), 2);
        assert_eq!(pend[&2], vec![0x20; 250]);
        assert_eq!(pend[&4], vec![0x50; 60]);
        assert_eq!(part.len(), 2);
        assert_eq!(part[&3], vec![0x40; 90]);
        assert_eq!(part[&4], vec![0x60; 30]);

        let expected_bytes: u64 = pend.values().chain(part.values()).map(|v| v.len() as u64).sum();
        assert_eq!(expected_bytes, 250 + 60 + 90 + 30);
        assert_eq!(
            saved_hls_pending_bytes(&path, 1, 10),
            expected_bytes,
            "header-only progress must match streaming load byte-for-byte including duplicates"
        );

        // Corrupt / adversarial files must return 0 / empty without panicking or over-allocating.
        let cases: &[(&str, Vec<u8>)] = &[
            ("too_short", b"SDMHLS2".to_vec()),
            ("bad_magic", [b"BADMAGIC".as_slice(), &1u64.to_le_bytes()].concat()),
            ("absurd_count", [HLS_PENDING_MAGIC.as_slice(), &u64::MAX.to_le_bytes()].concat()),
            (
                "overflow_len",
                [
                    HLS_PENDING_MAGIC.as_slice(),
                    &1u64.to_le_bytes(),
                    &1u64.to_le_bytes(),
                    &[1u8],
                    &u64::MAX.to_le_bytes(),
                ]
                .concat(),
            ),
            (
                "exceeds_file_len",
                [
                    HLS_PENDING_MAGIC.as_slice(),
                    &1u64.to_le_bytes(),
                    &1u64.to_le_bytes(),
                    &[1u8],
                    &(1024u64 * 1024).to_le_bytes(),
                    &[0u8; 8],
                ]
                .concat(),
            ),
            (
                "second_record_truncated",
                [
                    HLS_PENDING_MAGIC.as_slice(),
                    &2u64.to_le_bytes(),
                    &1u64.to_le_bytes(),
                    &[1u8],
                    &4u64.to_le_bytes(),
                    b"good",
                    &2u64.to_le_bytes(),
                    &[1u8],
                    &100u64.to_le_bytes(),
                    b"short",
                ]
                .concat(),
            ),
        ];
        for (name, bytes) in cases {
            let p = tmp.path().join(format!("corrupt_{name}.hls.pending"));
            std::fs::write(&p, bytes).unwrap();
            assert_eq!(saved_hls_pending_bytes(&p, 0, 100), 0, "corrupt case {name} must return 0");
            let (cp, cpart) = load_hls_pending(&p, 0, 100);
            assert!(cp.is_empty() && cpart.is_empty(), "corrupt case {name} must return empty maps");
        }
    }

    #[test]
    fn dir_track_index_matches_unindexed_discover_paused_tracks() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();

        // Multi-track HLS video + audio.
        let dest1 = dir.join("clip.mp4");
        let v1 = dir.join("clip.mp4.sdm-v.312.mp4");
        let a1 = dir.join("clip.mp4.sdm-a.234.m4a");
        std::fs::write(with_suffix(&v1, ".part"), vec![0u8; 96 * 1024]).unwrap();
        save_hls_state(
            &with_suffix(&v1, ".hls.json"),
            &HlsState {
                key: "ytdlp:abc:312:v".into(),
                total_segs: 10,
                next_seg: 1,
                written: 96 * 1024,
                init_bytes: 0,
                media_done: 1,
                media_bytes: 96 * 1024,
                media_secs: 5.0,
            },
        )
        .unwrap();
        std::fs::write(with_suffix(&a1, ".part"), vec![0u8; 32 * 1024]).unwrap();
        save_hls_state(
            &with_suffix(&a1, ".hls.json"),
            &HlsState {
                key: "ytdlp:abc:234:a".into(),
                total_segs: 10,
                next_seg: 1,
                written: 32 * 1024,
                init_bytes: 0,
                media_done: 1,
                media_bytes: 32 * 1024,
                media_secs: 5.0,
            },
        )
        .unwrap();

        // Filename containing `.sdm-` literally in the video title.
        let dest2 = dir.join("my.sdm-demo.mp4");
        let v2 = dir.join("my.sdm-demo.mp4.sdm-v.299.mp4");
        std::fs::write(with_suffix(&v2, ".part"), vec![0u8; 80 * 1024]).unwrap();
        save_hls_state(
            &with_suffix(&v2, ".hls.json"),
            &HlsState {
                key: "ytdlp:xyz:299:v".into(),
                total_segs: 5,
                next_seg: 1,
                written: 80 * 1024,
                init_bytes: 0,
                media_done: 1,
                media_bytes: 80 * 1024,
                media_secs: 4.0,
            },
        )
        .unwrap();

        // Single-stream paused video (no `.sdm-` track files, fallback to `dest`).
        let dest3 = dir.join("single.mp4");
        std::fs::File::create(with_suffix(&dest3, ".part")).unwrap().set_len(200 * 1024).unwrap();
        std::fs::write(
            with_suffix(&dest3, ".part.json"),
            r#"{"url":"https://example.com/single.mp4","total":204800,"segments":[[102400,204800]]}"#,
        )
        .unwrap();

        let index = DirTrackIndex::scan(dir);
        for dest in [&dest1, &dest2, &dest3] {
            let direct: Vec<_> = discover_paused_tracks(dest)
                .into_iter()
                .map(|(v, p, e, r)| (v, p, e, r.verified_bytes(), r.contiguous_prefix()))
                .collect();
            let indexed: Vec<_> = discover_paused_tracks_indexed(dest, &index)
                .into_iter()
                .map(|(v, p, e, r)| (v, p, e, r.verified_bytes(), r.contiguous_prefix()))
                .collect();
            assert_eq!(indexed, direct, "indexed discovery must match unindexed for {}", dest.display());
            assert!(!indexed.is_empty());
        }
    }

    #[test]
    fn multi_track_saved_progress_aggregates_owned_tracks_and_enforces_ownership() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let url_a = "https://www.youtube.com/watch?v=123456789ab";
        let url_b = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";

        // Case 1: Explicit temp_tracks with two HTTP partials (64 KiB/512 KiB video + 64 KiB/128 KiB audio => 128 KiB / 640 KiB).
        let dest1 = dir.join("video1.mp4");
        let v1 = dir.join("video1.mp4.sdm-v.312.mp4");
        let a1 = dir.join("video1.mp4.sdm-a.234.m4a");
        File::create(with_suffix(&v1, ".part")).unwrap().set_len(512 * 1024).unwrap();
        std::fs::write(
            with_suffix(&v1, ".part.json"),
            r#"{"url":"ytdlp:123456789ab:312:v","total":524288,"segments":[[65536,524288]]}"#,
        )
        .unwrap();
        File::create(with_suffix(&a1, ".part")).unwrap().set_len(128 * 1024).unwrap();
        std::fs::write(
            with_suffix(&a1, ".part.json"),
            r#"{"url":"ytdlp:123456789ab:234:a","total":131072,"segments":[[65536,131072]]}"#,
        )
        .unwrap();
        let owned1 = vec!["video1.mp4.sdm-v.312.mp4".into(), "video1.mp4.sdm-a.234.m4a".into()];
        assert_eq!(
            saved_multi_track_progress_indexed(&dest1, TrackOwnership::Explicit(&owned1), Some(url_a), None),
            Some((128 * 1024, Some(640 * 1024)))
        );

        // Ownership protection: contradictory video ID must return None for BOTH progress AND paused preview discovery!
        assert_eq!(
            saved_multi_track_progress_indexed(&dest1, TrackOwnership::Explicit(&owned1), Some(url_b), None),
            None,
            "contradictory video ID must never aggregate another download's tracks"
        );
        assert!(
            discover_owned_paused_tracks_indexed(&dest1, TrackOwnership::Explicit(&owned1), Some(url_b), None).is_empty(),
            "contradictory video ID must never expose foreign tracks to preview"
        );
        assert!(
            discover_owned_paused_tracks_indexed(&dest1, TrackOwnership::Legacy, Some(url_b), None).is_empty(),
            "legacy preview discovery must also reject contradictory video ID"
        );

        // Explicitly empty/invalid ownership (`TrackOwnership::Explicit(&[])`) must NEVER fall back to legacy discovery!
        assert_eq!(
            saved_multi_track_progress_indexed(&dest1, TrackOwnership::Explicit(&[]), Some(url_a), None),
            None,
            "invalid explicit temp_tracks must not fall back to legacy directory discovery"
        );
        assert!(
            discover_owned_paused_tracks_indexed(&dest1, TrackOwnership::Explicit(&[]), Some(url_a), None).is_empty(),
            "invalid explicit temp_tracks must not fall back to legacy preview discovery"
        );

        // Ownership protection: actively locked track must be skipped (and combined total marked incomplete).
        let lock = engine::ActiveLock::try_acquire_path(&v1).unwrap().unwrap();
        assert_eq!(
            saved_multi_track_progress_indexed(&dest1, TrackOwnership::Explicit(&owned1), Some(url_a), None),
            Some((64 * 1024, None)),
            "actively locked track must be skipped and total left None"
        );
        drop(lock);

        // Legacy discovery (absent temp_tracks) via DirTrackIndex must recover the exact same 128 KiB / 640 KiB.
        let idx = DirTrackIndex::scan(dir);
        assert_eq!(
            saved_multi_track_progress_indexed(&dest1, TrackOwnership::Legacy, Some(url_a), Some(&idx)),
            Some((128 * 1024, Some(640 * 1024)))
        );

        // Case 2: Completed temp audio track (128 KiB) + paused HLS video track (32 KiB written + 32 KiB pending, est 512 KiB).
        let dest2 = dir.join("video2.mp4");
        let v2 = dir.join("video2.mp4.sdm-v.312.mp4");
        let a2 = dir.join("video2.mp4.sdm-a.234.m4a");
        std::fs::write(&a2, vec![0xAA; 128 * 1024]).unwrap(); // completed temporary track
        std::fs::write(with_suffix(&v2, ".part"), vec![0xBB; 32 * 1024]).unwrap();
        save_hls_state(
            &with_suffix(&v2, ".hls.json"),
            &HlsState {
                key: "ytdlp:123456789ab:312:v".into(),
                total_segs: 16,
                next_seg: 1,
                written: 32 * 1024,
                init_bytes: 0,
                media_done: 1,
                media_bytes: 32 * 1024,
                media_secs: 5.0,
            },
        )
        .unwrap();
        write_synthetic_hls_pending(&with_suffix(&v2, ".hls.pending"), 1, 32 * 1024);
        let owned2 = vec!["video2.mp4.sdm-v.312.mp4".into(), "video2.mp4.sdm-a.234.m4a".into()];
        assert_eq!(
            saved_multi_track_progress_indexed(&dest2, TrackOwnership::Explicit(&owned2), Some(url_a), None),
            Some((192 * 1024, Some(640 * 1024)))
        );

        // Case 3: Truncated HLS `.part` (`len < st.written`) must reject the ENTIRE checkpoint
        // (matching `download_hls_track_with_budget`), counting neither clamped bytes nor `.hls.pending`!
        File::create(with_suffix(&v2, ".part")).unwrap().set_len(16 * 1024).unwrap(); // < 32 KiB written!
        assert_eq!(
            saved_hls_progress_opt(&v2),
            None,
            "truncated HLS .part must reject checkpoint instead of reporting unrecoverable progress"
        );
        assert!(
            saved_hls_ranges(&v2).is_none(),
            "truncated HLS .part must not report playable ranges"
        );
        assert_eq!(
            saved_multi_track_progress_indexed(&dest2, TrackOwnership::Explicit(&owned2), Some(url_a), None),
            Some((128 * 1024, None)),
            "truncated HLS video track must contribute 0 and leave combined total unreliable"
        );
        // Restore full 32 KiB `.part` for Case 4.
        std::fs::write(with_suffix(&v2, ".part"), vec![0xBB; 32 * 1024]).unwrap();

        // Case 4: Unreliable total (HLS video has media_done == 0) preserves None total while aggregating done!
        save_hls_state(
            &with_suffix(&v2, ".hls.json"),
            &HlsState {
                key: "ytdlp:123456789ab:312:v".into(),
                total_segs: 16,
                next_seg: 1,
                written: 32 * 1024,
                init_bytes: 32 * 1024,
                media_done: 0,
                media_bytes: 0,
                media_secs: 0.0,
            },
        )
        .unwrap();
        assert_eq!(
            saved_multi_track_progress_indexed(&dest2, TrackOwnership::Explicit(&owned2), Some(url_a), None),
            Some((192 * 1024, None)),
            "unreliable HLS total must return None so caller preserves existing total"
        );
    }

    fn build_large_ytdlp_fixture_json() -> Vec<u8> {
        let mut formats = Vec::new();
        let tiers: &[(u32, u32, &str, u32)] = &[
            (3840, 2160, "2160p60", 60),
            (2560, 1440, "1440p60", 60),
            (1920, 1080, "1080p60", 60),
            (1920, 1080, "1080p", 30),
            (1280, 720, "720p60", 60),
            (1280, 720, "720p", 30),
            (854, 480, "480p", 30),
            (640, 360, "360p", 30),
            (426, 240, "240p", 30),
            (256, 144, "144p", 30),
        ];
        let pad = "x".repeat(4096);
        for (i, &(w, h, note, fps)) in tiers.iter().enumerate() {
            for (c_idx, (vc, ext)) in [("av01.0.08M.08", "mp4"), ("vp9", "webm"), ("avc1.64002a", "mp4")].iter().enumerate() {
                formats.push(serde_json::json!({
                    "format_id": format!("{}", 300 + i * 10 + c_idx),
                    "url": format!("https://rr1---sn-bench.googlevideo.com/videoplayback?id={i}_{c_idx}&sig={pad}"),
                    "ext": ext,
                    "protocol": "https",
                    "filesize": (w as u64) * (h as u64) * 50,
                    "vcodec": vc,
                    "acodec": "none",
                    "width": w,
                    "height": h,
                    "fps": fps as f64,
                    "tbr": (h as f64) * 4.0,
                    "format_note": note,
                }));
            }
        }
        for (i, (lang, note, abr)) in [("en", "English original", 128.0), ("es", "Spanish", 128.0), ("fr", "French", 128.0)].iter().enumerate() {
            formats.push(serde_json::json!({
                "format_id": format!("140-{i}"),
                "url": format!("https://rr1---sn-bench.googlevideo.com/videoplayback?audio={i}&sig={pad}"),
                "ext": "m4a",
                "protocol": "https",
                "filesize": 8_000_000u64,
                "vcodec": "none",
                "acodec": "mp4a.40.2",
                "abr": abr,
                "tbr": abr,
                "format_note": note,
                "language": lang,
                "language_preference": if i == 0 { 10 } else { 0 },
            }));
        }
        let root = serde_json::json!({
            "id": "benchVid123",
            "title": "Benchmark 4K Video",
            "ext": "mp4",
            "channel": "Bench Channel",
            "duration": 600.0,
            "extractor_key": "Youtube",
            "thumbnail": "https://i.ytimg.com/vi/benchVid123/maxresdefault.jpg",
            "formats": formats,
            "chapters": [
                {"start_time": 0.0, "end_time": 120.0, "title": "Intro"},
                {"start_time": 120.0, "end_time": 600.0, "title": "Main"}
            ]
        });
        serde_json::to_vec(&root).unwrap()
    }

    #[test]
    #[ignore = "manual benchmark"]
    fn bench_batch3_metadata_inspection_and_json_sharing() {
        let raw = build_large_ytdlp_fixture_json();
        let url = "https://www.youtube.com/watch?v=benchVid123";
        let iters = 50usize;
        let t0 = std::time::Instant::now();
        let mut last_info = None;
        for _ in 0..iters {
            // Single-parse yt-dlp inspect path: run_ytdlp_json parses Extract once,
            // then parse_inspection_from_extract reuses it with shared Arc<[u8]>.
            let extract: Extract = serde_json::from_slice(&raw).unwrap();
            let raw_arc: Arc<[u8]> = Arc::from(raw.as_slice());
            let info = parse_inspection_from_extract(url, extract, raw_arc);
            last_info = Some(info);
        }
        let dt = t0.elapsed();
        let info = last_info.unwrap();
        let mut ptrs: HashSet<usize> = HashSet::new();
        let mut total_bytes = 0usize;
        for q in &info.qualities {
            if let Some(pre) = &q.pre_extract
                && ptrs.insert(pre.raw_json.as_ptr() as usize)
            {
                total_bytes += pre.raw_json.len();
            }
        }
        eprintln!(
            "[BENCH metadata_ytdlp raw={}B iters={iters}] avg={:.3}ms qualities={} distinct_raw_bufs={} total_retained_raw={}B",
            raw.len(),
            dt.as_secs_f64() * 1000.0 / iters as f64,
            info.qualities.len(),
            ptrs.len(),
            total_bytes
        );
    }

    #[test]
    #[ignore = "manual benchmark"]
    fn bench_batch3_innertube_inspect_roundtrip() {
        let pad = "a".repeat(256);
        let mut m3u8 = String::from("#EXTM3U\n");
        for (i, (lang, name)) in [("en", "English"), ("es", "Spanish"), ("fr", "French")].iter().enumerate() {
            m3u8.push_str(&format!(
                "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"{name}\",LANGUAGE=\"{lang}\",DEFAULT={},URI=\"https://manifest.googlevideo.com/api/manifest/hls_playlist/itag/234/id/{i}/{pad}.m3u8\"\n",
                if i == 0 { "YES" } else { "NO" }
            ));
        }
        for (w, h, itag, fps) in [
            (3840, 2160, 315, 60),
            (2560, 1440, 308, 60),
            (1920, 1080, 312, 60),
            (1280, 720, 311, 60),
            (854, 480, 231, 30),
            (640, 360, 230, 30),
            (426, 240, 229, 30),
            (256, 144, 269, 30),
        ] {
            m3u8.push_str(&format!(
                "#EXT-X-STREAM-INF:BANDWIDTH={},RESOLUTION={w}x{h},FRAME-RATE={fps}.0,CODECS=\"avc1.64002a\",AUDIO=\"a\"\nhttps://manifest.googlevideo.com/api/manifest/hls_playlist/itag/{itag}/{pad}.m3u8\n",
                h * 4000
            ));
        }
        let data = serde_json::json!({
            "videoDetails": {
                "title": "Innertube Benchmark Video",
                "author": "Bench Channel",
                "lengthSeconds": "600",
                "shortDescription": "0:00 Intro\n2:00 Part 1\n5:00 Part 2\n8:00 Outro",
                "thumbnail": {"thumbnails": [{"url": "https://i.ytimg.com/vi/benchVid123/maxresdefault.jpg", "width": 1280}]}
            },
            "captions": {
                "playerCaptionsTracklistRenderer": {
                    "captionTracks": [
                        {"languageCode": "en", "baseUrl": "https://www.youtube.com/api/timedtext?lang=en", "name": {"simpleText": "English"}},
                        {"languageCode": "es", "baseUrl": "https://www.youtube.com/api/timedtext?lang=es", "name": {"simpleText": "Spanish"}}
                    ]
                }
            }
        });
        let url = "https://www.youtube.com/watch?v=benchVid123";
        let iters = 100usize;
        let t0 = std::time::Instant::now();
        let mut last_info = None;
        for _ in 0..iters {
            let (extract, raw) = innertube_hls_to_extract_json("benchVid123", "UA", &data, "https://manifest.googlevideo.com/master.m3u8", &m3u8).unwrap();
            let info = parse_inspection_from_extract(url, extract, raw);
            last_info = Some(info);
        }
        let dt = t0.elapsed();
        let info = last_info.unwrap();
        let mut ptrs: HashSet<usize> = HashSet::new();
        for q in &info.qualities {
            if let Some(pre) = &q.pre_extract {
                ptrs.insert(pre.raw_json.as_ptr() as usize);
            }
        }
        eprintln!(
            "[BENCH metadata_innertube iters={iters}] avg={:.3}ms qualities={} distinct_raw_bufs={}",
            dt.as_secs_f64() * 1000.0 / iters as f64,
            info.qualities.len(),
            ptrs.len()
        );
    }

    #[test]
    fn metadata_inspection_shares_single_raw_json_and_matches_direct_innertube_parse() {
        // 1. yt-dlp path: all quality options AND `apply_selected_audio` share ONE `Arc<[u8]>` buffer.
        let raw = build_large_ytdlp_fixture_json();
        let url = "https://www.youtube.com/watch?v=benchVid123";
        let info = parse_inspection(url, &raw).unwrap();
        assert!(info.qualities.len() >= 9, "expected >= 9 quality options");
        let first_raw = info.qualities[0].pre_extract.as_ref().unwrap().raw_json.clone();
        for q in &info.qualities {
            let pre = q.pre_extract.as_ref().unwrap();
            assert!(
                Arc::ptr_eq(&first_raw, &pre.raw_json),
                "every quality option must share the exact same Arc<[u8]> raw_json buffer"
            );
        }
        let (rebuilt_pre, _, _) = apply_selected_audio(&info.qualities[0], &info.audio_tracks[..2]);
        assert!(
            Arc::ptr_eq(&first_raw, &rebuilt_pre.unwrap().raw_json),
            "apply_selected_audio must keep sharing the exact same Arc<[u8]> raw_json buffer"
        );

        // 2. Innertube direct Extract path produces identical VideoInspection to JSON round-trip
        // AND shares a single Arc<[u8]> across all quality options.
        let m3u8 = "\
#EXTM3U\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"https://manifest.googlevideo.com/api/manifest/hls_playlist/itag/234/en.m3u8\"\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Spanish\",LANGUAGE=\"es\",DEFAULT=NO,URI=\"https://manifest.googlevideo.com/api/manifest/hls_playlist/itag/234/es.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=8000000,RESOLUTION=1920x1080,FRAME-RATE=60.0,CODECS=\"avc1.64002a\",AUDIO=\"a\"\n\
https://manifest.googlevideo.com/api/manifest/hls_playlist/itag/312/v1080.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1280x720,FRAME-RATE=60.0,CODECS=\"avc1.640020\",AUDIO=\"a\"\n\
https://manifest.googlevideo.com/api/manifest/hls_playlist/itag/311/v720.m3u8\n";
        let data = serde_json::json!({
            "videoDetails": {
                "title": "Direct Extract Video",
                "author": "Test Creator",
                "lengthSeconds": "300",
                "shortDescription": "0:00 Intro\n1:30 Middle\n3:00 End",
                "thumbnail": {"thumbnails": [{"url": "https://i.ytimg.com/vi/benchVid123/hqdefault.jpg", "width": 480}]}
            },
            "captions": {
                "playerCaptionsTracklistRenderer": {
                    "captionTracks": [
                        {"languageCode": "en", "baseUrl": "https://www.youtube.com/api/timedtext?lang=en", "name": {"simpleText": "English"}}
                    ]
                }
            }
        });
        let (extract, raw_arc) =
            innertube_hls_to_extract_json("benchVid123", "UA", &data, "https://manifest.googlevideo.com/master.m3u8", m3u8)
                .unwrap();
        let direct = parse_inspection_from_extract(url, extract, Arc::clone(&raw_arc));
        let reparsed = parse_inspection(url, &raw_arc).unwrap();
        assert_eq!(direct.title, reparsed.title);
        assert_eq!(direct.duration, reparsed.duration);
        assert_eq!(direct.artist, reparsed.artist);
        assert_eq!(direct.qualities.len(), reparsed.qualities.len());
        assert_eq!(direct.audio_tracks.len(), reparsed.audio_tracks.len());
        assert_eq!(direct.subtitles.len(), reparsed.subtitles.len());
        assert_eq!(direct.chapters.len(), reparsed.chapters.len());
        assert_eq!(direct.chapters_raw, reparsed.chapters_raw);
        for q in &direct.qualities {
            assert!(
                Arc::ptr_eq(&raw_arc, &q.pre_extract.as_ref().unwrap().raw_json),
                "Innertube quality options must share the exact same Arc<[u8]> raw_json"
            );
        }
    }

    #[tokio::test]
    async fn hls_writer_queue_bounds_bytes_handles_oversized_and_releases_on_stop() {
        let budget = 64 * 1024usize;
        let (tx, mut rx) = hls_writer_channel(16, budget);

        // 1) Normal chunk (40 KiB) sends immediately and consumes 40 KiB of permits.
        assert!(tx.send(vec![1u8; 40 * 1024], 1, 40 * 1024, 0, 1, 40 * 1024, 1.0).await);
        assert_eq!(tx.byte_sem.available_permits(), 24 * 1024);

        // 2) Oversized chunk (100 KiB > 64 KiB budget) must block until chunk 1 drains, then
        //    succeed without deadlocking (clamped to budget) and return all permits when dropped.
        let tx_oversized = Arc::new(tx);
        let tx_bg = Arc::clone(&tx_oversized);
        let send_task = tokio::spawn(async move {
            tx_bg.send(vec![2u8; 100 * 1024], 2, 140 * 1024, 0, 2, 140 * 1024, 2.0).await
        });
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(!send_task.is_finished(), "oversized chunk must wait while 40 KiB is still queued");

        let c1 = rx.rx.recv().await.unwrap();
        assert_eq!(c1.chunk.len(), 40 * 1024);
        drop(c1);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), send_task).await.unwrap().unwrap(),
            "oversized chunk must proceed once prior queued chunks drain"
        );
        assert_eq!(tx_oversized.byte_sem.available_permits(), 0);
        let c2 = rx.rx.recv().await.unwrap();
        assert_eq!(c2.chunk.len(), 100 * 1024);
        drop(c2);
        assert_eq!(tx_oversized.byte_sem.available_permits(), budget);

        // 3) Cancelling a blocked send() mid-await must not leak permits.
        assert!(tx_oversized.send(vec![3u8; budget], 3, 204 * 1024, 0, 3, 204 * 1024, 3.0).await);
        assert_eq!(tx_oversized.byte_sem.available_permits(), 0);
        let timed_out = tokio::time::timeout(
            Duration::from_millis(25),
            tx_oversized.send(vec![4u8; 8 * 1024], 4, 212 * 1024, 0, 4, 212 * 1024, 4.0),
        )
        .await;
        assert!(timed_out.is_err(), "send must apply backpressure when byte budget is full");

        // 4) Dropping receiver (simulating writer thread I/O error) must immediately unblock
        //    any sender waiting for byte permits with `false` (no deadlock).
        let tx_err = Arc::clone(&tx_oversized);
        let blocked_send = tokio::spawn(async move {
            tx_err.send(vec![5u8; 16 * 1024], 5, 228 * 1024, 0, 5, 228 * 1024, 5.0).await
        });
        tokio::time::sleep(Duration::from_millis(25)).await;
        drop(rx);
        let ok = tokio::time::timeout(Duration::from_secs(2), blocked_send)
            .await
            .expect("sender must wake immediately when writer stops")
            .unwrap();
        assert!(!ok, "send must return false after writer stops");
        assert_eq!(tx_oversized.byte_sem.available_permits(), budget);
    }

    #[test]
    fn hls_dedicated_os_writers_do_not_saturate_tokio_blocking_pool() {
        // Deliberately tiny blocking pool (4 threads) with 6 concurrent active HLS writers:
        // with `spawn_blocking` writers, all 4 blocking threads would be completely starved.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        rt.block_on(async {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let release_seg1 = Arc::new(tokio::sync::Notify::new());
            let rel_srv = release_seg1.clone();
            let seg0_done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let seg0_srv = seg0_done.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let seg0_bytes = vec![0x41u8; 16 * 1024];
            let seg1_bytes = vec![0x42u8; 16 * 1024];
            let s0_body = Arc::new(seg0_bytes.clone());
            let s1_body = Arc::new(seg1_bytes.clone());
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut s, _)) = listener.accept().await else { break };
                    let rel = rel_srv.clone();
                    let cnt = seg0_srv.clone();
                    let b0 = s0_body.clone();
                    let b1 = s1_body.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let n = s.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req.split_whitespace().nth(1).unwrap_or("/");
                        if path == "/p.m3u8" {
                            let body = format!(
                                "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nhttp://{addr}/s0.ts\n#EXTINF:4.0,\nhttp://{addr}/s1.ts\n#EXT-X-ENDLIST\n"
                            );
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = s.write_all(hdr.as_bytes()).await;
                            let _ = s.write_all(body.as_bytes()).await;
                        } else if path == "/s0.ts" {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                b0.len()
                            );
                            let _ = s.write_all(hdr.as_bytes()).await;
                            let _ = s.write_all(&b0).await;
                            cnt.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        } else {
                            rel.notified().await;
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                b1.len()
                            );
                            let _ = s.write_all(hdr.as_bytes()).await;
                            let _ = s.write_all(&b1).await;
                        }
                    });
                }
            });

            let client = engine::client().unwrap();
            let limiter = RateLimiter::new(0);
            let cancel = CancellationToken::new();
            let mut tasks = Vec::new();
            let mut paths = Vec::new();
            let url = format!("http://{addr}/p.m3u8");
            for i in 0..6usize {
                let p = tmp.path().join(format!("t_{i}.ts"));
                paths.push(p.clone());
                let (cl, u, lim, st, tok) = (
                    client.clone(),
                    url.clone(),
                    limiter.clone(),
                    Arc::new(Stats::default()),
                    cancel.child_token(),
                );
                tasks.push(tokio::spawn(async move {
                    download_hls_track(
                        &cl,
                        &u,
                        Some(&format!("pool-test-{i}")),
                        p,
                        1,
                        engine::HeaderMap::new(),
                        lim,
                        st,
                        None,
                        tok,
                    )
                    .await
                }));
            }

            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while seg0_done.load(std::sync::atomic::Ordering::Relaxed) < 6 && std::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(seg0_done.load(std::sync::atomic::Ordering::Relaxed), 6);
            tokio::time::sleep(Duration::from_millis(30)).await;

            // All 6 HLS writers are actively live; blocking pool must remain completely free!
            let mut probes = Vec::new();
            for k in 0..8usize {
                probes.push(tokio::task::spawn_blocking(move || k * 2));
            }
            for (k, h) in probes.into_iter().enumerate() {
                let v = tokio::time::timeout(Duration::from_millis(300), h)
                    .await
                    .expect("Tokio blocking pool must not be starved by active HLS writers")
                    .unwrap();
                assert_eq!(v, k * 2);
            }

            // Release seg1 and verify all 6 tracks finish byte-for-byte intact.
            release_seg1.notify_waiters();
            let mut expected = seg0_bytes;
            expected.extend_from_slice(&seg1_bytes);
            for (t, p) in tasks.into_iter().zip(paths.into_iter()) {
                let out = t.await.unwrap().unwrap();
                assert!(matches!(out, Outcome::Done(_)));
                assert_eq!(std::fs::read(&p).unwrap(), expected);
            }
            srv.abort();
        });
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hls_aborted_coordinator_keeps_active_lock_until_writer_exits() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let tmp = tempfile::tempdir().unwrap();
        let track = tmp.path().join("aborted.ts");
        let part = with_suffix(&track, ".part");

        // Create a real Unix FIFO at `.part` so the dedicated `"sdm-hls-writer"` thread
        // blocks inside `write_all` once the pipe buffer fills (with a 3 MiB segment > 2 MiB BufWriter).
        let mkfifo_ok = std::process::Command::new("mkfifo")
            .arg(&part)
            .status()
            .is_ok_and(|s| s.success());
        if !mkfifo_ok {
            return;
        }

        let seg0_len = 3 * 1024 * 1024usize;
        let seg0_served = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seg0_srv = seg0_served.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let served = seg0_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.split_whitespace().nth(1).unwrap_or("/");
                    if path == "/p.m3u8" {
                        let body = format!(
                            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nhttp://{addr}/s0.ts\n#EXTINF:4.0,\nhttp://{addr}/s1.ts\n#EXT-X-ENDLIST\n"
                        );
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                        let _ = s.write_all(body.as_bytes()).await;
                    } else if path == "/s0.ts" {
                        let body = vec![0x5Au8; seg0_len];
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                        let _ = s.write_all(&body).await;
                        served.store(true, std::sync::atomic::Ordering::Release);
                    } else {
                        // Stall seg1 until aborted.
                        tokio::time::sleep(Duration::from_secs(30)).await;
                    }
                });
            }
        });

        // Open FIFO read end on a background thread (unblocking `File::create(&part)`),
        // then wait until told to drain so `"sdm-hls-writer"` stays blocked inside `write_all`.
        let (drain_tx, drain_rx) = std::sync::mpsc::channel::<()>();
        let part_reader = part.clone();
        let reader_thread = std::thread::spawn(move || -> usize {
            let mut f = File::open(&part_reader).unwrap();
            let _ = drain_rx.recv();
            let mut total = 0usize;
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match f.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => total += n,
                    Err(_) => break,
                }
            }
            total
        });

        let client = engine::client().unwrap();
        let track_dl = track.clone();
        let url = format!("http://{addr}/p.m3u8");
        let task = tokio::spawn(async move {
            download_hls_track(
                &client,
                &url,
                Some("abort-lock-test"),
                track_dl,
                1,
                engine::HeaderMap::new(),
                RateLimiter::new(0),
                Arc::new(Stats::default()),
                None,
                CancellationToken::new(),
            )
            .await
        });

        // Wait for seg0 to be delivered to the blocked writer thread.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !seg0_served.load(std::sync::atomic::Ordering::Acquire) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(seg0_served.load(std::sync::atomic::Ordering::Acquire));
        tokio::time::sleep(Duration::from_millis(80)).await;

        // Abruptly abort the async coordinator while the dedicated OS writer is still blocked.
        task.abort();
        let join_err = task.await.unwrap_err();
        assert!(join_err.is_cancelled());

        // Exclusive lock MUST remain held and shutdown accounting MUST see the live writer!
        assert!(engine::is_locked(&track), "ActiveLock must remain held while aborted HLS writer is still running");
        assert!(
            engine::ActiveLock::try_acquire_path(&track).unwrap().is_none(),
            "another download must not acquire the lock while aborted HLS writer is still writing"
        );
        assert!(
            !wait_for_hls_writers(Duration::from_millis(40)),
            "wait_for_hls_writers must report active writer until it exits"
        );

        // Drain the FIFO so the writer completes its in-flight chunk and exits cleanly.
        let _ = drain_tx.send(());
        let drained = reader_thread.join().unwrap();
        assert_eq!(drained, seg0_len, "blocked writer must finish flushing its chunk before releasing lock");
        assert!(
            wait_for_hls_writers(Duration::from_secs(3)),
            "wait_for_hls_writers must complete once writer exits"
        );
        assert!(!engine::is_locked(&track), "ActiveLock must be released after writer exits");
        assert!(engine::ActiveLock::try_acquire_path(&track).unwrap().is_some());
        srv.abort();
    }

    #[tokio::test]
    async fn hls_checkpoint_failures_report_error_and_wake_coordinator_immediately() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // 1) `.hls.json` failure on pause must return Err (never Outcome::Paused)
        //    AND preserve a pre-existing valid checkpoint when atomic rename fails.
        {
            let tmp = tempfile::tempdir().unwrap();
            let track = tmp.path().join("meta_fail.ts");
            let meta_path = with_suffix(&track, ".hls.json");
            // Blocking directory at `.hls.json` forces `rename(.tmp -> .hls.json)` to fail!
            std::fs::create_dir_all(&meta_path).unwrap();
            std::fs::write(meta_path.join("keep"), b"x").unwrap();

            let seg0_served = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let s0 = seg0_served.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    let s0 = s0.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req.split_whitespace().nth(1).unwrap_or("/");
                        if path == "/p.m3u8" {
                            let body = format!(
                                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nhttp://{addr}/s0.ts\n#EXTINF:4.0,\nhttp://{addr}/s1.ts\n#EXT-X-ENDLIST\n"
                            );
                            let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(body.as_bytes()).await;
                        } else if path == "/s0.ts" {
                            let body = vec![0x11u8; 32 * 1024];
                            let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&body).await;
                            s0.store(true, std::sync::atomic::Ordering::Release);
                        } else {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        }
                    });
                }
            });

            let cancel = CancellationToken::new();
            let cancel_bg = cancel.clone();
            let dl = tokio::spawn(async move {
                download_hls_track(
                    &engine::client().unwrap(),
                    &format!("http://{addr}/p.m3u8"),
                    Some("meta-fail-key"),
                    track,
                    1,
                    engine::HeaderMap::new(),
                    RateLimiter::new(0),
                    Arc::new(Stats::default()),
                    None,
                    cancel_bg,
                )
                .await
            });
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !seg0_served.load(std::sync::atomic::Ordering::Acquire) && std::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
            cancel.cancel();
            let res = dl.await.unwrap();
            assert!(res.is_err(), ".hls.json persistence failure on pause must return Err, got {res:?}");
            srv.abort();
        }

        // 2) `.hls.pending` failure on pause must return Err (never Outcome::Paused).
        {
            let tmp = tempfile::tempdir().unwrap();
            let track = tmp.path().join("pending_fail.ts");
            let pend_path = with_suffix(&track, ".hls.pending");
            // Create a non-empty directory at `.hls.pending` (so remove_file fails and rename fails).
            std::fs::create_dir_all(&pend_path).unwrap();
            std::fs::write(pend_path.join("keep"), b"x").unwrap();

            let seg1_served = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let s1 = seg1_served.clone();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    let s1 = s1.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req.split_whitespace().nth(1).unwrap_or("/");
                        if path == "/p.m3u8" {
                            let body = format!(
                                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nhttp://{addr}/s0.ts\n#EXTINF:4.0,\nhttp://{addr}/s1.ts\n#EXT-X-ENDLIST\n"
                            );
                            let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(body.as_bytes()).await;
                        } else if path == "/s1.ts" {
                            let body = vec![0x22u8; 32 * 1024];
                            let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&body).await;
                            s1.store(true, std::sync::atomic::Ordering::Release);
                        } else {
                            // Stall seg0 so seg1 stays in `pending` when paused.
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        }
                    });
                }
            });

            let cancel = CancellationToken::new();
            let cancel_bg = cancel.clone();
            let dl = tokio::spawn(async move {
                download_hls_track(
                    &engine::client().unwrap(),
                    &format!("http://{addr}/p.m3u8"),
                    Some("pending-fail-key"),
                    track,
                    2,
                    engine::HeaderMap::new(),
                    RateLimiter::new(0),
                    Arc::new(Stats::default()),
                    None,
                    cancel_bg,
                )
                .await
            });
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !seg1_served.load(std::sync::atomic::Ordering::Acquire) && std::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
            cancel.cancel();
            let res = dl.await.unwrap();
            assert!(res.is_err(), ".hls.pending persistence failure on pause must return Err, got {res:?}");
            srv.abort();
        }

        // 3) Live writer failure during periodic checkpoint (after 32 segments) must wake the
        //    coordinator IMMEDIATELY while segment 32 stalls on the network (no hanging until cancel!).
        {
            let tmp = tempfile::tempdir().unwrap();
            let track = tmp.path().join("writer_fail_live.ts");
            let meta_path = with_suffix(&track, ".hls.json");
            std::fs::create_dir_all(&meta_path).unwrap();
            std::fs::write(meta_path.join("keep"), b"x").unwrap();

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let mut pl = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:2\n");
            for i in 0..33 {
                pl.push_str(&format!("#EXTINF:2.0,\nhttp://{addr}/seg{i}.ts\n"));
            }
            pl.push_str("#EXT-X-ENDLIST\n");
            let pl = Arc::new(pl);
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut sock, _)) = listener.accept().await else { break };
                    let pl = pl.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let n = sock.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req.split_whitespace().nth(1).unwrap_or("/");
                        if path == "/p.m3u8" {
                            let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", pl.len());
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(pl.as_bytes()).await;
                        } else if path == "/seg32.ts" {
                            // Hang indefinitely on the 33rd segment.
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        } else {
                            let body = vec![0x33u8; 4 * 1024];
                            let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&body).await;
                        }
                    });
                }
            });

            let res = tokio::time::timeout(
                Duration::from_secs(3),
                download_hls_track(
                    &engine::client().unwrap(),
                    &format!("http://{addr}/p.m3u8"),
                    Some("live-writer-fail"),
                    track,
                    4,
                    engine::HeaderMap::new(),
                    RateLimiter::new(0),
                    Arc::new(Stats::default()),
                    None,
                    CancellationToken::new(),
                ),
            )
            .await
            .expect("coordinator must wake immediately on writer failure instead of waiting for stalled seg32");
            assert!(res.is_err(), "writer checkpoint failure must propagate Err, got {res:?}");
            srv.abort();
        }

        // 4) Preserving last valid checkpoint: if atomic save fails, existing `.hls.json` stays intact.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("ro");
            std::fs::create_dir_all(&dir).unwrap();
            let meta = dir.join("track.hls.json");
            let valid = HlsState {
                key: "valid-v1".into(),
                total_segs: 10,
                next_seg: 3,
                written: 12345,
                init_bytes: 0,
                media_done: 3,
                media_bytes: 12345,
                media_secs: 6.0,
            };
            save_hls_state(&meta, &valid).unwrap();
            let before_bytes = std::fs::read(&meta).unwrap();

            // Make directory read-only so creating `.tmp` fails.
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
            let res = save_hls_state(
                &meta,
                &HlsState {
                    next_seg: 4,
                    written: 20000,
                    ..valid
                },
            );
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(res.is_err(), "save_hls_state in read-only dir must return Err");
            assert_eq!(std::fs::read(&meta).unwrap(), before_bytes, "last valid checkpoint must remain untouched");
        }
    }

    #[tokio::test]
    async fn multi_track_hls_checkpoint_failures_report_io_error_offline() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        #[derive(Clone, Copy)]
        enum Case {
            NormalPause,
            VideoMetaFail,
            AudioMetaFail,
            VideoPendingFail,
            Video404PlusAudioMetaFail,
        }

        let dummy_ytdlp = PathBuf::from("yt-dlp-unused");
        for case in [
            Case::NormalPause,
            Case::VideoMetaFail,
            Case::AudioMetaFail,
            Case::VideoPendingFail,
            Case::Video404PlusAudioMetaFail,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let dest = dir.join("clip.mp4");
            let block_dir = |name: &str| {
                let p = dir.join(name);
                std::fs::create_dir_all(&p).unwrap();
                std::fs::write(p.join("keep"), b"x").unwrap();
            };
            match case {
                Case::NormalPause => {}
                Case::VideoMetaFail => block_dir("clip.mp4.sdm-v.312.mp4.hls.json"),
                Case::AudioMetaFail | Case::Video404PlusAudioMetaFail => block_dir("clip.mp4.sdm-a.234.m4a.hls.json"),
                Case::VideoPendingFail => block_dir("clip.mp4.sdm-v.312.mp4.hls.pending"),
            }

            let v_ready = Arc::new(AtomicBool::new(false));
            let a_ready = Arc::new(AtomicBool::new(false));
            let v_err_armed = Arc::new(AtomicBool::new(false));
            let trigger_v_err = Arc::new(tokio::sync::Notify::new());
            let (vr_s, ar_s, va_s, tv_s) = (
                v_ready.clone(),
                a_ready.clone(),
                v_err_armed.clone(),
                trigger_v_err.clone(),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                loop {
                    let Ok((mut s, _)) = listener.accept().await else { break };
                    let (vr, ar, va, tv) = (vr_s.clone(), ar_s.clone(), va_s.clone(), tv_s.clone());
                    tokio::spawn(async move {
                        let mut buf = [0u8; 1024];
                        let n = s.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req.split_whitespace().nth(1).unwrap_or("/");
                        if path == "/v.m3u8" {
                            let body = format!(
                                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nhttp://{addr}/v0.ts\n#EXTINF:4.0,\nhttp://{addr}/v1.ts\n#EXT-X-ENDLIST\n"
                            );
                            let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                            let _ = s.write_all(hdr.as_bytes()).await;
                            let _ = s.write_all(body.as_bytes()).await;
                        } else if path == "/a.m3u8" {
                            let body = format!(
                                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4.0,\nhttp://{addr}/a0.ts\n#EXTINF:4.0,\nhttp://{addr}/a1.ts\n#EXT-X-ENDLIST\n"
                            );
                            let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                            let _ = s.write_all(hdr.as_bytes()).await;
                            let _ = s.write_all(body.as_bytes()).await;
                        } else if path == "/v0.ts" {
                            match case {
                                Case::VideoPendingFail => tokio::time::sleep(Duration::from_secs(30)).await,
                                Case::Video404PlusAudioMetaFail => {
                                    while !va.load(Ordering::Acquire) {
                                        tv.notified().await;
                                    }
                                    let _ = s
                                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                        .await;
                                }
                                _ => {
                                    let body = vec![0x11u8; 32 * 1024];
                                    let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                                    let _ = s.write_all(hdr.as_bytes()).await;
                                    let _ = s.write_all(&body).await;
                                    vr.store(true, Ordering::Release);
                                }
                            }
                        } else if path == "/v1.ts" {
                            if matches!(case, Case::VideoPendingFail) {
                                let body = vec![0x12u8; 32 * 1024];
                                let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                                let _ = s.write_all(hdr.as_bytes()).await;
                                let _ = s.write_all(&body).await;
                                vr.store(true, Ordering::Release);
                            } else {
                                tokio::time::sleep(Duration::from_secs(30)).await;
                            }
                        } else if path == "/a0.ts" {
                            let body = vec![0x22u8; 16 * 1024];
                            let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                            let _ = s.write_all(hdr.as_bytes()).await;
                            let _ = s.write_all(&body).await;
                            ar.store(true, Ordering::Release);
                        } else {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        }
                    });
                }
            });

            let page_url = "https://www.youtube.com/watch?v=123456789ab";
            let raw_json = format!(
                r#"{{"id":"123456789ab","title":"clip","ext":"mp4","formats":[{{"format_id":"312","url":"http://{addr}/v.m3u8","ext":"mp4","protocol":"m3u8_native","vcodec":"avc1.640028","acodec":"none","height":1080,"fps":60}},{{"format_id":"234","url":"http://{addr}/a.m3u8","ext":"m4a","protocol":"m3u8_native","vcodec":"none","acodec":"mp4a.40.2","abr":128,"language":"en"}}]}}"#
            );
            let insp = parse_inspection(page_url, raw_json.as_bytes()).unwrap();
            let pre = insp.qualities.into_iter().next().and_then(|q| q.pre_extract).unwrap();

            let cancel = CancellationToken::new();
            let cancel_dl = cancel.clone();
            let yt = dummy_ytdlp.clone();
            let opts = VideoDownloadOpts {
                format_expr: Some("312+234".into()),
                pre_extract: Some(pre),
                ..Default::default()
            };
            let dl_task = tokio::spawn(async move {
                download_with_tools(
                    &engine::client().unwrap(),
                    &yt,
                    None,
                    page_url,
                    Target::File(dest),
                    4,
                    opts,
                    Vec::new(),
                    RateLimiter::new(0),
                    Arc::new(Stats::default()),
                    Arc::new(phase::Phase::new(0)),
                    cancel_dl,
                )
                .await
            });

            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            match case {
                Case::Video404PlusAudioMetaFail => {
                    while !a_ready.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    assert!(a_ready.load(Ordering::Acquire));
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    v_err_armed.store(true, Ordering::Release);
                    trigger_v_err.notify_waiters();
                }
                _ => {
                    while (!v_ready.load(Ordering::Acquire) || !a_ready.load(Ordering::Acquire))
                        && std::time::Instant::now() < deadline
                    {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    assert!(v_ready.load(Ordering::Acquire) && a_ready.load(Ordering::Acquire));
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    cancel.cancel();
                }
            }

            let res = tokio::time::timeout(Duration::from_secs(10), dl_task).await.unwrap().unwrap();
            match case {
                Case::NormalPause => assert!(matches!(res, Ok(Outcome::Paused)), "{res:?}"),
                _ => assert!(matches!(res, Err(Error::Io(_))), "{res:?}"),
            }
            srv.abort();
        }
    }

    #[test]
    fn clean_title_hint_strips_site_branding_without_hurting_real_titles() {
        assert_eq!(
            clean_title_hint("Cosmic Samson — HDPlay4u", Some("https://hdplay4u.net/watch/tt39139918")),
            "Cosmic Samson"
        );
        assert_eq!(
            clean_title_hint("Cosmic Samson—HDPlay4u", Some("https://hdplay4u.net/watch/tt39139918")),
            "Cosmic Samson"
        );
        assert_eq!(
            clean_title_hint("HDPlay4u | Cosmic Samson", Some("https://www.hdplay4u.net/watch/1")),
            "Cosmic Samson"
        );
        assert_eq!(
            clean_title_hint("Inception - Official Trailer | ExampleStream", Some("https://examplestream.co.uk/v/1")),
            "Inception - Official Trailer"
        );
        assert_eq!(
            clean_title_hint("Avatar - The Way of Water — HDPlay4u", Some("https://hdplay4u.net/watch/1")),
            "Avatar - The Way of Water"
        );
        assert_eq!(
            clean_title_hint("Mission: Impossible — Dead Reckoning", Some("https://hdplay4u.net/watch/1")),
            "Mission: Impossible — Dead Reckoning"
        );
        assert_eq!(
            clean_title_hint("Spider-Man: No Way Home - Part 1", Some("https://hdplay4u.net/watch/1")),
            "Spider-Man: No Way Home - Part 1"
        );
    }

    #[tokio::test]
    async fn quick_preview_with_headers_uses_thumb_hint_referer_fallback_and_isolates_cookies() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut png_bytes = Vec::new();
        let img = image::RgbaImage::from_pixel(32, 18, image::Rgba([12, 34, 56, 255]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();
        let png_arc = Arc::new(png_bytes);

        let saw_cookie_on_thumb = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_referer_on_thumb = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sc_srv = saw_cookie_on_thumb.clone();
        let sr_srv = saw_referer_on_thumb.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let png_srv = png_arc.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let png = png_srv.clone();
                let sc = sc_srv.clone();
                let sr = sr_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req.split_whitespace().nth(1).unwrap_or("/");
                    let lower = req.to_ascii_lowercase();
                    if path == "/poster.png" {
                        if lower.contains("\r\ncookie:") {
                            sc.store(true, std::sync::atomic::Ordering::Release);
                            let _ = s.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                            return;
                        }
                        if lower.contains("\r\nreferer:") {
                            sr.store(true, std::sync::atomic::Ordering::Release);
                        }
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            png.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                        let _ = s.write_all(&png).await;
                    } else if path == "/range/disguised_stream" {
                        let body = b"#EXTM3U\n#EXT-X-VERSION:3\n";
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                        let _ = s.write_all(body).await;
                    } else if path == "/watch/123" {
                        let html = format!(
                            r#"<!doctype html><html><head><title>Cosmic Samson — Example</title><meta property="og:image" content="http://{addr}/poster.png"></head><body></body></html>"#
                        );
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            html.len()
                        );
                        let _ = s.write_all(hdr.as_bytes()).await;
                        let _ = s.write_all(html.as_bytes()).await;
                    }
                });
            }
        });

        let client = engine::client().unwrap();
        let headers = vec![
            ("Referer".into(), format!("http://{addr}/watch/123")),
            ("Cookie".into(), "secret=do-not-leak".into()),
            ("User-Agent".into(), "SDM-Test/1.0".into()),
        ];

        // 1) Explicit `thumb_hint` forwards Referer, strips Cookie, and returns decoded ThumbData.
        let (_, thumb1, resolved1) = quick_preview_with_headers(
            &client,
            &format!("http://{addr}/range/disguised_stream"),
            &headers,
            Some(&format!("http://{addr}/poster.png")),
            &CancellationToken::new(),
        )
        .await;
        assert!(!saw_cookie_on_thumb.load(std::sync::atomic::Ordering::Acquire), "Cookie must never leak to thumbnail host");
        assert!(saw_referer_on_thumb.load(std::sync::atomic::Ordering::Acquire), "Referer must be forwarded to thumbnail host");
        let t1 = thumb1.expect("thumb_hint must load thumbnail");
        assert_eq!((t1.width, t1.height), (32, 18));
        assert_eq!(resolved1.as_deref(), Some(format!("http://{addr}/poster.png").as_str()));

        // 2) Disguised CDN stream WITHOUT `thumb_hint` falls back to Referer's OpenGraph `og:image`.
        let (title2, thumb2, resolved2) = quick_preview_with_headers(
            &client,
            &format!("http://{addr}/range/disguised_stream"),
            &headers,
            None,
            &CancellationToken::new(),
        )
        .await;
        assert!(title2.is_some(), "expected title from Referer fallback");
        let t2 = thumb2.expect("Referer og:image fallback must load thumbnail");
        assert_eq!((t2.width, t2.height), (32, 18));
        assert_eq!(resolved2.as_deref(), Some(format!("http://{addr}/poster.png").as_str()));
        srv.abort();
    }

    #[test]
    fn should_apply_title_hint_handles_long_opaque_url_tokens_without_hurting_real_titles() {
        let long_token = "Ad_PL5ZpMPQ40qdGDO04d5Q8I5dWm3_DO7EowKYTtWXYPqy3J2kp6QcRWFWdI9CbPWGfnp0Zaxsuc96HoU_RBzRN9EU-VxiMSeSQbARQe1lnjdoqmSXBNrOwv7nAs3opCZMDCJVmUbJGqE-GhglWLsF0IPQgAqiWCNEdUVI1jl2QsRXVIhdScFqMa7Lq8GIlyKXBM_TqoHr-jNTfTIfFEVrWvAsKSz7jYI-aXxmkj9fGT_1x18EmMZL7icC49F9co53q6MZsJOA4vGplu9mHAL-n-Q24Ikn9g3EO1n0LOtmZSrtnzTyOL0sa6N_p_Rb5xp-1P9yWQ-P31_Q";
        let url = format!("https://cdn.example.top/m/{long_token}");
        // Untruncated 320+ char URL token (previously broke because engine::name_from_url truncates at 180 bytes).
        assert!(should_apply_title_hint(long_token, &url));
        // Differently truncated prefix (e.g. 200 chars from yt-dlp vs 320-char URL).
        assert!(should_apply_title_hint(&long_token[..200], &url));
        // Redirected opaque token that doesn't match the original URL path.
        assert!(should_apply_title_hint(
            "bekzxR5tbQAj3tyd4uC_3_XX1tr7HLV8BdKEG4_XVmStQtjjZm_Gcl",
            "https://other.example.top/stream/master.m3u8"
        ));
        assert!(should_apply_title_hint("550e8400-e29b-41d4-a716-446655440000", "https://other.example.top/v"));
        assert!(should_apply_title_hint("a3f9c02b4e8d1a7c9f0123456789abcd", "https://other.example.top/v"));
        assert_eq!(clean_title_hint(long_token, Some("https://miruro.tv/watch/1")), "");

        // Genuine human video titles and readable filenames MUST NOT be overwritten.
        assert!(!should_apply_title_hint("Detective Conan — Episode 1225", &url));
        assert!(!should_apply_title_hint("My_Vacation_Video_2026_1080p", "https://example.com/watch/1"));
        assert!(!should_apply_title_hint("S01E02_Detective_Conan_1080p_BluRay_x265", "https://example.com/watch/1"));
        assert!(!should_apply_title_hint("Spider-Man", "https://example.com/watch/1"));
    }

    #[tokio::test]
    async fn quick_preview_decodes_bounded_data_thumb_and_retries_hotlink_403_without_referer() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut png_bytes = Vec::new();
        let img = image::RgbaImage::from_pixel(40, 24, image::Rgba([90, 120, 150, 255]));
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();

        // Encode PNG to base64 without external crate.
        const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut b64 = String::new();
        for chunk in png_bytes.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = *chunk.get(1).unwrap_or(&0) as u32;
            let b2 = *chunk.get(2).unwrap_or(&0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;
            b64.push(B64[((n >> 18) & 63) as usize] as char);
            b64.push(B64[((n >> 12) & 63) as usize] as char);
            b64.push(if chunk.len() > 1 { B64[((n >> 6) & 63) as usize] as char } else { '=' });
            b64.push(if chunk.len() > 2 { B64[(n & 63) as usize] as char } else { '=' });
        }
        let data_uri = format!("data:image/png;base64,{b64}");

        let client = engine::client().unwrap();
        // 1) Bounded data URI decodes to ThumbData and NEVER returns a persistable resolved_thumb_url.
        let (_, thumb_data, resolved_data) = quick_preview_with_headers(
            &client,
            "https://cdn.example.top/m/token",
            &[],
            Some(&data_uri),
            &CancellationToken::new(),
        )
        .await;
        let td = thumb_data.expect("bounded data URI thumbnail must decode");
        assert_eq!((td.width, td.height), (40, 24));
        assert!(resolved_data.is_none(), "data URI must never be persisted as thumbnail_url");
        assert!(!is_valid_data_thumb(&format!("data:image/png;base64,{}", "A".repeat(70_000))));
        assert!(!is_valid_data_thumb("data:image/svg+xml;base64,PHN2Zz4="));

        // 2) Cross-origin Referer 403 triggers a single cookie-free retry without Referer + image Accept header.
        let png_arc = Arc::new(png_bytes);
        let saw_accept = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let png_srv = png_arc.clone();
        let acc_srv = saw_accept.clone();
        let att_srv = attempts.clone();
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else { break };
                let png = png_srv.clone();
                let acc = acc_srv.clone();
                let att = att_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let lower = req.to_ascii_lowercase();
                    att.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                    if lower.contains("\r\naccept: image/webp,image/png,image/jpeg") {
                        acc.store(true, std::sync::atomic::Ordering::Release);
                    }
                    if lower.contains("\r\nreferer:") {
                        let _ = s.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        return;
                    }
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        png.len()
                    );
                    let _ = s.write_all(hdr.as_bytes()).await;
                    let _ = s.write_all(&png).await;
                });
            }
        });

        let headers = vec![
            ("Referer".into(), "https://embed.foreign.example/".into()),
            ("Cookie".into(), "sid=never".into()),
        ];
        let t_retry = fetch_thumbnail_with_headers(
            &client,
            &format!("http://{addr}/cover.png"),
            &headers,
            Some(&CancellationToken::new()),
        )
        .await
        .expect("should recover from hotlink 403 by retrying without Referer");
        assert_eq!((t_retry.width, t_retry.height), (40, 24));
        assert!(saw_accept.load(std::sync::atomic::Ordering::Acquire), "must request WebP/PNG/JPEG via Accept");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Acquire), 2);
        srv.abort();
    }
}
