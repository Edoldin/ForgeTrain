//! Cross-platform child process supervision: logging, stdin prompts, timeouts and
//! cancellation that kill the entire process tree.

use anyhow::{Context, Result};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::{Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Exited(Option<i32>),
    TimedOut,
    Cancelled,
}

impl Outcome {
    #[allow(dead_code)]
    pub fn success(&self) -> bool {
        matches!(self, Outcome::Exited(Some(0)))
    }
}

pub struct Spec {
    pub program: OsString,
    pub args: Vec<OsString>,
    /// Windows only: argument string passed verbatim (used for `cmd /S /C "..."`).
    pub raw_args: Option<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<String>,
    pub stdin: Option<String>,
    /// Keep stdin open after `stdin`, for what [`run_talking`] says later.
    pub live: bool,
    pub log: PathBuf,
    pub timeout: Option<Duration>,
    /// Also end what it left running in the background (macOS: elsewhere the sandbox does).
    pub reap: bool,
    /// Also end what it started and still works in `cwd` when it is over, even from a process group
    /// of its own. What went elsewhere (build daemons serve other tasks too) is left alone.
    pub tidy: bool,
}

impl Spec {
    pub fn new(program: impl Into<OsString>, cwd: &Path, log: &Path) -> Self {
        Self {
            program: program.into(),
            args: vec![],
            raw_args: None,
            cwd: cwd.to_path_buf(),
            env: vec![],
            env_remove: vec![],
            stdin: None,
            live: false,
            log: log.to_path_buf(),
            timeout: None,
            reap: false,
            tidy: false,
        }
    }
}

/// Build a Spec that runs `command` through the configured (or platform default) shell.
pub fn shell_spec(shell: &[String], command: &str, cwd: &Path, log: &Path) -> Spec {
    if let Some((prog, rest)) = shell.split_first() {
        let mut s = Spec::new(prog, cwd, log);
        s.args = rest.iter().map(OsString::from).collect();
        s.args.push(command.into());
        return s;
    }
    if cfg!(windows) {
        let mut s = Spec::new("cmd.exe", cwd, log);
        // /S + outer quotes: cmd strips exactly the outer pair and runs the rest verbatim.
        s.raw_args = Some(format!("/D /S /C \"{command}\""));
        s
    } else {
        let mut s = Spec::new("sh", cwd, log);
        s.args = vec!["-c".into(), command.into()];
        s
    }
}

pub fn open_log(path: &Path) -> Result<File> {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    OpenOptions::new().create(true).append(true).open(path).with_context(|| format!("opening log {}", path.display()))
}

pub fn log_line(path: &Path, line: &str) {
    if let Ok(mut f) = open_log(path) {
        let _ = writeln!(f, "{line}");
    }
}

/// Supervised children alive right now: working directory and PID.
static RUNNING: Mutex<Vec<(PathBuf, u32)>> = Mutex::new(Vec::new());

/// PIDs of the supervised children (agents and checks) currently running in `cwd`.
pub fn running_in(cwd: &Path) -> Vec<u32> {
    RUNNING.lock().unwrap().iter().filter(|(d, _)| d == cwd).map(|(_, pid)| *pid).collect()
}

/// Lists a child in `RUNNING` until dropped.
struct Tracked(u32);

impl Tracked {
    fn new(cwd: &Path, pid: u32) -> Self {
        RUNNING.lock().unwrap().push((cwd.to_path_buf(), pid));
        Tracked(pid)
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        RUNNING.lock().unwrap().retain(|(_, pid)| *pid != self.0);
    }
}

/// Write `input` to a child's stdin on a separate thread, then close it. A child may exit without
/// reading it all: that must not raise SIGPIPE, which would kill the whole CLI.
fn feed_stdin(mut pipe: ChildStdin, input: String) -> JoinHandle<()> {
    std::thread::spawn(move || {
        platform::ignore_sigpipe(&pipe);
        let _ = pipe.write_all(input.as_bytes());
    })
}

/// What to tell a running child, see [`run_talking`].
pub enum Say {
    Nothing,
    Text(String),
    /// Close its stdin: nothing more comes.
    End,
}

