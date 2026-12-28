//! Self-update from GitHub Releases. Verify the platform ZIP before extracting
//! the executable.

use crate::format::{fmt_eta, fmt_size, fmt_speed};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

pub const GITHUB_REPO: &str = "rohityadav-sas/sdm";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub latest: String,
    pub is_newer: bool,
    pub url: String,
    pub sha256: String,
    pub changelog: String,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ReleaseApplied {
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub changelog: String,
}

const UPDATED_RELEASE_FILE: &str = ".updated_release.json";

/// The running executable, remembered from the first call: after an update has
/// replaced the file, Linux reports `current_exe()` as "... (deleted)".
pub fn exe() -> std::io::Result<&'static Path> {
    static EXE: OnceLock<PathBuf> = OnceLock::new();
    if let Some(path) = EXE.get() {
        return Ok(path);
    }
    let path = std::env::current_exe()?;
    Ok(EXE.get_or_init(|| path))
}

/// This platform's release asset, e.g. `sdm-linux-x86_64.zip`.
/// Returns `None` for targets without published CI release binaries.
pub fn asset_name() -> Option<String> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("sdm-linux-x86_64.zip".into()),
        ("windows", "x86_64") => Some("sdm-windows-x86_64.zip".into()),
        _ => None,
    }
}

fn version(v: &str) -> Option<(u64, u64, u64)> {
    let mut it = v.trim().trim_start_matches('v').split(['.', '-', '+']).map(|p| p.parse().ok());
    Some((it.next()??, it.next()??, it.next()??))
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    matches!((version(latest), version(current)), (Some(l), Some(c)) if l > c)
}

/// Can we replace our own executable (not installed in a system directory)?
pub fn check_permissions() -> Result<()> {
    let exe = exe().context("Cannot locate the running executable")?;
    let dir = exe.parent().context("The executable has no folder")?;
    let probe = dir.join(format!(".sdm-write-test-{}", std::process::id()));
    std::fs::File::create(&probe).map(|_| ()).map_err(|_| {
        anyhow::anyhow!("SDM is installed in a system folder ({}). Update it with your package manager.", dir.display())
    })?;
    let _ = std::fs::remove_file(probe);
    Ok(())
}

/// Ask GitHub for the latest release via redirect + `SHA256SUMS` (avoids REST API rate limits).
pub async fn check(client: &engine::Client) -> Result<UpdateInfo> {
    let repo = std::env::var("SDM_UPDATE_REPO").unwrap_or_else(|_| GITHUB_REPO.into());
    let base = if repo.starts_with("http://") || repo.starts_with("https://") {
        repo.trim_end_matches('/').to_string()
    } else {
        format!("https://github.com/{repo}")
    };
    check_from(client, &base, CURRENT).await
}

async fn check_from(client: &engine::Client, repo_base: &str, current: &str) -> Result<UpdateInfo> {
    let tag = crate::tools::resolve_github_latest_tag(client, repo_base)
        .await
        .map_err(|e| anyhow::anyhow!(e))?;
    let latest = tag.trim_start_matches('v').to_string();
    let is_newer = is_newer(&latest, current);
    let (mut url, mut sha256, mut changelog) = (String::new(), String::new(), String::new());
    if is_newer {
        let name = asset_name().context("No builds for this platform")?;
        let base = repo_base.trim_end_matches('/');
        sha256 = match crate::tools::fetch_github_asset_digest(client, base, &tag, &name).await {
            Some((digest, _)) => digest,
            None => {
                let sums_url = format!("{base}/releases/download/{tag}/SHA256SUMS");
                let (sums, _) = crate::tools::fetch_text_with_modified(client, &sums_url)
                    .await
                    .map_err(|e| anyhow::anyhow!(e))?;
                crate::tools::parse_sha256_sums(&sums, &name)
                    .with_context(|| format!("SHA256SUMS has no entry for {name}"))?
            }
        };
        url = format!("{base}/releases/download/{tag}/{name}");
        changelog = fetch_release_notes(client, base, &tag).await;
    }
    Ok(UpdateInfo { latest, is_newer, url, sha256, changelog })
}

fn decode_html_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
}

