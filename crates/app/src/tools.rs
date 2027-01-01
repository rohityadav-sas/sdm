//! Self-managed standalone video tools (`yt-dlp`, `ffmpeg`, `deno`).
//!
//! All tools are downloaded directly from upstream releases with SHA-256
//! verification, extracted in pure Rust into [`managed_tools_dir()`], and
//! discovered **only** from that directory—system-wide installs and OS package
//! managers are never used.

use crate::store;
use crate::update::{self, UpdateProgress};
use engine::{CancellationToken, Client, HttpError, HttpResponse, Outcome, Target};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Tool {
    YtDlp,
    Ffmpeg,
    Deno,
}

impl Tool {
    pub const ALL: [Tool; 3] = [Tool::YtDlp, Tool::Ffmpeg, Tool::Deno];

    pub const fn id(self) -> &'static str {
        match self {
            Self::YtDlp => "yt-dlp",
            Self::Ffmpeg => "ffmpeg",
            Self::Deno => "deno",
        }
    }

    pub const fn display_name(self) -> &'static str {
        self.id()
    }

    pub const fn exe_name(self) -> &'static str {
        if cfg!(windows) {
            match self {
                Self::YtDlp => "yt-dlp.exe",
                Self::Ffmpeg => "ffmpeg.exe",
                Self::Deno => "deno.exe",
            }
        } else {
            self.id()
        }
    }

    pub const fn companion_exe(self) -> Option<&'static str> {
        match self {
            Self::Ffmpeg => Some(if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" }),
            Self::YtDlp | Self::Deno => None,
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "yt-dlp" => Some(Self::YtDlp),
            "ffmpeg" => Some(Self::Ffmpeg),
            "deno" => Some(Self::Deno),
            _ => None,
        }
    }

    pub fn path_in(self, dir: &Path) -> Option<PathBuf> {
        let p = dir.join(self.exe_name());
        is_executable(&p).then_some(p)
    }

    pub fn is_ready(self) -> bool {
        self.path_in(&managed_tools_dir()).is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveKind {
    RawExecutable,
    Zip,
    TarXz,
    ZipBundle,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolMeta {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolUpdateInfo {
    pub tool: Tool,
    pub installed: bool,
    pub installed_version: Option<String>,
    pub latest_version: String,
    pub is_newer: bool,
    pub url: String,
    pub sha256: String,
    pub archive: ArchiveKind,
}

/// Directory where SDM keeps its self-managed standalone tools (`yt-dlp`, `ffmpeg`, `deno`).
pub fn managed_tools_dir() -> PathBuf {
    crate::ipc::data_dir().join("tools")
}

/// Locate an executable inside SDM's own [`managed_tools_dir()`] (never falls back to system `PATH`).
pub fn find_tool(name: &str) -> Option<PathBuf> {
    find_tool_in(&managed_tools_dir(), name)
}

pub fn find_tool_in(dir: &Path, name: &str) -> Option<PathBuf> {
    let exe = if cfg!(windows) && !name.ends_with(".exe") {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    let p = dir.join(exe);
    is_executable(&p).then_some(p)
}

pub(crate) fn is_executable(p: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(p) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn tools_ready() -> (bool, bool) {
    (Tool::YtDlp.is_ready(), Tool::Ffmpeg.is_ready())
}

pub fn all_tools_ready() -> bool {
    all_tools_ready_in(&managed_tools_dir())
}

pub fn all_tools_ready_in(dir: &Path) -> bool {
    Tool::ALL.iter().all(|t| t.path_in(dir).is_some())
}

const MANIFEST_FILE: &str = ".tools.json";
static MANIFEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn lock_for(tool: Tool) -> &'static tokio::sync::Mutex<()> {
    static LOCKS: OnceLock<[tokio::sync::Mutex<()>; 3]> = OnceLock::new();
    let arr = LOCKS.get_or_init(|| [tokio::sync::Mutex::new(()), tokio::sync::Mutex::new(()), tokio::sync::Mutex::new(())]);
    match tool {
        Tool::YtDlp => &arr[0],
        Tool::Ffmpeg => &arr[1],
        Tool::Deno => &arr[2],
    }
}

fn manifest_lock() -> &'static Mutex<()> {
    MANIFEST_LOCK.get_or_init(|| Mutex::new(()))
}

pub fn read_manifest_in(dir: &Path) -> BTreeMap<String, ToolMeta> {
    let _g = manifest_lock().lock().unwrap_or_else(|e| e.into_inner());
    std::fs::read(dir.join(MANIFEST_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn read_meta_in(dir: &Path, tool: Tool) -> Option<ToolMeta> {
    tool.path_in(dir)?;
    read_manifest_in(dir).remove(tool.id())
}

fn write_meta_in(dir: &Path, tool: Tool, meta: ToolMeta) -> io::Result<()> {
    let _g = manifest_lock().lock().unwrap_or_else(|e| e.into_inner());
    let path = dir.join(MANIFEST_FILE);
    let mut map: BTreeMap<String, ToolMeta> = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    map.insert(tool.id().to_string(), meta);
    let bytes = serde_json::to_vec_pretty(&map).map_err(io::Error::other)?;
    store::write_atomic(&path, &bytes, false)
}

pub fn installed_version_in(dir: &Path, tool: Tool) -> Option<String> {
    read_meta_in(dir, tool).map(|m| m.version).filter(|v| !v.is_empty())
}

fn normalize_version(v: &str) -> &str {
    v.trim().trim_start_matches('v')
}

fn ytdlp_asset() -> (&'static str, ArchiveKind) {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        // One-dir zip avoids PyInstaller's per-run DLL extraction + Windows Defender rescanning.
        ("windows", "aarch64") => ("yt-dlp_win_arm64.zip", ArchiveKind::ZipBundle),
        ("windows", _) => ("yt-dlp_win.zip", ArchiveKind::ZipBundle),
        ("linux", "aarch64") => ("yt-dlp_linux_aarch64", ArchiveKind::RawExecutable),
        _ => ("yt-dlp_linux", ArchiveKind::RawExecutable),
    }
}

fn ffmpeg_asset() -> (&'static str, ArchiveKind) {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "aarch64") => ("ffmpeg-master-latest-winarm64-gpl.zip", ArchiveKind::Zip),
        ("windows", _) => ("ffmpeg-master-latest-win64-gpl.zip", ArchiveKind::Zip),
        ("linux", "aarch64") => ("ffmpeg-master-latest-linuxarm64-gpl.tar.xz", ArchiveKind::TarXz),
        _ => ("ffmpeg-master-latest-linux64-gpl.tar.xz", ArchiveKind::TarXz),
    }
}

fn deno_asset_name() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "aarch64") => "deno-aarch64-pc-windows-msvc.zip",
        ("windows", _) => "deno-x86_64-pc-windows-msvc.zip",
        ("linux", "aarch64") => "deno-aarch64-unknown-linux-gnu.zip",
        _ => "deno-x86_64-unknown-linux-gnu.zip",
    }
}

pub(crate) fn friendly_request_error(e: &HttpError) -> String {
    if e.is_timeout() {
        "Connection timed out".into()
    } else if e.is_connect() {
        "Could not connect — check your internet".into()
    } else if let Some(s) = e.status() {
        match s.as_u16() {
            403 | 429 => "Rate limited — try again later".into(),
            404 => "Release not found".into(),
            500..=599 => format!("Server unavailable (HTTP {})", s.as_u16()),
            c => format!("Server returned HTTP {c}"),
        }
    } else {
        "Network error — check your connection".into()
    }
}

fn no_redirect_http_client(fallback: &Client) -> &Client {
    static NO_REDIR: OnceLock<Option<Client>> = OnceLock::new();
    NO_REDIR.get_or_init(|| engine::no_redirect_client().ok()).as_ref().unwrap_or(fallback)
}

async fn request_with_retry<F, Fut>(op: F) -> Result<HttpResponse, String>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = Result<Result<HttpResponse, HttpError>, tokio::time::error::Elapsed>>,
{
    const BACKOFFS_MS: [u64; 3] = [0, 250, 750];
    let mut last_err = String::new();
    for (attempt, delay) in BACKOFFS_MS.iter().enumerate() {
        if *delay > 0 {
            tokio::time::sleep(Duration::from_millis(*delay)).await;
        }
        match op().await {
            Ok(Ok(resp)) => {
                if resp.status().is_server_error() && attempt + 1 < BACKOFFS_MS.len() {
                    last_err = format!("Server unavailable (HTTP {})", resp.status().as_u16());
                    continue;
                }
                return Ok(resp);
            }
            Ok(Err(e)) => {
                let retryable = e.is_timeout() || e.is_connect() || e.is_request();
                last_err = friendly_request_error(&e);
                if !retryable || attempt + 1 == BACKOFFS_MS.len() {
                    return Err(last_err);
                }
            }
            Err(_) => {
                last_err = "Connection timed out".into();
                if attempt + 1 == BACKOFFS_MS.len() {
                    return Err(last_err);
                }
            }
        }
    }
    Err(last_err)
}

pub(crate) async fn head_with_retry(client: &Client, url: &str, timeout_secs: u64) -> Result<HttpResponse, String> {
    request_with_retry(|| tokio::time::timeout(Duration::from_secs(timeout_secs), client.head(url).send())).await
}

pub(crate) async fn resolve_github_latest_tag(client: &Client, repo_base: &str) -> Result<String, String> {
    let latest_url = format!("{repo_base}/releases/latest");
    let nr = no_redirect_http_client(client);
    let mut resp = head_with_retry(nr, &latest_url, 12).await?;
    if resp.status() == engine::StatusCode::METHOD_NOT_ALLOWED || resp.status() == engine::StatusCode::FORBIDDEN {
        resp = request_with_retry(|| {
            tokio::time::timeout(Duration::from_secs(12), nr.get(&latest_url).header("range", "bytes=0-0").send())
        })
        .await?;
    }
    if resp.status() == engine::StatusCode::NOT_FOUND {
        return Err("No published releases yet".into());
    }
    if resp.status().is_redirection() {
        let loc = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().trim_end_matches('/'))
            .ok_or_else(|| "No published releases yet".to_string())?;
        if !loc.contains("/releases/tag/") {
            return Err("No published releases yet".into());
        }
        return loc
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty() && *s != "latest")
            .map(str::to_string)
            .ok_or_else(|| format!("Unexpected release redirect: {loc}"));
    }
    if !resp.status().is_success() {
        return Err(match resp.error_for_status() {
            Ok(_) => "Unexpected release check response".into(),
            Err(e) => friendly_request_error(&e),
        });
    }
    let final_url = resp.url().as_str().trim_end_matches('/');
    if !final_url.contains("/releases/tag/") {
        return Err("No published releases yet".into());
    }
    final_url
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty() && *s != "latest")
        .map(str::to_string)
        .ok_or_else(|| "Unexpected release redirect URL".into())
}

