//! Orchestration core: task execution, validation, integration trains, recovery and scheduling.

use crate::config::Config;
use crate::store::{Store, Task, Train, short_id};
use crate::{agent, gitops, procs};
use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Set on Ctrl+C / SIGTERM / API shutdown. Running agents are stopped and re-queued.
pub static SHUTDOWN: AtomicBool = AtomicBool::new(false);

pub fn shutting_down() -> bool {
    SHUTDOWN.load(Ordering::SeqCst)
}

pub fn state_dir(root: &Path) -> PathBuf {
    root.join(".forgetrain")
}

enum Check {
    Pass,
    Fail(String),
    Stopped,
}

enum End {
    Completed(String),
    Cancelled,
    Interrupted,
}

pub struct Engine {
    pub root: PathBuf,
    pub cfg: Config,
    pub store: Store,
    git_lock: Mutex<()>,
    active: Mutex<HashSet<String>>,
    train_busy: AtomicBool,
}

/// Exclusive lock: only one process (server or CLI runner) executes tasks per repository.
pub struct RunnerLock {
    _file: File,
}

impl Engine {
    pub fn open(root: &Path) -> Result<Self> {
        let cfg = Config::load(root)?;
        Self::with_config(root, cfg)
    }

    pub fn with_config(root: &Path, cfg: Config) -> Result<Self> {
        let store = Store::open(&state_dir(root).join("state.sqlite3"))?;
        Ok(Self {
            root: root.to_path_buf(),
            cfg,
            store,
            git_lock: Mutex::new(()),
            active: Mutex::new(HashSet::new()),
            train_busy: AtomicBool::new(false),
        })
    }

    pub fn log_path(&self, name: &str) -> PathBuf {
        state_dir(&self.root).join("logs").join(format!("{name}.log"))
    }

    pub fn lock_runner(&self) -> Result<RunnerLock> {
        let p = state_dir(&self.root).join("runner.lock");
        std::fs::create_dir_all(state_dir(&self.root))?;
        let f = File::options().create(true).truncate(false).write(true).open(&p)?;
        match f.try_lock() {
            Ok(()) => Ok(RunnerLock { _file: f }),
            Err(_) => {
                let hint = std::fs::read_to_string(state_dir(&self.root).join("server.json"))
                    .ok()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                    .and_then(|v| v["url"].as_str().map(|u| format!(" (server at {u})")))
                    .unwrap_or_default();
                bail!(
                    "another ForgeTrain runner is active for this repository{hint}. \
                     The server schedules tasks and trains automatically; use the dashboard or API, or stop it first."
                )
            }
        }
    }

    /// Requeue work left behind by a crashed or killed runner. Requires the runner lock.
    pub fn recover(&self, _lock: &RunnerLock) -> Result<usize> {
        let mut n = 0;
        for t in self.store.tasks(Some("running"))? {
            if t.cancel_requested {
                self.store.transition(&t.id, "cancelled", Some("cancelled while runner was down"))?;
            } else {
                self.store.transition(&t.id, "ready", Some("interrupted; requeued on restart"))?;
                self.store.event(Some(&t.id), None, "recovered", "requeued after interrupted run")?;
            }
            n += 1;
        }
        self.store.recover_trains()?;
        Ok(n)
    }

    pub fn active_tasks(&self) -> Vec<String> {
        self.active.lock().unwrap().iter().cloned().collect()
    }

    pub fn train_running(&self) -> bool {
        self.train_busy.load(Ordering::SeqCst)
    }

    // ---------------------------------------------------------------- tasks

    /// Execute one ready task to completion. Returns the final status.
    pub fn run_task(&self, id: &str) -> Result<String> {
        if !self.store.claim(id)? {
            return Ok(self.store.task(id)?.status);
        }
        let result = self.execute(id);
        let log = self.log_path(id);
        let final_status = match result {
            Ok(End::Completed(head)) => {
                self.store.set_head(id, &head)?;
                self.store.transition(id, "completed", None)?;
                procs::log_line(&log, "=== forgetrain: task completed ===");
                "completed"
            }
            Ok(End::Cancelled) => {
                self.store.transition(id, "cancelled", Some("cancelled by user"))?;
                procs::log_line(&log, "=== forgetrain: task cancelled ===");
                "cancelled"
            }
            Ok(End::Interrupted) => {
                self.store.transition(id, "ready", Some("interrupted by shutdown; requeued"))?;
                procs::log_line(&log, "=== forgetrain: interrupted by shutdown, task requeued ===");
                "ready"
            }
            Err(e) => {
                let msg = format!("{e:#}");
                procs::log_line(&log, &format!("=== forgetrain: task failed: {msg} ==="));
                self.store.transition(id, "failed", Some(&msg))?;
                "failed"
            }
        };
        Ok(final_status.to_string())
    }

