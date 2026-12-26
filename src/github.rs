//! The GitHub account ForgeTrain uses, linked through the GitHub CLI (`gh`) or a pasted token.
//!
//! Like agent accounts it belongs to the user, not to a repository. A pasted token is kept in the
//! per-user ForgeTrain directory (`server::hub_dir()`) and handed to child processes as `GH_TOKEN`.
//! Nothing here ever prints a token.

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde_json::Value;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

pub const HOST: &str = "github.com";
/// Scopes of a classic token needed for pushes, pull requests and issues (`project` only for boards).
pub const REQUIRED_SCOPES: &[&str] = &["repo", "read:org"];
/// Told to the user whenever a GitHub feature is used without a working login.
pub const LINK_HINT: &str =
    "link GitHub in ForgeTrain settings (dashboard) or run 'forgetrain github login' (or 'forgetrain github token')";

const TIMEOUT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------- stored token

fn token_file() -> PathBuf {
    crate::server::hub_dir().join("github-token")
}

pub fn stored_token() -> Option<String> {
    let t = std::fs::read_to_string(token_file()).ok()?.trim().to_string();
    Some(t).filter(|t| !t.is_empty())
}

/// Write the token readable by this user only (on Windows the hub directory's ACL does that).
fn store_token(token: &str) -> Result<()> {
    let path = token_file();
    write_secret(&path, token).with_context(|| format!("storing the token in {}", path.display()))
}

/// Atomically write a secret to a file readable by this user only, creating its directory.
pub(crate) fn write_secret(path: &Path, secret: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options.open(&tmp).and_then(|mut f| f.write_all(secret.as_bytes()));
    written.and_then(|()| std::fs::rename(&tmp, path)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// Delete the stored token; false if there was none.
fn forget_token() -> Result<bool> {
    match std::fs::remove_file(token_file()) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).context("removing the stored GitHub token"),
    }
}

fn env_token() -> Option<String> {
    ["GH_TOKEN", "GITHUB_TOKEN"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
}

/// Environment handing the stored token to a child process.
pub fn child_env() -> Vec<(String, String)> {
    stored_token().map(|t| vec![("GH_TOKEN".to_string(), t)]).unwrap_or_default()
}

/// `child_env`, plus (for git) configuration making HTTPS access to github.com use the stored token,
/// passed in the environment so no git configuration file is changed.
pub fn git_env() -> Vec<(String, String)> {
    let mut env = child_env();
    if env.is_empty() {
        return env;
    }
    let Some(gh) = program() else { return env };
    // The empty value drops the helpers configured before, which would be asked first.
    env.extend(helper_env(&[String::new(), credential_helper(&gh)]));
    env
}

/// The environment to clone `url` with: for github.com over HTTPS, the linked account (the stored
/// token, else the gh login after the credential helpers git already has).
pub fn clone_env(url: &str) -> Vec<(String, String)> {
    if !is_github_https(url) {
        return vec![];
    }
    if stored_token().is_some() {
        return git_env();
    }
    program().map(|gh| helper_env(&[credential_helper(&gh)])).unwrap_or_default()
}

fn credential_helper(gh: &Path) -> String {
    let gh = gh.to_string_lossy().replace('\\', "/").replace('\'', "'\\''");
    format!("!'{gh}' auth git-credential")
}

/// Environment adding credential helpers for github.com to the git configuration of a child process.
fn helper_env(values: &[String]) -> Vec<(String, String)> {
    let first: usize = std::env::var("GIT_CONFIG_COUNT").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut env = vec![("GIT_CONFIG_COUNT".to_string(), (first + values.len()).to_string())];
    for (i, value) in values.iter().enumerate() {
        let n = first + i;
        env.push((format!("GIT_CONFIG_KEY_{n}"), format!("credential.https://{HOST}.helper")));
        env.push((format!("GIT_CONFIG_VALUE_{n}"), value.clone()));
    }
    env
}

// ---------------------------------------------------------------- the GitHub CLI

/// Directory ForgeTrain downloads `gh` into when no package manager can install it.
fn download_dir() -> PathBuf {
    crate::server::hub_dir().join("gh")
}

/// The `gh` executable: `FORGETRAIN_GH` if set, else from PATH or where an install puts it.
pub fn program() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("FORGETRAIN_GH").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p)).filter(|p| p.is_file());
    }
    which::which("gh").ok().or_else(|| {
        // A server started before the install does not have it on its PATH.
        let fallback = if cfg!(windows) {
            PathBuf::from(std::env::var_os("ProgramFiles")?).join("GitHub CLI").join("gh.exe")
        } else {
            download_dir().join("bin").join("gh")
        };
        Some(fallback).filter(|p| p.is_file())
    })
}

