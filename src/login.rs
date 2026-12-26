//! Web login of agent accounts, for users who cannot type in the server's terminal: runs the
//! provider CLI's headless login on this computer, offers its verification URL and one-time code to
//! the dashboard and passes a pasted code back to the CLI.
//!
//! The CLI's output may carry secrets: it is kept in memory only, never logged, and redacted before
//! it is shown.

use crate::accounts::{self, Account};
use crate::procs::platform;
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the user has to finish a login (Codex's one-time code lasts this long).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Output kept per login.
const BUFFER: usize = 128 * 1024;
/// Characters of output shown in the dashboard.
const SHOWN: usize = 3000;
/// What Copilot CLI asks on a computer without a system keychain; declining cancels the login.
const PLAINTEXT_PROMPT: &str = "Store token in plaintext config file?";
/// Time a CLI gets to finish once its login has appeared.
const SETTLE: Duration = Duration::from_secs(3);

/// Whether the account can be logged in from the dashboard.
pub fn supported(a: &Account) -> bool {
    !a.has_api_key
        && match a.provider.as_str() {
            "claude" | "codex" | "grok" | "copilot" => true,
            // Needs a pseudo-terminal.
            "antigravity" => cfg!(unix),
            _ => false,
        }
}

/// How to run a provider's login.
pub struct Flow {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Run in a pseudo-terminal (the CLI only logs in interactively).
    pub terminal: bool,
}

pub fn flow(a: &Account) -> Result<Flow> {
    if a.has_api_key {
        bail!("account '{}' uses an API key: there is nothing to log in", a.name);
    }
    if !supported(a) {
        let command = accounts::login_command(a).unwrap_or_default();
        bail!("{} cannot be logged in from the dashboard here; run on the server's computer: {command}", a.provider);
    }
    let mut env = accounts::env_for(a);
    let (program, args): (&str, Vec<&str>) = match a.provider.as_str() {
        // Prints the URL and accepts the code it shows; `claude /login` needs the full terminal UI.
        "claude" => {
            if cfg!(unix) {
                env.push(("BROWSER".into(), "true".into())); // do not open one on the server
            }
            ("claude", vec!["auth", "login", "--claudeai"])
        }
        "codex" => ("codex", vec!["login", "--device-auth"]),
        "grok" => ("grok", vec!["login", "--device-auth"]),
        "copilot" => ("copilot", vec!["login", "--device-code"]),
        // The interactive CLI: its headless mode gives up on a login after a minute. As over SSH, it
        // then prints the URL instead of opening a browser and keeps the login in a file.
        _ => {
            env.extend(accounts::antigravity_file_login());
            ("agy", vec![])
        }
    };
    let args = accounts::args_for(a).into_iter().chain(args.into_iter().map(String::from)).collect();
    let program = which::which(program).with_context(|| {
        format!("'{program}' is not installed on the server (install it under Agent CLIs in ForgeTrain settings)")
    })?;
    // Copilot may ask a yes/no question after the authorization, which needs a terminal where there is one.
    let terminal = a.provider == "antigravity" || (a.provider == "copilot" && cfg!(unix));
    Ok(Flow { program, args, env, terminal })
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    #[default]
    Running,
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
}

/// A login as the dashboard sees it.
#[derive(Debug, Clone, Serialize)]
pub struct View {
    pub account: String,
    pub status: Status,
    pub running: bool,
    pub url: Option<String>,
    pub code: Option<String>,
    /// The CLI asks for a code to be pasted back.
    pub needs_input: bool,
    pub input_sent: bool,
    /// Redacted end of the CLI's output (empty for terminal UIs).
    pub output: String,
    pub error: Option<String>,
    pub expires_in_secs: u64,
}

#[derive(Default)]
struct Progress {
    output: Vec<u8>,
    status: Status,
    url: Option<String>,
    code: Option<String>,
    needs_input: bool,
    /// What the user pasted, to keep it out of the output.
    sent: Vec<String>,
    error: Option<String>,
}

struct Session {
    account: String,
    terminal: bool,
    deadline: Instant,
    cancel: AtomicBool,
    progress: Mutex<Progress>,
    input: Mutex<Box<dyn Write + Send>>,
}

impl Session {
    fn view(&self) -> View {
        let p = self.progress.lock().unwrap();
        let output = if self.terminal {
            String::new()
        } else {
            let text = redact(&plain(&p.output), &p.sent);
            let lines: Vec<&str> = text.lines().map(str::trim_end).filter(|l| !l.is_empty()).collect();
            let text = lines.join("\n");
            let skip = text.chars().count().saturating_sub(SHOWN);
            text.chars().skip(skip).collect()
        };
        let running = p.status == Status::Running;
        View {
            account: self.account.clone(),
            status: p.status,
            running,
            url: p.url.clone(),
            code: p.code.clone(),
            needs_input: running && p.needs_input,
            input_sent: !p.sent.is_empty(),
            output,
            error: p.error.clone(),
            expires_in_secs: if running {
                self.deadline.saturating_duration_since(Instant::now()).as_secs()
            } else {
                0
            },
        }
    }

    fn running(&self) -> bool {
        self.progress.lock().unwrap().status == Status::Running
    }

    /// Cancel and wait for the CLI to be stopped.
    fn stop(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        let start = Instant::now();
        while self.running() && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// The logins started by this server, by account id.
#[derive(Default)]
pub struct Logins(Mutex<HashMap<String, Arc<Session>>>);

impl Logins {
    fn get(&self, id: &str) -> Option<Arc<Session>> {
        self.0.lock().unwrap().get(id).cloned()
    }

    /// Start logging `a` in, or return its login already in progress.
    pub fn start(&self, a: &Account, flow: Flow, timeout: Duration) -> Result<View> {
        let mut all = self.0.lock().unwrap();
        if let Some(s) = all.get(&a.id).filter(|s| s.running()) {
            return Ok(s.view());
        }
        let session = launch(a, flow, timeout)?;
        all.insert(a.id.clone(), Arc::clone(&session));
        Ok(session.view())
    }

    pub fn view(&self, id: &str) -> Option<View> {
        self.get(id).map(|s| s.view())
    }

    pub fn running(&self, id: &str) -> bool {
        self.get(id).is_some_and(|s| s.running())
    }

    /// Give the CLI the code the user pasted.
    pub fn send(&self, id: &str, text: &str) -> Result<View> {
        let s = self.get(id).filter(|s| s.running()).context("no login is in progress for this account")?;
        let text = text.trim();
        if text.is_empty() || text.len() > 4096 || text.chars().any(char::is_control) {
            bail!("paste the code as a single line");
        }
        s.progress.lock().unwrap().sent.push(text.to_string());
        let mut input = s.input.lock().unwrap();
        let mut write = |bytes: &[u8]| input.write_all(bytes).and_then(|()| input.flush());
        let written = if s.terminal {
            // A terminal UI takes an Enter arriving with the text as part of a paste.
            write(text.as_bytes()).and_then(|()| {
                std::thread::sleep(Duration::from_millis(300));
                write(b"\r")
            })
        } else {
            write(format!("{text}\n").as_bytes())
        };
        written.context("the login command no longer accepts input")?;
        drop(input);
        Ok(s.view())
    }

    /// Stop a login; false if none was running.
    pub fn cancel(&self, id: &str) -> bool {
        let Some(s) = self.get(id).filter(|s| s.running()) else { return false };
        s.stop();
        true
    }

    pub fn cancel_all(&self) {
        let all: Vec<Arc<Session>> = self.0.lock().unwrap().values().cloned().collect();
        for s in all {
            s.stop();
        }
    }
}

type Pipes = (Child, Box<dyn Write + Send>, Vec<Box<dyn Read + Send>>);

fn spawn_piped(mut cmd: Command) -> Result<Pipes> {
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    platform::prepare(&mut cmd, None);
    let mut child = cmd.spawn()?;
    let input = Box::new(child.stdin.take().expect("stdin piped"));
    let out = Box::new(child.stdout.take().expect("stdout piped"));
    let err = Box::new(child.stderr.take().expect("stderr piped"));
    Ok((child, input, vec![out, err]))
}

#[cfg(unix)]
fn spawn_terminal(mut cmd: Command) -> Result<Pipes> {
    use std::fs::File;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;

    let (mut master, mut slave) = (-1, -1);
    // Very wide, so that the verification URL stays on one line.
    let mut size = libc::winsize { ws_row: 50, ws_col: 4000, ws_xpixel: 0, ws_ypixel: 0 };
    // A raw pointer: macOS declares the size mutable, Linux does not.
    let size = std::ptr::addr_of_mut!(size);
    // SAFETY: openpty writes the two descriptors and reads `size`; the name and termios may be null.
    let opened = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), size) };
    if opened != 0 {
        return Err(std::io::Error::last_os_error()).context("opening a pseudo-terminal");
    }
    // SAFETY: both descriptors were just opened and nothing else owns them.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [&master, &slave] {
        // SAFETY: sets a flag on a descriptor we own. Other children must not inherit the terminal.
        unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    cmd.env("TERM", "xterm-256color").stdin(slave.try_clone()?).stdout(slave.try_clone()?).stderr(slave);
    // SAFETY: only async-signal-safe system calls run between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            // A new session (and process group, for kill_tree) with the terminal as its controlling one.
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn()?;
    drop(cmd); // closes our copies of the terminal's other end
    let master = File::from(master);
    let reader = Box::new(master.try_clone()?);
    Ok((child, Box::new(master), vec![reader]))
}