    fn execute(&self, id: &str) -> Result<End> {
        let task = self.store.task(id)?;
        let log = self.log_path(id);
        let target = &self.cfg.project.target_branch;
        procs::log_line(
            &log,
            &format!("\n=== forgetrain: attempt {} started {} ===", task.attempts, crate::store::now()),
        );
        let branch = format!("forgetrain/task-{}", task.id);
        let ws = self.cfg.work_root(&self.root).join(&task.id);
        {
            let _g = self.git_lock.lock().unwrap();
            if !gitops::is_worktree(&ws) {
                if ws.exists() {
                    gitops::remove_worktree(&self.root, &ws)?;
                }
                gitops::rev(&self.root, target).with_context(|| format!("target branch '{target}' not found"))?;
                gitops::add_worktree(&self.root, &ws, &branch, target).context("creating task worktree")?;
            }
        }
        self.store.set_workspace(id, &branch, &ws.to_string_lossy())?;

        let stop = || shutting_down() || self.store.cancel_requested(id);
        let prompt = agent::prompt(&task, target, &self.cfg.validation.commands, self.cfg.agent.auto_commit);
        let prompt_file = state_dir(&self.root).join("logs").join(format!("{}.prompt.md", task.id));
        std::fs::write(&prompt_file, &prompt)?;
        let spec = agent::spec(&self.cfg.agent, &self.root, &ws, &task, &prompt, &prompt_file, &log)?;
        procs::log_line(&log, &format!("--- agent: {} {:?}", Path::new(&spec.program).display(), spec.args));
        match procs::run(spec, &stop)? {
            procs::Outcome::Exited(Some(0)) => {}
            procs::Outcome::Exited(code) => match last_output_line(&log) {
                Some(line) => bail!("agent exited with {}: {line}", fmt_code(code)),
                None => bail!("agent exited with {} (see task log)", fmt_code(code)),
            },
            procs::Outcome::TimedOut => bail!("agent timed out after {} minutes", self.cfg.agent.timeout_minutes),
            procs::Outcome::Cancelled => return Ok(self.stop_reason()),
        }

        if gitops::is_dirty(&ws)? {
            if self.cfg.agent.auto_commit {
                gitops::commit_all(&ws, &format!("{}\n\nForgeTrain task {}", task.title, task.id))?;
                procs::log_line(&log, "--- forgetrain: committed changes left in the worktree");
            } else {
                bail!("agent left uncommitted changes (auto_commit = false)");
            }
        }
        if gitops::commits_ahead(&ws, target, "HEAD")? == 0 {
            bail!("agent finished without producing any change");
        }
        match self.validate(&ws, &log, &stop)? {
            Check::Pass => {}
            Check::Fail(why) => bail!("{why}"),
            Check::Stopped => return Ok(self.stop_reason()),
        }
        Ok(End::Completed(gitops::rev(&ws, "HEAD")?))
    }

    fn stop_reason(&self) -> End {
        if shutting_down() { End::Interrupted } else { End::Cancelled }
    }

    fn validate(&self, dir: &Path, log: &Path, stop: &dyn Fn() -> bool) -> Result<Check> {
        for command in &self.cfg.validation.commands {
            procs::log_line(log, &format!("--- validation: {command}"));
            let mut spec = procs::shell_spec(&self.cfg.validation.shell, command, dir, log);
            if self.cfg.validation.timeout_minutes > 0 {
                spec.timeout = Some(Duration::from_secs(self.cfg.validation.timeout_minutes * 60));
            }
            match procs::run(spec, stop)? {
                procs::Outcome::Exited(Some(0)) => {}
                procs::Outcome::Exited(code) => {
                    return Ok(Check::Fail(format!("validation '{command}' failed with {}", fmt_code(code))));
                }
                procs::Outcome::TimedOut => {
                    return Ok(Check::Fail(format!(
                        "validation '{command}' timed out after {} minutes",
                        self.cfg.validation.timeout_minutes
                    )));
                }
                procs::Outcome::Cancelled => return Ok(Check::Stopped),
            }
        }
        Ok(Check::Pass)
    }