fn strip_html_to_text(html: &str) -> String {
    let normalized = html
        .replace("</li>", "\n")
        .replace("</p>", "\n")
        .replace("</h1>", "\n")
        .replace("</h2>", "\n")
        .replace("</h3>", "\n")
        .replace("</h4>", "\n")
        .replace("<br>", "\n")
        .replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("<li>", "- ");
    let mut out = String::with_capacity(normalized.len());
    let mut in_tag = false;
    for ch in normalized.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    decode_html_entities(&out)
}

fn extract_markdown_body_from_html(html: &str) -> Option<String> {
    let marker = "markdown-body";
    let pos = html.find(marker)?;
    let div_start = html[..pos].rfind("<div")?;
    let body_start = html[div_start..].find('>')? + div_start + 1;
    let mut depth = 1usize;
    let mut i = body_start;
    let bytes = html.as_bytes();
    while i < bytes.len() && depth > 0 {
        if bytes[i] == b'<' {
            let rest = &html[i..];
            if rest.starts_with("<div") && rest.as_bytes().get(4).is_some_and(|b| b.is_ascii_whitespace() || *b == b'>') {
                depth += 1;
            } else if rest.starts_with("</div") {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(strip_html_to_text(&html[body_start..i]));
                }
            }
        }
        i += 1;
    }
    None
}

fn strip_markdown_links(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(open) = rest.find('[') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(mid) = after_open.find("](") {
            let after_mid = &after_open[mid + 2..];
            if let Some(close) = after_mid.find(')') {
                out.push_str(&after_open[..mid]);
                rest = &after_mid[close + 1..];
                continue;
            }
        }
        out.push('[');
        rest = after_open;
    }
    out.push_str(rest);
    out
}