/// Write to a child's stdin what is sent, on a thread of its own as it may take its time to read.
/// Closed when the sender is dropped.
fn talk_stdin(mut pipe: ChildStdin) -> Sender<String> {
    let (tx, rx) = channel::<String>();
    std::thread::spawn(move || {
        platform::ignore_sigpipe(&pipe);
        for text in rx {
            if pipe.write_all(text.as_bytes()).and_then(|_| pipe.flush()).is_err() {
                break;
            }
        }
    });
    tx
}

/// Run a supervised child. `should_stop` is polled a few times per second.
pub fn run(spec: Spec, should_stop: &dyn Fn() -> bool) -> Result<Outcome> {
    run_talking(spec, should_stop, &mut || Say::End)
}

/// Tells the processes of one run apart: every process started from it inherits the variable.
const RUN_VAR: &str = "FORGETRAIN_RUN";

/// End the processes that `pick` chooses, again until none is left: one may just have started another.
fn end_picked(what: sysinfo::ProcessRefreshKind, pick: &mut dyn FnMut(&sysinfo::Process) -> bool) -> usize {
    use sysinfo::{ProcessStatus, ProcessesToUpdate, System};
    let mut system = System::new();
    let mut ended = std::collections::HashSet::new();
    for _ in 0..5 {
        system.refresh_processes_specifics(ProcessesToUpdate::All, true, what.without_tasks());
        let found: Vec<_> = system
            .processes()
            .values()
            .filter(|p| p.pid().as_u32() != std::process::id())
            .filter(|p| !matches!(p.status(), ProcessStatus::Zombie | ProcessStatus::Dead))
            .filter(|p| pick(p) && p.kill())
            .map(|p| p.pid())
            .collect();
        if found.is_empty() {
            break;
        }
        ended.extend(found);
        std::thread::sleep(Duration::from_millis(100));
    }
    ended.len()
}

/// End every process that works in the throwaway worktree `ws`: what an agent leaves in the
/// background is often in no process group of ours any more.
pub fn end_leftovers(ws: &Path) -> usize {
    use sysinfo::{ProcessRefreshKind, UpdateKind};
    let ws = std::fs::canonicalize(ws).unwrap_or_else(|_| ws.to_path_buf());
    end_picked(ProcessRefreshKind::nothing().with_cwd(UpdateKind::Always), &mut |p| {
        p.cwd().is_some_and(|d| d.starts_with(&ws))
    })
}

/// Like [`end_leftovers`], but only what the run marked `mark` started: the user may have a shell or an
/// editor open in the worktree of a task.
fn end_marked(mark: &str, ws: &Path) -> usize {
    use sysinfo::{ProcessRefreshKind, UpdateKind};
    let ws = std::fs::canonicalize(ws).unwrap_or_else(|_| ws.to_path_buf());
    let var = format!("{RUN_VAR}={mark}");
    let what = ProcessRefreshKind::nothing().with_cwd(UpdateKind::Always).with_environ(UpdateKind::Always);
    end_picked(what, &mut |p| {
        p.cwd().is_some_and(|d| d.starts_with(&ws)) && p.environ().iter().any(|v| v.to_str() == Some(&var))
    })
}

/// Kill a child with all that descends from it, also what has a process group of its own (Claude Code
/// gives one to each command it runs).
fn kill_all(child: &mut std::process::Child) {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
    let mut system = System::new();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing().without_tasks());
    // By start time too: a number freed meanwhile may name another process.
    let mut known = std::collections::HashMap::new();
    let mut parents = vec![Pid::from_u32(child.id())];
    while let Some(parent) = parents.pop() {
        for p in system.processes().values().filter(|p| p.parent() == Some(parent)) {
            if known.insert(p.pid(), p.start_time()).is_none() {
                parents.push(p.pid());
            }
        }
    }
    platform::kill_tree(child);
    if !known.is_empty() {
        end_picked(ProcessRefreshKind::nothing(), &mut |p| known.get(&p.pid()) == Some(&p.start_time()));
    }
}

/// [`run`], asking `say` as often for what to write to the child's stdin (with [`Spec::live`]).
pub fn run_talking(mut spec: Spec, should_stop: &dyn Fn() -> bool, say: &mut dyn FnMut() -> Say) -> Result<Outcome> {
    if !spec.tidy {
        return supervise(spec, should_stop, say);
    }
    let mark = uuid::Uuid::new_v4().to_string();
    spec.env.push((RUN_VAR.into(), mark.clone()));
    let (cwd, log) = (spec.cwd.clone(), spec.log.clone());
    let outcome = supervise(spec, should_stop, say);
    let t = Instant::now();
    let ended = end_marked(&mark, &cwd);
    log_line(&log, &format!("DIAG-TIDY {:?} ended {ended}", t.elapsed()));
    if ended > 0 {
        log_line(&log, &format!("--- ended {ended} process(es) left running in the background"));
    }
    outcome
}