    pub fn retry(&self, id: &str, fresh: bool) -> Result<Task> {
        let t = self.store.task(id)?;
        if !matches!(t.status.as_str(), "failed" | "cancelled") {
            bail!("only failed or cancelled tasks can be retried (task {} is {})", t.id, t.status);
        }
        if fresh {
            self.discard_workspace(&t)?;
            self.store.reset_branch(&t.id)?;
        }
        self.store.transition(&t.id, "ready", None)
    }

    fn discard_workspace(&self, t: &Task) -> Result<()> {
        let _g = self.git_lock.lock().unwrap();
        if let Some(ws) = &t.workspace {
            gitops::remove_worktree(&self.root, Path::new(ws))?;
        }
        if let Some(b) = &t.branch {
            gitops::delete_branch(&self.root, b)?;
        }
        Ok(())
    }

    /// Remove worktrees of finished tasks (branches are kept).
    pub fn clean(&self, include_failed: bool) -> Result<usize> {
        let mut n = 0;
        for t in self.store.tasks(None)? {
            let eligible =
                matches!(t.status.as_str(), "integrable" | "cancelled") || (include_failed && t.status == "failed");
            if let (true, Some(ws)) = (eligible, &t.workspace) {
                let _g = self.git_lock.lock().unwrap();
                gitops::remove_worktree(&self.root, Path::new(ws))?;
                self.store.clear_workspace(&t.id)?;
                n += 1;
            }
        }
        Ok(n)
    }

    // ---------------------------------------------------------------- trains

    /// Integrate a batch of completed tasks onto the target branch in a candidate branch.
    /// Failing tasks are isolated and rejected individually; the rest still integrate.
    pub fn train(&self, batch: Option<usize>) -> Result<Option<Train>> {
        if self.train_busy.swap(true, Ordering::SeqCst) {
            bail!("an integration train is already running");
        }
        struct Reset<'a>(&'a AtomicBool);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _reset = Reset(&self.train_busy);

        let n = batch.unwrap_or(self.cfg.integration.batch_size).max(1);
        let mut tasks = self.store.tasks(Some("completed"))?;
        // Queue order (tasks() is ordered by creation), so integration is deterministic.

        tasks.truncate(n);
        if tasks.is_empty() {
            return Ok(None);
        }
        let target = self.cfg.project.target_branch.clone();
        let tid = short_id();
        let branch = format!("forgetrain/train-{tid}");
        let base = gitops::rev(&self.root, &target).with_context(|| format!("target branch '{target}' not found"))?;
        let ws = self.cfg.work_root(&self.root).join(format!("train-{tid}"));
        let log = self.log_path(&format!("train-{tid}"));
        self.store.create_train(&tid, &branch, &base)?;
        procs::log_line(&log, &format!("=== train {tid}: base {base}, {} task(s) ===", tasks.len()));

        let setup = {
            let _g = self.git_lock.lock().unwrap();
            gitops::add_worktree(&self.root, &ws, &branch, &base)
        };
        let outcome = setup.and_then(|_| self.assemble(&ws, &base, &tasks, &log));
        let head = gitops::rev(&ws, "HEAD").ok();
        {
            let _g = self.git_lock.lock().unwrap();
            let _ = gitops::remove_worktree(&self.root, &ws);
        }

        let (accepted, rejected) = match outcome {
            Ok(Some(r)) => r,
            Ok(None) => {
                self.store.finish_train(&tid, "interrupted", head.as_deref(), &[], &[], None, "stopped by shutdown")?;
                return Ok(self.store.trains(50)?.into_iter().find(|t| t.id == tid));
            }
            Err(e) => {
                let msg = format!("{e:#}");
                procs::log_line(&log, &format!("=== train error: {msg} ==="));
                self.store.finish_train(&tid, "error", head.as_deref(), &[], &[], None, &msg)?;
                return Err(e);
            }
        };

