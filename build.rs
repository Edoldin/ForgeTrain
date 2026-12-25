//! `FORGETRAIN_VERSION`: the version, followed by the commit (`0.3.0+5346cd9`) unless it is a release.

use std::path::Path;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok().filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The commit this is built from, if it is in this repository's checkout and not a release.
fn commit(version: &str) -> Option<String> {
    let top = git(&["rev-parse", "--show-toplevel"])?;
    // Sources unpacked inside another repository are not that repository's commit.
    if std::fs::canonicalize(top).ok()? != std::fs::canonicalize(".").ok()? {
        return None;
    }
    // Written by every commit and checkout; HEAD itself only names the branch.
    for file in ["HEAD", "logs/HEAD"] {
        if let Some(path) = git(&["rev-parse", "--git-path", file]).filter(|p| Path::new(p).exists()) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    let tag = format!("v{version}");
    let released = std::env::var("GITHUB_REF").is_ok_and(|r| r == format!("refs/tags/{tag}"))
        || git(&["tag", "--points-at", "HEAD"])?.lines().any(|t| t == tag);
    if released { None } else { git(&["rev-parse", "--short=7", "HEAD"]) }
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=GITHUB_REF");
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let full = match commit(&version) {
        Some(commit) => format!("{version}+{commit}"),
        None => version,
    };
    println!("cargo:rustc-env=FORGETRAIN_VERSION={full}");
}
