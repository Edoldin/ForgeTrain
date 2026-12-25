use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{OnceLock, RwLock};

/// Directories of worktrees whose content may be hostile, see [`harden`].
static HARDENED: RwLock<Vec<PathBuf>> = RwLock::new(Vec::new());

/// From now on, git run in the worktrees under `dir` executes neither hooks nor other programs that a
/// relative path or a repository inside could provide.
pub fn harden(dir: &Path) {
    let mut dirs = HARDENED.write().unwrap();
    if !dirs.iter().any(|d| d == dir) {
        dirs.push(dir.to_path_buf());
    }
}

fn hardened(path: &Path) -> bool {
    HARDENED.read().unwrap().iter().any(|d| path.starts_with(d))
}

const NO_PROGRAMS: [&str; 6] =
    ["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false", "-c", "submodule.recurse=false"];

/// `args` with the options that keep a command which compares files from running anything for it.
fn harden_args<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let mut out = args.to_vec();
    let mut at = 0;
    while let Some(a) = args.get(at).filter(|a| a.starts_with('-')) {
        at += if *a == "-c" { 2 } else { 1 };
    }
    let extra: &[&str] = match args.get(at) {
        Some(&"diff") => &["--no-ext-diff", "--no-textconv", "--ignore-submodules=dirty"],
        Some(&"show" | &"log") => &["--no-ext-diff", "--no-textconv"],
        Some(&"status") => &["--ignore-submodules=dirty"],
        _ => &[],
    };
    out.splice((at + 1).min(args.len())..(at + 1).min(args.len()), extra.iter().copied());
    out
}

fn base_cmd(cwd: &Path) -> Command {
    let mut c = Command::new("git");
    if hardened(cwd) {
        c.args(NO_PROGRAMS);
        // While a sandboxed run on macOS has its own git directory there, nobody else may use it.
        if std::fs::read_to_string(cwd.join(".git")).is_ok_and(|t| t.contains("/sandbox/runs/")) {
            c.env("GIT_DIR", "/nonexistent");
        }
    }
    c.current_dir(cwd).stdin(Stdio::null()).env("GIT_TERMINAL_PROMPT", "0");
    c.envs(crate::github::git_env());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    c
}

fn output(cwd: &Path, args: &[&str]) -> Result<Output> {
    let args = &if hardened(cwd) { harden_args(args) } else { args.to_vec() }[..];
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

/// At most `max` bytes of what a read-only git command prints, and whether there was more. It takes no
/// lock an agent working in `cwd` could stumble over. `index`: another index file to use; `input`:
/// what the command reads.
pub fn read(cwd: &Path, args: &[&str], index: Option<&Path>, input: &[u8], max: usize) -> Result<(Vec<u8>, bool)> {
    let args = &if hardened(cwd) { harden_args(args) } else { args.to_vec() }[..];
    let mut c = base_cmd(cwd);
    c.args(args).env("GIT_OPTIONAL_LOCKS", "0").stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(index) = index {
        c.env("GIT_INDEX_FILE", index);
    }
    if !input.is_empty() {
        c.stdin(Stdio::piped());
    }
    let mut child = c.spawn().with_context(|| format!("running git {} (is git installed?)", args.join(" ")))?;
    let (stdin, stderr) = (child.stdin.take(), child.stderr.take());
    let mut out = vec![];
    // Each pipe on its own: a full one would stop git while another is waited for.
    let error = std::thread::scope(|s| {
        s.spawn(move || stdin.map(|mut p| p.write_all(input)));
        let error = s.spawn(move || {
            let mut text = vec![];
            let _ = stderr.map(|mut p| p.read_to_end(&mut text));
            text
        });
        let read = child.stdout.take().map_or(Ok(0), |p| p.take(max as u64 + 1).read_to_end(&mut out));
        if out.len() > max || read.is_err() {
            let _ = child.kill();
        }
        read.map(|_| error.join().unwrap_or_default())
    })?;
    let status = child.wait()?;
    let more = out.len() > max;
    if !more && !status.success() {
        bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&error).trim());
    }
    out.truncate(max);
    Ok((out, more))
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