/// Run `gh` in `repo` with the linked account and return its trimmed output.
pub fn run(repo: &Path, args: &[&str]) -> Result<String> {
    let gh = program().ok_or_else(|| {
        anyhow!("GitHub is not linked: the GitHub CLI 'gh' is not installed ({}); {LINK_HINT}", install_hint())
    })?;
    let mut cmd = Command::new(gh);
    cmd.current_dir(repo).args(args).stdin(Stdio::null()).envs(child_env());
    let out = cmd.output().context("running gh")?;
    if !out.status.success() {
        let what = args.first().unwrap_or(&"");
        let stderr = String::from_utf8_lossy(&out.stderr);
        if is_auth_error(out.status.code(), &stderr) {
            bail!("GitHub is not linked: {LINK_HINT} (gh {what} needs a valid login)");
        }
        bail!("gh {what} failed: {}", stderr.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `run` for reading what may be long or slow in coming: it does not wait for ever.
pub fn read(repo: &Path, args: &[&str]) -> Result<String> {
    let gh = program().ok_or_else(|| anyhow!("GitHub is not linked: the GitHub CLI 'gh' is not installed"))?;
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let env = [("GH_PROMPT_DISABLED".to_string(), "1".to_string())];
    let out = crate::procs::capture(&gh, &args, repo, &env, "", TIMEOUT)?;
    if out.code != Some(0) {
        if is_auth_error(out.code, &out.stderr) {
            bail!("GitHub is not linked: {LINK_HINT} (gh needs a valid login)");
        }
        let why = redact(out.stderr.trim());
        bail!("gh {} failed: {why}", args.first().map(|a| a.to_string_lossy()).unwrap_or_default());
    }
    Ok(out.stdout)
}

fn capture(gh: &Path, args: &[&str], env: &[(String, String)], input: &str) -> Result<crate::procs::Captured> {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let mut env = env.to_vec();
    env.push(("GH_PROMPT_DISABLED".into(), "1".into()));
    crate::procs::capture(gh, &args, &std::env::temp_dir(), &env, input, TIMEOUT)
}

fn version(gh: &Path) -> Option<String> {
    let out = capture(gh, &["--version"], &[], "").ok()?;
    out.stdout.lines().next()?.split_whitespace().nth(2).map(str::to_string)
}

/// Whether a failed `gh` command failed for lack of a valid login.
pub fn is_auth_error(code: Option<i32>, stderr: &str) -> bool {
    // gh exits with 4 when a command needs authentication.
    code == Some(4)
        || ["gh auth login", "HTTP 401", "Bad credentials", "not logged into any"].iter().any(|m| stderr.contains(m))
}

/// Remove anything that looks like a token from a message.
fn redact(text: &str) -> String {
    const PREFIXES: &[&str] = &["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_"];
    text.split(' ')
        .map(|w| if PREFIXES.iter().any(|p| w.contains(p)) { "***" } else { w })
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------- status

struct User {
    login: String,
    /// Empty for fine-grained tokens, which have permissions instead of scopes.
    scopes: Vec<String>,
}

fn parse_scopes(header: &str) -> Vec<String> {
    header.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
}

/// Parse the output of `gh api --include user`: response headers, then the JSON body.
fn parse_user(output: &str) -> Result<User> {
    let mut scopes = vec![];
    let mut offset = 0;
    for line in output.split_inclusive('\n') {
        if line.starts_with('{') {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("x-oauth-scopes")
        {
            scopes = parse_scopes(value);
        }
        offset += line.len();
    }
    let body: Value = serde_json::from_str(output[offset..].trim()).context("parsing the answer of gh api user")?;
    let login = body["login"].as_str().context("gh api user did not return a login")?.to_string();
    Ok(User { login, scopes })
}

/// Who `token` (default: whatever gh is logged in with) belongs to.
fn api_user(token: Option<&str>) -> Result<User> {
    let Some(gh) = program() else {
        let token = token.context("the GitHub CLI 'gh' is not installed")?;
        return rest_user(token);
    };
    let env: Vec<(String, String)> = token.map(|t| ("GH_TOKEN".to_string(), t.to_string())).into_iter().collect();
    let out = capture(&gh, &["api", "--include", "--hostname", HOST, "user"], &env, "")?;
    if out.code != Some(0) {
        if token.is_none() && env_token().is_none() && stored_token().is_none() && is_auth_error(out.code, &out.stderr)
        {
            bail!("not logged in to {HOST}");
        }
        let why = redact(out.stderr.trim().lines().next().unwrap_or("gh api user failed"));
        bail!("{why}");
    }
    parse_user(&out.stdout)
}

/// `api_user` without `gh`, through the REST API.
fn rest_user(token: &str) -> Result<User> {
    let agent: ureq::Agent =
        ureq::Agent::config_builder().timeout_global(Some(TIMEOUT)).http_status_as_error(false).build().into();
    let mut resp = agent
        .get("https://api.github.com/user")
        .header("User-Agent", concat!("forgetrain/", env!("CARGO_PKG_VERSION")))
        .header("Accept", "application/vnd.github+json")
        .header("Authorization", &format!("Bearer {token}"))
        .call()
        .map_err(|e| anyhow!("contacting api.github.com: {}", redact(&e.to_string())))?;
    if resp.status() != 200 {
        bail!("api.github.com answered HTTP {}", resp.status());
    }
    let scopes = resp.headers().get("x-oauth-scopes").and_then(|v| v.to_str().ok()).map(parse_scopes);
    let body: Value = resp.body_mut().read_json().context("reading the answer of api.github.com")?;
    let login = body["login"].as_str().context("api.github.com did not return a login")?.to_string();
    Ok(User { login, scopes: scopes.unwrap_or_default() })
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub gh_installed: bool,
    pub version: Option<String>,
    pub logged_in: bool,
    pub user: Option<String>,
    pub host: &'static str,
    pub scopes: Vec<String>,
    /// Required scopes a classic token lacks.
    pub missing_scopes: Vec<&'static str>,
    /// "gh" (its own login), "GH_TOKEN" (environment, also GITHUB_TOKEN) or "stored" (pasted token).
    pub token_source: Option<&'static str>,
    pub error: Option<String>,
}

fn missing_scopes(scopes: &[String]) -> Vec<&'static str> {
    if scopes.is_empty() {
        return vec![];
    }
    let has = |s: &str| scopes.iter().any(|x| x == s);
    REQUIRED_SCOPES
        .iter()
        .copied()
        .filter(|r| !(has(r) || *r == "read:org" && (has("write:org") || has("admin:org"))))
        .collect()
}

pub fn status() -> Status {
    let gh = program();
    let stored = stored_token();
    // A token pasted into ForgeTrain wins over the environment, which wins over gh's own login.
    let source = if stored.is_some() {
        "stored"
    } else if env_token().is_some() {
        "GH_TOKEN"
    } else {
        "gh"
    };
    let mut s = Status {
        gh_installed: gh.is_some(),
        version: gh.as_deref().and_then(version),
        logged_in: false,
        user: None,
        host: HOST,
        scopes: vec![],
        missing_scopes: vec![],
        token_source: Some(source).filter(|s| *s != "gh"),
        error: None,
    };
    // Without gh, a token can still be checked through the REST API.
    let token = if gh.is_none() { stored.or_else(env_token) } else { None };
    match api_user(token.as_deref()) {
        Ok(u) => {
            s.logged_in = true;
            s.missing_scopes = missing_scopes(&u.scopes);
            s.user = Some(u.login);
            s.scopes = u.scopes;
            s.token_source = Some(source);
        }
        Err(e) => s.error = Some(format!("{e:#}")),
    }
    s
}

// ---------------------------------------------------------------- linking

/// Validate a pasted token and store it.
pub fn link_token(token: &str) -> Result<()> {
    let token = token.trim();
    if token.is_empty() || !token.chars().all(|c| c.is_ascii_graphic()) {
        bail!("paste a single GitHub token (fine-grained or classic personal access token)");
    }
    api_user(Some(token))
        .map_err(|e| anyhow!("the token was not accepted: {}", format!("{e:#}").replace(token, "***")))?;
    store_token(token)
}

/// Unlink: delete the stored token or, without one, log gh out. Returns what was done.
pub fn logout() -> Result<String> {
    if forget_token()? {
        return Ok("Removed the stored GitHub token.".into());
    }
    if env_token().is_some() {
        bail!("GitHub is linked through the GH_TOKEN (or GITHUB_TOKEN) environment variable; unset it to unlink");
    }
    let gh = program().context("GitHub is not linked (the GitHub CLI 'gh' is not installed)")?;
    let mut args = vec!["auth", "logout", "--hostname", HOST];
    let mut out = capture(&gh, &args, &[], "Y\n")?;
    // With several accounts gh wants to be told which one: the active one.
    let user;
    if out.code != Some(0) && out.stderr.contains("--user") {
        user = api_user(None)?.login;
        args.extend(["--user", &user]);
        out = capture(&gh, &args, &[], "Y\n")?;
    }
    if out.code != Some(0) {
        bail!("gh auth logout failed: {}", redact(out.stderr.trim()));
    }
    Ok(format!("Logged the GitHub CLI out of {HOST}."))
}

/// `gh auth login` through the browser. Environment tokens are removed: gh refuses to log in with one.
fn login_command() -> Result<Command> {
    let gh = program().with_context(|| {
        format!("the GitHub CLI 'gh' is not installed; install it first ({}) or paste a token", install_hint())
    })?;
    let mut c = Command::new(gh);
    c.args(["auth", "login", "--hostname", HOST, "--git-protocol", "https", "--web"])
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN");
    Ok(c)
}

/// Log in on this terminal; gh shows the one-time code itself.
pub fn login_interactive() -> Result<()> {
    let status = login_command()?.status().context("running gh auth login")?;
    if !status.success() {
        bail!("gh auth login failed ({status})");
    }
    // The new login replaces a pasted token, which would otherwise keep taking precedence.
    forget_token()?;
    Ok(())
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct LoginState {
    pub running: bool,
    /// One-time code to enter at `url`.
    pub code: Option<String>,
    pub url: Option<String>,
    pub success: Option<bool>,
    pub error: Option<String>,
}

/// The one-time code and URL in the output of `gh auth login --web`.
fn parse_device_prompt(output: &str) -> (Option<String>, Option<String>) {
    let code = output.split_once("one-time code:").and_then(|(_, rest)| {
        let word = rest.split_whitespace().next()?;
        let valid = word.contains('-') && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        valid.then(|| word.to_string())
    });
    let url = output
        .split_whitespace()
        .find(|w| w.starts_with("https://") && w.contains("/login/device"))
        .map(|w| w.trim_end_matches(['.', ',']).to_string());
    (code, url)
}

/// A browser ("device") login running in the background; dropping it stops it.
pub struct DeviceLogin {
    child: Child,
    log: PathBuf,
    success: Option<bool>,
}

impl DeviceLogin {
    pub fn start() -> Result<Self> {
        let log = crate::server::hub_dir().join("github-login.log");
        let mut c = login_command()?;
        let _ = std::fs::remove_file(&log);
        let out = crate::procs::open_log(&log)?;
        c.env("GH_PROMPT_DISABLED", "1").stdin(Stdio::null()).stdout(out.try_clone()?).stderr(out);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            c.creation_flags(0x0800_0000);
        }
        let child = c.spawn().context("running gh auth login")?;
        Ok(DeviceLogin { child, log, success: None })
    }

    pub fn state(&mut self) -> LoginState {
        if self.success.is_none() {
            match self.child.try_wait() {
                Ok(None) => {}
                Ok(Some(st)) => {
                    self.success = Some(st.success());
                    if st.success() {
                        // The new login replaces a pasted token (see `login_interactive`).
                        let _ = forget_token();
                    }
                }
                Err(_) => self.success = Some(false),
            }
        }
        let output = crate::procs::tail(&self.log, 8 * 1024);
        let (code, url) = parse_device_prompt(&output);
        let error = (self.success == Some(false)).then(|| {
            let last = output.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or("no output");
            format!("gh auth login failed: {}", redact(last))
        });
        LoginState { running: self.success.is_none(), code, url, success: self.success, error }
    }
}

impl Drop for DeviceLogin {
    fn drop(&mut self) {
        if self.success.is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

// ---------------------------------------------------------------- installing gh

/// Download of the latest release into `$FORGETRAIN_GH_DIR` (no root needed), checksum verified.
const LINUX_INSTALL: &str = r#"set -eu
case "$(uname -m)" in
  x86_64|amd64) arch=amd64 ;; aarch64|arm64) arch=arm64 ;; armv6l|armv7l) arch=armv6 ;; i386|i686) arch=386 ;;
  *) echo "unsupported architecture $(uname -m)"; exit 1 ;;
esac
latest=$(curl -fsSL -o /dev/null -w '%{url_effective}' https://github.com/cli/cli/releases/latest)
v=${latest##*/v}
name="gh_${v}_linux_${arch}.tar.gz"
base="https://github.com/cli/cli/releases/download/v${v}"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
echo "Downloading $base/$name"
curl -fsSL -o "$tmp/$name" "$base/$name"
curl -fsSL -o "$tmp/checksums" "$base/gh_${v}_checksums.txt"
(cd "$tmp" && grep " $name\$" checksums | sha256sum -c -)
mkdir -p "$FORGETRAIN_GH_DIR"
tar -xzf "$tmp/$name" -C "$FORGETRAIN_GH_DIR" --strip-components=1
echo "Installed $FORGETRAIN_GH_DIR/bin/gh"
"#;

struct Installer {
    /// What the user is asked to confirm.
    description: String,
    command: &'static str,
}

fn installer() -> Option<Installer> {
    let found = |p: &str| which::which(p).is_ok();
    let run = |command: &'static str| Some(Installer { description: command.into(), command });
    if cfg!(windows) {
        if !found("winget") {
            return None;
        }
        run("winget install --id GitHub.cli -e --accept-source-agreements --accept-package-agreements")
    } else if cfg!(target_os = "macos") {
        if !found("brew") {
            return None;
        }
        run("brew install gh")
    } else if cfg!(target_os = "linux") && ["curl", "tar", "sha256sum"].iter().all(|p| found(p)) {
        Some(Installer {
            description: format!(
                "download the latest release from github.com/cli/cli into {}",
                download_dir().display()
            ),
            command: LINUX_INSTALL,
        })
    } else {
        None
    }
}

/// How ForgeTrain would install `gh` here, if it can.
pub fn install_description() -> Option<String> {
    installer().map(|i| i.description)
}

/// How to install `gh` by hand.
pub fn install_hint() -> &'static str {
    if cfg!(windows) {
        "winget install --id GitHub.cli, or https://cli.github.com"
    } else if cfg!(target_os = "macos") {
        "brew install gh, or https://cli.github.com"
    } else {
        "sudo apt install gh, or https://cli.github.com"
    }
}

/// Start installing `gh` in the background; output goes to `log`.
pub fn install(log: &Path) -> Result<Child> {
    let i = installer().with_context(|| format!("cannot install gh automatically here: {}", install_hint()))?;
    let env = [("FORGETRAIN_GH_DIR".to_string(), download_dir().to_string_lossy().into_owned())];
    crate::accounts::spawn_shell(i.command, log, &env)
}

// ---------------------------------------------------------------- git

fn is_github_https(url: &str) -> bool {
    url.trim()
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next())
        .is_some_and(|authority| authority.rsplit('@').next() == Some(HOST))
}

/// Explain a push to (or clone of) github.com over HTTPS that failed for lack of credentials.
pub fn push_error(remote_url: &str, error: anyhow::Error) -> anyhow::Error {
    let text = format!("{error:#}");
    let auth = ["could not read Username", "could not read Password", "Authentication failed", "returned error: 401"];
    if is_github_https(remote_url) && auth.iter().any(|m| text.contains(m)) {
        return error.context(format!(
            "GitHub is not linked (or git cannot use the login): {LINK_HINT}; with a gh login, also run \
             'gh auth setup-git'"
        ));
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_prompt_is_parsed() {
        let out = "! First copy your one-time code: 1A2B-C3D4\n\
                   Open this URL to continue in your web browser: https://github.com/login/device\n";
        let (code, url) = parse_device_prompt(out);
        assert_eq!(code.as_deref(), Some("1A2B-C3D4"));
        assert_eq!(url.as_deref(), Some("https://github.com/login/device"));
        assert_eq!(parse_device_prompt("! First copy your one-time code: "), (None, None));
    }

    #[test]
    fn user_and_scopes_are_parsed() {
        let u = parse_user("HTTP/2.0 200 OK\r\nX-Oauth-Scopes: gist, repo\r\n\r\n{\"login\":\"me\"}\n").unwrap();
        assert_eq!((u.login.as_str(), u.scopes.clone()), ("me", vec!["gist".to_string(), "repo".to_string()]));
        assert_eq!(missing_scopes(&u.scopes), ["read:org"]);
        assert!(missing_scopes(&["repo".into(), "admin:org".into()]).is_empty());
        assert!(missing_scopes(&[]).is_empty(), "fine-grained tokens have no scopes");
    }

    #[test]
    fn tokens_are_redacted() {
        assert_eq!(redact("bad token ghp_abc123 here"), "bad token *** here");
    }

    #[test]
    fn only_credential_failures_on_github_https_ask_to_link() {
        let fail = || anyhow!("git push failed: fatal: could not read Username for 'https://github.com'");
        let explained =
            |url: &str| format!("{:#}", push_error(url, fail())).contains("link GitHub in ForgeTrain settings");
        assert!(explained("https://github.com/o/r.git"));
        assert!(explained("https://user@github.com/o/r"));
        assert!(!explained("git@github.com:o/r.git"));
        assert!(!explained("https://github.com.example.org/o/r"));
        let other = push_error("https://github.com/o/r", anyhow!("git push failed: non-fast-forward"));
        assert!(!format!("{other:#}").contains("link GitHub"));
    }
}