#[cfg(not(unix))]
fn spawn_terminal(_: Command) -> Result<Pipes> {
    bail!("logins that need a terminal are not supported on this system; log in on the server's computer")
}

fn launch(a: &Account, flow: Flow, timeout: Duration) -> Result<Arc<Session>> {
    // A directory of this user's, with nothing for the CLI to pick up.
    let cwd = a.home.as_ref().map(PathBuf::from).unwrap_or_else(|| crate::server::hub_dir().join("login"));
    std::fs::create_dir_all(&cwd).with_context(|| format!("creating {}", cwd.display()))?;
    // A login that was already there only counts once it has been written again.
    let before = (accounts::login_ready(a), credential_stamp(a));
    let mut cmd = Command::new(&flow.program);
    cmd.args(&flow.args).current_dir(&cwd).env_remove("CLAUDECODE").env_remove("CLAUDE_CODE_ENTRYPOINT");
    for var in accounts::env_remove_for(a) {
        cmd.env_remove(var);
    }
    cmd.envs(flow.env.iter().map(|(k, v)| (k, v)));
    let spawned = if flow.terminal { spawn_terminal(cmd) } else { spawn_piped(cmd) };
    let (child, input, outputs) = spawned.with_context(|| format!("starting {}", flow.program.display()))?;
    let session = Arc::new(Session {
        account: a.name.clone(),
        terminal: flow.terminal,
        deadline: Instant::now() + timeout,
        cancel: AtomicBool::new(false),
        progress: Mutex::new(Progress::default()),
        input: Mutex::new(input),
    });
    let readers: Vec<_> = outputs
        .into_iter()
        .map(|mut r| {
            let s = Arc::clone(&session);
            std::thread::spawn(move || {
                let mut chunk = [0u8; 4096];
                // A terminal reports an error rather than the end once the CLI is gone.
                while let Ok(n @ 1..) = r.read(&mut chunk) {
                    let mut p = s.progress.lock().unwrap();
                    p.output.extend_from_slice(&chunk[..n]);
                    let excess = p.output.len().saturating_sub(BUFFER);
                    p.output.drain(..excess);
                }
            })
        })
        .collect();
    let (s, a) = (Arc::clone(&session), a.clone());
    std::thread::spawn(move || supervise(&s, &a, child, readers, before));
    Ok(session)
}

