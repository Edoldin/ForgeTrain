//! The operating system sandbox agents and checks run in (`agent.sandbox`): bubblewrap on Linux,
//! `sandbox-exec` on macOS. Anything that must be sandboxed and cannot be is refused, never run without.
//!
//! What runs inside sees the system read-only, without the places secrets are kept in, and writes only
//! to its worktree, a private temporary directory, its CLI's own state and caches that only sandboxed
//! runs use. It gets a private copy of the git directory (configuration, hooks, refs) whose objects
//! borrow from the real one: only the commit it ends on, on the branch of its task, is taken over
//! afterwards. Git run later outside therefore never reads configuration a sandboxed process wrote.
//!
//! The network is not restricted.

use crate::config::Config;
use crate::gitops;
use crate::procs::Spec;
use anyhow::{Context, Result, anyhow, bail};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Values of `agent.sandbox`.
pub const MODES: &[&str] = &["off", "imported", "all"];

/// This process serves the API without a token.
static OPEN_API: AtomicBool = AtomicBool::new(false);

pub fn set_open_api(open: bool) {
    OPEN_API.store(open, Ordering::SeqCst);
}

/// What a sandboxed run needs besides the system.
#[derive(Default)]
pub struct Needs<'a> {
    /// An agent run: its provider and the configuration directory of the account it uses. None: a check.
    pub agent: Option<(&'a str, PathBuf)>,
    /// Files it reads (the prompt).
    pub read: Vec<PathBuf>,
    /// Files it writes (a usage report); created empty.
    pub write: Vec<PathBuf>,
    /// Take over what it commits.
    pub keep: bool,
}

// ---------------------------------------------------------------- what is hidden and writable

/// Places under the home directory that hold credentials, or sockets of services that would run things
/// outside for whoever asks.
const HIDDEN: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".boto",
    ".s3cfg",
    ".oci",
    ".config/gcloud",
    ".config/doctl",
    ".config/hcloud",
    ".config/rclone",
    ".config/op",
    ".config/sops",
    ".config/age",
    ".config/gh",
    ".config/hub",
    ".config/glab-cli",
    ".config/git/credentials",
    ".config/github-copilot",
    ".git-credentials",
    ".netrc",
    "_netrc",
    ".npmrc",
    ".yarnrc.yml",
    ".pypirc",
    ".pgpass",
    ".my.cnf",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".gem/credentials",
    ".composer/auth.json",
    ".config/composer/auth.json",
    ".vault-token",
    ".terraform.d",
    ".terraformrc",
    ".kube",
    ".docker",
    ".config/containers",
    ".colima",
    ".lima",
    ".rd",
    ".orbstack",
    ".password-store",
    ".local/share/keyrings",
    ".local/share/kwalletd",
    ".mozilla",
    ".thunderbird",
    ".config/google-chrome",
    ".config/chromium",
    ".config/BraveSoftware",
    ".config/microsoft-edge",
    ".config/Slack",
    ".config/discord",
    ".config/Signal",
    ".config/1Password",
    ".config/Bitwarden",
    ".Xauthority",
    ".ICEauthority",
    ".env",
    ".bash_history",
    ".zsh_history",
    ".local/share/fish/fish_history",
    ".python_history",
    ".node_repl_history",
    ".psql_history",
    ".mysql_history",
    // The agents' own logins; the one in use is made available again.
    ".claude",
    ".claude.json",
    ".codex",
    ".gemini",
    ".grok",
    ".copilot",
    ".config/opencode",
    ".local/share/opencode",
    ".local/state/opencode",
    // macOS
    "Library/Keychains",
    "Library/Cookies",
    "Library/Mail",
    "Library/Messages",
    "Library/Safari",
    "Library/Application Support/Google/Chrome",
    "Library/Application Support/Firefox",
    "Library/Application Support/BraveSoftware",
    "Library/Application Support/Slack",
    "Library/Application Support/1Password",
];

/// Variables that name such a place somewhere else.
const HIDDEN_VARS: &[&str] = &[
    "GNUPGHOME",
    "AWS_SHARED_CREDENTIALS_FILE",
    "AWS_CONFIG_FILE",
    "KUBECONFIG",
    "DOCKER_CONFIG",
    "GH_CONFIG_DIR",
    "CLOUDSDK_CONFIG",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "NPM_CONFIG_USERCONFIG",
    "NETRC",
    "XAUTHORITY",
];

/// Outside the home directory: other users' secrets (ForgeTrain may run as root) and sockets.
const HIDDEN_SYSTEM: &[&str] = &[
    "/run",
    "/var/run",
    "/var/tmp",
    "/etc/shadow",
    "/etc/gshadow",
    "/etc/ssh",
    "/etc/ssl/private",
    "/var/lib/lxd",
    "/var/lib/incus",
    "/var/snap/lxd",
];

/// Caches of build tools, relative to the home directory. Sandboxed runs have their own: code of a
/// shared one would later run outside.
const CACHES: &[&str] = &[
    ".cache",
    ".npm",
    ".gradle",
    ".m2",
    ".ivy2",
    ".sbt",
    ".nuget",
    ".pub-cache",
    ".deno",
    ".yarn",
    ".cocoapods",
    "go/pkg",
    ".bun/install/cache",
    ".local/share/pnpm/store",
    ".cargo/registry",
    ".cargo/git",
];

/// Names in a CLI's configuration directory that it only keeps state in (a prefix, when it ends with
/// `*`). Every other file already there stays read-only: settings, hooks, skills and programs are run by
/// the CLI when it is started outside.
fn state_names(provider: &str) -> &'static [&'static str] {
    match provider {
        "claude" => &[
            ".credentials.json",
            ".last-cleanup",
            "backups",
            "cache",
            "debug",
            "file-history",
            "history.jsonl",
            "paste-cache",
            "plans",
            "projects",
            "session-env",
            "sessions",
            "shell-snapshots",
            "stats-cache.json",
            "statsig",
            "tasks",
            "telemetry",
            "todos",
        ],
        "codex" => &[
            "auth.json",
            "archived_sessions",
            "cache",
            "history.jsonl",
            "installation_id",
            "log",
            "logs*",
            "models_cache.json",
            "sessions",
            "shell_snapshots",
            "state*",
            "tmp",
            ".tmp",
            "version.json",
        ],
        "gemini" | "antigravity" => &[
            "oauth_creds.json",
            "google_accounts.json",
            "installation_id",
            "state.json",
            "projects.json",
            "tmp",
            "history",
            "antigravity-oauth-token",
            "brain",
            "cache",
            "conversations",
            "implicit",
            "log",
            "logs",
        ],
        "grok" => &["auth.json", "cache", "grok.db*", "log", "logs", "sessions", "tmp"],
        "copilot" => {
            &["command-history-state.json", "history-session-state", "logs", "session-state", "session-store*"]
        }
        "opencode" => &["*"],
        _ => &[],
    }
}