pub(crate) fn parse_sha256_sums(body: &str, asset: &str) -> Option<String> {
    body.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?.trim();
        let name = parts.next()?.trim().trim_start_matches('*');
        let matches = name == asset || Path::new(name).file_name().and_then(|s| s.to_str()) == Some(asset);
        (matches && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then(|| hash.to_ascii_lowercase())
    })
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_single_sha256(body: &str) -> Option<String> {
    let body = body.trim_start_matches('\u{feff}');
    // 1) Standard `sha256sum` / bare hash (`<64-hex>` or `<64-hex>  filename`).
    if let Some(tok) = body.split_whitespace().next().map(str::trim).filter(|h| is_sha256_hex(h)) {
        return Some(tok.to_ascii_lowercase());
    }
    // 2) PowerShell `Get-FileHash | Format-List` (published by Deno for Windows):
    //      Algorithm : SHA256
    //      Hash      : <64-hex>
    //      Path      : ...
    // Require an explicit `Algorithm : SHA256` and reject multiple conflicting hashes.
    let mut ps_algo_sha256 = false;
    let mut ps_hash: Option<String> = None;
    for line in body.lines() {
        let trimmed = line.trim();
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("algorithm") {
                if !val.eq_ignore_ascii_case("sha256") {
                    return None;
                }
                ps_algo_sha256 = true;
            } else if key.eq_ignore_ascii_case("hash") {
                if !is_sha256_hex(val) {
                    return None;
                }
                let lower = val.to_ascii_lowercase();
                if let Some(ref prev) = ps_hash
                    && prev != &lower
                {
                    return None;
                }
                ps_hash = Some(lower);
            }
        }
    }
    if ps_algo_sha256 && let Some(hash) = ps_hash {
        return Some(hash);
    }
    // 3) BSD style (`SHA256 (filename) = <64-hex>` or `SHA256 = <64-hex>`).
    for line in body.lines() {
        let trimmed = line.trim();
        if let Some((lhs, rhs)) = trimmed.split_once('=') {
            let lhs_trim = lhs.trim();
            let is_bsd_sha256 = lhs_trim.eq_ignore_ascii_case("sha256")
                || lhs_trim
                    .get(..6)
                    .is_some_and(|p| p.eq_ignore_ascii_case("sha256"))
                    && lhs_trim[6..].trim_start().starts_with('(');
            if is_bsd_sha256 {
                let val = rhs.trim();
                if is_sha256_hex(val) {
                    return Some(val.to_ascii_lowercase());
                }
            }
        }
    }
    None
}

fn parse_http_date_ymd(hdr: &str) -> Option<String> {
    // Example: "Fri, 04 Dec 2026 22:17:58 GMT"
    let parts: Vec<&str> = hdr.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    let day: u8 = parts[1].parse().ok()?;
    let month = match parts[2] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: u16 = parts[3].parse().ok()?;
    Some(format!("{year:04}-{month:02}-{day:02}"))
}

pub(crate) fn parse_expanded_assets_digest(html: &str, asset: &str) -> Option<(String, Option<String>)> {
    let needle = format!("/{asset}\"");
    let pos = html.find(&needle)?;
    let row_start = html[..pos].rfind("<li").unwrap_or(pos);
    let row_end = html[pos..].find("</li>").map_or(html.len(), |n| pos + n);
    let row = &html[row_start..row_end];

    let sha_pos = row.find("sha256:")?;
    let tail = row.get(sha_pos + 7..)?;
    let hex: String = tail.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
    if hex.len() != 64 {
        return None;
    }
    let sha256 = hex.to_ascii_lowercase();

    let date = row.find("datetime=\"").and_then(|dp| {
        let d = row.get(dp + 10..dp + 20)?;
        let b = d.as_bytes();
        (b.len() == 10
            && b[4] == b'-'
            && b[7] == b'-'
            && b.iter().enumerate().all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit()))
        .then(|| d.to_string())
    });
    Some((sha256, date))
}