fn credential_stamp(a: &Account) -> Option<std::time::SystemTime> {
    accounts::credential_file(a).and_then(|f| f.metadata().ok()).and_then(|m| m.modified().ok())
}

/// Follow the login until the account is ready, the CLI exits, or it is cancelled or too slow.
fn supervise(
    s: &Session,
    a: &Account,
    mut child: Child,
    readers: Vec<std::thread::JoinHandle<()>>,
    before: (bool, Option<std::time::SystemTime>),
) {
    let mut ready_since: Option<Instant> = None;
    let mut menu_since: Option<Instant> = None;
    let mut menu_answered = false;
    let mut consent_given = false;
    let (status, error) = loop {
        if s.cancel.load(Ordering::SeqCst) {
            break (Status::Cancelled, None);
        }
        // Before looking for the login: a CLI that exited has written it already.
        let exited = child.try_wait();
        let (menu, rejected) = scan(s);
        // Antigravity first asks how to log in; Enter picks the preselected Google account.
        if s.terminal
            && menu
            && !menu_answered
            && menu_since.get_or_insert_with(Instant::now).elapsed() >= Duration::from_millis(700)
        {
            menu_answered = true;
            let mut input = s.input.lock().unwrap();
            let _ = input.write_all(b"\r").and_then(|()| input.flush());
        }
        // Without a keychain Copilot can only keep the token in a file of the account's directory (as the
        // other CLIs do): answer yes, which the user asked for by logging in here.
        if a.provider == "copilot"
            && !consent_given
            && plain(&s.progress.lock().unwrap().output).contains(PLAINTEXT_PROMPT)
        {
            consent_given = true;
            let mut input = s.input.lock().unwrap();
            let yes: &[u8] = if s.terminal { b"y\r" } else { b"y\n" };
            let _ = input.write_all(yes).and_then(|()| input.flush());
        }
        let ready = accounts::login_ready(a);
        if ready && (!before.0 || credential_stamp(a) != before.1) {
            if matches!(exited, Ok(Some(_))) || ready_since.get_or_insert_with(Instant::now).elapsed() >= SETTLE {
                break (Status::Succeeded, None);
            }
        } else if let Some(why) = rejected {
            break (Status::Failed, Some(why));
        } else {
            match exited {
                Ok(Some(code)) => {
                    // Let the readers collect the CLI's last words.
                    let start = Instant::now();
                    while !readers.iter().all(|r| r.is_finished()) && start.elapsed() < Duration::from_secs(1) {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    scan(s);
                    if code.success() && ready {
                        break (Status::Succeeded, None);
                    }
                    let p = s.progress.lock().unwrap();
                    let text = redact(&plain(&p.output), &p.sent);
                    let last = text.lines().rev().map(str::trim).find(|l| !l.is_empty()).filter(|_| !s.terminal);
                    let why = format!(
                        "the login command ended ({code}) without logging in{}",
                        last.map(|l| format!(": {}", l.chars().take(300).collect::<String>())).unwrap_or_default()
                    );
                    break (Status::Failed, Some(why));
                }
                Err(e) => break (Status::Failed, Some(format!("waiting for the login command: {e}"))),
                Ok(None) => {}
            }
        }
        if Instant::now() >= s.deadline {
            break (Status::TimedOut, Some("the login was not completed in time; start it again".into()));
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    // An exited child was reaped: killing it again could hit an unrelated process group.
    if matches!(child.try_wait(), Ok(None)) {
        platform::kill_tree(&mut child);
    }
    let mut p = s.progress.lock().unwrap();
    p.status = status;
    p.error = error;
}

/// Update the prompt found in the output. Returns whether a login method menu is shown, and the
/// error of a terminal UI that rejected the pasted code (it stays open).
fn scan(s: &Session) -> (bool, Option<String>) {
    let mut p = s.progress.lock().unwrap();
    let text = plain(&p.output);
    if p.url.is_none() {
        p.url = find_url(&text);
    }
    if p.code.is_none() {
        p.code = find_code(&text).or_else(|| p.url.as_deref().and_then(url_code));
    }
    let lower = text.to_ascii_lowercase();
    p.needs_input |= lower.contains("paste") && lower.contains("code");
    let rejected = (s.terminal && !p.sent.is_empty())
        .then(|| text.lines().find_map(|l| l.find("Got an error:").map(|at| &l[at..])))
        .flatten()
        .map(|l| redact(l.trim(), &p.sent).chars().take(300).collect());
    (text.contains("Select login method"), rejected)
}

/// Output without terminal escape sequences; cursor movements become spaces or line breaks.
fn plain(output: &[u8]) -> String {
    let text = String::from_utf8_lossy(output);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                // Control sequence: parameters, then a final byte.
                Some('[') => {
                    if let Some(f) = chars.by_ref().find(|c| ('\x40'..='\x7e').contains(c)) {
                        match f {
                            'H' | 'f' | 'B' | 'E' | 'd' => out.push('\n'),
                            'C' | 'G' => out.push(' '),
                            _ => {}
                        }
                    }
                }
                // Strings (window titles, hyperlinks...) ended by BEL or ESC \.
                Some(']' | 'P' | '_' | '^') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                Some('(' | ')') => {
                    chars.next();
                }
                _ => {}
            },
            '\r' | '\n' => out.push('\n'),
            '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// The verification URL: the first complete https URL, preferring one that looks like a login.
fn find_url(text: &str) -> Option<String> {
    let urls: Vec<&str> = text
        .match_indices("https://")
        .filter_map(|(at, _)| {
            let rest = &text[at..];
            // Without anything after it, the URL may still be arriving.
            let end = rest.find(|c: char| !c.is_ascii_graphic() || matches!(c, '"' | '\'' | '<' | '>'))?;
            Some(rest[..end].trim_end_matches(['.', ',', ')', ']']))
        })
        .collect();
    let login = |u: &&&str| ["auth", "device", "login"].iter().any(|k| u.contains(k));
    urls.iter().find(login).or_else(|| urls.first()).map(|u| u.to_string())
}

/// A device code such as `ABCD-1234`, alone on its line or on a line mentioning a code.
fn find_code(text: &str) -> Option<String> {
    let is_code = |w: &str| {
        let parts: Vec<&str> = w.split('-').collect();
        (2..=3).contains(&parts.len())
            && parts
                .iter()
                .all(|p| (3..=8).contains(&p.len()) && p.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()))
    };
    // Only complete lines.
    let complete = &text[..text.rfind('\n')?];
    complete.lines().map(str::trim).find_map(|line| {
        let mentions = line.to_ascii_lowercase().contains("code");
        line.split_whitespace()
            .map(|w| w.trim_matches(|c: char| !c.is_ascii_alphanumeric()))
            .find(|w| (mentions || *w == line) && is_code(w))
            .map(str::to_string)
    })
}

fn url_code(url: &str) -> Option<String> {
    url.split(['?', '&']).find_map(|p| p.strip_prefix("user_code=")).map(str::to_string)
}

/// Hide anything that looks like a token or key, and what the user pasted.
pub fn redact(text: &str, pasted: &[String]) -> String {
    let mut text = text.to_string();
    for s in pasted.iter().filter(|s| s.len() >= 4) {
        text = text.replace(s.as_str(), "***");
    }
    text.split_inclusive(char::is_whitespace)
        .map(|word| match word.find("https://").or_else(|| word.find("http://")) {
            Some(at) => redact_run(&word[..at]) + &redact_url(&word[at..]),
            None => redact_run(word),
        })
        .collect()
}

/// A URL stays usable (it is what the user opens); only parameters carrying secrets are hidden.
fn redact_url(url: &str) -> String {
    const SECRET: &[&str] =
        &["access_token", "refresh_token", "id_token", "token", "client_secret", "api_key", "key", "code"];
    let mut out = String::with_capacity(url.len());
    for piece in url.split_inclusive(['?', '&', '#']) {
        let body = piece.trim_end_matches(['?', '&', '#']);
        match body.split_once('=') {
            Some((k, _)) if SECRET.contains(&k) => {
                out.push_str(k);
                out.push_str("=***");
                out.push_str(&piece[body.len()..]);
            }
            _ => out.push_str(piece),
        }
    }
    out
}

fn redact_run(text: &str) -> String {
    let token = |c: char| c.is_ascii_alphanumeric() || "_-./+~#".contains(c);
    let secret = |s: &str| {
        let known = ["sk-", "xai-", "AIza", "ya29.", "1//", "4/0", "ghp_", "gho_", "github_pat_", "eyJ"];
        (s.len() >= 12 && known.iter().any(|p| s.starts_with(p)))
            || (s.len() >= 24
                && !s.starts_with('/')
                && s.chars().any(|c| c.is_ascii_digit())
                && s.chars().any(|c| c.is_ascii_alphabetic()))
    };
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let end = rest.find(|c| !token(c)).unwrap_or(rest.len());
        let (run, tail) = rest.split_at(end);
        out.push_str(if secret(run) { "***" } else { run });
        let mut tail = tail.chars();
        out.extend(tail.next());
        rest = tail.as_str();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompts_of_each_cli() {
        let codex = "1. Open this link in your browser and sign in to your account\n   \
                     \x1b[94mhttps://auth.openai.com/codex/device\x1b[0m\n\n\
                     2. Enter this one-time code \x1b[90m(expires in 15 minutes)\x1b[0m\n   \x1b[94m94NB-P9E1M\x1b[0m\n";
        let text = plain(codex.as_bytes());
        assert_eq!(find_url(&text).as_deref(), Some("https://auth.openai.com/codex/device"));
        assert_eq!(find_code(&text).as_deref(), Some("94NB-P9E1M"));

        let grok = "To sign in, open this URL in your browser:\n\n  \
                    https://accounts.x.ai/oauth2/device?user_code=7VVB-ACT2\n\nConfirm this code in your browser:\n\n  7VVB-ACT2\n";
        assert_eq!(find_url(grok).as_deref(), Some("https://accounts.x.ai/oauth2/device?user_code=7VVB-ACT2"));
        assert_eq!(find_code(grok).as_deref(), Some("7VVB-ACT2"));

        // A hyperlink wraps the visible URL; the cursor moves instead of printing line breaks.
        let tui = "Open the URL below:\x1b[3;2H\x1b]8;;https://accounts.google.com/o/oauth2/auth?state=a\x07\
                   https://accounts.google.com/o/oauth2/auth?state=a\x1b]8;;\x1b\\\x1b[5;2Hpaste it below";
        let text = plain(tui.as_bytes());
        assert_eq!(find_url(&text).as_deref(), Some("https://accounts.google.com/o/oauth2/auth?state=a"));
        assert_eq!(find_code(&text), None);

        assert_eq!(find_url("visit: https://claude.ai/oauth/auth"), None, "may be incomplete");
        assert_eq!(find_code("hashed with SHA-256 and UTF-8\n"), None);
    }

    #[test]
    fn output_is_redacted() {
        let pasted = vec!["my-pasted-code".to_string()];
        let out = redact(
            "token: sk-ant-oat01-abcdefgh\nAuthorization: Bearer abc123def456ghi789jkl012mno\n\
             got my-pasted-code\nhttps://x.test/cb?state=s1&code=SECRET&access_token=T0K\n\
             Enter this one-time code 94NB-P9E1M\nrefresh=1//0gabcdefghijkl",
            &pasted,
        );
        for secret in ["sk-ant", "abc123def456", "my-pasted-code", "SECRET", "T0K", "0gabcdef"] {
            assert!(!out.contains(secret), "{secret} in {out}");
        }
        assert!(out.contains("94NB-P9E1M") && out.contains("state=s1"), "{out}");
    }

    /// Antigravity: a login menu, a URL and a pasted code, all in a terminal.
    #[cfg(unix)]
    #[test]
    fn terminal_login_picks_the_method_and_pastes_the_code() {
        let d = tempfile::tempdir().unwrap();
        let script = r#"test -t 0 || exit 9
echo 'Select login method:'
read method
printf '\033]8;;https://accounts.example/o/oauth2/auth\007https://accounts.example/o/oauth2/auth\033]8;;\007\n'
echo 'copy the code displayed in the browser and paste it below:'
read code
[ "$code" = good-code ] || { echo "Got an error: bad code"; sleep 30; }
mkdir -p "$1/antigravity-cli" && echo '{}' > "$1/antigravity-cli/antigravity-oauth-token"
sleep 30
"#;
        let store = accounts::Accounts::open(&d.path().join("a.sqlite3")).unwrap();
        let a = store
            .add(&accounts::NewAccount { name: "g".into(), provider: "antigravity".into(), ..Default::default() })
            .unwrap();
        let home = a.home.clone().unwrap();
        let logins = Logins::default();
        let wait = |done: &dyn Fn(&View) -> bool| {
            let start = Instant::now();
            loop {
                let v = logins.view(&a.id).unwrap();
                if done(&v) {
                    return v;
                }
                assert!(start.elapsed() < Duration::from_secs(20), "{v:?}");
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        for (code, status) in [("bad-code", Status::Failed), ("good-code", Status::Succeeded)] {
            let flow = Flow {
                program: "sh".into(),
                args: vec!["-c".into(), script.into(), "agy".into(), home.clone()],
                env: vec![],
                terminal: true,
            };
            logins.start(&a, flow, Duration::from_secs(60)).unwrap();
            let v = wait(&|v| v.needs_input && v.url.is_some());
            assert_eq!(v.url.as_deref(), Some("https://accounts.example/o/oauth2/auth"));
            logins.send(&a.id, code).unwrap();
            let v = wait(&|v| !v.running);
            assert_eq!(v.status, status, "{v:?}");
            assert!(v.output.is_empty());
        }
        assert!(accounts::login_ready(&a));
        assert!(logins.send(&a.id, "late").is_err());
    }
}