/// Files and directories (ending with `/`) that would make a CLI run something if they appeared in its
/// configuration directory. They are created empty, so that they can be made read-only.
fn guarded(provider: &str) -> &'static [(&'static str, &'static str)] {
    match provider {
        "claude" => &[
            ("settings.json", "{}\n"),
            ("CLAUDE.md", ""),
            ("agents/", ""),
            ("commands/", ""),
            ("hooks/", ""),
            ("plugins/", ""),
            ("rules/", ""),
            ("skills/", ""),
        ],
        "codex" => &[
            ("config.toml", ""),
            ("hooks.json", "{}\n"),
            ("AGENTS.md", ""),
            ("AGENTS.override.md", ""),
            ("prompts/", ""),
            ("rules/", ""),
            ("skills/", ""),
            ("plugins/", ""),
        ],
        "gemini" | "antigravity" => &[
            ("settings.json", "{}\n"),
            ("GEMINI.md", ""),
            ("agents/", ""),
            ("commands/", ""),
            ("extensions/", ""),
            ("policies/", ""),
            ("skills/", ""),
        ],
        "grok" => &[("config.toml", ""), ("AGENTS.md", ""), ("hooks/", ""), ("plugins/", ""), ("skills/", "")],
        "copilot" => &[
            ("mcp-config.json", "{\"mcpServers\":{}}\n"),
            ("copilot-instructions.md", ""),
            ("agents/", ""),
            ("hooks/", ""),
            ("installed-plugins/", ""),
            ("skills/", ""),
        ],
        "opencode" => &[("bin/", "")],
        _ => &[],
    }
}

/// Parts of Claude Code's state that tell about the user's other work, or that its other sessions run.
/// Sandboxed runs keep their own (sessions must survive to be resumed).
const CLAUDE_PRIVATE: &[&str] = &["projects", "file-history", "paste-cache", "session-env", "shell-snapshots"];

/// Whether an environment variable looks like it holds a secret, or a way out of the sandbox.
fn sensitive(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    const PARTS: &[&str] = &[
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "PASSPHRASE",
        "API_KEY",
        "APIKEY",
        "ACCESS_KEY",
        "PRIVATE_KEY",
        "CREDENTIAL",
        "_AUTH",
        "DATABASE_URL",
        "CONNECTION_STRING",
    ];
    const EXACT: &[&str] = &[
        "SSH_AUTH_SOCK",
        "SSH_AGENT_PID",
        "SSH_ASKPASS",
        "GIT_ASKPASS",
        "GPG_AGENT_INFO",
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_RUNTIME_DIR",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "DOCKER_HOST",
        "WSL_INTEROP",
        "TMUX",
        "PGPASSFILE",
    ];
    // Git of the sandbox must not be pointed at another repository.
    let git = ["GIT_DIR", "GIT_COMMON_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY"];
    PARTS.iter().any(|p| n.contains(p))
        || EXACT.contains(&n.as_str())
        || HIDDEN_VARS.contains(&n.as_str())
        || git.contains(&n.as_str())
        || n.starts_with("AWS_")
        || n.starts_with("FORGETRAIN_")
        || n.starts_with("GIT_CONFIG_")
}

/// Whether the CLI of `provider` may log in with this variable.
fn login_var(provider: &str, name: &str) -> bool {
    let set = |k: &str| std::env::var(k).is_ok_and(|v| !v.is_empty() && v != "0" && v != "false");
    let prefixes: &[&str] = match provider {
        "claude" if set("CLAUDE_CODE_USE_BEDROCK") => &["ANTHROPIC_", "CLAUDE_", "AWS_"],
        "claude" if set("CLAUDE_CODE_USE_VERTEX") => &["ANTHROPIC_", "CLAUDE_", "GOOGLE_", "CLOUDSDK_"],
        "claude" => &["ANTHROPIC_", "CLAUDE_"],
        "codex" => &["OPENAI_", "CODEX_"],
        "gemini" | "antigravity" => &["GEMINI_", "GOOGLE_"],
        "grok" => &["XAI_", "GROK_"],
        "copilot" => &["COPILOT_", "GH_TOKEN", "GITHUB_TOKEN"],
        "opencode" => &["OPENCODE_", "ANTHROPIC_", "OPENAI_", "GEMINI_", "OPENROUTER_"],
        _ => &[],
    };
    prefixes.iter().any(|p| name.starts_with(p))
}

// ---------------------------------------------------------------- mounts

#[derive(Debug, Clone, PartialEq)]
enum Access {
    Hidden,
    Read,
    Write,
}

#[derive(Debug, Clone, PartialEq)]
struct Mount {
    access: Access,
    /// What appears there instead of the path itself (Linux only).
    from: Option<PathBuf>,
}

/// Access per path: the deepest entry that contains a path decides.
#[derive(Debug, Default)]
struct Mounts(BTreeMap<PathBuf, Mount>);

impl Mounts {
    fn set(&mut self, path: &Path, access: Access) {
        self.0.insert(path.to_path_buf(), Mount { access, from: None });
    }

    fn replace(&mut self, path: &Path, access: Access, from: &Path) {
        self.0.insert(path.to_path_buf(), Mount { access, from: Some(from.to_path_buf()) });
    }

    /// Parents before what they contain.
    fn sorted(&self) -> Vec<(&PathBuf, &Mount)> {
        let mut v: Vec<_> = self.0.iter().collect();
        v.sort_by_key(|(p, _)| p.components().count());
        v
    }

    fn deciding(&self, path: &Path) -> Option<&Mount> {
        path.ancestors().find_map(|p| self.0.get(p))
    }
}

fn bwrap_args(mounts: &Mounts, empty: &Path, cwd: &Path) -> Vec<OsString> {
    let mut a: Vec<OsString> = [
        "--unshare-user-try",
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-cgroup-try",
        "--die-with-parent",
        // Without the terminal, whose input it could type.
        "--new-session",
        "--cap-drop",
        "ALL",
        "--ro-bind",
        "/",
        "/",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
    ]
    .iter()
    .map(Into::into)
    .collect();
    let mut hidden = vec![];
    for (path, m) in mounts.sorted() {
        let source = m.from.as_ref().unwrap_or(path);
        let (flag, source) = match m.access {
            Access::Hidden if path.is_dir() => {
                a.extend(["--tmpfs".into(), path.into()]);
                hidden.push(path);
                continue;
            }
            Access::Hidden => ("--ro-bind", &empty.to_path_buf()),
            Access::Read => ("--ro-bind", source),
            Access::Write => ("--bind", source),
        };
        a.extend([flag.into(), source.into(), path.into()]);
    }
    // Writing there fails instead of getting lost.
    for path in hidden {
        a.extend(["--remount-ro".into(), path.into()]);
    }
    a.extend(["--chdir".into(), cwd.into(), "--".into()]);
    a
}