/// Resolve an asset's SHA-256 (and optional `YYYY-MM-DD` date) straight from GitHub's
/// `releases/expanded_assets/<tag>` fragment so update checks never depend on the
/// release-assets CDN being reachable.
pub(crate) async fn fetch_github_asset_digest(
    client: &Client,
    repo_base: &str,
    tag: &str,
    asset: &str,
) -> Option<(String, Option<String>)> {
    let url = format!("{}/releases/expanded_assets/{tag}", repo_base.trim_end_matches('/'));
    let (html, _) = fetch_text_with_modified(client, &url).await.ok()?;
    parse_expanded_assets_digest(&html, asset)
}

pub(crate) async fn fetch_text_with_modified(client: &Client, url: &str) -> Result<(String, Option<String>), String> {
    let resp = request_with_retry(|| tokio::time::timeout(Duration::from_secs(15), client.get(url).send())).await?;
    let resp = resp.error_for_status().map_err(|e| friendly_request_error(&e))?;
    let modified = resp
        .headers()
        .get("last-modified")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_http_date_ymd);
    let text = tokio::time::timeout(Duration::from_secs(15), resp.text())
        .await
        .map_err(|_| "Connection timed out".to_string())?
        .map_err(|e| friendly_request_error(&e))?;
    Ok((text, modified))
}

#[derive(Clone, Debug)]
struct Sources {
    ytdlp_repo: String,
    ffmpeg_builds_repo: String,
    deno_repo: String,
}

impl Sources {
    fn upstream() -> Self {
        Self {
            ytdlp_repo: "https://github.com/yt-dlp/yt-dlp".into(),
            ffmpeg_builds_repo: "https://github.com/yt-dlp/FFmpeg-Builds".into(),
            deno_repo: "https://github.com/denoland/deno".into(),
        }
    }
}

pub async fn check_tool(client: &Client, tool: Tool) -> Result<ToolUpdateInfo, String> {
    check_tool_in(client, &managed_tools_dir(), tool).await
}

pub async fn check_tool_in(client: &Client, dir: &Path, tool: Tool) -> Result<ToolUpdateInfo, String> {
    check_tool_with_sources(client, dir, tool, &Sources::upstream()).await
}

async fn check_tool_with_sources(client: &Client, dir: &Path, tool: Tool, src: &Sources) -> Result<ToolUpdateInfo, String> {
    let installed = tool.path_in(dir).is_some();
    let meta = if installed { read_manifest_in(dir).remove(tool.id()) } else { None };
    let installed_version = meta.as_ref().map(|m| m.version.clone()).filter(|v| !v.is_empty());

    let stored_sha = meta.as_ref().map(|m| m.sha256.clone()).unwrap_or_default();

    let (latest_version, url, sha256, archive, fast_up_to_date) = match tool {
        Tool::YtDlp => {
            let tag = resolve_github_latest_tag(client, &src.ytdlp_repo).await?;
            let (asset, archive) = ytdlp_asset();
            let url = format!("{}/releases/download/{tag}/{asset}", src.ytdlp_repo);
            let has_bundle = archive != ArchiveKind::ZipBundle || dir.join("_internal").is_dir();
            if installed
                && has_bundle
                && installed_version.as_deref().is_some_and(|v| normalize_version(v) == normalize_version(&tag))
            {
                (tag, url, stored_sha, archive, true)
            } else {
                let sha256 = match fetch_github_asset_digest(client, &src.ytdlp_repo, &tag, asset).await {
                    Some((digest, _)) => digest,
                    None => {
                        let sums_url = format!("{}/releases/download/{tag}/SHA2-256SUMS", src.ytdlp_repo);
                        let (sums, _) = fetch_text_with_modified(client, &sums_url).await?;
                        parse_sha256_sums(&sums, asset)
                            .ok_or_else(|| format!("SHA2-256SUMS has no entry for {asset}"))?
                    }
                };
                (tag, url, sha256, archive, false)
            }
        }
        Tool::Ffmpeg => {
            let (asset, archive) = ffmpeg_asset();
            let sums_url = format!("{}/releases/latest/download/checksums.sha256", src.ffmpeg_builds_repo);
            let url = format!("{}/releases/latest/download/{asset}", src.ffmpeg_builds_repo);
            if let Some((sha256, date)) = fetch_github_asset_digest(client, &src.ffmpeg_builds_repo, "latest", asset).await {
                let ver = date.unwrap_or_else(|| sha256[..8].to_string());
                (ver, url, sha256, archive, false)
            } else {
                let head_modified = if installed && installed_version.is_some() {
                    head_with_retry(client, &sums_url, 12)
                        .await
                        .ok()
                        .filter(|r| r.status().is_success())
                        .and_then(|r| r.headers().get("last-modified")?.to_str().ok().and_then(parse_http_date_ymd))
                } else {
                    None
                };
                if let (Some(cur), Some(m)) = (&installed_version, &head_modified)
                    && cur == m
                {
                    (cur.clone(), url, stored_sha, archive, true)
                } else {
                    let (sums, modified) = fetch_text_with_modified(client, &sums_url).await?;
                    let sha256 = parse_sha256_sums(&sums, asset)
                        .ok_or_else(|| format!("checksums.sha256 has no entry for {asset}"))?;
                    let ver = modified.unwrap_or_else(|| sha256[..8].to_string());
                    (ver, url, sha256, archive, false)
                }
            }
        }
        Tool::Deno => {
            let tag = resolve_github_latest_tag(client, &src.deno_repo).await?;
            let ver = normalize_version(&tag).to_string();
            let asset = deno_asset_name();
            let url = format!("{}/releases/download/{tag}/{asset}", src.deno_repo);
            if installed && installed_version.as_deref().is_some_and(|v| normalize_version(v) == ver) {
                (ver, url, stored_sha, ArchiveKind::Zip, true)
            } else {
                let sha256 = match fetch_github_asset_digest(client, &src.deno_repo, &tag, asset).await {
                    Some((digest, _)) => digest,
                    None => {
                        let sum_url = format!("{}/releases/download/{tag}/{asset}.sha256sum", src.deno_repo);
                        let (sum_txt, _) = fetch_text_with_modified(client, &sum_url).await?;
                        parse_single_sha256(&sum_txt).ok_or_else(|| format!("Invalid checksum for {asset}"))?
                    }
                };
                (ver, url, sha256, ArchiveKind::Zip, false)
            }
        }
    };

    let is_newer = if fast_up_to_date {
        false
    } else if !installed || (tool == Tool::YtDlp && archive == ArchiveKind::ZipBundle && !dir.join("_internal").is_dir()) {
        true
    } else if let Some(m) = &meta {
        !m.sha256.eq_ignore_ascii_case(&sha256)
            && (tool == Tool::Ffmpeg || normalize_version(&m.version) != normalize_version(&latest_version))
    } else {
        true
    };

    Ok(ToolUpdateInfo {
        tool,
        installed,
        installed_version,
        latest_version,
        is_newer,
        url,
        sha256,
        archive,
    })
}

pub async fn check_all_tools(client: &Client) -> Vec<(Tool, Result<ToolUpdateInfo, String>)> {
    let dir = managed_tools_dir();
    let (r0, r1, r2) = tokio::join!(
        check_tool_in(client, &dir, Tool::YtDlp),
        check_tool_in(client, &dir, Tool::Ffmpeg),
        check_tool_in(client, &dir, Tool::Deno),
    );
    vec![(Tool::YtDlp, r0), (Tool::Ffmpeg, r1), (Tool::Deno, r2)]
}