/// Paths changed between commits `from` and `to`; a rename counts as both of its paths.
pub fn changed_files(cwd: &Path, from: &str, to: &str) -> Result<Vec<String>> {
    let range = format!("{from}..{to}");
    let out = git(cwd, &["diff", "--name-only", "--no-renames", "-z", &range, "--"])?;
    Ok(out.split('\0').filter(|p| !p.is_empty()).map(str::to_string).collect())
}

/// Whether `a` and `b` both changed `path` since their merge base by adding lines only.
pub fn both_only_add(cwd: &Path, a: &str, b: &str, path: &str) -> Result<bool> {
    let base = git(cwd, &["merge-base", a, b])?;
    for side in [a, b] {
        let args =
            ["--literal-pathspecs", "diff", "--numstat", "--no-renames", "--no-ext-diff", &base, side, "--", path];
        let stat = git(cwd, &args)?;
        let mut fields = stat.split('\t');
        // Binary files report "-" for both counts.
        let added = fields.next().and_then(|n| n.parse::<u64>().ok());
        if added.is_none_or(|n| n == 0) || fields.next() != Some("0") {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The paths among `paths` whose `merge` attribute is `union`, with extra git `options`.
pub fn union_merged(cwd: &Path, options: &[String], paths: &[&str]) -> Result<HashSet<String>> {
    let mut args: Vec<&str> = options.iter().map(String::as_str).collect();
    args.extend(["check-attr", "-z", "merge", "--"]);
    args.extend_from_slice(paths);
    let out = git(cwd, &args)?;
    // Output: path, attribute and value, each followed by NUL.
    let fields: Vec<&str> = out.split('\0').collect();
    Ok(fields.chunks_exact(3).filter(|c| c[2] == "union").map(|c| c[0].to_string()).collect())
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

/// "zdiff3" needs git 2.35; older versions refuse to merge with a style they do not know.
fn conflict_style(cwd: &Path) -> &'static str {
    static STYLE: OnceLock<&str> = OnceLock::new();
    STYLE.get_or_init(|| {
        let version = git(cwd, &["version"]).unwrap_or_default();
        let mut parts = version.split_whitespace().nth(2).unwrap_or_default().split('.');
        let mut next = || parts.next().and_then(|n| n.parse::<u32>().ok()).unwrap_or(0);
        if (next(), next()) >= (2, 35) { "zdiff3" } else { "diff3" }
    })
}

/// Options for the git commands that merge in a train workspace: conflict resolutions recorded by
/// `rerere` (in the shared git directory) are reused, and `attributes` is an extra attributes file.
/// They are passed on the command line, so the repository's configuration is never changed.
pub fn merge_options(cwd: &Path, attributes: Option<&Path>) -> Vec<String> {
    let mut settings = vec![
        "rerere.enabled=true".to_string(),
        "rerere.autoUpdate=true".to_string(),
        format!("merge.conflictStyle={}", conflict_style(cwd)),
    ];
    if let Some(file) = attributes {
        settings.push(format!("core.attributesFile={}", path_arg(file)));
    }
    settings.into_iter().flat_map(|s| ["-c".to_string(), s]).collect()
}

/// Options for the merge of a conflict repair. `rerere` is off, so that a resolution is not recorded
/// (and reused by later trains) before it passed any check.
pub fn repair_options(cwd: &Path, attributes: Option<&Path>) -> Vec<String> {
    let mut options = merge_options(cwd, attributes);
    for o in &mut options {
        if o.starts_with("rerere.") {
            *o = o.replace("=true", "=false");
        }
    }
    options
}

/// The user's own global attributes file, which `core.attributesFile` in [`merge_options`] replaces.
pub fn global_attributes(cwd: &Path) -> String {
    let configured = git(cwd, &["config", "--path", "core.attributesFile"]).ok().filter(|s| !s.is_empty());
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let file = configured.map(|f| cwd.join(f)).or_else(|| {
        var("XDG_CONFIG_HOME")
            .or_else(|| var("HOME").or_else(|| var("USERPROFILE")).map(|h| h.join(".config")))
            .map(|d| d.join("git").join("attributes"))
    });
    file.and_then(|f| std::fs::read_to_string(f).ok()).unwrap_or_default()
}

/// Why a branch could not be merged.
#[derive(Debug)]
pub struct Conflict {
    /// Paths left with conflicts.
    pub files: Vec<String>,
    pub error: String,
}

impl From<anyhow::Error> for Conflict {
    fn from(e: anyhow::Error) -> Self {
        Conflict { files: vec![], error: format!("{e:#}") }
    }
}

fn merge_step(cwd: &Path, options: &[String], args: &[&str]) -> Result<Output> {
    base_cmd(cwd)
        .env("LC_ALL", "C") // rerere's messages are matched by `reused_resolution`
        .env("GIT_EDITOR", ":")
        .args(identity_args(cwd))
        .args(options)
        .args(args)
        .output()
        .with_context(|| format!("running git {} (is git installed?)", args.join(" ")))
}

/// True when a git command stopped on conflicts that `rerere` then resolved completely.
fn reused_resolution(cwd: &Path, out: &Output) -> bool {
    String::from_utf8_lossy(&out.stderr).contains("using previous resolution") && unmerged(cwd).is_empty()
}

fn unmerged(cwd: &Path) -> Vec<String> {
    git(cwd, &["-c", "core.quotepath=false", "diff", "--name-only", "--diff-filter=U"])
        .map(|s| s.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

fn failure(command: &str, out: &Output) -> String {
    format!(
        "git {command} failed: {}{}",
        String::from_utf8_lossy(&out.stderr).trim(),
        String::from_utf8_lossy(&out.stdout).trim()
    )
}

/// Merge `rev` into HEAD with a merge commit. A failed merge leaves HEAD and the index as they were.
pub fn merge(cwd: &Path, options: &[String], rev: &str, message: &str) -> std::result::Result<(), Conflict> {
    let out = merge_step(cwd, options, &["merge", "--no-ff", "--no-edit", "-q", "-m", message, rev])?;
    if out.status.success() {
        return Ok(());
    }
    if reused_resolution(cwd, &out)
        && git_ok(cwd, &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"])
        && merge_step(cwd, options, &["commit", "-q", "-m", message])?.status.success()
    {
        return Ok(());
    }
    let conflict = Conflict { files: unmerged(cwd), error: failure("merge", &out) };
    let _ = git(cwd, &["merge", "--abort"]);
    Err(conflict)
}

/// Merge `rev` into HEAD with a merge commit, leaving a conflicted merge in progress. Returns the
/// conflicted paths (none if the merge was committed).
pub fn merge_leaving_conflicts(cwd: &Path, options: &[String], rev: &str, message: &str) -> Result<Vec<String>> {
    let out = merge_step(cwd, options, &["merge", "--no-ff", "--no-edit", "-q", "-m", message, rev])?;
    if out.status.success() {
        return Ok(vec![]);
    }
    let files = unmerged(cwd);
    if files.is_empty() {
        bail!(failure("merge", &out));
    }
    Ok(files)
}

pub fn merging(cwd: &Path) -> bool {
    git_ok(cwd, &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"])
}

fn marker_lines(content: &[u8]) -> usize {
    let marker = |l: &&[u8]| {
        [&b"<<<<<<<"[..], b"|||||||", b">>>>>>>"]
            .iter()
            .any(|m| l.strip_prefix(*m).is_some_and(|rest| rest.first().is_none_or(u8::is_ascii_whitespace)))
    };
    content.split(|&b| b == b'\n').filter(marker).count()
}

/// Whether the worktree copy of `file` has more conflict marker lines than any of `revs` has.
pub fn has_conflict_markers(cwd: &Path, file: &str, revs: &[&str]) -> bool {
    let found = std::fs::read(cwd.join(file)).map(|c| marker_lines(&c)).unwrap_or(0);
    let own = |rev: &&str| {
        output(cwd, &["show", &format!("{rev}:{file}")])
            .ok()
            .filter(|o| o.status.success())
            .map_or(0, |o| marker_lines(&o.stdout))
    };
    found > revs.iter().map(own).max().unwrap_or(0)
}

/// [`merge`], and when that conflicts, rebase a temporary copy of `branch` onto HEAD and merge the
/// result. Conflicts reported are those of the plain merge.
pub fn merge_branch(cwd: &Path, options: &[String], branch: &str, message: &str) -> std::result::Result<(), Conflict> {
    let Err(conflict) = merge(cwd, options, branch, message) else { return Ok(()) };
    merge_rebased(cwd, options, branch, message)
        .map_err(|e| Conflict { error: format!("{}; after rebasing: {e:#}", conflict.error), files: conflict.files })
}

/// The merge commit keeps the original branch (not the rebased copy) as its second parent, so the
/// task is still recognised as landed through ancestry. `branch` itself is not moved.
fn merge_rebased(cwd: &Path, options: &[String], branch: &str, message: &str) -> Result<()> {
    let onto = rev(cwd, "HEAD")?;
    let tip = rev(cwd, branch)?;
    let attached = current_branch(cwd);
    git(cwd, &["checkout", "-q", "-f", "--detach", &tip])?;
    let rebased = rebase(cwd, options, &onto, &onto, &tip);
    match &attached {
        Some(b) => git(cwd, &["checkout", "-q", "-f", b])?,
        None => git(cwd, &["checkout", "-q", "-f", "--detach", &onto])?,
    };
    let tree = rebased?;
    let commit = git_with_identity(cwd, &["commit-tree", &tree, "-p", &onto, "-p", &tip, "-m", message])?;
    git(cwd, &["reset", "--hard", "-q", &commit])?;
    Ok(())
}

/// Rebase the commits of the detached HEAD (at `tip`) that are not in `upstream` onto `onto`; returns
/// the resulting tree. A failed rebase is aborted.
pub fn rebase(cwd: &Path, options: &[String], onto: &str, upstream: &str, tip: &str) -> Result<String> {
    let mut stops = commits_ahead(cwd, upstream, tip)?;
    let mut out = merge_step(
        cwd,
        options,
        &[
            // Never move branches that point into the rebased range, such as the task's own.
            "-c",
            "rebase.updateRefs=false",
            "-c",
            "rebase.autoStash=false",
            "rebase",
            "--merge",
            "--no-verify",
            // A change picked upstream and reverted later must not be dropped silently.
            "--reapply-cherry-picks",
            "--empty=drop",
            "-q",
            "--onto",
            onto,
            upstream,
        ],
    )?;
    while !out.status.success() && stops > 0 && reused_resolution(cwd, &out) {
        stops -= 1;
        out = merge_step(cwd, options, &["rebase", "--continue"])?;
    }
    if !out.status.success() {
        let mut error = failure("rebase", &out);
        let files = unmerged(cwd);
        if !files.is_empty() {
            error = format!("conflicts in: {}; {error}", files.join(", "));
        }
        let _ = git(cwd, &["rebase", "--abort"]);
        bail!(error);
    }
    tree(cwd, "HEAD")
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
    let mut args = if hardened(path) { NO_PROGRAMS.to_vec() } else { vec![] };
    if branch_exists(root, branch) {
        args.extend(["worktree", "add", "--force", &p, branch]);
    } else {
        args.extend(["worktree", "add", "-b", branch, &p, start]);
    }
    git(root, &args)?;
    Ok(())
}

/// Worktree at `start` without a branch (scratch space, e.g. for parallel isolation).
pub fn add_detached_worktree(root: &Path, path: &Path, start: &str) -> Result<()> {
    if path.exists() {
        remove_worktree(root, path)?;
    }
    let _ = git(root, &["worktree", "prune"]);
    let p = path_arg(path);
    let mut args = if hardened(path) { NO_PROGRAMS.to_vec() } else { vec![] };
    args.extend(["worktree", "add", "--detach", "--force", &p, start]);
    git(root, &args)?;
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

/// True when any worktree (including the main checkout) has `branch` checked out, or that cannot be told.
pub fn is_checked_out(root: &Path, branch: &str) -> bool {
    let line = format!("branch refs/heads/{branch}");
    git(root, &["worktree", "list", "--porcelain"]).map(|out| out.lines().any(|l| l == line)).unwrap_or(true)
}

/// Path of the worktree (including the main checkout) that has `branch` checked out.
pub fn worktree_of(root: &Path, branch: &str) -> Result<Option<PathBuf>> {
    let wanted = format!("branch refs/heads/{branch}");
    let list = git(root, &["worktree", "list", "--porcelain"])?;
    let mut path = None;
    for line in list.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            path = Some(PathBuf::from(p));
        } else if line == wanted {
            return Ok(path);
        }
    }
    Ok(None)
}

/// Fast-forward the target branch `base` from `old` to `new`, never forcing: with a push when it is
/// a remote-tracking ref, otherwise by moving the local branch (and the worktree that has it).
pub fn fast_forward(root: &Path, base: &str, old: &str, new: &str) -> Result<()> {
    if let Some((remote, branch)) = remote_of(root, base) {
        git(root, &["push", "--quiet", &remote, &format!("{new}:refs/heads/{branch}")]).map_err(|e| {
            let url = git(root, &["remote", "get-url", "--push", &remote]).unwrap_or_default();
            crate::github::push_error(&url, e)
        })?;
        return Ok(());
    }
    let branch = base.strip_prefix("refs/heads/").unwrap_or(base);
    if !branch_exists(root, branch) {
        bail!("base '{base}' is neither a local branch nor a remote-tracking ref; it cannot be fast-forwarded");
    }
    if !is_ancestor(root, old, new) {
        bail!("{new} is not a fast-forward of {branch}");
    }
    match worktree_of(root, branch)? {
        // Git refuses to overwrite uncommitted changes of that checkout.
        Some(checkout) => git(&checkout, &["merge", "--ff-only", "--quiet", new])?,
        None => git(root, &["update-ref", &format!("refs/heads/{branch}"), new, old])?,
    };
    Ok(())
}

/// Delete `branch` on `remote`. Ok(false) if the remote does not have it.
pub fn delete_remote_branch(root: &Path, remote: &str, branch: &str) -> Result<bool> {
    let full = format!("refs/heads/{branch}");
    let out = base_cmd(root)
        .env("LC_ALL", "C") // the error message is matched below
        .args(["push", "--quiet", remote, "--delete", &full])
        .output()
        .context("running git push --delete (is git installed?)")?;
    if out.status.success() {
        return Ok(true);
    }
    let err = String::from_utf8_lossy(&out.stderr);
    if err.contains("remote ref does not exist") {
        return Ok(false);
    }
    bail!("git push {remote} --delete {branch} failed: {}", err.trim())
}

/// Delete `branch` on `remote`, unless it no longer points at `expected`.
pub fn delete_remote_branch_at(root: &Path, remote: &str, branch: &str, expected: &str) -> Result<()> {
    let full = format!("refs/heads/{branch}");
    let lease = format!("--force-with-lease={full}:{expected}");
    git(root, &["push", "--quiet", &lease, remote, &format!(":{full}")])?;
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

pub fn is_ancestor(cwd: &Path, ancestor: &str, descendant: &str) -> bool {
    git_ok(cwd, &["merge-base", "--is-ancestor", ancestor, descendant])
}

/// [`is_ancestor`], but true as well when git cannot tell.
pub fn may_contain(cwd: &Path, rev: &str, ancestor: &str) -> bool {
    output(cwd, &["merge-base", "--is-ancestor", ancestor, rev]).map_or(true, |o| o.status.code() != Some(1))
}

/// The tree of everything in the worktree, staging it all: what committing it now would record.
pub fn snapshot(ws: &Path) -> Result<String> {
    git(ws, &["add", "-A"])?;
    git(ws, &["write-tree"])
}

/// Write a pack to `file` with the objects of `commit` and its history that `have` lacks. Commits of
/// `have` this repository does not know are ignored.
pub fn pack(cwd: &Path, commit: &str, have: &[&String], file: &Path) -> Result<()> {
    let mut wanted = format!("{commit}\n");
    for h in have.iter().filter(|h| git_ok(cwd, &["cat-file", "-e", &format!("{h}^{{commit}}")])) {
        wanted.push_str(&format!("^{h}\n"));
    }
    let mut child = base_cmd(cwd)
        .args(["pack-objects", "--revs", "--stdout", "--thin", "--delta-base-offset", "-q"])
        .stdin(Stdio::piped())
        .stdout(std::fs::File::create(file)?)
        .stderr(Stdio::piped())
        .spawn()
        .context("running git pack-objects")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(wanted.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("git pack-objects failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Add the objects of a pack made by [`pack`].
pub fn unpack(repo: &Path, file: &Path) -> Result<()> {
    let out =
        base_cmd(repo).args(["index-pack", "--stdin", "--fix-thin"]).stdin(std::fs::File::open(file)?).output()?;
    if !out.status.success() {
        bail!("git index-pack failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

pub fn tree(cwd: &Path, rev: &str) -> Result<String> {
    git(cwd, &["rev-parse", &format!("{rev}^{{tree}}")])
}

/// Result tree of merging `a` and `b` without touching any worktree; None if it conflicts
/// (or git is older than 2.38).
pub fn merge_tree(cwd: &Path, a: &str, b: &str) -> Option<String> {
    merge_tree_with(cwd, &[], a, b)
}

/// [`merge_tree`] with extra git options (see [`merge_options`]).
pub fn merge_tree_with(cwd: &Path, options: &[String], a: &str, b: &str) -> Option<String> {
    let mut args: Vec<&str> = options.iter().map(String::as_str).collect();
    args.extend(["merge-tree", "--write-tree", a, b]);
    let out = output(cwd, &args).ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).lines().next().map(|l| l.trim().to_string())
}

/// True when everything `head` changes is already contained in `base`: either `head` is an
/// ancestor of `base` (merge, fast-forward) or merging it would not change `base`'s tree
/// (squash merge, rebase, cherry-pick, or the same fix made independently).
pub fn already_contains(cwd: &Path, base: &str, head: &str) -> bool {
    if is_ancestor(cwd, head, base) {
        return true;
    }
    match (merge_tree(cwd, base, head), tree(cwd, base)) {
        (Some(merged), Ok(base_tree)) => merged == base_tree,
        _ => false,
    }
}

/// `(remote, branch)` when `r` names a remote-tracking ref such as `origin/main`.
pub fn remote_of(root: &Path, r: &str) -> Option<(String, String)> {
    let remotes = git(root, &["remote"]).ok()?;
    let r = r.strip_prefix("refs/remotes/").unwrap_or(r);
    remotes.lines().map(str::trim).filter(|x| !x.is_empty()).find_map(|remote| {
        r.strip_prefix(&format!("{remote}/")).filter(|b| !b.is_empty()).map(|b| (remote.to_string(), b.to_string()))
    })
}

/// Fetch the remote branch behind a remote-tracking ref. Ok(false) if `r` is not remote-tracking.
pub fn fetch_ref(root: &Path, r: &str) -> Result<bool> {
    let Some((remote, branch)) = remote_of(root, r) else { return Ok(false) };
    let spec = format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}");
    git(root, &["fetch", "--quiet", "--no-tags", &remote, &spec])?;
    Ok(true)
}

/// (ahead, behind) of `a` relative to `b`.
pub fn ahead_behind(cwd: &Path, a: &str, b: &str) -> Option<(u64, u64)> {
    let out = git(cwd, &["rev-list", "--left-right", "--count", &format!("{a}...{b}")]).ok()?;
    let mut it = out.split_whitespace().map(|n| n.parse().unwrap_or(0));
    Some((it.next()?, it.next()?))
}

pub fn upstream_of(cwd: &Path, branch: &str) -> Option<String> {
    git(cwd, &["rev-parse", "--abbrev-ref", &format!("{branch}@{{upstream}}")]).ok().filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_in_a_hardened_worktree_runs_no_hooks() {
        assert_eq!(
            harden_args(&["-c", "a=b", "diff", "--quiet"]),
            ["-c", "a=b", "diff", "--no-ext-diff", "--no-textconv", "--ignore-submodules=dirty", "--quiet"]
        );
        assert_eq!(harden_args(&["add", "-A"]), ["add", "-A"]);
        let dir = tempfile::tempdir().unwrap();
        let (root, work) = (dir.path().join("r"), dir.path().join("work"));
        std::fs::create_dir_all(root.join("hooks")).unwrap();
        git(&root, &["init", "-q", "-b", "main"]).unwrap();
        for hook in ["post-commit", "post-checkout"] {
            let file = root.join("hooks").join(hook);
            std::fs::write(&file, format!("#!/bin/sh\ntouch '{}'\n", path_arg(&dir.path().join("ran")))).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        commit_all(&root, "hooks").unwrap();
        // Relative: the hooks of each worktree are its own files.
        git(&root, &["config", "core.hooksPath", "hooks"]).unwrap();
        harden(&work);
        add_worktree(&root, &work.join("t"), "t", "main").unwrap();
        std::fs::write(work.join("t/x"), "x").unwrap();
        commit_all(&work.join("t"), "x").unwrap();
        assert!(!dir.path().join("ran").exists());
        assert!(may_contain(&root, "t", "main") && !may_contain(&root, "main", "t"));
        assert!(may_contain(&root, "main", "0123456789012345678901234567890123456789"));
    }

    #[test]
    fn rebasing_resolves_what_a_plain_merge_cannot() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let write = |text: &str, message: &str| {
            std::fs::write(d.join("f.txt"), text).unwrap();
            commit_all(d, message).unwrap();
        };
        git(d, &["init", "-q", "-b", "main"]).unwrap();
        git(d, &["config", "core.autocrlf", "false"]).unwrap();
        write("a\n", "a");
        git(d, &["checkout", "-q", "-b", "task"]).unwrap();
        write("b\n", "a to b");
        write("c\n", "b to c");
        git(d, &["checkout", "-q", "main"]).unwrap();
        // The first commit of the task is already upstream: merging sees both sides changing "a".
        write("b\n", "the same change, made upstream");
        let (onto, tip) = (rev(d, "HEAD").unwrap(), rev(d, "task").unwrap());
        let options = merge_options(d, None);
        let conflict = merge(d, &options, "task", "merge").unwrap_err();
        assert_eq!(conflict.files, ["f.txt"]);
        assert_eq!(rev(d, "HEAD").unwrap(), onto);

        merge_branch(d, &options, "task", "merge task").unwrap();
        assert_eq!(std::fs::read_to_string(d.join("f.txt")).unwrap(), "c\n");
        assert_eq!(current_branch(d).as_deref(), Some("main"));
        assert_eq!(git(d, &["log", "-1", "--format=%P"]).unwrap(), format!("{onto} {tip}"));
        assert_eq!(rev(d, "task").unwrap(), tip, "the task branch is not moved");
    }
}