/// The `sandbox-exec` profile: the last rule that matches decides.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn profile(mounts: &Mounts) -> String {
    let quote = |p: &Path| format!("\"{}\"", p.to_string_lossy().replace('\\', "\\\\").replace('"', "\\\""));
    let mut p = String::from(
        "(version 1)\n(allow default)\n(deny file-write*)\n\
         (allow file-write* (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/tty\") (literal \"/dev/dtracehelper\") (subpath \"/dev/fd\"))\n\
         (deny appleevent-send)\n(deny job-creation)\n\
         (deny process-exec (literal \"/bin/launchctl\") (literal \"/usr/bin/open\") (literal \"/usr/bin/osascript\") (literal \"/usr/bin/at\") (literal \"/usr/bin/crontab\"))\n\
         (deny network-outbound (remote unix-socket))\n\
         (allow network-outbound (literal \"/private/var/run/mDNSResponder\"))\n",
    );
    for (path, m) in mounts.sorted() {
        let path = quote(path);
        p.push_str(&match m.access {
            Access::Hidden => format!("(deny file-read* file-write* (subpath {path}))\n"),
            Access::Read => format!("(allow file-read* (subpath {path}))\n(deny file-write* (subpath {path}))\n"),
            Access::Write => format!("(allow file-read* file-write* (subpath {path}))\n"),
        });
    }
    p
}

// ---------------------------------------------------------------- availability

const INSTALL: &str = "install bubblewrap (e.g. 'sudo apt install bubblewrap' or 'sudo dnf install bubblewrap')";

/// The program that makes the sandbox.
fn tool() -> Result<PathBuf> {
    if cfg!(target_os = "linux") {
        which::which("bwrap").map_err(|_| anyhow!("bubblewrap (the bwrap command) is not installed: {INSTALL}"))
    } else if cfg!(target_os = "macos") {
        let p = PathBuf::from("/usr/bin/sandbox-exec");
        if p.is_file() { Ok(p) } else { Err(anyhow!("this macOS has no /usr/bin/sandbox-exec")) }
    } else {
        Err(anyhow!("there is no sandbox for {} (only Linux and macOS)", std::env::consts::OS))
    }
}

fn probe(tool: &Path, args: &[OsString]) -> Result<()> {
    let out = Command::new(tool)
        .args(args)
        .args(["/bin/sh", "-c", ":"])
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("starting {}", tool.display()))?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let hint = if why.contains("uid map") || why.contains("namespace") || why.contains("RTM_NEWADDR") {
            " (this system does not let bubblewrap create user namespaces; on Ubuntu 24.04 and later it needs an \
             AppArmor profile, see the README)"
        } else {
            ""
        };
        bail!("{} does not work here: {why}{hint}", tool.display());
    }
    Ok(())
}

/// Why nothing can be sandboxed with this configuration, if so.
pub fn problem(root: &Path) -> Option<String> {
    check(root).err().map(|e| format!("{e:#}"))
}

fn check(root: &Path) -> Result<()> {
    let tool = tool()?;
    if cfg!(target_os = "linux") {
        probe(&tool, &bwrap_args(&Mounts::default(), Path::new("/dev/null"), Path::new("/")))?;
    } else {
        probe(&tool, &["-p".into(), profile(&Mounts::default()).into()])?;
    }
    check_git(root)?;
    if open_api() {
        bail!(
            "the ForgeTrain server has no API token, so a sandboxed process could use its API to run anything \
             outside: generate one in ForgeTrain settings > Remote access (or set FORGETRAIN_TOKEN) and restart the server"
        );
    }
    Ok(())
}

/// Whether this user's ForgeTrain server answers without a token.
fn open_api() -> bool {
    if OPEN_API.load(Ordering::SeqCst) {
        return true;
    }
    let info = crate::server::hub_dir().join("server.json");
    let Some(url) = std::fs::read_to_string(info)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v["url"].as_str().map(str::to_string))
    else {
        return false;
    };
    let agent: ureq::Agent =
        ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(3))).proxy(None).build().into();
    agent.get(format!("{url}/api/projects")).call().is_ok()
}

/// Git configuration that would make the git ForgeTrain runs outside execute files of the worktree.
fn check_git(root: &Path) -> Result<()> {
    let format = gitops::git(root, &["config", "extensions.refStorage"]).unwrap_or_default();
    if !format.is_empty() && format != "files" {
        bail!("the repository stores its refs as '{format}', which the sandbox does not support");
    }
    let pattern = r"^(filter\..*\.(clean|smudge|process)|merge\..*\.driver)$";
    let set = gitops::git(root, &["config", "--get-regexp", pattern]).unwrap_or_default();
    for line in set.lines() {
        let (key, command) = line.split_once(' ').unwrap_or((line, ""));
        if !trusted_driver(command) {
            bail!(
                "the git configuration {key} runs '{command}' on the files of a task, outside the sandbox: \
                 remove it, or set agent.sandbox = \"off\""
            );
        }
    }
    Ok(())
}

/// Filters known not to run anything of the files they are given.
fn trusted_driver(command: &str) -> bool {
    if command.contains([';', '&', '|', '`', '$', '<', '>', '\n']) {
        return false;
    }
    let mut words = command.split_whitespace().map(|w| w.trim_matches(['"', '\'']));
    let Some(first) = words.next() else { return true };
    let known = |n: &str| matches!(n, "git-lfs" | "git-crypt" | "nbstripout");
    if first.contains('/') && !first.starts_with('/') {
        return false;
    }
    let name = first.rsplit('/').next().unwrap_or(first);
    known(name) || (name == "git" && matches!(words.next(), Some("lfs" | "crypt" | "merge-file")))
}

// ---------------------------------------------------------------- a run

/// A run being sandboxed. [`Run::finish`] must follow, however it ends.
pub struct Run {
    root: PathBuf,
    ws: PathBuf,
    /// Private files of this run.
    dir: PathBuf,
    /// The real git directory, and the worktree's part of it.
    common: PathBuf,
    admin: PathBuf,
    /// Content of the worktree's `.git` file.
    pointer: String,
    /// Branch and commit to take new work over from and to.
    keep: Option<(String, String)>,
}