struct TempCleanup {
    files: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
}
impl Drop for TempCleanup {
    fn drop(&mut self) {
        for p in &self.files {
            let _ = std::fs::remove_file(p);
        }
        for d in &self.dirs {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

fn extract_bundle_from_zip(archive_path: &Path, stage_dir: &Path, main_exe: &str) -> Result<PathBuf, String> {
    let file = File::open(archive_path).map_err(|e| format!("Failed opening archive: {e}"))?;
    let mut zip = zip::ZipArchive::new(BufReader::new(file)).map_err(|e| format!("Invalid zip archive: {e}"))?;
    std::fs::create_dir_all(stage_dir).map_err(|e| e.to_string())?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|e| format!("Zip read error: {e}"))?;
        let Some(rel) = entry.enclosed_name().map(PathBuf::from) else {
            continue;
        };
        let dest = stage_dir.join(&rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
            continue;
        }
        if !entry.is_file() {
            continue;
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut f = OpenOptions::new().write(true).create(true).truncate(true).open(&dest).map_err(|e| e.to_string())?;
        io::copy(&mut entry, &mut f).map_err(|e| format!("Failed extracting {}: {e}", rel.display()))?;
        #[cfg(unix)]
        if rel == Path::new(main_exe) {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        }
    }
    let exe = stage_dir.join(main_exe);
    let len = std::fs::metadata(&exe).map(|m| m.len()).unwrap_or(0);
    if !exe.is_file() || len == 0 {
        return Err(format!("Archive did not contain valid {main_exe}"));
    }
    Ok(stage_dir.to_path_buf())
}

fn extract_from_zip(archive_path: &Path, stage_dir: &Path, wanted: &[&str]) -> Result<Vec<(String, PathBuf)>, String> {
    let file = File::open(archive_path).map_err(|e| format!("Failed opening archive: {e}"))?;
    let mut zip = zip::ZipArchive::new(BufReader::new(file)).map_err(|e| format!("Invalid zip archive: {e}"))?;
    let mut out = Vec::new();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(|e| format!("Zip read error: {e}"))?;
        if !entry.is_file() {
            continue;
        }
        let Some(leaf) = entry.enclosed_name().and_then(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_string)) else {
            continue;
        };
        if !wanted.contains(&leaf.as_str()) || out.iter().any(|(n, _)| n == &leaf) {
            continue;
        }
        let dest = stage_dir.join(format!(".extract-{}-{}-{leaf}", std::process::id(), TMP_SEQ.fetch_add(1, Ordering::Relaxed)));
        let mut f = OpenOptions::new().write(true).create(true).truncate(true).open(&dest).map_err(|e| e.to_string())?;
        io::copy(&mut entry, &mut f).map_err(|e| format!("Failed extracting {leaf}: {e}"))?;
        out.push((leaf, dest));
        if out.len() == wanted.len() {
            break;
        }
    }
    Ok(out)
}

fn extract_from_tar_xz(archive_path: &Path, stage_dir: &Path, wanted: &[&str]) -> Result<Vec<(String, PathBuf)>, String> {
    let file = File::open(archive_path).map_err(|e| format!("Failed opening archive: {e}"))?;
    let xz = lzma_rust2::XzReader::new(BufReader::new(file), false);
    let mut tar = tar::Archive::new(xz);
    let entries = tar.entries().map_err(|e| format!("Invalid .tar.xz archive: {e}"))?;
    let mut out = Vec::new();
    for entry_res in entries {
        let mut entry = entry_res.map_err(|e| format!("Tar read error: {e}"))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let Ok(path) = entry.path() else { continue };
        let Some(leaf) = path.file_name().and_then(|n| n.to_str()).map(str::to_string) else {
            continue;
        };
        if !wanted.contains(&leaf.as_str()) || out.iter().any(|(n, _)| n == &leaf) {
            continue;
        }
        let dest = stage_dir.join(format!(".extract-{}-{}-{leaf}", std::process::id(), TMP_SEQ.fetch_add(1, Ordering::Relaxed)));
        let mut f = OpenOptions::new().write(true).create(true).truncate(true).open(&dest).map_err(|e| e.to_string())?;
        io::copy(&mut entry, &mut f).map_err(|e| format!("Failed extracting {leaf}: {e}"))?;
        out.push((leaf, dest));
        if out.len() == wanted.len() {
            break;
        }
    }
    Ok(out)
}

