//! Adding projects from the dashboard: browse the folders of the user's home, clone or create a
//! repository there, and write its ForgeTrain.toml the way `forgetrain init` does.
//!
//! Every path given here must be inside the home directory of the user running the server.

use crate::config::{self, CONFIG_FILE, Config, GithubImport};
use crate::github;
use crate::gitops;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::ffi::OsString;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

const CLONE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MAX_DIRS: usize = 1000;
/// What `.gitignore` gets, and the ways of writing it that already do the same.
const IGNORE_LINE: &str = ".forgetrain/";
const IGNORE_FORMS: &[&str] = &[".forgetrain", ".forgetrain/", "/.forgetrain", "/.forgetrain/"];

/// A path the dashboard may not use.
#[derive(Debug)]
pub struct OutsideHome(String);

impl std::fmt::Display for OutsideHome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} is not allowed: only folders inside your home directory", self.0)
    }
}

impl std::error::Error for OutsideHome {}

/// Where the repository of a new project comes from.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// A repository already on this computer.
    Folder,
    /// A git URL to clone.
    Clone,
    /// A new, empty repository.
    Init,
}

/// What `init` finds out about a repository.
pub struct Detected {
    pub branch: String,
    /// Empty: the target branch.
    pub base: String,
    pub validation: Vec<String>,
}

pub fn detect(root: &Path) -> Detected {
    let branch = gitops::current_branch(root).unwrap_or_else(|| "main".into());
    // Prefer the remote branch as base when there is one: the local branch is often behind.
    let remote_base = format!("origin/{branch}");
    let base = if gitops::rev(root, &remote_base).is_ok() { remote_base } else { String::new() };
    Detected { base, validation: config::detect_validation(root), branch }
}

/// The ForgeTrain.toml written for a repository without one.
pub fn generate(found: &Detected, land: &str) -> Result<String> {
    let how = [("integration.land".to_string(), Value::from(land))].into_iter().collect();
    let template = Config::render_template(&found.branch, &found.base, &found.validation);
    Ok(Config::edit_settings(&template, &how)?.0)
}

/// A canonical path without the `\\?\` prefix of Windows, which git does not accept.
fn plain(path: PathBuf) -> PathBuf {
    match path.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
        _ => path,
    }
}

fn home() -> Result<PathBuf> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
    let home = if cfg!(windows) {
        var("USERPROFILE").or_else(|| var("HOME"))
    } else {
        var("HOME").or_else(|| var("USERPROFILE"))
    };
    let home = PathBuf::from(home.context("the home directory of the server is unknown (HOME is not set)")?);
    let home = std::fs::canonicalize(&home).with_context(|| format!("no such home directory: {}", home.display()))?;
    Ok(plain(home))
}

/// Resolve `input` (absolute, or starting with `~`), which may not exist yet, following links; fails
/// unless the result is inside the home directory.
pub fn within_home(input: &str) -> Result<PathBuf> {
    let home = home()?;
    let input = input.trim();
    let path = match input.strip_prefix('~') {
        Some("") => home.clone(),
        Some(rest) if rest.starts_with(['/', '\\']) => home.join(&rest[1..]),
        _ => PathBuf::from(input),
    };
    if !path.is_absolute() {
        bail!("give a full path (or one starting with ~/), not '{input}'");
    }
    if path.components().any(|c| c == Component::ParentDir) {
        return Err(OutsideHome(format!("'{input}' (it contains '..')")).into());
    }
    // The part that exists is resolved; the rest is appended to it.
    let mut existing = path.as_path();
    let mut missing: Vec<OsString> = vec![];
    while existing.symlink_metadata().is_err() {
        let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
            break;
        };
        missing.push(name.to_os_string());
        existing = parent;
    }
    let mut resolved =
        plain(std::fs::canonicalize(existing).with_context(|| format!("cannot open {}", existing.display()))?);
    resolved.extend(missing.iter().rev());
    if !resolved.starts_with(&home) {
        return Err(OutsideHome(format!("'{input}'")).into());
    }
    Ok(resolved)
}

