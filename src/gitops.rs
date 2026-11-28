use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn base_cmd(cwd: &Path) -> Command {
    let mut c = Command::new("git");
    c.current_dir(cwd).stdin(Stdio::null()).env("GIT_TERMINAL_PROMPT", "0");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    c
}

fn output(cwd: &Path, args: &[&str]) -> Result<Output> {
    base_cmd(cwd).args(args).output().with_context(|| format!("running git {} (is git installed?)", args.join(" ")))
}

/// Run git and return trimmed stdout, failing with stderr on non-zero exit.
pub fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    let out = output(cwd, args)?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}{}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim(),
            String::from_utf8_lossy(&out.stdout).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub fn git_ok(cwd: &Path, args: &[&str]) -> bool {
    output(cwd, args).map(|o| o.status.success()).unwrap_or(false)
}

/// Repository top-level directory containing `start`.
pub fn toplevel(start: &Path) -> Result<PathBuf> {
    let p = git(start, &["rev-parse", "--show-toplevel"])
        .with_context(|| format!("{} is not inside a git repository", start.display()))?;
    Ok(PathBuf::from(p))
}

pub fn current_branch(root: &Path) -> Option<String> {
    git(root, &["symbolic-ref", "--quiet", "--short", "HEAD"]).ok().filter(|s| !s.is_empty())
}

pub fn rev(cwd: &Path, rev: &str) -> Result<String> {
    git(cwd, &["rev-parse", "--verify", &format!("{rev}^{{commit}}")])
}

pub fn branch_exists(root: &Path, branch: &str) -> bool {
    git_ok(root, &["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")])
}

pub fn is_dirty(cwd: &Path) -> Result<bool> {
    Ok(!git(cwd, &["status", "--porcelain"])?.is_empty())
}

pub fn commits_ahead(cwd: &Path, base: &str, head: &str) -> Result<u64> {
    Ok(git(cwd, &["rev-list", "--count", &format!("{base}..{head}")])?.parse().unwrap_or(0))
}

/// Identity flags so ForgeTrain-made commits work even without a global git identity.
pub fn identity_args(cwd: &Path) -> Vec<String> {
    let mut v = vec![];
    if git(cwd, &["config", "user.name"]).map(|s| s.is_empty()).unwrap_or(true) {
        v.extend(["-c".to_string(), "user.name=ForgeTrain".to_string()]);
    }
    if git(cwd, &["config", "user.email"]).map(|s| s.is_empty()).unwrap_or(true) {
        v.extend(["-c".to_string(), "user.email=forgetrain@localhost".to_string()]);
    }
    v
}

pub fn git_with_identity(cwd: &Path, args: &[&str]) -> Result<String> {
    let id = identity_args(cwd);
    let mut all: Vec<&str> = id.iter().map(String::as_str).collect();
    all.extend_from_slice(args);
    git(cwd, &all)
}

pub fn commit_all(cwd: &Path, message: &str) -> Result<()> {
    git(cwd, &["add", "-A"])?;
    git_with_identity(cwd, &["commit", "--no-verify", "-q", "-m", message])?;
    Ok(())
}

/// Path string git accepts on every platform.
pub fn path_arg(p: &Path) -> String {
    p.to_string_lossy().replace('\\', "/")
}

pub fn is_worktree(path: &Path) -> bool {
    path.join(".git").exists() && git_ok(path, &["rev-parse", "--is-inside-work-tree"])
}

pub fn add_worktree(root: &Path, path: &Path, branch: &str, start: &str) -> Result<()> {
    let _ = git(root, &["worktree", "prune"]);
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    let p = path_arg(path);
    if branch_exists(root, branch) {
        git(root, &["worktree", "add", "--force", &p, branch])?;
    } else {
        git(root, &["worktree", "add", "-b", branch, &p, start])?;
    }
    Ok(())
}

pub fn remove_worktree(root: &Path, path: &Path) -> Result<()> {
    if path.exists() {
        let r = git(root, &["worktree", "remove", "--force", &path_arg(path)]);
        if r.is_err() && path.exists() {
            std::fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))?;
        }
    }
    let _ = git(root, &["worktree", "prune"]);
    Ok(())
}

pub fn delete_branch(root: &Path, branch: &str) -> Result<()> {
    if branch_exists(root, branch) {
        git(root, &["branch", "-D", branch])?;
    }
    Ok(())
}

/// Ensure `pattern` is listed in the repository-local exclude file (not committed).
pub fn ensure_excluded(root: &Path, pattern: &str) -> Result<()> {
    let common = git(root, &["rev-parse", "--git-common-dir"])?;
    let mut info = PathBuf::from(common);
    if info.is_relative() {
        info = root.join(info);
    }
    let info = info.join("info");
    std::fs::create_dir_all(&info)?;
    let file = info.join("exclude");
    let current = std::fs::read_to_string(&file).unwrap_or_default();
    if !current.lines().any(|l| l.trim() == pattern) {
        let mut text = current;
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(pattern);
        text.push('\n');
        std::fs::write(&file, text)?;
    }
    Ok(())
}