fn unpack_binaries(archive_path: &Path, dir: &Path, info: &ToolUpdateInfo) -> Result<Vec<(String, PathBuf)>, String> {
    let main_exe = info.tool.exe_name();
    let mut wanted = vec![main_exe];
    if let Some(comp) = info.tool.companion_exe() {
        wanted.push(comp);
    }

    let extracted = match info.archive {
        ArchiveKind::RawExecutable => {
            let stage = dir.join(format!(".extract-{}-{}-{main_exe}", std::process::id(), TMP_SEQ.fetch_add(1, Ordering::Relaxed)));
            if std::fs::rename(archive_path, &stage).is_err() {
                std::fs::copy(archive_path, &stage).map_err(|e| e.to_string())?;
            }
            vec![(main_exe.to_string(), stage)]
        }
        ArchiveKind::Zip => extract_from_zip(archive_path, dir, &wanted)?,
        ArchiveKind::TarXz => extract_from_tar_xz(archive_path, dir, &wanted)?,
        ArchiveKind::ZipBundle => unreachable!("ZipBundle is installed via unpack_and_install_bundle"),
    };

    if !extracted.iter().any(|(n, _)| n == main_exe) {
        return Err(format!("Archive did not contain {main_exe}"));
    }
    for (name, p) in &extracted {
        let len = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        if len == 0 {
            return Err(format!("Extracted {name} is empty"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        }
    }
    Ok(extracted)
}

pub async fn install_or_update_with_progress(
    client: &Client,
    info: &ToolUpdateInfo,
    progress: &UpdateProgress,
    cancel: &CancellationToken,
) -> Result<PathBuf, String> {
    install_or_update_in(client, &managed_tools_dir(), info, progress, cancel).await
}

pub async fn install_or_update_in(
    client: &Client,
    dir: &Path,
    info: &ToolUpdateInfo,
    progress: &UpdateProgress,
    cancel: &CancellationToken,
) -> Result<PathBuf, String> {
    let lock = lock_for(info.tool);
    let _guard = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err("Cancelled".into()),
        g = lock.lock() => g,
    };

    store::create_private_dir(dir).map_err(|e| e.to_string())?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{}-{}-{seq}.download", info.tool.id(), std::process::id()));
    let mut part = tmp.as_os_str().to_os_string();
    part.push(".part");
    let part_path = PathBuf::from(part);
    let mut json = part_path.as_os_str().to_os_string();
    json.push(".json");
    let json_path = PathBuf::from(json);
    let mut cleanup = TempCleanup {
        files: vec![tmp.clone(), part_path.clone(), json_path.clone()],
        dirs: Vec::new(),
    };
    let _ = std::fs::remove_file(&tmp);
    let _ = std::fs::remove_file(&part_path);
    let _ = std::fs::remove_file(&json_path);

    let mut req = engine::Request::new(&info.url, Target::File(tmp.clone()));
    req.connections = 16;
    let outcome = tokio::time::timeout(
        Duration::from_secs(600),
        engine::download(client, &req, progress.stats(), cancel),
    )
    .await
    .map_err(|_| format!("Timed out downloading {}", info.tool.display_name()))?
    .map_err(|e| match e {
        engine::Error::Network(ref req) => friendly_request_error(req),
        other => format!("Download failed: {other}"),
    })?;

    let downloaded = match outcome {
        Outcome::Done(p) => p,
        Outcome::Paused => return Err("Cancelled".into()),
    };

    progress.set_stage(update::STAGE_VERIFYING);
    let expected_sha = info.sha256.clone();
    let dl_verify = downloaded.clone();
    let actual_sha = tokio::task::spawn_blocking(move || update::sha256_of(&dl_verify))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("Checksum error: {e}"))?;
    if !actual_sha.eq_ignore_ascii_case(&expected_sha) {
        return Err(format!("Checksum mismatch for {} (download may be corrupt)", info.tool.display_name()));
    }

    progress.set_stage(update::STAGE_INSTALLING);
    let dir_owned = dir.to_path_buf();
    let info_owned = info.clone();
    let dl_extract = downloaded.clone();
    let main_dest = if info.archive == ArchiveKind::ZipBundle {
        let stage_dir = dir.join(format!(".extract-bundle-{}-{}", std::process::id(), seq));
        cleanup.dirs.push(stage_dir.clone());
        let main_exe = info.tool.exe_name().to_string();
        let stage_clone = stage_dir.clone();
        tokio::task::spawn_blocking(move || extract_bundle_from_zip(&dl_extract, &stage_clone, &main_exe))
            .await
            .map_err(|e| e.to_string())??;

        let staged_internal = stage_dir.join("_internal");
        let dest_internal = dir.join("_internal");
        let mut backup_internal = None;
        if staged_internal.is_dir() {
            if dest_internal.exists() {
                let bak = dir.join(format!(".old-internal-{}-{}", std::process::id(), seq));
                let _ = std::fs::remove_dir_all(&bak);
                std::fs::rename(&dest_internal, &bak).map_err(|e| format!("Could not replace _internal: {e}"))?;
                backup_internal = Some(bak);
            }
            if let Err(e) = std::fs::rename(&staged_internal, &dest_internal) {
                if let Some(ref bak) = backup_internal {
                    let _ = std::fs::rename(bak, &dest_internal);
                }
                return Err(format!("Could not install _internal: {e}"));
            }
        }
        let dest_exe = dir.join(info.tool.exe_name());
        if let Err(e) = std::fs::rename(stage_dir.join(info.tool.exe_name()), &dest_exe) {
            if let Some(ref bak) = backup_internal {
                let _ = std::fs::remove_dir_all(&dest_internal);
                let _ = std::fs::rename(bak, &dest_internal);
            }
            return Err(format!("Could not install {}: {e}", info.tool.exe_name()));
        }
        if let Some(bak) = backup_internal {
            let _ = std::fs::remove_dir_all(bak);
        }
        dest_exe
    } else {
        let staged = tokio::task::spawn_blocking(move || unpack_binaries(&dl_extract, &dir_owned, &info_owned))
            .await
            .map_err(|e| e.to_string())??;
        for (_, p) in &staged {
            cleanup.files.push(p.clone());
        }

        let mut main_dest = None;
        for (name, src) in staged {
            let dest = dir.join(&name);
            std::fs::rename(&src, &dest).map_err(|e| format!("Could not install {name}: {e}"))?;
            if name == info.tool.exe_name() {
                main_dest = Some(dest);
            }
        }
        main_dest.ok_or_else(|| format!("Missing installed {}", info.tool.exe_name()))?
    };
    write_meta_in(
        dir,
        info.tool,
        ToolMeta {
            version: info.latest_version.clone(),
            sha256: info.sha256.clone(),
        },
    )
    .map_err(|e| format!("Failed saving tool metadata: {e}"))?;

    Ok(main_dest)
}

pub async fn setup_or_update_tool(
    client: &Client,
    tool: Tool,
    progress: &UpdateProgress,
    cancel: &CancellationToken,
) -> Result<ToolUpdateInfo, String> {
    setup_or_update_tool_in(client, &managed_tools_dir(), tool, progress, cancel).await
}

pub async fn setup_or_update_tool_in(
    client: &Client,
    dir: &Path,
    tool: Tool,
    progress: &UpdateProgress,
    cancel: &CancellationToken,
) -> Result<ToolUpdateInfo, String> {
    let info = check_tool_in(client, dir, tool).await?;
    if info.is_newer {
        install_or_update_in(client, dir, &info, progress, cancel).await?;
    }
    Ok(ToolUpdateInfo {
        installed: true,
        installed_version: Some(info.latest_version.clone()),
        is_newer: false,
        ..info
    })
}

pub async fn upgrade_ytdlp(client: &Client, cancel: &CancellationToken) -> Result<PathBuf, String> {
    let progress = UpdateProgress::new();
    let info = check_tool(client, Tool::YtDlp).await?;
    if !info.is_newer
        && let Some(existing) = Tool::YtDlp.path_in(&managed_tools_dir())
    {
        return Ok(existing);
    }
    install_or_update_with_progress(client, &info, &progress, cancel).await
}

pub async fn setup_ytdlp(client: &Client, cancel: &CancellationToken) -> Result<PathBuf, String> {
    let progress = UpdateProgress::new();
    let info = check_tool(client, Tool::YtDlp).await?;
    install_or_update_with_progress(client, &info, &progress, cancel).await
}

pub async fn setup_ffmpeg(client: &Client, cancel: &CancellationToken) -> Result<PathBuf, String> {
    let progress = UpdateProgress::new();
    let info = check_tool(client, Tool::Ffmpeg).await?;
    install_or_update_with_progress(client, &info, &progress, cancel).await
}

pub async fn setup_deno(client: &Client, cancel: &CancellationToken) -> Result<PathBuf, String> {
    let progress = UpdateProgress::new();
    let info = check_tool(client, Tool::Deno).await?;
    install_or_update_with_progress(client, &info, &progress, cancel).await
}