fn canonical(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

fn home() -> Option<PathBuf> {
    let h = canonical(Path::new(&std::env::var_os("HOME").filter(|h| !h.is_empty())?));
    (h.is_absolute() && h.parent().is_some() && h.is_dir()).then_some(h)
}

/// A path of the settings: absolute, under the home directory (`~/`) or under the repository.
fn expand(root: &Path, p: &str) -> PathBuf {
    let p = p.trim();
    match (p.strip_prefix('~'), home()) {
        (Some(rest), Some(h)) if rest.is_empty() || rest.starts_with('/') => h.join(rest.trim_start_matches('/')),
        _ => root.join(p),
    }
}

/// `text` of a git configuration file without credentials.
fn without_credentials(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let key = line.trim_start().split(['=', ' ', '\t']).next().unwrap_or("").to_ascii_lowercase();
        if key == "extraheader" || key.contains("password") || key.contains("token") {
            continue;
        }
        let mut line = line.to_string();
        let mut from = 0;
        while let Some(at) = line[from..].find("://").map(|i| from + i) {
            let start = at + 3;
            let end = line[start..].find(|c: char| c == '/' || c == '"' || c.is_whitespace());
            let end = end.map_or(line.len(), |i| start + i);
            if let Some(i) = line[start..end].rfind('@') {
                // ssh://git@host names a user, not a secret.
                if !line[..at].ends_with("ssh") || line[start..start + i].contains(':') {
                    line.replace_range(start..start + i + 1, "");
                }
            }
            from = start;
        }
        out.push_str(&line);
        out.push('\n');
    }
    out
}

/// Copy a directory tree; links are left out.
fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    let Ok(entries) = std::fs::read_dir(from) else { return Ok(()) };
    for e in entries.flatten() {
        let kind = e.file_type()?;
        let target = to.join(e.file_name());
        if kind.is_dir() {
            copy_tree(&e.path(), &target)?;
        } else if kind.is_file()
            && let Err(err) = std::fs::copy(e.path(), &target)
            // A lock or a ref that another process just removed.
            && err.kind() != std::io::ErrorKind::NotFound
        {
            return Err(err).with_context(|| format!("copying {}", e.path().display()));
        }
    }
    Ok(())
}

/// Read a file a sandboxed process may have replaced: only a regular one, never through a link.
fn read_plain(path: &Path) -> Option<String> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > 1 << 20 {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn object_id(s: &str) -> Option<String> {
    let s = s.trim();
    (matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())).then(|| s.to_string())
}

fn private_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Make `spec`, which runs in a worktree of `root`, run in the sandbox. Fails if that is not possible.
pub fn enter(cfg: &Config, root: &Path, spec: Spec, needs: &Needs) -> Result<(Spec, Run)> {
    enter_inner(cfg, root, spec, needs).context("sandbox")
}

fn enter_inner(cfg: &Config, root: &Path, mut spec: Spec, needs: &Needs) -> Result<(Spec, Run)> {
    check(root)?;
    let tool = tool()?;
    let root = canonical(root);
    let ws = canonical(&spec.cwd);
    let pointer = read_plain(&ws.join(".git")).context("only a git worktree can be sandboxed")?;
    let common = canonical(&root.join(gitops::git(&root, &["rev-parse", "--git-common-dir"])?));
    let admin = canonical(Path::new(pointer.trim().strip_prefix("gitdir: ").context("unreadable .git file")?));
    if admin.parent() != Some(&common.join("worktrees")) {
        bail!("{} is not a worktree of {}", ws.display(), root.display());
    }
    let state = canonical(&crate::engine::state_dir(&root)).join("sandbox");
    private_dir(&state)?;
    let dir = state.join("runs").join(uuid::Uuid::new_v4().simple().to_string());
    private_dir(&dir)?;
    let mut run = Run {
        root: root.clone(),
        ws: ws.clone(),
        dir: dir.clone(),
        common: common.clone(),
        admin,
        pointer,
        keep: None,
    };
    if needs.keep
        && let Some(branch) = gitops::current_branch(&ws)
    {
        run.keep = Some((branch, gitops::rev(&ws, "HEAD")?));
    }
    let prepared = (|| {
        let git_dir = run.private_git()?;
        let mounts = run.mounts(cfg, &state, needs, &mut spec)?;
        let linux = cfg!(target_os = "linux");
        let mut args: Vec<OsString> = if linux {
            bwrap_args(&mounts, &dir.join("empty"), &ws)
        } else {
            std::fs::write(ws.join(".git"), format!("gitdir: {}\n", git_dir.display()))?;
            vec!["-p".into(), profile(&mounts).into()]
        };
        probe(&tool, &args)?;
        args.push(std::mem::replace(&mut spec.program, tool.clone().into()));
        args.append(&mut spec.args);
        spec.args = args;
        spec.reap = true;
        let agent = needs.agent.as_ref().map(|(p, _)| *p);
        let passed = &cfg.agent.sandbox_env;
        let names = std::env::vars_os().filter_map(|(k, _)| k.into_string().ok());
        for name in names.chain(["GH_TOKEN".to_string()]) {
            if sensitive(&name) && !passed.contains(&name) && !agent.is_some_and(|p| login_var(p, &name)) {
                spec.env_remove.push(name);
            }
        }
        let tmp = if linux { PathBuf::from("/tmp") } else { dir.join("tmp") };
        for name in ["TMPDIR", "TMP", "TEMP"] {
            spec.env.push((name.into(), tmp.to_string_lossy().into_owned()));
        }
        spec.env.push(("FORGETRAIN_SANDBOX".into(), "1".into()));
        Ok(())
    })();
    match prepared {
        Ok(()) => Ok((spec, run)),
        Err(e) => {
            run.keep = None;
            let _ = run.finish();
            Err(e)
        }
    }
}

impl Run {
    fn git(&self) -> PathBuf {
        self.dir.join("git")
    }

    fn private_admin(&self) -> PathBuf {
        self.git().join("worktrees").join(self.admin.file_name().unwrap_or_default())
    }