/// The folders inside `path` (the home directory when empty), for the path autocomplete. Names only:
/// no files and nothing of their content.
pub fn list_dirs(path: &str) -> Result<Value> {
    let home = home()?;
    let dir = if path.trim().is_empty() { home.clone() } else { within_home(path)? };
    let entries = std::fs::read_dir(&dir).with_context(|| format!("cannot list {}", dir.display()))?;
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().into_string().ok().filter(|n| !n.starts_with('.'))?;
            let kind = e.file_type().ok()?;
            // A link is listed only when it leads to a folder inside the home directory.
            let linked = || std::fs::canonicalize(e.path()).is_ok_and(|t| t.is_dir() && plain(t).starts_with(&home));
            (kind.is_dir() || (kind.is_symlink() && linked())).then_some(name)
        })
        .collect();
    names.sort_by_key(|n| n.to_lowercase());
    let truncated = names.len() > MAX_DIRS;
    names.truncate(MAX_DIRS);
    let dirs: Vec<Value> = names
        .into_iter()
        .map(|name| {
            let path = dir.join(&name);
            json!({ "name": name, "path": path.to_string_lossy(), "git": path.join(".git").exists() })
        })
        .collect();
    Ok(json!({
        "home": home.to_string_lossy(),
        "path": dir.to_string_lossy(),
        "parent": dir.parent().filter(|_| dir != home).map(|p| p.to_string_lossy()),
        "dirs": dirs,
        "truncated": truncated,
    }))
}

/// Make the repository of a new project ready (cloning or creating it) and return its root.
pub fn prepare(source: Source, path: &str, url: Option<&str>) -> Result<PathBuf> {
    if path.trim().is_empty() {
        bail!("give the folder of the project");
    }
    let path = within_home(path)?;
    match source {
        Source::Folder => {}
        Source::Clone => clone(url.unwrap_or_default().trim(), &path)?,
        Source::Init => init_empty(&path)?,
    }
    if !path.is_dir() {
        bail!("no such folder: {}", path.display());
    }
    let root = gitops::toplevel(&path).with_context(|| {
        format!("{} is not a git repository (create an empty repository, or run 'git init' there)", path.display())
    })?;
    // The repository may start above the folder given.
    let root = within_home(&root.to_string_lossy())?;
    if gitops::rev(&root, "HEAD").is_err() {
        bail!("{} has no commits yet; make a first commit", root.display());
    }
    Ok(root)
}

/// A destination for a new repository: missing, or an empty folder.
fn must_be_free(dest: &Path) -> Result<()> {
    let free = match std::fs::read_dir(dest) {
        Ok(mut entries) => entries.next().is_none(),
        Err(_) => !dest.exists(),
    };
    if !free {
        bail!("{} already exists and is not an empty folder", dest.display());
    }
    Ok(())
}

/// What git is asked to clone. A repository on this computer must be inside the home directory too.
fn clone_source(url: &str) -> Result<String> {
    if url.is_empty() {
        bail!("give the git URL to clone");
    }
    // "helper::address" runs a remote helper, which may be any command.
    if url.starts_with('-') || url.contains("::") && !url.contains("://") || url.chars().any(char::is_control) {
        bail!("not a git URL: {url}");
    }
    let local = match url.split_once("://") {
        Some(("file", path)) => {
            if path.contains('%') {
                bail!("give the plain path of the repository instead of an encoded file:// URL");
            }
            path
        }
        Some(("https" | "http" | "ssh" | "git", _)) => return Ok(url.to_string()),
        Some((scheme, _)) => bail!("unsupported URL scheme '{scheme}' (use https, ssh, git or a path)"),
        // "host:path" is SSH; a single letter is a Windows drive.
        None => match url.split_once(':') {
            Some((host, _)) if host.len() > 1 && !host.contains(['/', '\\']) => return Ok(url.to_string()),
            _ => url,
        },
    };
    Ok(within_home(local)?.to_string_lossy().into_owned())
}

fn clone(url: &str, dest: &Path) -> Result<()> {
    let source = clone_source(url)?;
    must_be_free(dest)?;
    let existed = dest.exists();
    let parent = dest.parent().context("the destination needs a parent folder")?;
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let args: Vec<OsString> =
        ["clone".into(), "--quiet".into(), "--".into(), source.into(), dest.as_os_str().to_os_string()].into();
    let mut env = github::clone_env(url);
    env.push(("GIT_TERMINAL_PROMPT".into(), "0".into()));
    env.push(("GIT_ALLOW_PROTOCOL".into(), "file:git:http:https:ssh".into()));
    let result = crate::procs::capture(Path::new("git"), &args, parent, &env, "", CLONE_TIMEOUT).and_then(|out| {
        if out.code != Some(0) {
            bail!("git clone failed: {}", out.stderr.trim());
        }
        Ok(())
    });
    // git removes what it created when it fails, but not when it is killed. Only a folder that did
    // not exist before is removed.
    if result.is_err() && !existed && dest.exists() {
        let _ = std::fs::remove_dir_all(dest);
    }
    result.map_err(|e| github::push_error(url, e))
}

