//! Self-update from GitHub Releases: find the latest release, download the archive for this
//! platform, verify it against SHA256SUMS, check that the new binary runs, then swap it in place.
//!
//! `FORGETRAIN_UPDATE_API` (URL of a GitHub-style "latest release" JSON) and
//! `FORGETRAIN_DOWNLOAD_BASE` (folder with the release files, like the installers use) point the
//! updater at a mirror.

use anyhow::{Context, Result, bail};
use chrono::Utc;
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const REPO: &str = "Edoldin/ForgeTrain";
const CHECK_TTL_HOURS: i64 = 6;

#[derive(Debug, Clone, Serialize, Default)]
pub struct UpdateInfo {
    pub current: String,
    pub latest: Option<String>,
    pub available: bool,
    /// Prebuilt binaries exist for this OS/architecture.
    pub supported: bool,
    pub release_url: Option<String>,
    pub checked_at: Option<String>,
    pub error: Option<String>,
}

/// Release archive name for this platform.
pub fn asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("forgetrain-linux-x86_64.tar.gz"),
        ("windows", "x86_64") => Some("forgetrain-windows-x86_64.zip"),
        _ => None,
    }
}

/// Numeric comparison of dotted versions ("v0.10.1" > "0.9.3"); pre-release suffixes sort lower.
pub fn newer(candidate: &str, current: &str) -> bool {
    fn parts(v: &str) -> (Vec<u64>, bool) {
        let v = v.trim().trim_start_matches('v');
        let (main, pre) = match v.split_once('-') {
            Some((m, _)) => (m, true),
            None => (v, false),
        };
        (main.split('.').map(|p| p.parse().unwrap_or(0)).collect(), pre)
    }
    let (a, a_pre) = parts(candidate);
    let (b, b_pre) = parts(current);
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    b_pre && !a_pre
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(120)))
        .http_status_as_error(false)
        .build()
        .into()
}

fn get(url: &str) -> Result<ureq::http::Response<ureq::Body>> {
    let resp = agent()
        .get(url)
        .header("User-Agent", concat!("forgetrain/", env!("CARGO_PKG_VERSION")))
        .header("Accept", "application/vnd.github+json")
        .call()
        .with_context(|| format!("contacting {url}"))?;
    if resp.status() != 200 {
        bail!("{url} answered HTTP {}", resp.status());
    }
    Ok(resp)
}

fn cache_file() -> PathBuf {
    crate::server::hub_dir().join("update.json")
}

/// Latest release (cached for a few hours unless `force`).
pub fn check(force: bool) -> UpdateInfo {
    let current = env!("CARGO_PKG_VERSION").to_string();
    let mut info = UpdateInfo { current: current.clone(), supported: asset_name().is_some(), ..Default::default() };
    let cached: Option<Value> = std::fs::read_to_string(cache_file()).ok().and_then(|t| serde_json::from_str(&t).ok());
    let fresh = cached
        .as_ref()
        .and_then(|c| c["checked_at"].as_str())
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .is_some_and(|t| Utc::now().signed_duration_since(t).num_hours() < CHECK_TTL_HOURS);
    let release = match cached.filter(|_| fresh && !force) {
        Some(c) => Ok(c),
        None => fetch_latest().inspect(|v| {
            let _ = std::fs::create_dir_all(crate::server::hub_dir());
            let _ = std::fs::write(cache_file(), v.to_string());
        }),
    };
    match release {
        Ok(r) => {
            info.latest = r["tag"].as_str().map(str::to_string);
            info.release_url = r["url"].as_str().map(str::to_string);
            info.checked_at = r["checked_at"].as_str().map(str::to_string);
            info.available = info.latest.as_deref().is_some_and(|l| newer(l, &current));
        }
        Err(e) => info.error = Some(format!("{e:#}")),
    }
    info
}

fn fetch_latest() -> Result<Value> {
    let api = std::env::var("FORGETRAIN_UPDATE_API")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| format!("https://api.github.com/repos/{REPO}/releases/latest"));
    let v: Value = get(&api)?.body_mut().read_json().context("reading the latest release")?;
    let tag = v["tag_name"].as_str().context("no tag_name in the latest release")?;
    Ok(json!({
        "tag": tag,
        "url": v["html_url"],
        "checked_at": Utc::now().to_rfc3339(),
    }))
}

fn download(url: &str, to: &Path) -> Result<()> {
    let mut resp = get(url)?;
    let mut reader = resp.body_mut().with_config().limit(200 * 1024 * 1024).reader();
    let mut f = std::fs::File::create(to)?;
    std::io::copy(&mut reader, &mut f).with_context(|| format!("downloading {url}"))?;
    Ok(())
}