    /// Copy what git needs of the real git directory; returns the worktree's part of the copy.
    fn private_git(&self) -> Result<PathBuf> {
        let git = self.git();
        let admin = self.private_admin();
        copy_tree(&self.admin, &admin)?;
        std::fs::write(admin.join("commondir"), "../..\n")?;
        for name in ["refs", "info", "hooks"] {
            copy_tree(&self.common.join(name), &git.join(name))?;
        }
        for name in ["HEAD", "packed-refs", "shallow"] {
            if self.common.join(name).is_file() {
                std::fs::copy(self.common.join(name), git.join(name))?;
            }
        }
        for file in [Path::new("config"), Path::new("config.worktree")] {
            for (from, to) in [(&self.common, &git), (&self.admin, &admin)] {
                if let Ok(text) = std::fs::read_to_string(from.join(file)) {
                    let mut text = without_credentials(&text);
                    if file == Path::new("config") {
                        text.push_str("[gc]\n\tauto = 0\n[maintenance]\n\tauto = false\n[core]\n\tfsmonitor = false\n");
                    }
                    std::fs::write(to.join(file), text)?;
                }
            }
        }
        std::fs::create_dir_all(git.join("objects/info"))?;
        std::fs::create_dir_all(git.join("objects/pack"))?;
        let objects = gitops::path_arg(&self.common.join("objects"));
        std::fs::write(git.join("objects/info/alternates"), format!("{objects}\n"))?;
        std::fs::write(self.dir.join("pointer"), format!("gitdir: {}\n", admin.display()))?;
        Ok(admin)
    }

