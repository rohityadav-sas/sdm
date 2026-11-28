//! Self-update from GitHub Releases. Every release carries one raw binary per
//! platform (`sdm-linux-x86_64`, `sdm-windows-x86_64.exe`, ...) and a
//! `SHA256SUMS` file; the download is verified before it replaces the running
//! executable.

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

pub const GITHUB_REPO: &str = "rohityadav-sas/sdm";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub latest: String,
    pub is_newer: bool,
    pub url: String,
    pub sha256: String,
}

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

/// This platform's release asset, e.g. `sdm-linux-x86_64`.
/// Returns `None` for targets without published CI release binaries.
pub fn asset_name() -> Option<String> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("sdm-linux-x86_64".into()),
        ("windows", "x86_64") => Some("sdm-windows-x86_64.exe".into()),
        ("macos", "aarch64") => Some("sdm-macos-arm64".into()),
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

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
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

/// Ask GitHub for the latest release.
pub async fn check(client: &engine::Client) -> Result<UpdateInfo> {
    let repo = std::env::var("SDM_UPDATE_REPO").unwrap_or_else(|_| GITHUB_REPO.into());
    let resp = client.get(format!("https://api.github.com/repos/{repo}/releases/latest")).send().await.context("Could not reach GitHub")?;
    if resp.status() == engine::StatusCode::NOT_FOUND {
        bail!("No published releases yet");
    }
    let body = resp.error_for_status()?.bytes().await?;
    let release: Release = serde_json::from_slice(&body).context("Unexpected answer from GitHub")?;
    let latest = release.tag_name.trim_start_matches('v').to_string();
    let is_newer = is_newer(&latest, CURRENT);
    let (mut url, mut sha256) = (String::new(), String::new());
    if is_newer {
        let name = asset_name().context("No builds for this platform")?;
        let find = |n: &str| release.assets.iter().find(|a| a.name == n).map(|a| a.browser_download_url.clone());
        url = find(&name).with_context(|| format!("The release has no {name}"))?;
        let sums = client.get(find("SHA256SUMS").context("The release has no SHA256SUMS")?).send().await?.error_for_status()?.text().await?;
        sha256 = sums
            .lines()
            .find_map(|l| l.split_once(char::is_whitespace).filter(|(_, n)| n.trim().trim_start_matches('*') == name).map(|(h, _)| h.to_lowercase()))
            .with_context(|| format!("SHA256SUMS has no entry for {name}"))?;
    }
    Ok(UpdateInfo { latest, is_newer, url, sha256 })
}

fn sha256_of(path: &Path) -> Result<String> {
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

/// Download the new binary next to the running one, verify it, swap it in.
pub async fn apply(client: &engine::Client, info: &UpdateInfo) -> Result<()> {
    check_permissions()?;
    let exe = exe()?;
    // Same folder as the executable, so the final swap is a rename on one filesystem.
    let tmp = exe.with_file_name(format!(".sdm-update-{}", std::process::id()));
    let req = engine::Request { connections: 4, ..engine::Request::new(&info.url, engine::Target::File(tmp.clone())) };
    let res = engine::download(client, &req, &Arc::default(), &engine::CancellationToken::new()).await;
    let res = match res {
        Ok(engine::Outcome::Done(file)) => {
            let swapped = verify_and_swap(&file, &info.sha256);
            let _ = std::fs::remove_file(file);
            swapped
        }
        Ok(engine::Outcome::Paused) => Err(anyhow::anyhow!("cancelled")),
        Err(e) => Err(anyhow::Error::new(e).context("Download failed")),
    };
    engine::discard(&tmp);
    res
}

fn verify_and_swap(file: &Path, sha256: &str) -> Result<()> {
    ensure!(sha256_of(file)? == sha256, "The download is corrupt (checksum mismatch)");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755))?;
    }
    self_replace::self_replace(file).context("Could not replace the executable")
}

/// Has a day passed since the last background check?
pub fn should_check_background(data_dir: &Path) -> bool {
    std::fs::metadata(data_dir.join(".last_update_check"))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_none_or(|e| e >= Duration::from_secs(24 * 3600))
}

pub fn touch_update_check(data_dir: &Path) {
    let _ = crate::store::create_private_dir(data_dir);
    let _ = std::fs::write(data_dir.join(".last_update_check"), b"");
}

/// `sdm --update`
pub fn run_cli() -> Result<()> {
    println!("Checking for updates...");
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let client = engine::client()?;
    let info = rt.block_on(check(&client))?;
    if !info.is_newer {
        println!("SDM is up to date (v{CURRENT}).");
        return Ok(());
    }
    println!("Updating SDM v{CURRENT} -> v{}...", info.latest);
    rt.block_on(apply(&client, &info))?;
    println!("Updated to v{}. Restart SDM to use it.", info.latest);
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

    #[test]
    fn verifies_checksum() {
        let f = std::env::temp_dir().join(format!("sdm-sha-{}", std::process::id()));
        std::fs::write(&f, b"abc").unwrap();
        assert_eq!(sha256_of(&f).unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert!(verify_and_swap(&f, "00").is_err());
        let _ = std::fs::remove_file(f);
    }
}