fn init_empty(dest: &Path) -> Result<()> {
    must_be_free(dest)?;
    std::fs::create_dir_all(dest).with_context(|| format!("creating {}", dest.display()))?;
    gitops::git(dest, &["init", "--quiet"])?;
    gitops::git_with_identity(dest, &["commit", "--allow-empty", "--no-verify", "-q", "-m", "Initial commit"])?;
    Ok(())
}

/// A file of the repository that is about to be read or written. A repository is not trusted: a link
/// in it may not lead outside it.
fn repo_file(root: &Path, name: &str) -> Result<PathBuf> {
    let path = root.join(name);
    if path.symlink_metadata().is_ok_and(|m| m.is_symlink()) {
        let root = std::fs::canonicalize(root)?;
        if !std::fs::canonicalize(&path).is_ok_and(|t| t.starts_with(root)) {
            bail!("{name} is a link leading outside the repository (or nowhere)");
        }
    }
    Ok(path)
}

/// The configuration a project would start with.
pub struct Proposal {
    pub text: String,
    pub config: Config,
    /// The repository already has this ForgeTrain.toml.
    pub existing: bool,
}

pub fn proposal(root: &Path) -> Result<Proposal> {
    let path = repo_file(root, CONFIG_FILE)?;
    let existing = path.exists();
    let text = if existing {
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?
    } else {
        generate(&detect(root), "manual")?
    };
    let (text, config) = Config::edit_settings(&text, &Map::new()).with_context(|| format!("in {}", path.display()))?;
    Ok(Proposal { text, config, existing })
}

pub fn is_ignored(root: &Path) -> bool {
    repo_file(root, ".gitignore")
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .is_some_and(|text| text.lines().any(|l| IGNORE_FORMS.contains(&l.trim())))
}

fn add_to_gitignore(path: &Path) -> Result<()> {
    let current = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let end = if current.windows(2).any(|w| w == b"\r\n") { "\r\n" } else { "\n" };
    let before = if current.is_empty() || current.ends_with(b"\n") { "" } else { end };
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| f.write_all(format!("{before}{IGNORE_LINE}{end}").as_bytes()))
        .with_context(|| format!("writing {}", path.display()))
}

/// Save the configuration of a new project: the proposed one with `settings` changed and, optionally,
/// the GitHub issues connector. Nothing is written unless all of it is valid.
pub fn configure(
    root: &Path,
    settings: &Map<String, Value>,
    github: Option<&GithubImport>,
    gitignore: bool,
) -> Result<()> {
    let start = proposal(root)?;
    let (mut text, mut cfg) = (start.text.clone(), start.config);
    if !settings.is_empty() {
        (text, cfg) = Config::edit_settings(&text, settings)?;
    }
    if let Some(new) = github {
        (text, cfg) = Config::edit_github_import(&text, new)?;
    }
    let base = cfg.project.base_ref();
    if cfg.project.fetch {
        // A failure shows below: the ref is then not known here.
        let _ = gitops::fetch_ref(root, base);
    }
    if gitops::rev(root, base).is_err() {
        bail!("not saved: '{base}' is not a branch or ref of this repository");
    }
    let ignore = if gitignore && !is_ignored(root) { Some(repo_file(root, ".gitignore")?) } else { None };
    let path = repo_file(root, CONFIG_FILE)?;
    // Where ForgeTrain keeps the state of the project.
    repo_file(root, ".forgetrain")?;
    if !start.existing {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .and_then(|mut f| f.write_all(text.as_bytes()))
            .with_context(|| format!("writing {}", path.display()))?;
    } else if text != start.text {
        crate::server::replace_file(&path, &text)?;
    }
    if let Some(file) = ignore {
        add_to_gitignore(&file)?;
    }
    gitops::ensure_excluded(root, "/.forgetrain/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clone_sources_are_checked() {
        for url in ["https://github.com/o/r.git", "ssh://git@host/r", "git@github.com:o/r.git", "host:repo"] {
            assert_eq!(clone_source(url).unwrap(), url);
        }
        for url in ["", "-oProxyCommand=x", "ext::sh -c x", "ftp://host/r", "file:///a%2e%2e/r", "relative/path"] {
            assert!(clone_source(url).is_err(), "{url}");
        }
    }

    #[test]
    fn paths_stay_inside_the_home_directory() {
        let home = home().unwrap();
        assert_eq!(within_home("~").unwrap(), home);
        assert_eq!(within_home("~/no-such/folder").unwrap(), home.join("no-such").join("folder"));
        let outside = home.parent().unwrap().to_string_lossy().into_owned();
        for path in [outside.as_str(), "~/../other", "~/x/../../.."] {
            let error = within_home(path).unwrap_err();
            assert!(error.downcast_ref::<OutsideHome>().is_some(), "{path}: {error:#}");
        }
        assert!(within_home("relative").is_err());
    }
}