    fn mounts(&self, cfg: &Config, state: &Path, needs: &Needs, spec: &mut Spec) -> Result<Mounts> {
        let linux = cfg!(target_os = "linux");
        let mut m = Mounts::default();
        let empty = self.dir.join("empty");
        std::fs::write(&empty, "")?;
        let private_home = self.dir.join("home");
        let tmp = self.dir.join("tmp");
        std::fs::create_dir_all(&private_home)?;
        std::fs::create_dir_all(&tmp)?;
        let own = crate::server::hub_dir();
        let own = canonical(&own);
        let forge = canonical(&crate::engine::state_dir(&self.root));

        for p in HIDDEN_SYSTEM {
            let p = canonical(Path::new(p));
            if p.exists() {
                m.set(&p, Access::Hidden);
            }
        }
        let host_tmp = canonical(Path::new("/tmp"));
        if linux {
            m.replace(&host_tmp, Access::Write, &tmp);
            // Often a link into /run, which is hidden.
            let resolv = canonical(Path::new("/etc/resolv.conf"));
            if resolv.is_file() {
                m.set(&resolv, Access::Read);
            }
            for p in ["/run/current-system", "/run/wrappers", "/run/opengl-driver"] {
                if Path::new(p).exists() {
                    m.set(Path::new(p), Access::Read);
                }
            }
        } else {
            m.set(&host_tmp, Access::Hidden);
        }

        let home = home();
        let mut hidden: Vec<PathBuf> = vec![];
        if let Some(home) = &home {
            hidden.extend(HIDDEN.iter().map(|p| home.join(p)));
            if linux {
                // An empty home with what is already there, read-only: new files are possible, and lost.
                m.replace(home, Access::Write, &private_home);
                for e in std::fs::read_dir(home)?.flatten() {
                    if hidden.contains(&e.path()) {
                        continue;
                    }
                    let kind = e.file_type()?;
                    if kind.is_symlink() {
                        #[cfg(unix)]
                        std::os::unix::fs::symlink(std::fs::read_link(e.path())?, private_home.join(e.file_name()))?;
                    } else if kind.is_dir() || kind.is_file() {
                        m.set(&e.path(), Access::Read);
                    }
                }
            }
        }
        hidden.extend(HIDDEN_VARS.iter().filter_map(std::env::var_os).filter(|v| !v.is_empty()).map(PathBuf::from));
        for provider in crate::accounts::ACCOUNT_PROVIDERS {
            hidden.push(crate::accounts::config_dir(&crate::accounts::current_login(provider)));
        }
        if let Ok(accounts) = crate::accounts::Accounts::open_default().and_then(|a| a.list()) {
            hidden.extend(accounts.iter().map(crate::accounts::config_dir));
        }
        for p in hidden.iter().filter(|p| p.exists()) {
            let real = canonical(p);
            if home.as_ref() != Some(&real) && real.parent().is_some() {
                m.set(&real, Access::Hidden);
            }
        }

        if let Some(home) = &home {
            self.caches(&mut m, home, state, spec)?;
            for file in [".gitconfig", ".config/git/config"] {
                let path = canonical(&home.join(file));
                if linux && let Ok(text) = std::fs::read_to_string(&path) {
                    let copy = self.dir.join(file.replace('/', "-"));
                    std::fs::write(&copy, without_credentials(&text))?;
                    m.replace(&path, Access::Read, &copy);
                }
            }
        }

        // The user's own wishes.
        let a = &cfg.agent;
        for (setting, list, access) in [
            ("sandbox_read", &a.sandbox_read, Access::Read),
            ("sandbox_write", &a.sandbox_write, Access::Write),
            ("sandbox_hide", &a.sandbox_hide, Access::Hidden),
        ] {
            for p in list {
                let path = canonical(&expand(&self.root, p));
                if !path.exists() {
                    continue;
                }
                let forbidden = [&own, &forge, &self.common].into_iter().find(|f| path.starts_with(f));
                if let Some(f) = forbidden.filter(|_| access != Access::Hidden) {
                    bail!("agent.{setting} names {p:?}, which is inside {}: that stays closed", f.display());
                }
                if path.parent().is_none() {
                    bail!("agent.{setting} names the whole file system");
                }
                m.set(&path, access.clone());
            }
        }

        if let Some((provider, dir)) = &needs.agent {
            self.agent_state(&mut m, provider, dir, state)?;
        }

        // The repository: read-only, without ForgeTrain's state, its settings and .env files.
        m.set(&self.root, Access::Read);
        for e in std::fs::read_dir(&self.root)?.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let sample = ["example", "sample", "template", "dist"].iter().any(|s| name.ends_with(s));
            let env = name == ".env" || (name.starts_with(".env.") && !sample);
            let shown = m.0.get(&canonical(&e.path())).is_some_and(|x| x.access != Access::Hidden);
            if (env && !shown) || name == crate::config::CONFIG_FILE {
                m.set(&canonical(&e.path()), Access::Hidden);
            }
        }
        for p in [&own, &forge, &canonical(&cfg.work_root(&self.root))] {
            // The directory of the worktrees may be one that holds other things too.
            if p.exists() && !self.root.starts_with(p) && home.as_ref() != Some(p) {
                m.set(p, Access::Hidden);
            }
        }
        // An account ForgeTrain keeps lies in its own directory, which was just hidden.
        m.set(&self.common, Access::Hidden);
        m.set(&self.common.join("objects"), Access::Read);
        m.set(&self.ws, Access::Write);
        m.set(&self.git(), Access::Write);
        for name in ["hooks", "config"] {
            let p = self.git().join(name);
            if p.exists() {
                m.set(&p, Access::Read);
            }
        }
        if linux {
            m.replace(&self.ws.join(".git"), Access::Read, &self.dir.join("pointer"));
        } else {
            m.set(&self.ws.join(".git"), Access::Read);
            m.set(&tmp, Access::Write);
        }
        for p in &needs.read {
            m.set(&canonical(p), Access::Read);
        }
        for p in &needs.write {
            std::fs::write(p, "")?;
            m.set(&canonical(p), Access::Write);
        }
        // A program in a place that is hidden, such as a CLI ForgeTrain installed.
        let program = canonical(Path::new(&spec.program));
        if program.is_absolute()
            && program.is_file()
            && m.deciding(&program).is_some_and(|d| d.access == Access::Hidden || d.from.is_some())
        {
            m.set(&program, Access::Read);
        }
        Ok(m)
    }

    /// Caches of sandboxed runs in place of the user's.
    fn caches(&self, m: &mut Mounts, home: &Path, state: &Path, spec: &mut Spec) -> Result<()> {
        let kept = state.join("cache");
        if !cfg!(target_os = "linux") {
            // Nothing can be put in place of a directory there: tools are told where to go.
            m.set(&kept, Access::Write);
            for (var, name) in [
                ("XDG_CACHE_HOME", "xdg"),
                ("npm_config_cache", "npm"),
                ("YARN_CACHE_FOLDER", "yarn"),
                ("PIP_CACHE_DIR", "pip"),
                ("CARGO_HOME", "cargo"),
                ("GOCACHE", "go-build"),
                ("GOMODCACHE", "go-mod"),
                ("GRADLE_USER_HOME", "gradle"),
            ] {
                private_dir(&kept.join(name))?;
                spec.env.push((var.into(), kept.join(name).to_string_lossy().into_owned()));
            }
            return Ok(());
        }
        let cargo = std::env::var_os("CARGO_HOME").filter(|c| !c.is_empty()).map(PathBuf::from);
        for name in CACHES {
            let mut path = home.join(name);
            if let (Some(rest), Some(cargo)) = (name.strip_prefix(".cargo/"), &cargo) {
                path = cargo.join(rest);
            }
            // Its place must exist where the directory around it is read-only.
            let top = path.strip_prefix(home).ok().and_then(|p| p.components().next()).map(|c| home.join(c));
            if top.is_none_or(|t| t.exists() && t != path) {
                std::fs::create_dir_all(&path).with_context(|| format!("creating {}", path.display()))?;
            }
            let from = kept.join(name.trim_start_matches('.').replace('/', "-"));
            private_dir(&from)?;
            m.replace(&canonical(&path), Access::Write, &from);
        }
        let browsers = home.join(".cache/ms-playwright");
        if browsers.is_dir() {
            m.set(&canonical(&browsers), Access::Read);
        }
        Ok(())
    }

    /// The configuration directory of the CLI that runs: its state is writable, the rest is not.
    fn agent_state(&self, m: &mut Mounts, provider: &str, dir: &Path, state: &Path) -> Result<()> {
        let home = home();
        let dir = match (provider, &home) {
            ("opencode", Some(h)) => {
                let config = h.join(".config/opencode");
                if config.exists() {
                    m.set(&canonical(&config), Access::Read);
                }
                let log = h.join(".local/state/opencode");
                std::fs::create_dir_all(&log)?;
                m.set(&canonical(&log), Access::Write);
                h.join(".local/share/opencode")
            }
            _ => dir.to_path_buf(),
        };
        if state_names(provider).is_empty() {
            return Ok(());
        }
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let dir = canonical(&dir);
        if home.as_ref() == Some(&dir) || self.root.starts_with(&dir) {
            bail!("the configuration directory of the agent, {}, holds other things too", dir.display());
        }
        let mut dirs = vec![dir.clone()];
        // Gemini CLI keeps its files one level down when told where its home is.
        dirs.extend([".gemini", "antigravity-cli"].iter().map(|d| dir.join(d)).filter(|d| d.is_dir()));
        m.set(&dir, Access::Write);
        for d in &dirs {
            for (name, content) in guarded(provider) {
                let path = d.join(name.trim_end_matches('/'));
                if path.symlink_metadata().is_ok() {
                    continue;
                }
                if name.ends_with('/') {
                    std::fs::create_dir(&path)?;
                } else {
                    std::fs::write(&path, content)?;
                }
            }
            let names = state_names(provider);
            for e in std::fs::read_dir(d)?.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let is_state = names.iter().any(|n| match n.strip_suffix('*') {
                    Some(prefix) => name.starts_with(prefix),
                    None => *n == name,
                }) && !guarded(provider).iter().any(|(g, _)| g.trim_end_matches('/') == name);
                if is_state || dirs.contains(&e.path()) || (provider == "claude" && name == ".claude.json") {
                    continue;
                }
                // A link out of the directory shows whatever it points to, as far as that is visible.
                if !e.file_type()?.is_symlink() {
                    m.set(&e.path(), Access::Read);
                } else if cfg!(target_os = "linux") && canonical(&e.path()).starts_with(&dir) {
                    m.set(&canonical(&e.path()), Access::Read);
                }
            }
        }
        if provider == "claude" && cfg!(target_os = "linux") {
            for name in CLAUDE_PRIVATE {
                let (path, own) = (dir.join(name), state.join("claude").join(name));
                private_dir(&own)?;
                std::fs::create_dir_all(&path)?;
                m.replace(&canonical(&path), Access::Write, &own);
            }
            // Lists the MCP servers it starts: what a sandboxed run writes there is lost.
            let default = home.as_ref().is_some_and(|h| canonical(&h.join(".claude")) == dir)
                && std::env::var_os("CLAUDE_CONFIG_DIR").is_none_or(|v| v.is_empty());
            for (at, name) in
                [(if default { home.as_ref() } else { Some(&dir) }, ".claude.json"), (Some(&dir), "history.jsonl")]
            {
                let Some(path) = at.map(|d| d.join(name)) else { continue };
                let copy = self.dir.join(name.trim_start_matches('.'));
                match std::fs::read(&path) {
                    Ok(text) if name == ".claude.json" => std::fs::write(&copy, text)?,
                    Ok(_) => std::fs::write(&copy, "")?,
                    Err(_) => {
                        std::fs::write(&copy, if name == ".claude.json" { "{}\n" } else { "" })?;
                        std::fs::write(&path, if name == ".claude.json" { "{}\n" } else { "" })?;
                    }
                }
                m.replace(&canonical(&path), Access::Write, &copy);
            }
        } else if provider == "claude" {
            let file = home.as_ref().map(|h| h.join(".claude.json")).filter(|f| f.exists());
            if let Some(f) = file {
                m.set(&canonical(&f), Access::Read);
            }
        }
        if cfg!(target_os = "macos")
            && let Some(keys) = home.map(|h| h.join("Library/Keychains")).filter(|k| k.exists())
        {
            // Where the CLIs keep their login; macOS still asks before giving out others' items.
            m.set(&canonical(&keys), Access::Read);
        }
        Ok(())
    }

    /// Take over the commits of the run and remove its private files. Nothing of it runs any more.
    pub fn finish(self) -> Result<Vec<String>> {
        let result = self.finish_inner();
        let _ = std::fs::remove_dir_all(&self.dir);
        result.context("sandbox: taking over the work of a sandboxed run")
    }

    fn finish_inner(&self) -> Result<Vec<String>> {
        let mut notes = vec![];
        if read_plain(&self.ws.join(".git")).as_ref() != Some(&self.pointer) {
            restore_pointer(&self.ws, &self.pointer)?;
        }
        // Git also reads the configuration of repositories inside the worktree.
        for p in nested_repositories(&self.ws)? {
            let removed =
                if p.is_dir() && !p.is_symlink() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
            removed.with_context(|| format!("removing {}", p.display()))?;
            let shown = p.strip_prefix(&self.ws).unwrap_or(&p).display().to_string();
            notes.push(format!("removed {shown}: a repository made in the sandbox could run commands outside"));
        }
        let Some((branch, before)) = &self.keep else { return Ok(notes) };
        self.import_objects()?;
        self.import_lfs()?;
        let head = self.private_head()?;
        let merging = |dir: &Path| read_plain(&dir.join("MERGE_HEAD"));
        let real = merging(&self.admin);
        let theirs = merging(&self.private_admin())
            .map(|t| t.lines().map(|l| object_id(l).context("unreadable MERGE_HEAD")).collect::<Result<Vec<_>>>())
            .transpose()?;
        for id in theirs.iter().flatten().chain([&head]) {
            gitops::rev(&self.root, id).with_context(|| format!("commit {id} was not found"))?;
            gitops::git(&self.root, &["rev-list", "--objects", "--quiet", id, "--not", "--all"])
                .with_context(|| format!("commit {id} is incomplete"))?;
        }
        if head != *before {
            gitops::git(&self.root, &["update-ref", &format!("refs/heads/{branch}"), &head, before])?;
        }
        let file = self.admin.join("MERGE_HEAD");
        match &theirs {
            Some(ids) => std::fs::write(&file, ids.join("\n") + "\n")?,
            None if real.is_some() => {
                for name in ["MERGE_HEAD", "MERGE_MSG", "MERGE_MODE"] {
                    let _ = std::fs::remove_file(self.admin.join(name));
                }
            }
            None => {}
        }
        if head != *before || (real.is_some() && theirs.is_none()) {
            // The index is not taken over: it follows from the commit and the files.
            gitops::git(&self.ws, &["read-tree", "HEAD"])?;
        }
        Ok(notes)
    }

    /// The commit the worktree was left on.
    fn private_head(&self) -> Result<String> {
        let mut text = read_plain(&self.private_admin().join("HEAD")).context("unreadable HEAD")?;
        for _ in 0..5 {
            if let Some(id) = object_id(&text) {
                return Ok(id);
            }
            let name = text.trim().strip_prefix("ref: ").context("unreadable HEAD")?.trim().to_string();
            let plain = Path::new(&name).components().all(|c| matches!(c, Component::Normal(_)));
            if !name.starts_with("refs/") || !plain {
                bail!("unreadable HEAD");
            }
            match read_plain(&self.git().join(&name)) {
                Some(t) => text = t,
                None => return gitops::rev(&self.root, &name),
            }
        }
        bail!("unreadable HEAD")
    }

    /// Git reads the new objects and names them itself, so none can pass for another.
    fn import_objects(&self) -> Result<()> {
        let objects = self.git().join("objects");
        let info = objects.join("info");
        match info.symlink_metadata() {
            Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&info)?,
            Ok(_) => std::fs::remove_file(&info)?,
            Err(_) => {}
        }
        let real = self.common.join("objects");
        let new = |args: &[&str], stdin: Stdio, out: Stdio, borrow: bool| -> Result<Vec<u8>> {
            let mut c = Command::new("git");
            c.current_dir(&self.root).args(args).env("GIT_OBJECT_DIRECTORY", &objects).stdin(stdin).stdout(out);
            c.env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES").env("GIT_NO_LAZY_FETCH", "1");
            if borrow {
                c.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &real);
            }
            let out = c.stderr(Stdio::piped()).spawn()?.wait_with_output()?;
            if !out.status.success() {
                bail!("git {} failed: {}", args[0], String::from_utf8_lossy(&out.stderr).trim());
            }
            Ok(out.stdout)
        };
        let list = new(
            &["cat-file", "--batch-all-objects", "--batch-check=%(objectname)"],
            Stdio::null(),
            Stdio::piped(),
            false,
        )?;
        if list.is_empty() {
            return Ok(());
        }
        // Next to, not in, what the sandbox could write.
        let (ids, pack) = (self.dir.join("new-objects"), self.dir.join("new-pack"));
        std::fs::write(&ids, &list)?;
        let file = std::fs::File::create(&pack)?;
        new(&["pack-objects", "--stdout", "-q"], std::fs::File::open(&ids)?.into(), file.into(), true)?;
        let args: &[&str] = if list.split(|b| *b == b'\n').count() > 1000 {
            &["index-pack", "--stdin"]
        } else {
            &["unpack-objects", "-q"]
        };
        let out = Command::new("git")
            .current_dir(&self.root)
            .args(args)
            .stdin(std::fs::File::open(&pack)?)
            .output()
            .context("running git (is git installed?)")?;
        if !out.status.success() {
            bail!("git {} failed: {}", args[0], String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    /// Files of Git LFS, which are named after their content.
    fn import_lfs(&self) -> Result<()> {
        use sha2::{Digest, Sha256};
        let mut dirs = vec![self.git().join("lfs/objects")];
        while let Some(dir) = dirs.pop() {
            if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                continue;
            }
            for e in std::fs::read_dir(&dir)?.flatten() {
                let kind = e.file_type()?;
                let name = e.file_name().to_string_lossy().into_owned();
                if kind.is_dir() {
                    dirs.push(e.path());
                } else if kind.is_file() && name.len() == 64 && object_id(&name).is_some() {
                    let to = self.common.join("lfs/objects").join(&name[..2]).join(&name[2..4]);
                    if to.join(&name).exists() {
                        continue;
                    }
                    let mut hash = Sha256::new();
                    std::io::copy(&mut std::fs::File::open(e.path())?, &mut hash)?;
                    let found: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
                    if found == name {
                        std::fs::create_dir_all(&to)?;
                        std::fs::copy(e.path(), to.join(&name))?;
                    }
                }
            }
        }
        Ok(())
    }
}