fn supervise(spec: Spec, should_stop: &dyn Fn() -> bool, say: &mut dyn FnMut() -> Say) -> Result<Outcome> {
    let log = open_log(&spec.log)?;
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args)
        .current_dir(&spec.cwd)
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log))
        .stdin(if spec.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .envs(crate::github::child_env());
    for k in &spec.env_remove {
        cmd.env_remove(k);
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    platform::prepare(&mut cmd, spec.raw_args.as_deref());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("starting {} in {}", Path::new(&spec.program).display(), spec.cwd.display()))?;
    let _tracked = Tracked::new(&spec.cwd, child.id());
    let mut talk = None;
    if let Some(input) = spec.stdin {
        let pipe = child.stdin.take().expect("stdin piped");
        // Not joined: a child that never reads stdin must not block supervision.
        if spec.live {
            let tx = talk_stdin(pipe);
            let _ = tx.send(input);
            talk = Some(tx);
        } else {
            feed_stdin(pipe, input);
        }
    }
    let start = Instant::now();
    let mut last_poll = Instant::now() - Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait()? {
            if spec.reap && cfg!(target_os = "macos") {
                platform::kill_tree(&mut child);
            }
            // A child killed as part of a shutdown/cancel (e.g. SIGTERM from systemd) is a stop, not a failure.
            if !status.success() && should_stop() {
                return Ok(Outcome::Cancelled);
            }
            return Ok(Outcome::Exited(status.code()));
        }
        if spec.timeout.is_some_and(|t| start.elapsed() >= t) {
            kill_all(&mut child);
            return Ok(Outcome::TimedOut);
        }
        if last_poll.elapsed() >= Duration::from_millis(500) {
            last_poll = Instant::now();
            if should_stop() {
                kill_all(&mut child);
                return Ok(Outcome::Cancelled);
            }
            while let Some(tx) = &talk {
                match say() {
                    Say::Nothing => break,
                    Say::Text(text) => drop(tx.send(text)),
                    Say::End => talk = None,
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub struct Captured {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Run a short-lived child with `input` on stdin, capturing stdout/stderr. The process tree is
/// killed if it exceeds `timeout`.
pub fn capture(
    program: &Path,
    args: &[OsString],
    cwd: &Path,
    env: &[(String, String)],
    input: &str,
    timeout: Duration,
) -> Result<Captured> {
    use std::io::Read;
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.envs(crate::github::child_env());
    for (k, v) in env {
        cmd.env(k, v);
    }
    platform::prepare(&mut cmd, None);
    let mut child = cmd.spawn().with_context(|| format!("starting {}", program.display()))?;
    let writer = feed_stdin(child.stdin.take().expect("stdin piped"), input.to_string());
    let reader = |mut r: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = r.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        })
    };
    let out = reader(Box::new(child.stdout.take().expect("stdout piped")));
    let err = reader(Box::new(child.stderr.take().expect("stderr piped")));
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if start.elapsed() >= timeout {
            platform::kill_tree(&mut child);
            anyhow::bail!("{} timed out after {}s", program.display(), timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = writer.join();
    Ok(Captured { code: status.code(), stdout: out.join().unwrap_or_default(), stderr: err.join().unwrap_or_default() })
}

/// Read up to `max` bytes from the end of a file (lossy UTF-8).
pub fn tail(path: &Path, max: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = File::open(path) else { return String::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(max);
    let _ = f.seek(SeekFrom::Start(start));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// A piece of a log, for a reader that follows it.
pub struct Chunk {
    pub text: String,
    /// The byte to continue from.
    pub next: u64,
    /// `text` does not continue what was read before: it replaces it.
    pub reset: bool,
}

/// What a log gained since byte `offset`, at most its last `max` bytes. A character still being
/// written is left for the next read.
pub fn read_from(path: &Path, offset: u64, max: u64) -> Chunk {
    use std::io::{Read, Seek, SeekFrom};
    let mut buf = Vec::new();
    let mut f = File::open(path).ok();
    let len = f.as_ref().and_then(|f| f.metadata().ok()).map(|m| m.len()).unwrap_or(0);
    // A shorter log is another one; one that grew too much is read from its tail.
    let reset = offset > len || len - offset > max;
    let start = if reset { len.saturating_sub(max) } else { offset };
    if let Some(f) = f.as_mut()
        && f.seek(SeekFrom::Start(start)).is_ok()
    {
        let _ = f.take(len - start).read_to_end(&mut buf);
    }
    let end = complete_utf8(&buf);
    Chunk { text: String::from_utf8_lossy(&buf[..end]).into_owned(), next: start + end as u64, reset }
}

/// Length of `buf` without a UTF-8 character cut short at its end.
fn complete_utf8(buf: &[u8]) -> usize {
    for back in 1..=buf.len().min(3) {
        let b = buf[buf.len() - back];
        // The first byte of the last character tells how long it is.
        if b & 0xC0 != 0x80 {
            let need = match b {
                0xF0.. => 4,
                0xE0.. => 3,
                0xC0.. => 2,
                _ => 1,
            };
            return if need > back { buf.len() - back } else { buf.len() };
        }
    }
    buf.len()
}

#[cfg(test)]
mod read_tests {
    use super::read_from;

    #[test]
    fn a_log_is_read_from_where_the_reader_left_off() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("a.log");
        let missing = read_from(&log, 0, 100);
        assert_eq!((missing.text.as_str(), missing.next, missing.reset), ("", 0, false));
        // The last character is only half written.
        std::fs::write(&log, [b'a', b'b', 0xC3]).unwrap();
        let first = read_from(&log, 0, 100);
        assert_eq!((first.text.as_str(), first.next, first.reset), ("ab", 2, false));
        std::fs::write(&log, "abü€\n").unwrap();
        let more = read_from(&log, first.next, 100);
        assert_eq!((more.text.as_str(), more.next, more.reset), ("ü€\n", 8, false));
        assert_eq!(read_from(&log, 8, 100).text, "");
        // Too much to continue, or a shorter log: the tail replaces what was read.
        let tail = read_from(&log, 0, 4);
        assert_eq!((tail.text.as_str(), tail.next, tail.reset), ("€\n", 8, true));
        std::fs::write(&log, "new").unwrap();
        let again = read_from(&log, 8, 100);
        assert_eq!((again.text.as_str(), again.next, again.reset), ("new", 3, true));
    }
}

#[cfg(unix)]
pub(crate) mod platform {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, ChildStdin, Command};

    /// Make writes to `pipe` from the calling thread fail with EPIPE instead of raising SIGPIPE.
    pub fn ignore_sigpipe(_pipe: &ChildStdin) {
        // SAFETY: `set` is initialised by sigemptyset before use; only this thread's mask changes.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGPIPE);
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        }
        // macOS may deliver the signal to another thread: turn it off on the pipe itself.
        #[cfg(target_os = "macos")]
        // SAFETY: the descriptor is open for as long as `_pipe` is borrowed.
        unsafe {
            use std::os::fd::AsRawFd;
            libc::fcntl(_pipe.as_raw_fd(), libc::F_SETNOSIGPIPE, 1);
        }
    }

    pub fn prepare(cmd: &mut Command, _raw: Option<&str>) {
        // Own process group so the whole tree can be signalled.
        cmd.process_group(0);
    }

    pub fn kill_tree(child: &mut Child) {
        let pgid = format!("-{}", child.id());
        let _ = Command::new("kill").args(["-KILL", "--", &pgid]).status();
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(windows)]
pub(crate) mod platform {
    use std::os::windows::process::CommandExt;
    use std::process::{Child, ChildStdin, Command, Stdio};

    /// Writing to a closed pipe is already just an error here.
    pub fn ignore_sigpipe(_pipe: &ChildStdin) {}

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    pub fn prepare(cmd: &mut Command, raw: Option<&str>) {
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
        if let Some(r) = raw {
            cmd.raw_arg(r);
        }
    }

    pub fn kill_tree(child: &mut Child) {
        let _ = Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn shell_runs_and_logs() {
        let d = tmp();
        let log = d.path().join("x.log");
        let out = run(shell_spec(&[], "echo hello-forge", d.path(), &log), &|| false).unwrap();
        assert!(out.success());
        assert!(tail(&log, 1000).contains("hello-forge"));
    }

    /// Whether the process whose number is in `file` still runs.
    #[cfg(unix)]
    fn runs(file: &Path) -> bool {
        let pid = std::fs::read_to_string(file).unwrap();
        let out = Command::new("ps").args(["-o", "stat=", "-p", pid.trim()]).output().unwrap();
        let state = String::from_utf8_lossy(&out.stdout).trim().to_string();
        !state.is_empty() && !state.starts_with('Z')
    }

    /// A command that gives a `sleep` a process group of its own, as Claude Code does with commands.
    #[cfg(unix)]
    fn own_group(then: &str) -> String {
        format!("set -m; sleep 60 & echo $! > pid.tmp; mv pid.tmp pid; set +m; {then}")
    }

    #[cfg(unix)]
    #[test]
    fn stopping_ends_what_has_a_process_group_of_its_own() {
        let d = tmp();
        let pid = d.path().join("pid");
        let spec = shell_spec(&[], &own_group("wait"), d.path(), &d.path().join("x.log"));
        assert_eq!(run(spec, &|| pid.exists()).unwrap(), Outcome::Cancelled);
        assert!(!runs(&pid));
    }

    #[cfg(unix)]
    #[test]
    fn a_tidy_run_leaves_nothing_of_its_own_behind() {
        let d = tmp();
        let (pid, log) = (d.path().join("pid"), d.path().join("x.log"));
        // The user's own process in that directory.
        let mut users = Command::new("sleep").arg("60").current_dir(d.path()).spawn().unwrap();
        let mut spec = shell_spec(&[], &own_group("exit 0"), d.path(), &log);
        assert!(run(shell_spec(&[], &own_group("exit 0"), d.path(), &log), &|| false).unwrap().success());
        assert!(runs(&pid), "only agents are tidied up after");
        Command::new("kill").arg(std::fs::read_to_string(&pid).unwrap().trim()).status().unwrap();
        spec.tidy = true;
        assert!(run(spec, &|| false).unwrap().success());
        assert!(!runs(&pid));
        assert!(tail(&log, 1000).contains("ended 1 process(es)"));
        assert!(users.try_wait().unwrap().is_none());
        users.kill().unwrap();
        users.wait().unwrap();
    }

    #[test]
    fn shell_reports_failure() {
        let d = tmp();
        let log = d.path().join("x.log");
        let out = run(shell_spec(&[], "exit 3", d.path(), &log), &|| false).unwrap();
        assert_eq!(out, Outcome::Exited(Some(3)));
    }

    #[test]
    fn shell_handles_quotes() {
        let d = tmp();
        let log = d.path().join("x.log");
        let cmd = if cfg!(windows) { r#"echo "a b">q.txt"# } else { r#"echo "a b" > q.txt"# };
        assert!(run(shell_spec(&[], cmd, d.path(), &log), &|| false).unwrap().success());
        assert!(std::fs::read_to_string(d.path().join("q.txt")).unwrap().contains("a b"));
    }

    fn sleeper() -> &'static str {
        if cfg!(windows) { "ping -n 30 127.0.0.1 >NUL" } else { "sleep 30" }
    }

    #[test]
    fn timeout_kills_tree() {
        let d = tmp();
        let log = d.path().join("x.log");
        let mut s = shell_spec(&[], sleeper(), d.path(), &log);
        s.timeout = Some(Duration::from_millis(800));
        let t = Instant::now();
        assert_eq!(run(s, &|| false).unwrap(), Outcome::TimedOut);
        assert!(t.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn cancel_stops_process() {
        let d = tmp();
        let log = d.path().join("x.log");
        let t = Instant::now();
        let out =
            run(shell_spec(&[], sleeper(), d.path(), &log), &|| t.elapsed() > Duration::from_millis(600)).unwrap();
        assert_eq!(out, Outcome::Cancelled);
        assert!(t.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn stdin_is_delivered() {
        let d = tmp();
        let log = d.path().join("x.log");
        let cmd = if cfg!(windows) { "more > got.txt" } else { "cat > got.txt" };
        let mut s = shell_spec(&[], cmd, d.path(), &log);
        s.stdin = Some("prompt-body\n".into());
        assert!(run(s, &|| false).unwrap().success());
        assert!(std::fs::read_to_string(d.path().join("got.txt")).unwrap().contains("prompt-body"));
    }
}