/// Format an optional version label concisely for the UI.
pub fn format_installed_label(meta: Option<&ToolMeta>, tool: Tool) -> String {
    match meta.map(|m| m.version.trim()).filter(|v| !v.is_empty()) {
        Some(v) if tool == Tool::YtDlp => v.to_string(),
        Some(v) => format!("v{}", normalize_version(v)),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn temp_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("sdm-tools-test-{name}-{}-{}", std::process::id(), TMP_SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn sha256_bytes(data: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
    }

    fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut buf = io::Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            for (name, data) in entries {
                zw.start_file(*name, opts).unwrap();
                zw.write_all(data).unwrap();
            }
            zw.finish().unwrap();
        }
        buf.into_inner()
    }

    fn make_tar_xz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar_buf = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_buf);
            for (name, data) in entries {
                let mut hdr = tar::Header::new_gnu();
                hdr.set_size(data.len() as u64);
                hdr.set_mode(0o755);
                hdr.set_cksum();
                builder.append_data(&mut hdr, *name, &data[..]).unwrap();
            }
            builder.finish().unwrap();
        }
        let mut xz_buf = Vec::new();
        {
            let mut xz = lzma_rust2::XzWriter::new(&mut xz_buf, lzma_rust2::XzOptions::default()).unwrap();
            xz.write_all(&tar_buf).unwrap();
            xz.finish().unwrap();
        }
        xz_buf
    }

    async fn serve_mock(routes: Vec<(String, u16, Vec<(String, String)>, Vec<u8>)>) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let routes = Arc::new(routes);
        let h = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let routes = routes.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = sock.read(&mut buf).await else { return };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let mut line = req.lines().next().unwrap_or("").split_whitespace();
                    let method = line.next().unwrap_or("GET");
                    let path = line.next().unwrap_or("/");
                    if let Some((_, status, hdrs, body)) = routes.iter().find(|(p, _, _, _)| p == path) {
                        let mut head = format!("HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n", body.len());
                        for (k, v) in hdrs {
                            head.push_str(&format!("{k}: {v}\r\n"));
                        }
                        head.push_str("\r\n");
                        let _ = sock.write_all(head.as_bytes()).await;
                        if method != "HEAD" {
                            let _ = sock.write_all(body).await;
                        }
                    } else {
                        let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    }
                });
            }
        });
        (format!("http://{addr}"), h)
    }

    #[test]
    fn find_tool_in_ignores_system_path_and_checks_only_managed_dir() {
        let managed = temp_dir("isolated");
        // Even with standard binaries in system PATH (like `sh`), find_tool_in must never see them.
        assert!(find_tool_in(&managed, "sh").is_none());
        assert!(find_tool_in(&managed, "yt-dlp").is_none());
        assert!(find_tool_in(&managed, "ffmpeg").is_none());
        assert!(find_tool_in(&managed, "deno").is_none());

        let yt = managed.join(Tool::YtDlp.exe_name());
        std::fs::write(&yt, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&yt, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(find_tool_in(&managed, "yt-dlp"), Some(yt));
        let _ = std::fs::remove_dir_all(&managed);
    }

    #[tokio::test]
    async fn installs_and_updates_raw_zip_and_tar_xz_archives_with_checksum_verification() {
        let dir = temp_dir("archives");
        let client = engine::client().unwrap();
        let cancel = CancellationToken::new();

        // 1. Raw executable (yt-dlp style)
        let raw_bin = b"#!/bin/sh\necho yt-dlp-2026.12.01\n".to_vec();
        let (yt_asset, yt_archive) = ytdlp_asset();
        let yt_payload = if yt_archive == ArchiveKind::ZipBundle {
            make_zip(&[(Tool::YtDlp.exe_name(), &raw_bin), ("_internal/python.dll", b"py-v1")])
        } else {
            raw_bin.clone()
        };
        let yt_sha = sha256_bytes(&yt_payload);

        // 2. Zip archive with nested bin/ (deno + ffmpeg windows/mac style)
        let ff_exe = Tool::Ffmpeg.exe_name();
        let probe_exe = Tool::Ffmpeg.companion_exe().unwrap();
        let ff_bytes = b"ffmpeg-binary-payload-v1".to_vec();
        let probe_bytes = b"ffprobe-binary-payload-v1".to_vec();
        let zip_bytes = make_zip(&[
            (&format!("ffmpeg-build/bin/{ff_exe}"), &ff_bytes),
            (&format!("ffmpeg-build/bin/{probe_exe}"), &probe_bytes),
        ]);
        let zip_sha = sha256_bytes(&zip_bytes);

        // 3. Tar.xz archive with nested bin/ (ffmpeg linux style)
        let ff_v2 = b"ffmpeg-binary-payload-v2".to_vec();
        let tarxz_bytes = make_tar_xz(&[(&format!("ffmpeg-master/bin/{ff_exe}"), &ff_v2)]);
        let tarxz_sha = sha256_bytes(&tarxz_bytes);

        let deno_asset = deno_asset_name();
        let (ff_asset, _) = ffmpeg_asset();
        let deno_bin = b"deno-binary-v2.9.8".to_vec();
        let deno_zip = make_zip(&[(Tool::Deno.exe_name(), &deno_bin)]);
        let deno_sha = sha256_bytes(&deno_zip);

        // 4. Explicit ZipBundle (Windows --onedir layout) install & upgrade
        let bundle_v1 = make_zip(&[(Tool::YtDlp.exe_name(), &raw_bin), ("_internal/python.dll", b"py-v1")]);
        let bundle_v1_sha = sha256_bytes(&bundle_v1);
        let bundle_v2_bin = b"#!/bin/sh\necho yt-dlp-bundle-v2\n".to_vec();
        let bundle_v2 = make_zip(&[(Tool::YtDlp.exe_name(), &bundle_v2_bin), ("_internal/python.dll", b"py-v2")]);
        let bundle_v2_sha = sha256_bytes(&bundle_v2);

        let (base, srv) = serve_mock(vec![
            ("/yt/releases/latest".into(), 302, vec![("Location".into(), "/yt/releases/tag/2026.12.01".into())], vec![]),
            ("/yt/releases/tag/2026.12.01".into(), 200, vec![], vec![]),
            (
                "/yt/releases/download/2026.12.01/SHA2-256SUMS".into(),
                200,
                vec![],
                format!("{yt_sha}  {yt_asset}\n").into_bytes(),
            ),
            (format!("/yt/releases/download/2026.12.01/{yt_asset}"), 200, vec![], yt_payload),
            ("/bundle/v1.zip".into(), 200, vec![], bundle_v1),
            ("/bundle/v2.zip".into(), 200, vec![], bundle_v2),
            ("/deno/releases/latest".into(), 302, vec![("Location".into(), "/deno/releases/tag/v2.9.8".into())], vec![]),
            ("/deno/releases/tag/v2.9.8".into(), 200, vec![], vec![]),
            (
                format!("/deno/releases/download/v2.9.8/{deno_asset}.sha256sum"),
                200,
                vec![],
                format!("{deno_sha}  {deno_asset}\n").into_bytes(),
            ),
            (format!("/deno/releases/download/v2.9.8/{deno_asset}"), 200, vec![], deno_zip),
            (
                "/ff/releases/latest/download/checksums.sha256".into(),
                200,
                vec![("Last-Modified".into(), "Fri, 04 Dec 2026 22:17:58 GMT".into())],
                format!("{tarxz_sha}  {ff_asset}\n").into_bytes(),
            ),
            (format!("/ff/releases/latest/download/{ff_asset}"), 200, vec![], tarxz_bytes),
            ("/zipff/ffmpeg.zip".into(), 200, vec![], zip_bytes),
        ])
        .await;

        let src = Sources {
            ytdlp_repo: format!("{base}/yt"),
            ffmpeg_builds_repo: format!("{base}/ff"),
            deno_repo: format!("{base}/deno"),
        };

        // Check + install yt-dlp
        let yt_info = check_tool_with_sources(&client, &dir, Tool::YtDlp, &src).await.unwrap();
        assert!(yt_info.is_newer);
        assert_eq!(yt_info.latest_version, "2026.12.01");
        let yt_path = install_or_update_in(&client, &dir, &yt_info, &UpdateProgress::new(), &cancel).await.unwrap();
        assert_eq!(std::fs::read(&yt_path).unwrap(), raw_bin);
        let yt_recheck = check_tool_with_sources(&client, &dir, Tool::YtDlp, &src).await.unwrap();
        assert!(!yt_recheck.is_newer);

        // Check + install deno (.zip)
        let deno_info = check_tool_with_sources(&client, &dir, Tool::Deno, &src).await.unwrap();
        assert!(deno_info.is_newer);
        assert_eq!(deno_info.latest_version, "2.9.8");
        let deno_path = install_or_update_in(&client, &dir, &deno_info, &UpdateProgress::new(), &cancel).await.unwrap();
        assert_eq!(std::fs::read(&deno_path).unwrap(), deno_bin);
        assert!(!check_tool_with_sources(&client, &dir, Tool::Deno, &src).await.unwrap().is_newer);

        // Install ffmpeg from zip (verifies companion ffprobe extraction too)
        let zip_info = ToolUpdateInfo {
            tool: Tool::Ffmpeg,
            installed: false,
            installed_version: None,
            latest_version: "zip-v1".into(),
            is_newer: true,
            url: format!("{base}/zipff/ffmpeg.zip"),
            sha256: zip_sha,
            archive: ArchiveKind::Zip,
        };
        let ff_path = install_or_update_in(&client, &dir, &zip_info, &UpdateProgress::new(), &cancel).await.unwrap();
        assert_eq!(std::fs::read(&ff_path).unwrap(), ff_bytes);
        assert_eq!(std::fs::read(dir.join(probe_exe)).unwrap(), probe_bytes);

        // Upgrade ffmpeg from .tar.xz (on Linux) or verify TarXz path directly
        let tarxz_info = ToolUpdateInfo {
            tool: Tool::Ffmpeg,
            installed: true,
            installed_version: Some("zip-v1".into()),
            latest_version: "2026-12-04".into(),
            is_newer: true,
            url: format!("{base}/ff/releases/latest/download/{ff_asset}"),
            sha256: tarxz_sha,
            archive: ArchiveKind::TarXz,
        };
        let ff_path2 = install_or_update_in(&client, &dir, &tarxz_info, &UpdateProgress::new(), &cancel).await.unwrap();
        assert_eq!(std::fs::read(&ff_path2).unwrap(), ff_v2);

        let ff_recheck = check_tool_with_sources(&client, &dir, Tool::Ffmpeg, &src).await.unwrap();
        assert!(!ff_recheck.is_newer);
        assert_eq!(ff_recheck.latest_version, "2026-12-04");

        // Corrupted checksum must fail before modifying destination
        let bad_info = ToolUpdateInfo {
            sha256: "0".repeat(64),
            is_newer: true,
            ..yt_info
        };
        assert!(install_or_update_in(&client, &dir, &bad_info, &UpdateProgress::new(), &cancel).await.is_err());
        assert_eq!(std::fs::read(&yt_path).unwrap(), raw_bin);

        // Verify ZipBundle install + atomic _internal/ upgrade on all platforms
        let bdir = temp_dir("zip-bundle");
        let b1_info = ToolUpdateInfo {
            tool: Tool::YtDlp,
            installed: false,
            installed_version: None,
            latest_version: "2026.12.01".into(),
            is_newer: true,
            url: format!("{base}/bundle/v1.zip"),
            sha256: bundle_v1_sha,
            archive: ArchiveKind::ZipBundle,
        };
        let b_exe = install_or_update_in(&client, &bdir, &b1_info, &UpdateProgress::new(), &cancel).await.unwrap();
        assert_eq!(std::fs::read(&b_exe).unwrap(), raw_bin);
        assert_eq!(std::fs::read(bdir.join("_internal/python.dll")).unwrap(), b"py-v1");

        let b2_info = ToolUpdateInfo {
            installed: true,
            installed_version: Some("2026.12.01".into()),
            latest_version: "2026.12.02".into(),
            url: format!("{base}/bundle/v2.zip"),
            sha256: bundle_v2_sha,
            ..b1_info
        };
        let b_exe2 = install_or_update_in(&client, &bdir, &b2_info, &UpdateProgress::new(), &cancel).await.unwrap();
        assert_eq!(std::fs::read(&b_exe2).unwrap(), bundle_v2_bin);
        assert_eq!(std::fs::read(bdir.join("_internal/python.dll")).unwrap(), b"py-v2");
        let _ = std::fs::remove_dir_all(&bdir);

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn up_to_date_checks_skip_checksum_downloads_and_retry_transient_errors() {
        use std::sync::atomic::AtomicUsize;

        let dir = temp_dir("fast-check");
        let client = engine::client().unwrap();
        let cancel = CancellationToken::new();

        let raw_bin = b"#!/bin/sh\necho yt-dlp\n".to_vec();
        let (yt_asset, yt_archive) = ytdlp_asset();
        let yt_payload = if yt_archive == ArchiveKind::ZipBundle {
            make_zip(&[(Tool::YtDlp.exe_name(), &raw_bin), ("_internal/python.dll", b"py")])
        } else {
            raw_bin.clone()
        };
        let raw_sha = sha256_bytes(&yt_payload);
        let deno_asset = deno_asset_name();
        let (ff_asset, ff_archive) = ffmpeg_asset();
        let deno_zip = make_zip(&[(Tool::Deno.exe_name(), b"deno-bin")]);
        let deno_sha = sha256_bytes(&deno_zip);
        let ff_payload = match ff_archive {
            ArchiveKind::Zip | ArchiveKind::ZipBundle => make_zip(&[(Tool::Ffmpeg.exe_name(), b"ff-bin")]),
            ArchiveKind::TarXz => make_tar_xz(&[(Tool::Ffmpeg.exe_name(), b"ff-bin")]),
            ArchiveKind::RawExecutable => b"ff-bin".to_vec(),
        };
        let ff_sha = sha256_bytes(&ff_payload);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let checksum_gets = Arc::new(AtomicUsize::new(0));
        let tag_hits = Arc::new(AtomicUsize::new(0));
        let (cg_srv, th_srv) = (checksum_gets.clone(), tag_hits.clone());
        let yt_sums = format!("{raw_sha}  {yt_asset}\n");
        let ff_sums = format!("{ff_sha}  {ff_asset}\n");
        let deno_sum = format!("{deno_sha}  {deno_asset}\n");
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let (cg, th) = (cg_srv.clone(), th_srv.clone());
                let (yt_sums, ff_sums, deno_sum) = (yt_sums.clone(), ff_sums.clone(), deno_sum.clone());
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = sock.read(&mut buf).await else { return };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let mut line = req.lines().next().unwrap_or("").split_whitespace();
                    let method = line.next().unwrap_or("GET");
                    let path = line.next().unwrap_or("/");
                    match path {
                        "/yt/releases/latest" => {
                            if th.fetch_add(1, Ordering::SeqCst) == 0 {
                                let _ = sock.write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                            } else {
                                let _ = sock.write_all(b"HTTP/1.1 302 Found\r\nLocation: /yt/releases/tag/2026.12.06\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                            }
                        }
                        "/deno/releases/latest" => {
                            let _ = sock.write_all(b"HTTP/1.1 302 Found\r\nLocation: /deno/releases/tag/v2.9.9\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        }
                        "/yt/releases/download/2026.12.06/SHA2-256SUMS" => {
                            if method != "HEAD" {
                                cg.fetch_add(1, Ordering::SeqCst);
                            }
                            let _ = sock.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", yt_sums.len()).as_bytes()).await;
                            if method != "HEAD" {
                                let _ = sock.write_all(yt_sums.as_bytes()).await;
                            }
                        }
                        p if p == format!("/deno/releases/download/v2.9.9/{deno_asset}.sha256sum") => {
                            if method != "HEAD" {
                                cg.fetch_add(1, Ordering::SeqCst);
                            }
                            let _ = sock.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", deno_sum.len()).as_bytes()).await;
                            if method != "HEAD" {
                                let _ = sock.write_all(deno_sum.as_bytes()).await;
                            }
                        }
                        "/ff/releases/latest/download/checksums.sha256" => {
                            if method != "HEAD" {
                                cg.fetch_add(1, Ordering::SeqCst);
                            }
                            let _ = sock.write_all(format!("HTTP/1.1 200 OK\r\nLast-Modified: Sun, 06 Dec 2026 10:00:00 GMT\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", ff_sums.len()).as_bytes()).await;
                            if method != "HEAD" {
                                let _ = sock.write_all(ff_sums.as_bytes()).await;
                            }
                        }
                        _ => {
                            let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        }
                    }
                });
            }
        });

        let src = Sources {
            ytdlp_repo: format!("http://{addr}/yt"),
            ffmpeg_builds_repo: format!("http://{addr}/ff"),
            deno_repo: format!("http://{addr}/deno"),
        };

        // Pre-seed installed binaries + matching metadata at latest versions.
        std::fs::write(dir.join(Tool::YtDlp.exe_name()), &raw_bin).unwrap();
        if yt_archive == ArchiveKind::ZipBundle {
            std::fs::create_dir_all(dir.join("_internal")).unwrap();
        }
        std::fs::write(dir.join(Tool::Deno.exe_name()), b"deno-bin").unwrap();
        std::fs::write(dir.join(Tool::Ffmpeg.exe_name()), b"ff-bin").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for t in Tool::ALL {
                let mut p = std::fs::metadata(dir.join(t.exe_name())).unwrap().permissions();
                p.set_mode(0o755);
                std::fs::set_permissions(dir.join(t.exe_name()), p).unwrap();
            }
        }
        write_meta_in(&dir, Tool::YtDlp, ToolMeta { version: "2026.12.06".into(), sha256: raw_sha.clone() }).unwrap();
        write_meta_in(&dir, Tool::Deno, ToolMeta { version: "2.9.9".into(), sha256: deno_sha.clone() }).unwrap();
        write_meta_in(&dir, Tool::Ffmpeg, ToolMeta { version: "2026-12-06".into(), sha256: ff_sha.clone() }).unwrap();

        // yt-dlp first request returns 503 and retries automatically; all 3 rechecks skip checksum GETs.
        let yt = check_tool_with_sources(&client, &dir, Tool::YtDlp, &src).await.unwrap();
        assert!(!yt.is_newer);
        let deno = check_tool_with_sources(&client, &dir, Tool::Deno, &src).await.unwrap();
        assert!(!deno.is_newer);
        let ff = check_tool_with_sources(&client, &dir, Tool::Ffmpeg, &src).await.unwrap();
        assert!(!ff.is_newer);
        assert_eq!(checksum_gets.load(Ordering::SeqCst), 0, "up-to-date checks must not GET checksum bodies");

        // Closed port produces clean human error without raw reqwest URL debug text.
        srv.abort();
        drop(cancel);
        let err = check_tool_with_sources(&client, &dir, Tool::YtDlp, &src).await.unwrap_err();
        assert!(!err.contains("error sending request for url"), "raw reqwest error leaked: {err}");
        assert!(!err.contains(&format!("http://{addr}")), "internal URL leaked: {err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn expanded_assets_resolves_digests_without_checksum_asset_downloads() {
        let dir = temp_dir("expanded-assets");
        let client = engine::client().unwrap();

        let (yt_asset, _) = ytdlp_asset();
        let (ff_asset, _) = ffmpeg_asset();
        let yt_sha = "1".repeat(64);
        let ff_sha = "2".repeat(64);
        let ff_other_sha = "3".repeat(64);

        // Include a decoy suffix row first (`/{ff_asset}.sha256`) to verify exact asset matching.
        let ff_html = format!(
            r#"<ul>
                <li class="Box-row"><a href="/ff/releases/download/latest/{ff_asset}.sha256">{ff_asset}.sha256</a><span>sha256:{ff_other_sha}</span><relative-time datetime="2026-12-01T00:00:00Z"></relative-time></li>
                <li class="Box-row"><a href="/ff/releases/download/latest/{ff_asset}">{ff_asset}</a><span>sha256:{ff_sha}</span><relative-time datetime="2026-12-06T22:08:23Z"></relative-time></li>
            </ul>"#
        );
        let yt_html = format!(
            r#"<ul>
                <li class="Box-row"><a href="/yt/releases/download/2026.12.06/{yt_asset}">{yt_asset}</a><span>sha256:{yt_sha}</span></li>
            </ul>"#
        );
        assert_eq!(parse_expanded_assets_digest(&ff_html, ff_asset), Some((ff_sha.clone(), Some("2026-12-06".into()))));
        assert_eq!(parse_expanded_assets_digest(&yt_html, yt_asset), Some((yt_sha.clone(), None)));

        let (base, srv) = serve_mock(vec![
            ("/yt/releases/latest".into(), 302, vec![("Location".into(), "/yt/releases/tag/2026.12.06".into())], vec![]),
            ("/yt/releases/expanded_assets/2026.12.06".into(), 200, vec![], yt_html.into_bytes()),
            ("/ff/releases/expanded_assets/latest".into(), 200, vec![], ff_html.into_bytes()),
        ])
        .await;

        let src = Sources {
            ytdlp_repo: format!("{base}/yt"),
            ffmpeg_builds_repo: format!("{base}/ff"),
            deno_repo: format!("{base}/deno"),
        };

        // Neither SHA2-256SUMS nor checksums.sha256 is served (404), yet both succeed from expanded_assets.
        let yt = check_tool_with_sources(&client, &dir, Tool::YtDlp, &src).await.unwrap();
        assert!(yt.is_newer);
        assert_eq!(yt.sha256, yt_sha);

        let ff = check_tool_with_sources(&client, &dir, Tool::Ffmpeg, &src).await.unwrap();
        assert!(ff.is_newer);
        assert_eq!(ff.sha256, ff_sha);
        assert_eq!(ff.latest_version, "2026-12-06");

        srv.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_single_sha256_supports_gnu_powershell_and_bsd_formats() {
        let hash = "a450f28de01bcad49005eb4a1963883e871c19a0a1f642292882e5d079f3482d";
        let upper = hash.to_ascii_uppercase();
        // Standard GNU sha256sum and BOM-prefixed raw hash.
        assert_eq!(parse_single_sha256(&format!("{hash}  deno-x86_64-unknown-linux-gnu.zip\n")).as_deref(), Some(hash));
        assert_eq!(parse_single_sha256(&format!("\u{feff}{upper}\r\n")).as_deref(), Some(hash));
        // PowerShell `Get-FileHash | Format-List` (published by Deno on Windows).
        let ps = format!(
            "\r\nAlgorithm : SHA256\r\nHash      : {upper}\r\nPath      : C:\\a\\deno\\deno\\target\\release\\deno-x86_64-pc-windows-msvc.zip\r\n\r\n"
        );
        assert_eq!(parse_single_sha256(&ps).as_deref(), Some(hash));
        // PowerShell non-SHA256, missing Algorithm, or conflicting duplicate hashes must be rejected.
        let ps_md5 = format!("Algorithm : MD5\r\nHash      : {upper}\r\n");
        assert_eq!(parse_single_sha256(&ps_md5), None);
        let ps_no_algo = format!("Hash      : {upper}\r\n");
        assert_eq!(parse_single_sha256(&ps_no_algo), None);
        let other = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let ps_dup = format!("Algorithm : SHA256\r\nHash      : {upper}\r\nHash      : {other}\r\n");
        assert_eq!(parse_single_sha256(&ps_dup), None);
        // BSD style (strict `SHA256 (...) =` or `SHA256 =`).
        assert_eq!(parse_single_sha256(&format!("SHA256 (deno.zip) = {upper}\n")).as_deref(), Some(hash));
        assert_eq!(parse_single_sha256(&format!("SHA256 = {upper}\n")).as_deref(), Some(hash));
        assert_eq!(parse_single_sha256(&format!("SHA256SUM = {upper}\n")), None);
        // Invalid inputs.
        assert_eq!(parse_single_sha256("not a checksum"), None);
        assert_eq!(parse_single_sha256("deadbeef"), None);
    }
}