pub(crate) fn clean_changelog(raw: &str) -> String {
    let mut lines = Vec::new();
    let mut prev_blank = false;
    for raw_line in raw.replace("\r\n", "\n").lines() {
        let mut s = raw_line.trim().to_string();
        if s.is_empty() {
            if !lines.is_empty() && !prev_blank {
                lines.push(String::new());
                prev_blank = true;
            }
            continue;
        }
        s = strip_markdown_links(&s)
            .replace("**", "")
            .replace("__", "")
            .replace('`', "");
        let lower = s.to_ascii_lowercase();
        if lower.starts_with("full changelog:") {
            continue;
        }
        while s.starts_with('#') {
            s.remove(0);
        }
        s = s.trim().to_string();
        if let Some(item) = s.strip_prefix("- ").or_else(|| s.strip_prefix("* ")) {
            s = format!("• {}", item.trim());
        }
        if s.is_empty() {
            continue;
        }
        prev_blank = false;
        lines.push(s);
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    let joined = lines.join("\n");
    const MAX_LEN: usize = 4000;
    if joined.len() <= MAX_LEN {
        joined
    } else {
        let end = joined.char_indices().take_while(|(idx, _)| *idx < MAX_LEN).last().map(|(i, c)| i + c.len_utf8()).unwrap_or(0);
        format!("{}…", joined[..end].trim_end())
    }
}

async fn fetch_release_notes(client: &engine::Client, repo_base: &str, tag: &str) -> String {
    let base = repo_base.trim_end_matches('/');
    if let Some(owner_repo) = base.strip_prefix("https://github.com/").map(|s| s.trim_matches('/')).filter(|s| !s.is_empty()) {
        let api_url = format!("https://api.github.com/repos/{owner_repo}/releases/tags/{tag}");
        if let Ok(Ok(resp)) = tokio::time::timeout(Duration::from_secs(8), client.get(&api_url).send()).await
            && resp.status().is_success()
            && let Ok(text) = resp.text().await
            && let Ok(json) = serde_json::from_str::<serde_json::Value>(&text)
            && let Some(body) = json.get("body").and_then(|v| v.as_str())
        {
            return clean_changelog(body);
        }
    }
    let html_url = format!("{base}/releases/tag/{tag}");
    if let Ok((html, _)) = crate::tools::fetch_text_with_modified(client, &html_url).await
        && let Some(body) = extract_markdown_body_from_html(&html)
    {
        return clean_changelog(&body);
    }
    String::new()
}

pub fn record_updated_release(data_dir: &Path, from: &str, version: &str, changelog: &str) {
    let payload = ReleaseApplied {
        from: from.to_string(),
        version: version.to_string(),
        changelog: changelog.to_string(),
    };
    if let Ok(bytes) = serde_json::to_vec_pretty(&payload) {
        let _ = crate::store::write_atomic(&data_dir.join(UPDATED_RELEASE_FILE), &bytes, false);
    }
}

/// Consume the post-update marker if the currently running binary matches the applied version.
pub fn take_updated_release(data_dir: &Path) -> Option<ReleaseApplied> {
    let path = data_dir.join(UPDATED_RELEASE_FILE);
    let raw = std::fs::read(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    let info: ReleaseApplied = serde_json::from_slice(&raw).ok()?;
    (version(&info.version) == version(CURRENT)).then_some(info)
}

pub(crate) fn sha256_of(path: &Path) -> Result<String> {
    use std::io::Read;
    let (mut h, mut f, mut buf) = (Sha256::new(), std::fs::File::open(path)?, vec![0u8; 1 << 16]);
    loop {
        match f.read(&mut buf)? {
            0 => break,
            n => h.update(&buf[..n]),
        }
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

pub const STAGE_CONNECTING: u8 = 0;
pub const STAGE_DOWNLOADING: u8 = 1;
pub const STAGE_VERIFYING: u8 = 2;
pub const STAGE_INSTALLING: u8 = 3;

const SPEED_WINDOW: Duration = Duration::from_secs(2);
const STALL_AFTER: Duration = Duration::from_secs(5);

/// Live progress and lifecycle stage for an in-flight self-update.
pub struct UpdateProgress {
    stats: Arc<engine::Stats>,
    stage: AtomicU8,
}

impl Default for UpdateProgress {
    fn default() -> Self {
        Self::new()
    }
}

impl UpdateProgress {
    pub fn new() -> Self {
        Self {
            stats: Arc::default(),
            stage: AtomicU8::new(STAGE_CONNECTING),
        }
    }

    pub fn stats(&self) -> &Arc<engine::Stats> {
        &self.stats
    }

    pub fn stage(&self) -> u8 {
        let s = self.stage.load(Relaxed);
        if s < STAGE_VERIFYING
            && (self.stats.total().is_some() || self.stats.downloaded() > 0 || self.stats.received() > 0)
        {
            return STAGE_DOWNLOADING;
        }
        s
    }

    pub fn set_stage(&self, stage: u8) {
        self.stage.store(stage, Relaxed);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateSnapshot {
    pub status: String,
    pub badge: String,
    pub fraction: f32,
}

/// Computes smoothed speed, ETA, stall state, and formatted status text for an update.
pub struct UpdateTracker {
    subject: String,
    source: String,
    progress: Arc<UpdateProgress>,
    last_received: u64,
    last_byte_at: Instant,
    samples: VecDeque<(Instant, u64)>,
    speed: f64,
}

impl UpdateTracker {
    pub fn new(version: String, progress: Arc<UpdateProgress>) -> Self {
        Self::with_start(version, progress, Instant::now())
    }

    pub fn with_subject(subject: impl Into<String>, source: impl Into<String>, progress: Arc<UpdateProgress>) -> Self {
        Self {
            subject: subject.into(),
            source: source.into(),
            progress,
            last_received: 0,
            last_byte_at: Instant::now(),
            samples: VecDeque::new(),
            speed: 0.0,
        }
    }

    fn with_start(version: String, progress: Arc<UpdateProgress>, now: Instant) -> Self {
        Self {
            subject: format!("v{version}"),
            source: "GitHub".into(),
            progress,
            last_received: 0,
            last_byte_at: now,
            samples: VecDeque::new(),
            speed: 0.0,
        }
    }

    pub fn snapshot(&mut self, now: Instant) -> UpdateSnapshot {
        let stage = self.progress.stage();
        let received = self.progress.stats.received();
        let done = self.progress.stats.downloaded();
        let total = self.progress.stats.total();

        if received > self.last_received || stage != STAGE_DOWNLOADING {
            self.last_byte_at = now;
        }
        if received > self.last_received {
            self.last_received = received;
        }

        if received == 0 && self.samples.is_empty() {
            self.samples.push_back((now, 0));
        } else if received == 0 && self.samples.len() == 1 {
            self.samples[0].0 = now;
        } else {
            let prev_t = self.samples.back().map(|s| s.0);
            self.samples.push_back((now, received));
            while self.samples.len() > 2 && now.duration_since(self.samples[1].0) >= SPEED_WINDOW {
                self.samples.pop_front();
            }
            if let Some(&(old_t, old_b)) = self.samples.front() {
                let span = now.duration_since(old_t).as_secs_f64();
                if span >= 0.05 {
                    let window_rate = received.saturating_sub(old_b) as f64 / span;
                    let dt = prev_t.map(|t| now.duration_since(t).as_secs_f64()).unwrap_or(span).max(0.001);
                    if self.speed < 1.0 {
                        self.speed = window_rate;
                    } else {
                        let alpha = 1.0 - (-dt / 0.5).exp();
                        self.speed += alpha * (window_rate - self.speed);
                    }
                }
            }
        }

        let fraction = match (stage, total) {
            (STAGE_VERIFYING | STAGE_INSTALLING, _) => 1.0,
            (_, Some(t)) if t > 0 => (done as f32 / t as f32).clamp(0.0, 1.0),
            _ => 0.0,
        };
        let stalled = stage == STAGE_DOWNLOADING && now.duration_since(self.last_byte_at) >= STALL_AFTER;
        let subj = &self.subject;
        let src = &self.source;

        match stage {
            STAGE_CONNECTING => UpdateSnapshot {
                status: format!("Connecting to {src}… ({subj})"),
                badge: "Connecting…".into(),
                fraction: 0.0,
            },
            STAGE_VERIFYING => UpdateSnapshot {
                status: format!("Verifying {subj} checksum (SHA-256)…"),
                badge: "Verifying…".into(),
                fraction: 1.0,
            },
            STAGE_INSTALLING => UpdateSnapshot {
                status: format!("Installing {subj}…"),
                badge: "Installing…".into(),
                fraction: 1.0,
            },
            _ => {
                let (size_part, badge) = match total {
                    Some(t) if t > 0 => {
                        (format!("{} of {}", fmt_size(done.min(t)), fmt_size(t)), format!("{:.0}%", fraction * 100.0))
                    }
                    _ => (fmt_size(done), fmt_size(done)),
                };
                let status = if stalled {
                    format!("Waiting for connection… {size_part}")
                } else if total.is_some_and(|t| t > done) && self.speed >= 1024.0 {
                    let secs = ((total.unwrap() - done) as f64 / self.speed).ceil() as u64;
                    format!("Downloading {subj}: {size_part} · {} · {}", fmt_speed(self.speed), fmt_eta(secs))
                } else if self.speed >= 1.0 {
                    format!("Downloading {subj}: {size_part} · {}", fmt_speed(self.speed))
                } else {
                    format!("Downloading {subj}: {size_part}")
                };
                UpdateSnapshot { status, badge, fraction }
            }
        }
    }
}

/// Download the new binary next to the running one, verify it, swap it in.
pub async fn apply(client: &engine::Client, info: &UpdateInfo) -> Result<()> {
    apply_with_progress(client, info, &UpdateProgress::new()).await
}

/// Download, verify, and apply an update while publishing live progress into `progress`.
pub async fn apply_with_progress(client: &engine::Client, info: &UpdateInfo, progress: &UpdateProgress) -> Result<()> {
    apply_with_progress_in(client, &crate::ipc::data_dir(), info, progress).await
}

/// Download, verify, and apply an update, recording `.updated_release.json` under `data_dir`.
pub async fn apply_with_progress_in(
    client: &engine::Client,
    data_dir: &Path,
    info: &UpdateInfo,
    progress: &UpdateProgress,
) -> Result<()> {
    check_permissions()?;
    let exe = exe()?;
    // Same folder as the executable, so the final swap is a rename on one filesystem.
    let tmp = exe.with_file_name(format!(".sdm-update-{}", std::process::id()));
    let req = engine::Request { connections: 4, ..engine::Request::new(&info.url, engine::Target::File(tmp.clone())) };
    let res = engine::download(client, &req, &progress.stats, &engine::CancellationToken::new()).await;
    let res = match res {
        Ok(engine::Outcome::Done(file)) => {
            let swapped = verify_and_swap(&file, &info.sha256, progress).await;
            let _ = std::fs::remove_file(file);
            if swapped.is_ok() {
                record_updated_release(data_dir, CURRENT, &info.latest, &info.changelog);
            }
            swapped
        }
        Ok(engine::Outcome::Paused) => Err(anyhow::anyhow!("cancelled")),
        Err(engine::Error::Network(ref req)) => Err(anyhow::anyhow!("{}", crate::tools::friendly_request_error(req))),
        Err(e) => Err(anyhow::anyhow!("{e}")),
    };
    engine::discard(&tmp);
    res
}

fn extract_update(file: &Path) -> Result<tempfile::TempPath> {
    use std::io::{BufReader, Read};
    let mut archive = zip::ZipArchive::new(BufReader::new(std::fs::File::open(file)?))?;
    let name = format!("sdm{}", std::env::consts::EXE_SUFFIX);
    ensure!(archive.len() == 1, "Expected one executable in the SDM archive");
    let entry = archive.by_name(&name).with_context(|| format!("Missing {name} in the SDM archive"))?;
    let size = entry.size();
    ensure!(entry.is_file() && (1..=128 * 1024 * 1024).contains(&size), "Invalid SDM executable");
    // Never write a path supplied by the archive. Drop also cleans up a failed extraction.
    let mut staged = tempfile::NamedTempFile::new_in(file.parent().context("Missing update folder")?)?;
    let written = std::io::copy(&mut entry.take(size + 1), &mut staged)?;
    ensure!(written == size, "Unexpected SDM executable size");
    Ok(staged.into_temp_path())
}

async fn verify_and_swap(file: &Path, sha256: &str, progress: &UpdateProgress) -> Result<()> {
    progress.set_stage(STAGE_VERIFYING);
    let path = file.to_owned();
    let hash = tokio::task::spawn_blocking(move || sha256_of(&path)).await??;
    ensure!(hash == sha256, "The download is corrupt (checksum mismatch)");
    progress.set_stage(STAGE_INSTALLING);
    let path = file.to_owned();
    tokio::task::spawn_blocking(move || {
        let executable = extract_update(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755))?;
        }
        self_replace::self_replace(executable).context("Could not replace the executable")
    })
    .await?
}

/// Have 15 minutes passed since the last background check?
pub fn should_check_background(data_dir: &Path) -> bool {
    std::fs::metadata(data_dir.join(".last_update_check"))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_none_or(|e| e >= Duration::from_secs(15 * 60))
}

pub fn touch_update_check(data_dir: &Path) {
    let _ = crate::store::create_private_dir(data_dir);
    let _ = std::fs::write(data_dir.join(".last_update_check"), b"");
}

async fn run_with_tty<T, F, Fut>(subject: String, source: String, progress: Arc<UpdateProgress>, f: F) -> T
where
    F: FnOnce(Arc<UpdateProgress>) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let is_tty = std::io::stdout().is_terminal();
    let mut tracker = UpdateTracker::with_subject(subject, source, progress.clone());
    let reporter = tokio::spawn(async move {
        if !is_tty {
            return;
        }
        let mut iv = tokio::time::interval(Duration::from_millis(200));
        loop {
            iv.tick().await;
            let snap = tracker.snapshot(Instant::now());
            print!("\r\x1b[2K  {} ({})", snap.status, snap.badge);
            let _ = std::io::stdout().flush();
        }
    });
    let res = f(progress).await;
    reporter.abort();
    let _ = reporter.await;
    if is_tty {
        print!("\r\x1b[2K");
        let _ = std::io::stdout().flush();
    }
    res
}

/// `sdm --update`
pub fn run_cli() -> Result<()> {
    println!("Checking for updates...");
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let client = engine::client()?;
    let info = rt.block_on(check(&client))?;
    if !info.is_newer {
        println!("SDM is up to date (v{CURRENT}).");
    } else {
        println!("Updating SDM v{CURRENT} -> v{}...", info.latest);
        let progress = Arc::new(UpdateProgress::new());
        let latest = info.latest.clone();
        let label = format!("v{latest}");
        let c = client.clone();
        rt.block_on(run_with_tty(label, "GitHub".into(), progress, |p| async move {
            apply_with_progress(&c, &info, &p).await
        }))?;
        println!("Updated SDM to v{latest}. Restart SDM to use it.");
    }

    let checks = rt.block_on(crate::tools::check_all_tools(&client));
    for (tool, res) in checks {
        if !tool.is_ready() {
            continue;
        }
        match res {
            Ok(ti) if ti.is_newer => {
                let latest = ti.latest_version.clone();
                println!("Updating {} -> {latest}...", tool.display_name());
                let progress = Arc::new(UpdateProgress::new());
                let subj = format!("{} {latest}", tool.display_name());
                let cancel = engine::CancellationToken::new();
                let c = client.clone();
                rt.block_on(run_with_tty(subj, "upstream".into(), progress, |p| async move {
                    crate::tools::install_or_update_with_progress(&c, &ti, &p, &cancel).await
                }))
                .map_err(|e| anyhow::anyhow!("{e}"))?;
                println!("Updated {} to {latest}.", tool.display_name());
            }
            Ok(ti) => println!("{} is up to date ({}).", tool.display_name(), ti.latest_version),
            Err(e) => eprintln!("Warning: could not check {} updates: {e}", tool.display_name()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comparison() {
        assert!(is_newer("1.0.1", "1.0.0"));
        assert!(is_newer("v1.1.0", "1.0.9"));
        assert!(is_newer("2.0.0", "1.99.99"));
        assert!(!is_newer("1.0.0", "1.0.0"));
        assert!(!is_newer("1.0.0", "1.0.1"));
        assert!(!is_newer("invalid", "1.0.0"));
        assert!(asset_name().is_some());
    }

    #[tokio::test]
    async fn verifies_checksum() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("update");
        std::fs::write(&f, b"abc").unwrap();
        assert_eq!(sha256_of(&f).unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let err = verify_and_swap(&f, "00", &UpdateProgress::new()).await.unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"));
    }

    #[test]
    fn extracts_only_the_platform_executable_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("update");
        let name = format!("sdm{}", std::env::consts::EXE_SUFFIX);
        let write_zip = |entries: &[(&str, &[u8])]| {
            let mut zip = zip::ZipWriter::new(std::fs::File::create(&file).unwrap());
            for &(entry, contents) in entries {
                zip.start_file(entry, zip::write::SimpleFileOptions::default()).unwrap();
                zip.write_all(contents).unwrap();
            }
            zip.finish().unwrap();
        };
        write_zip(&[(&name, b"new SDM")]);
        let staged = extract_update(&file).unwrap();
        assert_eq!(std::fs::read(&staged).unwrap(), b"new SDM");
        drop(staged);
        write_zip(&[(&name, b"")]);
        assert!(extract_update(&file).is_err());
        write_zip(&[("../sdm", b"unexpected")]);
        assert!(extract_update(&file).is_err());
        write_zip(&[(&name, b"new SDM"), ("extra", b"unexpected")]);
        assert!(extract_update(&file).is_err());
        std::fs::write(&file, b"invalid archive").unwrap();
        assert!(extract_update(&file).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn tracker_reports_connecting_downloading_stall_verifying_and_installing() {
        let t0 = Instant::now();
        let p = Arc::new(UpdateProgress::new());
        let mut tracker = UpdateTracker::with_start("1.0.3".into(), p.clone(), t0);

        let s0 = tracker.snapshot(t0);
        assert_eq!(s0.badge, "Connecting…");
        assert!(s0.status.contains("Connecting to GitHub"));
        assert_eq!(s0.fraction, 0.0);

        p.stats().set_total(10 * 1024 * 1024);
        p.stats().set_progress(4 * 1024 * 1024, 4 * 1024 * 1024, 4);
        let s1 = tracker.snapshot(t0 + Duration::from_secs(1));
        assert_eq!(s1.badge, "40%");
        assert!((s1.fraction - 0.4).abs() < 0.01);
        assert!(s1.status.contains("4.00 MB of 10.00 MB"), "status={}", s1.status);
        assert!(s1.status.contains("left"), "expected ETA in status={}", s1.status);

        // 5 seconds with no new bytes triggers the Waiting for connection state.
        let s2 = tracker.snapshot(t0 + Duration::from_secs(7));
        assert!(s2.status.starts_with("Waiting for connection… 4.00 MB of 10.00 MB"), "status={}", s2.status);

        p.set_stage(STAGE_VERIFYING);
        let s3 = tracker.snapshot(t0 + Duration::from_secs(7));
        assert_eq!(s3.badge, "Verifying…");
        assert_eq!(s3.fraction, 1.0);
        assert!(s3.status.contains("Verifying"));

        p.set_stage(STAGE_INSTALLING);
        let s4 = tracker.snapshot(t0 + Duration::from_secs(8));
        assert_eq!(s4.badge, "Installing…");
        assert_eq!(s4.fraction, 1.0);
        assert!(s4.status.contains("Installing"));
    }

    #[tokio::test]
    async fn check_from_resolves_redirect_and_checksums_without_github_api() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let asset = asset_name().unwrap();
        let expected_hash = "a".repeat(64);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let sums_body = format!("{expected_hash}  {asset}\n");
        let srv = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let sums = sums_body.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = sock.read(&mut buf).await else { return };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let mut parts = req.lines().next().unwrap_or("").split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let path = parts.next().unwrap_or("/");
                    match path {
                        "/releases/latest" => {
                            let _ = sock
                                .write_all(b"HTTP/1.1 302 Found\r\nLocation: /releases/tag/v9.9.9\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        }
                        "/releases/tag/v9.9.9" => {
                            let body = r#"<html><body><div class="markdown-body"><h2>What's Changed</h2><ul><li>Silent auto-update</li><li>Fix ultrawide labels</li></ul><p><strong>Full Changelog</strong>: <a href="https://example.com">v1.0.0...v9.9.9</a></p></div></body></html>"#;
                            let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            if method != "HEAD" {
                                let _ = sock.write_all(body.as_bytes()).await;
                            }
                        }
                        "/releases/download/v9.9.9/SHA256SUMS" => {
                            let hdr = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", sums.len());
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            if method != "HEAD" {
                                let _ = sock.write_all(sums.as_bytes()).await;
                            }
                        }
                        _ => {
                            let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        }
                    }
                });
            }
        });

        let client = engine::client().unwrap();
        let base = format!("http://{addr}");
        let info = check_from(&client, &base, "1.0.0").await.unwrap();
        assert!(info.is_newer);
        assert_eq!(info.latest, "9.9.9");
        assert_eq!(info.sha256, expected_hash);
        assert_eq!(info.url, format!("{base}/releases/download/v9.9.9/{asset}"));
        assert_eq!(info.changelog, "What's Changed\n• Silent auto-update\n• Fix ultrawide labels");

        let up_to_date = check_from(&client, &base, "9.9.9").await.unwrap();
        assert!(!up_to_date.is_newer);

        srv.abort();
    }

    #[test]
    fn changelog_cleaning_and_restart_marker_round_trip() {
        assert_eq!(
            clean_changelog("**Full Changelog**: https://github.com/a/b/compare/v1...v2"),
            ""
        );
        assert_eq!(
            clean_changelog("## Highlights\n* [Feature](https://x) added\n\n**Full Changelog**: https://x"),
            "Highlights\n• Feature added"
        );

        let dir = std::env::temp_dir().join(format!("sdm-rel-marker-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        record_updated_release(&dir, "1.0.0", CURRENT, "What's New\n• Item 1");
        let got = take_updated_release(&dir).expect("marker matches current");
        assert_eq!(got.version, CURRENT);
        assert_eq!(got.changelog, "What's New\n• Item 1");
        assert!(take_updated_release(&dir).is_none());

        record_updated_release(&dir, "1.0.0", "99.99.99", "Future notes");
        assert!(take_updated_release(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