        for (t, why) in &rejected {
            self.store.transition(&t.id, "failed", Some(&format!("rejected by train {tid}: {why}")))?;
        }
        for t in &accepted {
            self.store.set_train(&t.id, &tid)?;
            self.store.transition(&t.id, "integrable", None)?;
        }
        let status = if rejected.is_empty() {
            "passed"
        } else if accepted.is_empty() {
            "failed"
        } else {
            "partial"
        };
        let mut details = format!("{} accepted, {} rejected", accepted.len(), rejected.len());
        let mut pr_url = None;
        if accepted.is_empty() {
            let _ = gitops::delete_branch(&self.root, &branch);
        } else if self.cfg.integration.push || self.cfg.integration.create_pr {
            match self.publish(&branch, &tid, &accepted) {
                Ok(url) => pr_url = url,
                Err(e) => details.push_str(&format!("; publish failed: {e:#}")),
            }
        }
        procs::log_line(&log, &format!("=== train {tid} {status}: {details} ==="));
        let acc: Vec<String> = accepted.iter().map(|t| t.id.clone()).collect();
        let rej: Vec<String> = rejected.iter().map(|(t, _)| t.id.clone()).collect();
        self.store.finish_train(&tid, status, head.as_deref(), &acc, &rej, pr_url.as_deref(), &details)?;
        Ok(self.store.trains(50)?.into_iter().find(|t| t.id == tid))
    }

    /// Returns None when interrupted by shutdown.
    #[allow(clippy::type_complexity)]
    fn assemble(
        &self,
        ws: &Path,
        base: &str,
        tasks: &[Task],
        log: &Path,
    ) -> Result<Option<(Vec<Task>, Vec<(Task, String)>)>> {
        let stop = || shutting_down();
        // Fast path: whole batch at once.
        let mut all_merged = true;
        for t in tasks {
            if let Err(e) = self.merge(ws, t) {
                procs::log_line(log, &format!("--- batch merge of {} failed: {e:#}", t.id));
                all_merged = false;
                break;
            }
        }
        if all_merged {
            match self.validate(ws, log, &stop)? {
                Check::Pass => return Ok(Some((tasks.to_vec(), vec![]))),
                Check::Stopped => return Ok(None),
                Check::Fail(why) => procs::log_line(log, &format!("--- batch validation failed: {why}")),
            }
        }
        if tasks.len() == 1 {
            let why = if all_merged {
                "fails validation on top of the target branch"
            } else {
                "conflicts with the target branch"
            };
            return Ok(Some((vec![], vec![(tasks[0].clone(), why.to_string())])));
        }
        // Isolation: add tasks one by one, keeping only those that merge and validate.
        procs::log_line(log, "--- isolating failing tasks one by one");
        gitops::git(ws, &["reset", "--hard", "-q", base])?;
        let (mut accepted, mut rejected) = (vec![], vec![]);
        for t in tasks {
            let prev = gitops::rev(ws, "HEAD")?;
            if let Err(e) = self.merge(ws, t) {
                procs::log_line(log, &format!("--- reject {}: merge conflict ({e:#})", t.id));
                gitops::git(ws, &["reset", "--hard", "-q", &prev])?;
                rejected
                    .push((t.clone(), "merge conflict with the target branch or earlier tasks in the batch".into()));
                continue;
            }
            match self.validate(ws, log, &stop)? {
                Check::Pass => accepted.push(t.clone()),
                Check::Stopped => return Ok(None),
                Check::Fail(why) => {
                    procs::log_line(log, &format!("--- reject {}: {why}", t.id));
                    gitops::git(ws, &["reset", "--hard", "-q", &prev])?;
                    rejected.push((t.clone(), why));
                }
            }
        }
        Ok(Some((accepted, rejected)))
    }

    fn merge(&self, ws: &Path, t: &Task) -> Result<()> {
        let branch = t.branch.as_deref().ok_or_else(|| anyhow!("task {} has no branch", t.id))?;
        let msg = format!("Merge ForgeTrain task {}: {}", t.id, t.title);
        let r = gitops::git_with_identity(ws, &["merge", "--no-ff", "--no-edit", "-q", "-m", &msg, branch]);
        if r.is_err() {
            let _ = gitops::git(ws, &["merge", "--abort"]);
        }
        r.map(|_| ())
    }

    fn publish(&self, branch: &str, tid: &str, tasks: &[Task]) -> Result<Option<String>> {
        let remote = &self.cfg.integration.remote;
        gitops::git(&self.root, &["push", "-u", remote, branch])?;
        if !self.cfg.integration.create_pr {
            return Ok(None);
        }
        let gh = which::which("gh").map_err(|_| anyhow!("GitHub CLI 'gh' not found on PATH"))?;
        let title = if tasks.len() == 1 {
            format!("ForgeTrain: {}", tasks[0].title)
        } else {
            format!("ForgeTrain train {tid}: {} tasks", tasks.len())
        };
        let mut body = String::from("Integration candidate assembled and validated by ForgeTrain.\n\n");
        for t in tasks {
            body.push_str(&format!("- `{}` {}\n", t.id, t.title));
        }
        let out = std::process::Command::new(gh)
            .current_dir(&self.root)
            .args([
                "pr",
                "create",
                "--base",
                &self.cfg.project.target_branch,
                "--head",
                branch,
                "--title",
                &title,
                "--body",
                &body,
            ])
            .output()?;
        if !out.status.success() {
            bail!("gh pr create failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_string()))
    }

    // ---------------------------------------------------------------- scheduling

    fn spawn_task(self: &Arc<Self>, id: String) -> Option<std::thread::JoinHandle<()>> {
        if !self.active.lock().unwrap().insert(id.clone()) {
            return None;
        }
        let me = Arc::clone(self);
        Some(std::thread::spawn(move || {
            if let Err(e) = me.run_task(&id) {
                eprintln!("[forgetrain] task {id}: {e:#}");
            }
            me.active.lock().unwrap().remove(&id);
        }))
    }

    /// One scheduler step: start ready tasks up to the parallel limit, then maybe a train.
    pub fn tick(self: &Arc<Self>, auto_train: bool) -> Result<()> {
        if shutting_down() {
            return Ok(());
        }
        let running = self.active.lock().unwrap().len();
        let free = self.cfg.project.max_parallel.saturating_sub(running);
        if free > 0 {
            let active = self.active_tasks();
            for t in self.store.tasks(Some("ready"))?.into_iter().filter(|t| !active.contains(&t.id)).take(free) {
                self.spawn_task(t.id);
            }
        }
        if auto_train && !self.train_running() {
            let completed = self.store.count("completed")? as usize;
            let idle = self.store.count("ready")? == 0 && self.active.lock().unwrap().is_empty();
            if completed > 0 && (completed >= self.cfg.integration.batch_size || idle) {
                let me = Arc::clone(self);
                std::thread::spawn(move || {
                    if let Err(e) = me.train(None) {
                        eprintln!("[forgetrain] train: {e:#}");
                    }
                });
            }
        }
        Ok(())
    }

    /// CLI one-shot: run up to `limit` ready tasks with the configured parallelism.
    pub fn run_batch(self: &Arc<Self>, limit: usize) -> Result<Vec<(String, String)>> {
        let ids: Vec<String> = self.store.tasks(Some("ready"))?.into_iter().take(limit).map(|t| t.id).collect();
        let queue = Arc::new(Mutex::new(ids.clone()));
        let workers = self.cfg.project.max_parallel.min(ids.len());
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let me = Arc::clone(self);
                let q = Arc::clone(&queue);
                std::thread::spawn(move || {
                    loop {
                        if shutting_down() {
                            break;
                        }
                        let Some(id) = ({
                            let mut q = q.lock().unwrap();
                            if q.is_empty() { None } else { Some(q.remove(0)) }
                        }) else {
                            break;
                        };
                        me.active.lock().unwrap().insert(id.clone());
                        println!("[forgetrain] task {id} started");
                        match me.run_task(&id) {
                            Ok(s) => println!("[forgetrain] task {id} {s}"),
                            Err(e) => eprintln!("[forgetrain] task {id}: {e:#}"),
                        }
                        me.active.lock().unwrap().remove(&id);
                    }
                })
            })
            .collect();
        for h in handles {
            let _ = h.join();
        }
        ids.iter().map(|id| Ok((id.clone(), self.store.task(id)?.status))).collect()
    }

    pub fn wait_idle(&self, max: Duration) {
        let start = std::time::Instant::now();
        while start.elapsed() < max && (!self.active.lock().unwrap().is_empty() || self.train_running()) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Last meaningful line the agent printed, to surface the reason for a failure.
fn last_output_line(log: &Path) -> Option<String> {
    let text = procs::tail(log, 4096);
    let line =
        text.lines().rev().map(str::trim).find(|l| !l.is_empty() && !l.starts_with("---") && !l.starts_with("==="))?;
    let mut line = line.to_string();
    if line.len() > 300 {
        let mut cut = 300;
        while !line.is_char_boundary(cut) {
            cut -= 1;
        }
        line.truncate(cut);
        line.push('…');
    }
    Some(line)
}

fn fmt_code(code: Option<i32>) -> String {
    match code {
        Some(c) => format!("exit code {c}"),
        None => "a signal".to_string(),
    }
}