fn restore_pointer(ws: &Path, pointer: &str) -> Result<()> {
    let file = ws.join(".git");
    match file.symlink_metadata() {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&file)?,
        Ok(_) => std::fs::remove_file(&file)?,
        Err(_) => {}
    }
    std::fs::write(&file, pointer).with_context(|| format!("restoring {}", file.display()))
}

/// Everything called `.git` below `ws`, except its own.
fn nested_repositories(ws: &Path) -> Result<Vec<PathBuf>> {
    let mut found = vec![];
    let mut dirs = vec![ws.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        #[cfg(unix)]
        if std::fs::read_dir(&dir).is_err() {
            // A directory made unreadable must not hide one.
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        for e in std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
            let e = e?;
            if e.file_name().to_string_lossy().eq_ignore_ascii_case(".git") {
                if dir != ws {
                    found.push(e.path());
                }
            } else if e.file_type()?.is_dir() {
                dirs.push(e.path());
            }
        }
    }
    Ok(found)
}

/// Remove what runs that a crash interrupted left behind, and give their worktrees back their `.git`
/// file (only macOS changes it). Call while nothing runs.
pub fn recover(root: &Path) {
    let runs = crate::engine::state_dir(root).join("sandbox").join("runs");
    if !runs.is_dir() {
        return;
    }
    let common = gitops::git(root, &["rev-parse", "--git-common-dir"]).map(|c| root.join(c));
    if let Ok(entries) = common.and_then(|c| Ok(std::fs::read_dir(c.join("worktrees"))?)) {
        for e in entries.flatten() {
            let Ok(file) = std::fs::read_to_string(e.path().join("gitdir")) else { continue };
            let file = PathBuf::from(file.trim());
            let changed = read_plain(&file).is_some_and(|t| t.contains("/sandbox/runs/"));
            if let Some(ws) = file.parent().filter(|_| changed) {
                let _ = restore_pointer(ws, &format!("gitdir: {}\n", canonical(&e.path()).display()));
            }
        }
    }
    let _ = std::fs::remove_dir_all(runs);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[OsString]) -> Vec<String> {
        args.iter().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn the_deepest_path_decides() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        std::fs::create_dir_all(d.join("state/ws")).unwrap();
        std::fs::write(d.join("secret"), "x").unwrap();
        let mut m = Mounts::default();
        m.set(&d.join("state/ws"), Access::Write);
        m.set(&d.join("state"), Access::Hidden);
        m.set(&d.join("secret"), Access::Hidden);
        m.set(d, Access::Read);
        let args = strings(&bwrap_args(&m, Path::new("/empty"), &d.join("state/ws")));
        let at =
            |words: &[&str]| args.windows(words.len()).position(|w| w == words).unwrap_or_else(|| panic!("{args:?}"));
        let p = |s: &str| d.join(s).to_string_lossy().into_owned();
        let root = d.to_string_lossy().into_owned();
        assert!(at(&["--ro-bind", "/", "/"]) < at(&["--ro-bind", &root, &root]));
        assert!(at(&["--ro-bind", &root, &root]) < at(&["--tmpfs", &p("state")]));
        assert!(at(&["--tmpfs", &p("state")]) < at(&["--bind", &p("state/ws"), &p("state/ws")]));
        at(&["--ro-bind", "/empty", &p("secret")]);
        at(&["--remount-ro", &p("state")]);
        for flag in ["--unshare-pid", "--new-session", "--die-with-parent"] {
            at(&[flag]);
        }
        assert_eq!(args.last().unwrap(), "--");

        // The same for macOS, where the last rule wins.
        let text = profile(&m);
        let line = |s: &str| text.find(s).unwrap_or_else(|| panic!("{s}\n{text}"));
        let p = |s: &str| p(s).replace('\\', "\\\\"); // paths of Windows, where the tests run too
        assert!(
            line("(deny file-write*)\n") < line(&format!("(deny file-read* file-write* (subpath \"{}\"))", p("state")))
        );
        assert!(
            line(&format!("(deny file-read* file-write* (subpath \"{}\"))", p("state")))
                < line(&format!("(allow file-read* file-write* (subpath \"{}\"))", p("state/ws")))
        );
    }

    #[test]
    fn secrets_of_the_environment_are_told_apart() {
        for name in ["GITHUB_TOKEN", "AWS_PROFILE", "NPM_TOKEN", "DB_PASSWORD", "SSH_AUTH_SOCK", "FORGETRAIN_HOME"] {
            assert!(sensitive(name), "{name}");
        }
        for name in ["PATH", "HOME", "LANG", "HTTPS_PROXY", "CARGO_HOME", "JAVA_HOME", "CI"] {
            assert!(!sensitive(name), "{name}");
        }
        assert!(login_var("claude", "ANTHROPIC_API_KEY"));
        assert!(!login_var("claude", "OPENAI_API_KEY"));
        assert!(!login_var("codex", "GITHUB_TOKEN"));
    }

    #[test]
    fn git_configuration_is_passed_without_credentials() {
        let text = "[remote \"origin\"]\n\turl = https://me:tok@github.com/a/b\n[http]\n\textraheader = AUTHORIZATION: x\n\
                    [remote \"s\"]\n\turl = ssh://git@host/a\n[user]\n\temail = a@b.c\n";
        let clean = without_credentials(text);
        assert!(clean.contains("url = https://github.com/a/b\n"), "{clean}");
        assert!(clean.contains("ssh://git@host/a") && clean.contains("a@b.c"), "{clean}");
        assert!(!clean.contains("AUTHORIZATION") && !clean.contains("tok"), "{clean}");
    }

    #[test]
    fn only_known_filters_are_trusted() {
        for ok in ["git-lfs clean -- %f", "git lfs smudge %f", "\"/usr/bin/git-crypt\" clean", "nbstripout"] {
            assert!(trusted_driver(ok), "{ok}");
        }
        for bad in ["./tools/clean.sh", "sh -c x", "node clean.js", "git-lfs clean; ./x", "tools/git-lfs", "git foo"] {
            assert!(!trusted_driver(bad), "{bad}");
        }
    }
}