fn sha256_hex(path: &Path) -> Result<String> {
    let mut h = Sha256::new();
    let mut f = std::fs::File::open(path)?;
    std::io::copy(&mut f, &mut h)?;
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn find_binary(dir: &Path) -> Option<PathBuf> {
    let name = if cfg!(windows) { "forgetrain.exe" } else { "forgetrain" };
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).ok()?.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.file_name().is_some_and(|n| n == name) {
                return Some(p);
            }
        }
    }
    None
}

/// Download, verify and install `tag` over the running executable. Returns the installed path.
pub fn install(tag: &str) -> Result<PathBuf> {
    let asset = asset_name().with_context(|| {
        format!(
            "no prebuilt ForgeTrain for {} {}; update with 'cargo install --git https://github.com/{REPO}'",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })?;
    let base = std::env::var("FORGETRAIN_DOWNLOAD_BASE")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| format!("https://github.com/{REPO}/releases/download/{tag}"));
    let base = base.trim_end_matches('/');
    let work = crate::server::hub_dir().join(format!("update-{}", tag.trim_start_matches('v')));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(work.join("x"))?;
    let archive = work.join(asset);
    download(&format!("{base}/{asset}"), &archive)?;
    let sums = work.join("SHA256SUMS");
    download(&format!("{base}/SHA256SUMS"), &sums)?;
    let expected = std::fs::read_to_string(&sums)?
        .lines()
        .find_map(|l| {
            let mut it = l.split_whitespace();
            let (h, n) = (it.next()?, it.next()?);
            (n.trim_start_matches('*') == asset).then(|| h.to_ascii_lowercase())
        })
        .with_context(|| format!("{asset} is not listed in SHA256SUMS"))?;
    let actual = sha256_hex(&archive)?;
    if actual != expected {
        bail!("checksum mismatch for {asset} (expected {expected}, got {actual}); nothing was changed");
    }
    // tar extracts .tar.gz everywhere and .zip on Windows 10+ (bsdtar).
    let st = std::process::Command::new("tar")
        .arg("-xf")
        .arg(&archive)
        .arg("-C")
        .arg(work.join("x"))
        .status()
        .context("running tar to extract the update")?;
    if !st.success() {
        bail!("could not extract {asset} ({st})");
    }
    let new = find_binary(&work.join("x")).context("the release archive has no forgetrain binary")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))?;
    }
    // The new binary must run and report the expected version before it replaces this one.
    let out = std::process::Command::new(&new).arg("--version").output().context("running the downloaded binary")?;
    let version = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || !version.ends_with(tag.trim_start_matches('v')) {
        bail!("the downloaded binary reports '{version}', expected {tag}; nothing was changed");
    }
    let exe = self_exe()?;
    replace(&exe, &new).with_context(|| {
        format!("replacing {} (no write permission? reinstall with the install script instead)", exe.display())
    })?;
    let _ = std::fs::remove_dir_all(&work);
    Ok(exe)
}

/// Put `new` in place of the running executable `exe`.
fn replace(exe: &Path, new: &Path) -> Result<()> {
    let dir = exe.parent().context("executable has no parent folder")?;
    let staged = dir.join(if cfg!(windows) { ".forgetrain-new.exe" } else { ".forgetrain-new" });
    std::fs::copy(new, &staged)?;
    if cfg!(windows) {
        // A running .exe cannot be overwritten, but it can be renamed out of the way.
        let old = exe.with_extension("old.exe");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(exe, &old)?;
        if let Err(e) = std::fs::rename(&staged, exe) {
            let _ = std::fs::rename(&old, exe);
            return Err(e.into());
        }
    } else {
        // Atomic: running processes keep the old file until they exit.
        std::fs::rename(&staged, exe)?;
    }
    Ok(())
}

/// Path of this executable. After an update replaced the file, Linux reports the running (old)
/// one as "<path> (deleted)"; the path itself now holds the new version.
pub fn self_exe() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    Ok(match exe.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(p) => PathBuf::from(p),
        None => exe,
    })
}

/// Remove what a previous update left behind (Windows keeps the replaced .exe until restart).
pub fn cleanup() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(exe.with_extension("old.exe"));
    }
}

#[cfg(test)]
mod tests {
    use super::newer;

    #[test]
    fn version_order() {
        assert!(newer("v0.3.0", "0.2.0"));
        assert!(newer("v0.10.0", "0.9.9"));
        assert!(newer("1.0.0", "1.0.0-rc.1"));
        assert!(!newer("v0.2.0", "0.2.0"));
        assert!(!newer("v0.1.0", "0.2.0"));
        assert!(!newer("1.0.0-rc.1", "1.0.0"));
    }
}
