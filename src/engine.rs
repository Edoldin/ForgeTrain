//! Orchestration core: task execution, validation, integration trains, recovery and scheduling.

use crate::activity::{self, Doing};
use crate::automodel::{self, AUTO, Choice, Quota, Tier};
use crate::chat::artifacts;
use crate::cloud::{self, Cloud, Poll, Work};
use crate::config::{AgentConfig, Config, ConnectorConfig, LiveConfig, RouteConfig};
use crate::connectors::Connector;
use crate::epics::Progress;
use crate::gitops::Conflict;
use crate::helpers;
use crate::judge::{self, FIX_LIMIT, Judgement, Verdict::Unmet};
use crate::machines::{self, Did};
use crate::overlap::{self, FileRef};
use crate::pull::View;
use crate::review::{self, Action, Case, Decision, Failure, REVIEW_LIMIT};
use crate::store::{AutoRun, FixStep, NewSubtask, OutboxItem, Session, Store, Task, Train, short_id};
use crate::{accounts, agent, gitops, procs, sandbox, split};
use agent::AttemptType;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Set on Ctrl+C / SIGTERM / API shutdown. Running agents are stopped and re-queued.
pub static SHUTDOWN: AtomicBool = AtomicBool::new(false);

mod changes;
mod flow;
mod ops;
mod pull;
mod risk;
mod scenarios;
mod steer;
mod waiting;
use flow::PutOff;
use ops::MERGE_CONFLICT;
pub use ops::{CleanReport, RetryAdvice};
use steer::MESSAGED;

pub fn shutting_down() -> bool {
    SHUTDOWN.load(Ordering::SeqCst)
}

pub fn state_dir(root: &Path) -> PathBuf {
    root.join(".forgetrain")
}

/// Minimum time between two fetches of the base ref.
const FETCH_INTERVAL: Duration = Duration::from_secs(30);
/// How often the server checks whether integrated tasks landed in the base.
const SYNC_INTERVAL: Duration = Duration::from_secs(60);
/// Why a session kept for the user's answer ended, see [`Session::stopped`].
const ASKED: &str = "it asked the user a question";
/// Details of an "auto_merge" event when it was turned off again.
const AUTO_MERGE_OFF: &str = "turned off";
/// Rounds of rebuilding and pushing before a target that keeps moving is left for later.
const LAND_ATTEMPTS: usize = 3;

/// An accepted candidate that has not landed yet.
fn is_pending(train_status: &str) -> bool {
    matches!(train_status, "passed" | "partial" | "landing")
}

/// The single slot for assembling or landing trains, released when dropped.
struct Busy<'a>(&'a AtomicBool);

impl<'a> Busy<'a> {
    fn claim(flag: &'a AtomicBool) -> Option<Self> {
        (!flag.swap(true, Ordering::SeqCst)).then(|| Busy(flag))
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// State of a train's pull request.
enum PullRequest {
    Open,
    Merged,
    Closed,
}
/// A report that failed this many times is given up (visible in `forgetrain connector status`).
pub const REPORT_ATTEMPTS: i64 = 8;

enum Check {
    Pass,
    Fail(CheckFailure),
    Stopped,
}

#[derive(Debug, Clone, Default)]
struct CheckFailure {
    why: String,
    /// The command that failed (empty when merging the tasks to check failed).
    command: String,
    /// Last lines of its output.
    output: String,
}

enum End {
    Completed(String),
    /// The agent reported that the task needs no change (reason).
    NoChange(String),
    /// The agent asks the user something it needs to go on.
    Asked(String),
    /// A step of the task's process waits for the user's approval: (step, what to approve).
    Approval(String, String),
    /// Not run now (no agent account has usage left); back to ready.
    Deferred(String),
    /// Back to the queue, for another kind of run: (why, note for the history).
    Requeue(String, String),
    /// A failure a review can act on.
    Failed(Box<Failure>),
    Cancelled,
    Interrupted,
    /// The user sent a message no agent has read: back to the queue, where the next run gets it.
    Messaged,
}

/// What to do with a failed task, once a review decided.
enum Verdict {
    /// Run it again: (why, note for the history). Its branch is ready for the next run.
    Requeue(String, String),
    /// Run the failed checks again on the same work.
    RunChecks,
    Fail(String),
    NoChange(String),
}

enum AgentRun {
    /// No agent account has usage left (why); try again later.
    Deferred(String),
    /// The chosen account ran out of usage during the run and was parked (what it said).
    LimitHit(String),
    Ran(Box<AgentOutput>),
}

/// What one agent process did.
struct AgentOutput {
    outcome: procs::Outcome,
    result: Option<agent::AgentResult>,
    /// The error the agent itself reported.
    reported_error: Option<String>,
    /// Where its output starts in the log.
    offset: u64,
    /// The session it ran in, if the CLI reported one that can be resumed.
    session: Option<Session>,
}

impl AgentOutput {
    /// Why the run was stopped before it finished, if its session can go on: a timeout or the budget.
    fn stopped_by_limit(&self, timeout_minutes: u64) -> Option<String> {
        let budget = self.result.as_ref().and_then(|r| r.subtype.as_deref()) == Some("error_max_budget_usd");
        match self.outcome {
            procs::Outcome::TimedOut => Some(format!("it reached the time limit of {timeout_minutes} minutes")),
            procs::Outcome::Exited(_) if budget && self.reported_error.is_some() => {
                Some("its spending limit was reached".into())
            }
            _ => None,
        }
    }

    /// It failed at once, without cost: a resumed session that is gone, for one.
    fn never_started(&self, timeout_minutes: u64) -> bool {
        matches!(self.outcome, procs::Outcome::Exited(code) if code != Some(0))
            && self.stopped_by_limit(timeout_minutes).is_none()
            && self.result.as_ref().and_then(|r| r.cost_usd).unwrap_or(0.0) <= 0.0
    }

    /// An error unless the agent finished successfully; false if it was stopped.
    fn check(&self, log: &Path, timeout_minutes: u64) -> Result<bool> {
        match self.outcome {
            procs::Outcome::Exited(Some(0)) if self.reported_error.is_none() => Ok(true),
            procs::Outcome::Exited(code) => match self.reported_error.clone().or_else(|| last_output_line(log)) {
                Some(line) => bail!("agent exited with {}: {line}", fmt_code(code)),
                None => bail!("agent exited with {} (see task log)", fmt_code(code)),
            },
            procs::Outcome::TimedOut => bail!("agent timed out after {timeout_minutes} minutes"),
            procs::Outcome::Cancelled => Ok(false),
        }
    }
}

/// The warm rounds of one attempt: its agent session is resumed while the prompt cache is warm.
struct Warm<'a> {
    cfg: &'a AgentConfig,
    task: &'a Task,
    ws: &'a Path,
    log: &'a Path,
    stop: &'a dyn Fn() -> bool,
    /// Rounds left.
    left: u32,
    /// Spending limit of this attempt (repairs and fixes have one), counted from the task's cost
    /// when it started.
    cap: Option<f64>,
    session: Option<Session>,
}

/// How an agent run ended, after resuming it as far as possible.
enum Finished {
    Done(Box<AgentOutput>),
    /// Cancelled, shutting down, or stopped for a message its session cannot go on with now.
    Stopped,
    Failed {
        error: anyhow::Error,
        /// Where the output of the last run starts in the log.
        offset: u64,
        /// Why it was stopped, if a timeout or the budget did it.
        limit: Option<String>,
    },
}

/// A split about to run; the task stays locked until it is dropped.
pub struct SplitJob {
    pub task: Task,
    _lock: File,
}

/// A task about to have its text improved, locked like one being split.
pub struct RefineJob {
    pub task: Task,
    _locks: [File; 2],
}

/// What splitting a task produced.
pub struct SplitOutcome {
    pub created: Vec<Task>,
    /// Points already done on the base, as (title, commit): no subtask was created for them.
    pub done: Vec<(String, String)>,
}

impl SplitOutcome {
    /// One line per subtask created and per point dropped, for the CLI and MCP.
    pub fn summary(&self) -> String {
        let mut out = format!("Created {} subtask(s)", self.created.len());
        for t in &self.created {
            out.push_str(&format!("\n  {} [{}] {}", t.id, t.status, t.title));
            if !t.depends_on.is_empty() {
                out.push_str(&format!("  (depends on {})", t.depends_on.join(", ")));
            }
        }
        for (title, commit) in &self.done {
            out.push_str(&format!("\n  already done in {commit}: {title}"));
        }
        out
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Task,
    Train,
    Isolation,
}

impl Stage {
    fn env(self) -> &'static str {
        match self {
            Stage::Task => "task",
            Stage::Train => "train",
            Stage::Isolation => "isolation",
        }
    }
}

enum Placement {
    /// Where (local | cloud) and why.
    Run(&'static str, String),
    Deferred(String),
    Stopped,
}

enum CloudRun {
    /// The work is in the task worktree; holds the session's answer.
    Done(String),
    /// No cloud session was started: run locally instead.
    Unavailable(String),
    Deferred(String),
    Stopped,
}

/// Outcome of assembling a train.
struct Assembly {
    accepted: Vec<Task>,
    rejected: Vec<(Task, String)>,
    /// Tasks whose changes turned out to be in the base already.
    redundant: Vec<Task>,
    /// Rejected tasks whose only problem was a merge conflict, with the conflicted files.
    conflicted: HashMap<String, Vec<String>>,
    /// Rejected tasks that broke a check.
    failures: HashMap<String, CheckFailure>,
    /// Tasks left for a later train, with the earlier tasks of this batch they conflict with.
    deferred: Vec<(Task, Vec<String>)>,
    /// Rejected tasks whose failed check passes when they are tested alone.
    passing_alone: HashSet<String>,
    /// Rejected tasks whose failed check is known to fail alone on top of `floor`.
    failing_alone: HashSet<String>,
    /// Commit the train started from.
    floor: String,
}

/// What became of the tasks a train did not accept, as counted in its details.
struct Settled {
    /// Requeued after a merge conflict.
    requeued: usize,
    /// Requeued by a review.
    reviewed: usize,
    /// Back to `completed` without an agent.
    reintegrated: usize,
    /// Queued for an integration repair without a review.
    combined: usize,
}

/// State for culprit search during a failed train.
struct Isolation<'a> {
    ws: &'a Path,
    floor: String,
    log: &'a Path,
    order: HashMap<String, usize>,
    memo: HashMap<String, bool>,
    accepted: Vec<Task>,
    rejected: Vec<(Task, String)>,
    last_failure: CheckFailure,
    /// See [`Assembly::failures`].
    failures: HashMap<String, CheckFailure>,
    runs: usize,
    /// FORGETRAIN_STAGE for isolation runs: "train" unless dedicated isolation checks are configured.
    stage: Stage,
}

impl Isolation<'_> {
    fn sorted(&self, mut v: Vec<Task>) -> Vec<Task> {
        v.sort_by_key(|t| self.order[&t.id]);
        v
    }
    fn key(set: &[Task]) -> String {
        set.iter().map(|t| t.id.as_str()).collect::<Vec<_>>().join(",")
    }
}

/// A check, on this computer unless a helper takes it. The log of a train carries its name.
fn check_on(task: Option<&str>, log: &Path, command: &str) -> Doing {
    let log = log.file_stem().unwrap_or_default().to_string_lossy();
    Doing {
        task: task.map(Into::into),
        train: log.strip_prefix("train-").filter(|_| task.is_none()).map(Into::into),
        what: "check".into(),
        command: Some(command.into()),
        place: activity::HERE,
        ..Default::default()
    }
}

pub struct Engine {
    pub root: PathBuf,
    /// Replaced in place when settings are saved (see [`LiveConfig`]).
    pub cfg: LiveConfig,
    pub store: Store,
    pub(crate) git_lock: Mutex<()>,
    /// Conversations being answered (see [`crate::chat`]).
    pub chats: crate::chat::Live,
    active: Mutex<HashSet<String>>,
    /// What runs now, and where.
    pub(crate) doing: activity::Board,
    train_busy: AtomicBool,
    last_fetch: Mutex<Option<Instant>>,
    last_sync: Mutex<Option<Instant>>,
    last_import: Mutex<HashMap<String, Instant>>,
    last_pause_note: Mutex<Option<Instant>>,
    last_unlanded_note: Mutex<Option<Instant>>,
    /// When the sandbox was last tried and why it did not work.
    sandbox_checked: Mutex<Option<(Instant, Option<String>)>>,
    importing: AtomicBool,
    reporting: AtomicBool,
    /// Held while importing and while creating sub-tickets, so an import never picks up a new
    /// ticket before its task has recorded it.
    tickets: Mutex<()>,
    /// Set when this project is detached from a running server (the server itself keeps going).
    stop: AtomicBool,
}

/// Shared state of the workers of [`Engine::run_batch`].
struct BatchQueue {
    pending: Vec<String>,
    started: Vec<String>,
    running: usize,
}

/// Frees a running slot of the batch, even if the task panics, so that no worker waits forever.
struct BatchSlot<'a>(&'a Mutex<BatchQueue>);

impl Drop for BatchSlot<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().running -= 1;
    }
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
        let engine = Self {
            root: root.to_path_buf(),
            cfg: LiveConfig::new(cfg),
            store,
            git_lock: Mutex::new(()),
            chats: Default::default(),
            active: Mutex::new(HashSet::new()),
            doing: Default::default(),
            train_busy: AtomicBool::new(false),
            last_fetch: Mutex::new(None),
            last_sync: Mutex::new(None),
            last_import: Mutex::new(HashMap::new()),
            last_pause_note: Mutex::new(None),
            last_unlanded_note: Mutex::new(None),
            importing: AtomicBool::new(false),
            reporting: AtomicBool::new(false),
            tickets: Mutex::new(()),
            stop: AtomicBool::new(false),
            sandbox_checked: Mutex::new(None),
        };
        engine.harden_git();
        Ok(engine)
    }

    pub fn log_path(&self, name: &str) -> PathBuf {
        state_dir(&self.root).join("logs").join(format!("{name}.log"))
    }

    /// Use new settings from now on, without stopping running work.
    pub fn apply_config(&self, cfg: Config) {
        // A connector that changed imports again right away.
        self.last_import.lock().unwrap().retain(|name, _| {
            let of =
                |c: &Config| c.connectors.iter().find(|c| &c.name == name).and_then(|c| serde_json::to_value(c).ok());
            of(&self.cfg) == of(&cfg)
        });
        self.cfg.replace(cfg);
        self.harden_git();
        *self.sandbox_checked.lock().unwrap() = None;
        // Look at landing right away: it may just have been turned on.
        *self.last_sync.lock().unwrap() = None;
    }

    /// What to tell the user when ForgeTrain.toml is no longer what this engine uses: it was edited by
    /// hand, or a train landed changes to it.
    pub fn config_unapplied(&self) -> Option<String> {
        match Config::load(&self.root) {
            Ok(cfg) if self.cfg.same_as(&cfg) => None,
            Ok(_) => Some("ForgeTrain.toml changed and is not applied yet; apply it with: forgetrain reload".into()),
            Err(e) => Some(format!("ForgeTrain.toml cannot be used, so the settings from before still apply: {e:#}")),
        }
    }

    /// True when this engine must wind down: process shutdown or detached from the server.
    pub fn stopping(&self) -> bool {
        shutting_down() || self.stop.load(Ordering::SeqCst)
    }

    /// Stop scheduling work for this project; running agents are stopped and their tasks requeued.
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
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
        sandbox::recover(&self.root);
        let mut n = 0;
        for t in self.store.tasks(Some("running"))? {
            if t.cancel_requested {
                self.store.transition(&t.id, "cancelled", Some("cancelled while runner was down"))?;
            } else {
                self.store.put_off(&t.id, "interrupted; requeued on restart")?;
                self.store.event(Some(&t.id), None, "recovered", "requeued after interrupted run")?;
            }
            n += 1;
        }
        self.store.recover_trains()?;
        self.store.refresh_epics("")?;
        Ok(n)
    }

    pub fn active_tasks(&self) -> Vec<String> {
        self.active.lock().unwrap().iter().cloned().collect()
    }

    /// What runs now, with the title of its task. A task between two steps is there too, as "prepare".
    pub fn running(&self) -> Result<Vec<Value>> {
        let mut doing = self.doing.now();
        for id in self.active_tasks() {
            if !doing.iter().any(|d| d.task.as_deref() == Some(&id)) {
                let what = "prepare".into();
                doing.push(Doing { task: Some(id), what, place: activity::HERE, ..Default::default() });
            }
        }
        if self.train_running() && !doing.iter().any(|d| d.train.is_some()) {
            doing.push(Doing { what: "train".into(), place: activity::HERE, ..Default::default() });
        }
        for _ in 0..self.chats.running() {
            let provider = Some(self.cfg.agent.provider.clone());
            doing.push(Doing { what: "chat".into(), place: activity::HERE, provider, ..Default::default() });
        }
        doing
            .into_iter()
            .map(|d| {
                // It may have been deleted meanwhile.
                let title = d.task.as_deref().and_then(|id| self.store.task(id).ok()).map(|t| t.title);
                let mut v = serde_json::to_value(&d)?;
                v["title"] = json!(title);
                Ok(v)
            })
            .collect()
    }

    pub fn train_running(&self) -> bool {
        self.train_busy.load(Ordering::SeqCst)
    }

    // ---------------------------------------------------------------- base

    /// Resolve the base ref to a commit, fetching its remote first when configured.
    /// A failed fetch is logged and the last known remote state is used.
    pub fn base_commit(&self, force_fetch: bool) -> Result<String> {
        let base = self.cfg.project.base_ref();
        if self.cfg.project.fetch {
            let mut last = self.last_fetch.lock().unwrap();
            if force_fetch || last.is_none_or(|t| t.elapsed() >= FETCH_INTERVAL) {
                if let Err(e) = gitops::fetch_ref(&self.root, base) {
                    eprintln!("[forgetrain] warning: fetching {base} failed, using the last known state: {e:#}");
                    let _ = self.store.event(None, None, "fetch_failed", &format!("{base}: {e:#}"));
                }
                *last = Some(Instant::now());
            }
        }
        gitops::rev(&self.root, base).with_context(|| {
            format!("base '{base}' not found (check project.base / project.target_branch in ForgeTrain.toml)")
        })
    }

    /// Mark integrated (or completed) tasks whose changes are already in the base as `merged`,
    /// and trains whose tasks all landed as `landed`. Returns the number of tasks marked.
    /// With `integration.delete_merged_branches`, their branches are deleted.
    pub fn sync_landed(&self, force_fetch: bool) -> Result<usize> {
        let base = self.base_commit(force_fetch)?;
        let mut n = 0;
        for status in ["integrable", "completed"] {
            for t in self.store.tasks(Some(status))? {
                let Some(head) = t.head_commit.as_deref() else { continue };
                if gitops::rev(&self.root, head).is_err() || !gitops::already_contains(&self.root, &base, head) {
                    continue;
                }
                let note = if status == "integrable" {
                    "landed in the target branch"
                } else {
                    "changes already present in the target branch"
                };
                self.store.transition(&t.id, "merged", None)?;
                self.store.event(Some(&t.id), None, "merged", note)?;
                self.retire_merged(&t, &base);
                n += 1;
            }
        }
        let mut landed = HashSet::new();
        for train in self.store.trains(200)? {
            if !is_pending(&train.status) || train.accepted.is_empty() {
                continue;
            }
            let all_merged =
                train.accepted.iter().all(|id| self.store.task(id).map(|t| t.status == "merged").unwrap_or(false));
            let head_in_base = train.head_commit.as_deref().is_some_and(|h| gitops::is_ancestor(&self.root, h, &base));
            if all_merged || head_in_base {
                self.store.set_train_status(&train.id, "landed", "all accepted tasks are in the base")?;
                landed.insert(train.id);
            }
        }
        self.after_landing(&landed, &base)?;
        *self.last_sync.lock().unwrap() = Some(Instant::now());
        Ok(n)
    }

    /// The worktree and branch of a task that just became `merged`.
    fn retire_merged(&self, t: &Task, base: &str) {
        if !self.cfg.integration.deletes_merged_branches() {
            self.retire_worktree(&t.id, "merged");
            return;
        }
        // The worktree goes too, whatever `keep_worktrees` says: it holds the branch.
        self.remove_task_worktree(&t.id);
        if let (Some(branch), Some(head)) = (&t.branch, &t.head_commit) {
            self.delete_merged_branch((Some(&t.id), None), branch, head, base);
        }
    }

    fn after_landing(&self, landed: &HashSet<String>, base: &str) -> Result<()> {
        if self.cfg.integration.deletes_merged_branches() {
            self.delete_landed_train_branches(landed, base)?;
        }
        if !landed.is_empty() {
            self.rebase_completed(base)?;
        }
        Ok(())
    }

    // ---------------------------------------------------------------- landing

    /// Land accepted trains as `integration.land` says. Does nothing while a train is running.
    pub fn land(&self) -> Result<()> {
        if !self.cfg.integration.lands() {
            return Ok(());
        }
        let Some(_busy) = Busy::claim(&self.train_busy) else { return Ok(()) };
        self.sync_landed(true)?;
        self.land_pending()
    }

    /// A candidate that has not landed and still has work waiting for that.
    fn awaits_landing(&self, t: &Train) -> bool {
        is_pending(&t.status) && t.accepted.iter().any(|id| self.store.task(id).is_ok_and(|x| x.status == "integrable"))
    }

    fn parent_awaits_landing(&self, t: &Train) -> bool {
        t.parent.as_deref().is_some_and(|p| self.store.train(p).is_ok_and(|p| self.awaits_landing(&p)))
    }

    /// Move every waiting train towards the target branch, parents first. Requires the train slot.
    /// A train that cannot land now stays `landing` and is tried again later.
    fn land_pending(&self) -> Result<()> {
        if !self.cfg.integration.lands() {
            return Ok(());
        }
        let mut waiting: Vec<Train> = self.store.trains(200)?.into_iter().filter(|t| self.awaits_landing(t)).collect();
        waiting.reverse();
        for t in &waiting {
            if t.status != "landing" {
                let how = format!("{} (integration.land = {})", t.details, self.cfg.integration.land);
                self.store.set_train_status(&t.id, "landing", &how)?;
            }
        }
        if self.cfg.integration.land == "pr" {
            return self.land_pull_requests(&waiting);
        }
        for t in &waiting {
            if self.stopping() {
                break;
            }
            // Reloaded: landing or rebuilding an earlier train may have changed this one.
            let t = self.store.train(&t.id)?;
            if !self.awaits_landing(&t) || self.parent_awaits_landing(&t) {
                continue;
            }
            if let Some(why) = self.held(&t)? {
                self.note_held(&t.id, &why)?;
                continue;
            }
            if let Err(e) = self.land_push(&t.id) {
                self.land_failed(&t.id, "land_failed", &e);
            }
        }
        Ok(())
    }

    /// Record that a train waits for an approval before it lands.
    fn note_held(&self, train: &str, why: &str) -> Result<()> {
        if self.store.last_train_event(train, "land_held")?.as_deref() != Some(why) {
            self.store.event(None, Some(train), "land_held", why)?;
        }
        Ok(())
    }

    /// Record why a train could not land, once per distinct reason.
    fn land_failed(&self, train: &str, kind: &str, error: &anyhow::Error) {
        let why = format!("{error:#}");
        if self.store.last_train_event(train, kind).ok().flatten().as_deref() != Some(why.as_str()) {
            eprintln!("[forgetrain] train {train} {kind}, trying again later: {why}");
            let _ = self.store.event(None, Some(train), kind, &why);
        }
    }

    /// Fast-forward the target to the candidate, rebuilding it first whenever the target moved.
    fn land_push(&self, id: &str) -> Result<()> {
        let base_ref = self.cfg.project.base_ref();
        let mut refused = None;
        for _ in 0..LAND_ATTEMPTS {
            // Fetched even with `project.fetch = false`: a push needs the current target.
            if let Err(e) = gitops::fetch_ref(&self.root, base_ref) {
                refused = Some(e);
                break;
            }
            let t = self.store.train(id)?;
            if !self.awaits_landing(&t) || self.stopping() {
                return Ok(());
            }
            if let Some(why) = self.held(&t)? {
                bail!("{why}");
            }
            let base = self.base_commit(false)?;
            let head = t.head_commit.clone().context("the train has no candidate commit")?;
            if !gitops::is_ancestor(&self.root, &head, &base) {
                if !gitops::is_ancestor(&self.root, &base, &head) {
                    self.rebuild(&t, &base)?;
                    continue;
                }
                let pushed = {
                    let _g = self.git_lock.lock().unwrap();
                    gitops::fast_forward(&self.root, base_ref, &base, &head)
                };
                if let Err(e) = pushed {
                    // Worth another round only if the target moved in the meantime.
                    gitops::fetch_ref(&self.root, base_ref)?;
                    if self.base_commit(false)? == base {
                        return Err(e);
                    }
                    refused = Some(e);
                    continue;
                }
                self.store.event(
                    None,
                    Some(id),
                    "pushed",
                    &format!("{base_ref} fast-forwarded to {}", short(&head)),
                )?;
            }
            self.sync_landed(false)?;
            return Ok(());
        }
        Err(refused.unwrap_or_else(|| anyhow!("{base_ref} keeps moving")))
    }

    /// The target moved: assemble the train's tasks again on `base` and run the train checks, so that
    /// nothing lands unchecked. Conflicts are deferred or repaired as in any train.
    fn rebuild(&self, train: &Train, base: &str) -> Result<()> {
        let tid = &train.id;
        let mut tasks = vec![];
        let mut kept = vec![];
        for id in &train.accepted {
            let t = self.store.task(id)?;
            match t.status.as_str() {
                "integrable" => tasks.push(t),
                _ => kept.push(t.id),
            }
        }
        self.may_rebuild(&tasks, base)?;
        let ws = self.cfg.work_root(&self.root).join(format!("train-{tid}"));
        let log = self.log_path(&format!("train-{tid}"));
        procs::log_line(&log, &format!("=== train {tid}: the target moved, rebuilding on {} ===", short(base)));
        self.write_union_attributes()?;
        {
            let _g = self.git_lock.lock().unwrap();
            gitops::add_detached_worktree(&self.root, &ws, base)?;
        }
        let outcome = self.assemble(&ws, &tasks, &log).and_then(|out| self.still_as_seen(out));
        let head = gitops::rev(&ws, "HEAD");
        {
            let _g = self.git_lock.lock().unwrap();
            let _ = gitops::remove_worktree(&self.root, &ws);
        }
        let Some(out) = outcome? else { return Ok(()) };
        let head = head?;

        // Candidates stacked on this one carry the work it no longer accepts.
        let lost: Vec<&Task> = out.rejected.iter().map(|(t, _)| t).chain(out.deferred.iter().map(|(t, _)| t)).collect();
        if !lost.is_empty() {
            let stacked: Vec<String> = self
                .store
                .trains(500)?
                .into_iter()
                .filter(|t| is_pending(&t.status) && t.parent.as_deref() == Some(tid.as_str()))
                .map(|t| t.id)
                .collect();
            let note = format!("train {tid} was rebuilt without some of its tasks");
            self.drop_candidates(stacked, &lost, &note)?;
        }
        // Back to `completed` first: rejected tasks fail from there, deferred ones wait there.
        let reason = format!("rebuilding train {tid}");
        for (t, _) in &out.rejected {
            self.store.transition_requeuing(&t.id, "completed", Some(&reason))?;
        }
        for (t, _) in &out.deferred {
            self.store.transition(&t.id, "completed", Some(&reason))?;
        }

        let accepted: Vec<String> = kept.into_iter().chain(out.accepted.iter().map(|t| t.id.clone())).collect();
        let mut rejected = train.rejected.clone();
        rejected.extend(out.rejected.iter().map(|(t, _)| t.id.clone()));
        let details = format!(
            "rebuilt on {}: {} accepted, {} rejected, {} deferred, {} already in base",
            short(base),
            out.accepted.len(),
            out.rejected.len(),
            out.deferred.len(),
            out.redundant.len()
        );
        procs::log_line(&log, &format!("=== train {tid} {details} ==="));
        {
            let _g = self.git_lock.lock().unwrap();
            gitops::git(&self.root, &["update-ref", &format!("refs/heads/{}", train.branch), &head])?;
        }
        self.store.rebuild_train(tid, base, &head, &accepted, &rejected, &details)?;
        let nothing_left = out.accepted.is_empty();
        self.settle(tid, &out, &head)?;
        if nothing_left {
            let status = match (out.rejected.is_empty(), out.redundant.is_empty()) {
                (false, _) => "failed",
                (true, false) => "landed",
                (true, true) => "empty",
            };
            self.store.set_train_status(tid, status, &details)?;
            let _g = self.git_lock.lock().unwrap();
            let _ = gitops::delete_branch(&self.root, &train.branch);
        }
        Ok(())
    }

    /// Open the pull requests still missing and act on the ones that were merged or closed.
    fn land_pull_requests(&self, waiting: &[Train]) -> Result<()> {
        let (mut merged, mut closed) = (vec![], vec![]);
        for t in waiting {
            if self.stopping() {
                return Ok(());
            }
            match self.poll_pull_request(&t.id) {
                Ok(PullRequest::Merged) => merged.push(t.id.clone()),
                Ok(PullRequest::Closed) => closed.push(t.id.clone()),
                Ok(PullRequest::Open) => {}
                Err(e) => self.land_failed(&t.id, "land_failed", &e),
            }
        }
        // Merged ones first: merging a stacked candidate also merges the ones below it.
        if !merged.is_empty() {
            let base = self.base_commit(true)?;
            let mut landed = HashSet::new();
            for id in &merged {
                self.mark_landed(id, &base, &mut landed, None)?;
            }
            self.after_landing(&landed, &base)?;
        }
        for id in &closed {
            let t = self.store.train(id)?;
            if !is_pending(&t.status) {
                continue;
            }
            // They work on top of it; it is dropped once they stopped.
            if self.stop_fixes(id)? {
                continue;
            }
            let note = format!("the pull request of train {id} was closed without merging");
            match self.drop_candidates(vec![t.id.clone()], &[], &note) {
                Ok(_) => self.store.event(None, Some(id), "pr_closed", &note)?,
                Err(e) => self.land_failed(id, "land_failed", &e),
            }
        }
        Ok(())
    }

    fn poll_pull_request(&self, id: &str) -> Result<PullRequest> {
        let mut t = self.store.train(id)?;
        let held = self.held(&t)?;
        if let Some(why) = &held {
            self.note_held(id, why)?;
        }
        if t.pr_url.is_none() {
            if held.is_some() {
                return Ok(PullRequest::Open);
            }
            // Already requested from a connector that returns no URL: only the base can tell.
            if self.store.last_train_event(id, "pr_requested")?.is_some() {
                return Ok(PullRequest::Open);
            }
            let tasks = t.accepted.iter().map(|id| self.store.task(id)).collect::<Result<Vec<_>>>()?;
            let parent = t.parent.as_deref().and_then(|p| self.store.train(p).ok());
            let parent = parent.filter(|p| self.awaits_landing(p));
            if let Some(url) = self.publish(&t.branch, id, &tasks, parent.as_ref())? {
                self.store.set_train_pr(id, &url)?;
            }
            t = self.store.train(id)?;
        }
        let Some(url) = &t.pr_url else { return Ok(PullRequest::Open) };
        let (view, unseen) = View::read(&self.root, url)?;
        match view.state.as_str() {
            "MERGED" => {
                // What it was merged with tells whether the latest fixes are in.
                self.store.update_pull(id, |p| p.head = view.head)?;
                return Ok(PullRequest::Merged);
            }
            "CLOSED" => return Ok(PullRequest::Closed),
            "OPEN" => {}
            other => bail!("gh pr view reported an unknown state {other:?}"),
        }
        let asked = self.store.last_train_event(id, "auto_merge")?.is_some_and(|said| said != AUTO_MERGE_OFF);
        if held.is_some() {
            // Asked for before the settings wanted an approval.
            if asked {
                crate::github::run(&self.root, &["pr", "merge", url, "--disable-auto"])
                    .context("turning off its auto-merge, as it has delicate changes that wait for your approval")?;
                self.store.event(None, Some(id), "auto_merge", AUTO_MERGE_OFF)?;
            }
            return Ok(PullRequest::Open);
        }
        // A stacked pull request is only merged automatically after the one below it.
        if self.cfg.integration.auto_merge && !self.parent_awaits_landing(&t) && !asked {
            match crate::github::run(&self.root, &["pr", "merge", url, "--auto", "--merge"]) {
                Ok(_) => self.store.event(None, Some(id), "auto_merge", url)?,
                Err(e) => self.land_failed(id, "auto_merge_failed", &e),
            }
        }
        let followed = match unseen {
            Some(why) => Err(anyhow!("its checks and comments cannot be read: {why}")),
            None => self.follow_pull(id, &view),
        };
        if let Err(e) = followed {
            self.land_failed(id, "pr_follow_failed", &e);
        }
        Ok(PullRequest::Open)
    }

    /// A merged candidate: its parents first, then its tasks become `merged` and it is `landed`.
    /// `with` is the commit that was merged, for a parent that landed with a candidate stacked on it.
    fn mark_landed(&self, id: &str, base: &str, landed: &mut HashSet<String>, with: Option<&str>) -> Result<()> {
        let t = self.store.train(id)?;
        if !is_pending(&t.status) {
            return Ok(());
        }
        let own = t.pull.as_ref().map(|p| p.head.as_str()).filter(|h| !h.is_empty()).or(t.head_commit.as_deref());
        let merged = with.or(own).unwrap_or(base);
        if let Some(p) = &t.parent {
            self.mark_landed(p, base, landed, Some(merged))?;
        }
        let mut left = false;
        for task in &t.accepted {
            let task = self.store.task(task)?;
            // A fix pushed too late for what was merged has not landed.
            if task.status == "integrable"
                && task.recovery.pull_fix.is_some()
                && let Some(head) = &task.head_commit
                && !gitops::is_ancestor(&self.root, head, merged)
                && !gitops::already_contains(&self.root, base, head)
            {
                left = true;
                if with.is_none() {
                    let why = "the pull request was merged without it; it goes into another train";
                    self.store.transition(&task.id, "completed", Some(why))?;
                }
                continue;
            }
            if task.status == "integrable" {
                self.store.transition(&task.id, "merged", None)?;
                self.store.event(Some(&task.id), Some(&t.id), "merged", "its pull request was merged")?;
                self.retire_merged(&task, base);
            }
        }
        // Its own pull request stays open with the fixes that the merged one did not have.
        if left && with.is_some() {
            return Ok(());
        }
        self.store.set_train_status(&t.id, "landed", "the pull request was merged")?;
        landed.insert(t.id);
        Ok(())
    }

    /// After a train landed: move the branches of completed tasks onto the new base, so that
    /// conflicts surface early and small. A branch that cannot be rebased is left as it is.
    fn rebase_completed(&self, base: &str) -> Result<()> {
        // A train being assembled (maybe by another process) is merging these branches.
        if self.store.trains(50)?.iter().any(|t| t.status == "running") {
            return Ok(());
        }
        self.write_union_attributes()?;
        for t in self.store.tasks(Some("completed"))? {
            match self.rebase_task(&t, base) {
                Ok(false) => {}
                Ok(true) => {
                    let note = format!("onto the new base {}", short(base));
                    self.store.event(Some(&t.id), None, "rebased", &note)?;
                }
                Err(e) => {
                    let note = format!("onto {}, the branch is left as it was: {e:#}", short(base));
                    self.store.event(Some(&t.id), None, "rebase_failed", &note)?;
                }
            }
        }
        Ok(())
    }

    /// Rebase the task's own commits onto `base`. Ok(false) when it is left alone on purpose: it is
    /// up to date, builds on a candidate that has not landed, contains merges, or is in use.
    fn rebase_task(&self, t: &Task, base: &str) -> Result<bool> {
        let (Some(branch), Some(start), Some(head)) = (&t.branch, &t.start_commit, &t.head_commit) else {
            return Ok(false);
        };
        let _g = self.git_lock.lock().unwrap();
        let full = format!("refs/heads/{branch}");
        if !gitops::branch_exists(&self.root, branch)
            || gitops::rev(&self.root, &full)? != *head
            || gitops::is_ancestor(&self.root, base, head)
            || !gitops::already_contains(&self.root, base, start)
        {
            return Ok(false);
        }
        // A plain rebase would drop merge commits, and conflict resolutions with them.
        if !gitops::git(&self.root, &["rev-list", "--merges", &format!("{start}..{head}")])?.is_empty() {
            return Ok(false);
        }
        // A kept worktree having the branch checked out moves along, if it has nothing to lose.
        let own = t.workspace.as_deref().map(Path::new).filter(|ws| {
            gitops::is_worktree(ws)
                && gitops::current_branch(ws).as_ref() == Some(branch)
                && gitops::is_dirty(ws).is_ok_and(|dirty| !dirty)
        });
        if own.is_none() && gitops::is_checked_out(&self.root, branch) {
            return Ok(false);
        }
        let scratch = self.cfg.work_root(&self.root).join(format!("rebase-{}", t.id));
        gitops::add_detached_worktree(&self.root, &scratch, head)?;
        let rebased = gitops::rebase(&scratch, &self.merge_options(), base, start, head)
            .and_then(|_| gitops::rev(&scratch, "HEAD"));
        gitops::remove_worktree(&self.root, &scratch)?;
        let new = rebased?;
        match own {
            Some(ws) => gitops::git(ws, &["reset", "--keep", "-q", &new])?,
            None => gitops::git(&self.root, &["update-ref", &full, &new, head])?,
        };
        self.store.set_rebased(&t.id, base, &new)
    }

    /// Delete the branches of landed trains, except those a train that has not landed yet is stacked on.
    /// Looks at every landed train still having a branch, so one kept for that reason is deleted later.
    fn delete_landed_train_branches(&self, just_landed: &HashSet<String>, base: &str) -> Result<()> {
        let trains = self.store.trains(200)?;
        let stacked_on: HashSet<&str> = trains
            .iter()
            .filter(|t| t.status == "running" || is_pending(&t.status))
            .filter_map(|t| t.parent.as_deref())
            .collect();
        for t in trains.iter().filter(|t| t.status == "landed" && !stacked_on.contains(t.id.as_str())) {
            // Without a local branch there is only something left to do (on the remote) when it just landed.
            if let Some(head) = t.head_commit.as_deref()
                && (just_landed.contains(&t.id) || gitops::branch_exists(&self.root, &t.branch))
            {
                self.delete_merged_branch((None, Some(&t.id)), &t.branch, head, base);
            }
        }
        Ok(())
    }

    /// Delete a merged ForgeTrain branch, locally and (when ForgeTrain pushes) on the remote. It is kept
    /// if it is checked out, or if it moved past `head` with changes that are not in the base.
    /// Failures are recorded as events; they never fail the caller.
    fn delete_merged_branch(&self, (task, train): (Option<&str>, Option<&str>), branch: &str, head: &str, base: &str) {
        let record = |kind: &str, details: String| {
            let _ = self.store.event(task, train, kind, &details);
        };
        {
            let _g = self.git_lock.lock().unwrap();
            if gitops::branch_exists(&self.root, branch) {
                let merged = gitops::rev(&self.root, &format!("refs/heads/{branch}"))
                    .is_ok_and(|tip| tip == head || gitops::already_contains(&self.root, base, &tip));
                if !merged || gitops::is_checked_out(&self.root, branch) {
                    return;
                }
                if let Err(e) = gitops::delete_branch(&self.root, branch) {
                    record("branch_delete_failed", format!("{branch}: {e:#}"));
                    return;
                }
                record("branch_deleted", branch.to_string());
            }
        }
        let remote = &self.cfg.integration.remote;
        let published = self.cfg.integration.push_candidates
            || self.delivery_connector().is_some()
            || (self.cfg.integration.lands() && gitops::git_ok(&self.root, &["remote", "get-url", remote]));
        if published {
            match gitops::delete_remote_branch(&self.root, remote, branch) {
                Ok(true) => record("branch_deleted", format!("{branch} on {remote}")),
                Ok(false) => {}
                Err(e) => record("branch_delete_failed", format!("{e:#}")),
            }
        }
    }

    // ---------------------------------------------------------------- tasks

    /// Execute one ready task to completion. Returns the final status.
    pub fn run_task(&self, id: &str) -> Result<String> {
        self.skip_blocked(Some(id))?;
        if !self.store.claim(id)? {
            return Ok(self.store.task(id)?.status);
        }
        let before = self.store.task(id)?;
        if before.repair.is_none() && before.recovery.judgement.is_some() {
            self.store.update_recovery(id, |r| r.judgement = None)?;
        }
        let mut result = self.execute(id);
        let log = self.log_path(id);
        // Failed attempts count too: they tell what the next one is likely to touch.
        if let Err(e) = self.record_files(id) {
            procs::log_line(&log, &format!("--- forgetrain: could not record the changed files: {e:#}"));
        }
        if result.is_err() {
            self.keep_output(id, None)?;
        }
        let mut unmet = false;
        if let Ok(End::Completed(head)) = result {
            (result, unmet) = self.accept(id, head, &before)?;
        }
        // Learn how the automatically chosen model did.
        let success = match &result {
            _ if self.store.has_messages(id) => None,
            _ if unmet => Some(false),
            Ok(End::Completed(_) | End::NoChange(_)) => Some(true),
            Ok(End::Failed(_)) => Some(false),
            _ => None,
        };
        if let Some(success) = success {
            let t = self.store.task(id)?;
            if let Some(run) = t.recovery.auto.as_ref().filter(|a| a.run == t.attempts)
                && let Err(e) = self.store.record_outcome(id, run, success)
            {
                procs::log_line(&log, &format!("--- forgetrain: could not record the outcome: {e:#}"));
            }
        }
        let result = match result {
            Ok(End::Failed(failure)) => match self.handle_failure(id, *failure) {
                // Its checks passed after all.
                Ok(End::Completed(head)) => self.accept(id, head, &before)?.0,
                other => other,
            },
            other => other,
        };
        let result = result.and_then(|end| self.settle_messages(id, end));
        // Cancelled just as the agent ended: going back to the queue would forget it.
        let result = match result {
            Ok(
                End::Asked(_)
                | End::Approval(..)
                | End::Deferred(_)
                | End::Requeue(..)
                | End::Interrupted
                | End::Messaged,
            ) if self.store.cancel_requested(id) => Ok(End::Cancelled),
            other => other,
        };
        // The task is done: nothing is left to tell a next attempt, to port or to resume.
        if matches!(result, Ok(End::Completed(_) | End::NoChange(_))) {
            self.store.update_recovery(id, |r| {
                (r.output, r.port, r.session) = (String::new(), None, None);
                r.quality_failed = false;
            })?;
        } else if !matches!(result, Ok(End::Messaged)) {
            // Only kept in case a message came until now.
            self.store.update_recovery(id, |r| r.session = r.session.take().filter(|s| s.stopped != MESSAGED))?;
        }
        let final_status = match result {
            Ok(End::Completed(head)) => {
                self.store.set_head(id, &head)?;
                let t = self.store.transition(id, "completed", None)?;
                procs::log_line(&log, "=== forgetrain: task checked ===");
                // The scheduler looks again.
                if let Err(e) = self.guard_task(&t) {
                    procs::log_line(&log, &format!("--- could not ask for an approval: {e:#}"));
                }
                "completed"
            }
            Ok(End::NoChange(reason)) => {
                self.store.transition(id, "no_change", Some(&reason))?;
                procs::log_line(&log, &format!("=== forgetrain: nothing to do: {reason} ==="));
                "no_change"
            }
            Ok(End::Asked(question)) => {
                self.store.ask(id, &question)?;
                procs::log_line(&log, &format!("=== forgetrain: waiting for the user's answer to: {question} ==="));
                "ready"
            }
            Ok(End::Approval(step, what)) => {
                let r = self.store.task(id)?.recovery;
                // After the work, the text names what is delicate in it (see `approval_text`).
                let finished = r.flow.and_then(|f| f.head);
                let named = r.risk.filter(|r| Some(&r.head) == finished.as_ref() && !r.found.is_empty());
                let print = named.map(|r| r.print).unwrap_or_default();
                self.store.ask_approval(id, &step, &what, &print)?;
                procs::log_line(&log, &format!("=== forgetrain: waiting for the user's approval ({step}) ==="));
                "ready"
            }
            Ok(End::Deferred(why)) => {
                self.store.put_off(id, &why)?;
                self.store.event(Some(id), None, "deferred", &why)?;
                procs::log_line(&log, &format!("=== forgetrain: not run now: {why} ==="));
                "ready"
            }
            Ok(End::Requeue(why, note)) => {
                self.store.transition(id, "ready", Some(&why))?;
                self.store.event(Some(id), None, "requeued", &note)?;
                procs::log_line(&log, &format!("=== forgetrain: task requeued: {note} ==="));
                "ready"
            }
            Ok(End::Failed(_)) => unreachable!("handle_failure never returns it"),
            Ok(End::Cancelled) => {
                self.store.transition(id, "cancelled", Some("cancelled by user"))?;
                procs::log_line(&log, "=== forgetrain: task cancelled ===");
                "cancelled"
            }
            Ok(End::Interrupted) => {
                self.store.put_off(id, "interrupted by shutdown; requeued")?;
                procs::log_line(&log, "=== forgetrain: interrupted by shutdown, task requeued ===");
                "ready"
            }
            Ok(End::Messaged) => {
                self.store.put_off(id, MESSAGED)?;
                procs::log_line(&log, &format!("=== forgetrain: task requeued: {MESSAGED} ==="));
                "ready"
            }
            Err(e) => {
                let msg = format!("{e:#}");
                procs::log_line(&log, &format!("=== forgetrain: task failed: {msg} ==="));
                self.store.transition(id, "failed", Some(&msg))?;
                "failed"
            }
        };
        if matches!(final_status, "completed" | "cancelled" | "failed" | "no_change") {
            self.retire_worktree(id, final_status);
        }
        Ok(final_status.to_string())
    }

    /// Remember the output of the check `failure` failed on, for the next run of task `id`.
    fn keep_output(&self, id: &str, failure: Option<&Failure>) -> Result<()> {
        let output = failure.filter(|f| f.check.is_some()).map(|f| f.output.clone()).unwrap_or_default();
        let combined = failure.is_some_and(|f| f.combined);
        self.store.update_recovery(id, |r| (r.output, r.combined) = (output, combined))
    }

    /// Store the files the task's branch changes since it was created.
    fn record_files(&self, id: &str) -> Result<()> {
        let t = self.store.task(id)?;
        if let (Some(branch), Some(start)) = (&t.branch, &t.start_commit)
            && gitops::branch_exists(&self.root, branch)
        {
            let files = gitops::changed_files(&self.root, start, &format!("refs/heads/{branch}"))?;
            if !files.is_empty() {
                self.store.set_files(id, &files)?;
            }
        }
        Ok(())
    }

    /// Model and budget for the next attempt of `task`: task settings, then the first
    /// `[[agent.route]]` (without `attempts`) whose labels match, then the agent defaults. Returns the
    /// limits for this attempt and the task's total budget.
    pub fn limits_for(&self, task: &Task) -> (agent::RunLimits, Option<f64>) {
        let a = &self.agent_for(task);
        let route = Self::route(a, task, None);
        let mut model = task
            .model
            .clone()
            .or_else(|| route.map(|r| r.model.clone()).filter(|m| !m.is_empty()))
            .or_else(|| Some(a.model.clone()).filter(|m| !m.trim().is_empty()));
        if model.as_deref() == Some(AUTO) {
            model = self.auto_choice(task, false).model;
        }
        let total = task
            .max_budget_usd
            .or_else(|| route.map(|r| r.max_budget_usd).filter(|b| *b > 0.0))
            .or_else(|| Some(a.max_budget_usd).filter(|b| *b > 0.0));
        let left = total.map(|t| (t - task.cost_usd).max(0.0));
        (agent::RunLimits { model, budget_usd: left, resume: None }, total)
    }

    /// The first `[[agent.route]]` matching `task` for a run of type `kind`. Rules naming `attempts`
    /// only match those; with `kind` None, only rules for any type match.
    fn route<'a>(a: &'a AgentConfig, task: &Task, kind: Option<AttemptType>) -> Option<&'a RouteConfig> {
        a.route.iter().find(|r| {
            (r.labels.is_empty() || r.labels.iter().any(|l| task.labels.contains(l)))
                && (r.attempts.is_empty() || kind.is_some_and(|k| r.attempts.iter().any(|a| a == k.name())))
        })
    }

    /// The model a route naming the attempt type `kind` chooses for `task`.
    fn typed_model(&self, task: &Task, kind: AttemptType) -> Option<String> {
        // Rules for any type are not for cheap rounds, so an earlier one does not hide a typed rule.
        self.agent_for(task)
            .route
            .iter()
            .filter(|r| r.attempts.iter().any(|a| a == kind.name()))
            .find(|r| r.labels.is_empty() || r.labels.iter().any(|l| task.labels.contains(l)))
            .map(|r| r.model.clone())
            // Cheap rounds have no use for a choice by complexity: they keep their usual model.
            .filter(|m| !m.is_empty() && m != AUTO)
    }

    /// Limits of a full attempt of type `kind`: as [`Engine::limits_for`], with the model of the
    /// first route matching that type.
    fn full_limits(&self, task: &Task, kind: AttemptType) -> (agent::RunLimits, Option<f64>) {
        let (mut limits, total) = self.limits_for(task);
        if task.model.is_none()
            && let Some(model) =
                Self::route(&self.agent_for(task), task, Some(kind)).map(|r| r.model.clone()).filter(|m| !m.is_empty())
        {
            limits.model = match model.as_str() {
                AUTO => self.auto_choice(task, false).model,
                _ => Some(model),
            };
        }
        (limits, total)
    }

    /// The model of `task`, for attempts of type `kind`, is chosen automatically: it is "auto" where
    /// the task, a route or `agent.model` sets it.
    pub fn auto_applies(&self, task: &Task, kind: Option<AttemptType>) -> bool {
        let a = &self.agent_for(task);
        let routed = |kind| Self::route(a, task, kind).map(|r| r.model.as_str()).filter(|m| !m.is_empty());
        let model = task
            .model
            .as_deref()
            .or_else(|| kind.and_then(|k| routed(Some(k))))
            .or_else(|| routed(None))
            .unwrap_or(&a.model);
        model == AUTO
    }

    /// The usage left that automatic choices depend on: the best account of the provider and the daily
    /// budget. Without `fresh`, from the usage already known, never waiting for a provider.
    pub fn quota(&self, fresh: bool) -> Quota {
        self.quota_of(&self.cfg.agent.provider, fresh)
    }

    fn quota_of(&self, provider: &str, fresh: bool) -> Quota {
        let usage = accounts::ACCOUNT_PROVIDERS
            .contains(&provider)
            .then(|| {
                accounts::Accounts::open_default()
                    .and_then(|a| if fresh { a.pick(provider) } else { a.pick_cached(provider) })
            })
            .and_then(|pick| match pick {
                Ok(accounts::Pick::Chosen(c)) => Some(c.1),
                _ => None,
            });
        let cap = self.cfg.agent.daily_budget_usd;
        let daily = (cap > 0.0)
            .then(|| self.store.spend(Some(24)).ok())
            .flatten()
            .map(|spent| ((cap - spent) * 100.0 / cap).max(0.0));
        Quota::new(usage.as_ref(), daily, chrono::Utc::now())
    }

    /// The model `agent.model = "auto"` gives the next attempt of `task`.
    pub fn auto_choice(&self, task: &Task, fresh: bool) -> Choice {
        self.choice_with(task, &self.quota_of(&self.agent_for(task).provider, fresh))
    }

    /// [`Engine::auto_choice`] for usage already gathered.
    fn choice_with(&self, task: &Task, quota: &Quota) -> Choice {
        let complexity =
            task.complexity.as_deref().and_then(Tier::parse).or_else(|| automodel::heuristic(task).map(|(t, _)| t));
        let r = &task.recovery;
        // A failure no attempt has answered yet counts already.
        let escalation = r.escalation + u32::from(r.quality_failed);
        automodel::choose(&self.agent_for(task), complexity, escalation, r.recommended, quota)
    }

    /// Record that the latest attempt failed on the quality of its work.
    fn quality_failed(&self, id: &str) -> Result<()> {
        self.store.update_recovery(id, |r| (r.quality_failed, r.recommended) = (true, None))
    }

    /// Model of a resumed session: its own, as changing it would lose the prompt cache, unless a
    /// `warm_fix` route chooses one (a model set on the task wins).
    fn warm_model(&self, task: &Task, session: &Session) -> Option<String> {
        let routed = task.model.is_none().then(|| self.typed_model(task, AttemptType::WarmFix)).flatten();
        routed.or_else(|| session.model.clone())
    }

    /// Why new attempts are paused, if `agent.daily_budget_usd` is reached.
    pub fn daily_budget_reached(&self) -> Result<Option<String>> {
        let cap = self.cfg.agent.daily_budget_usd;
        if cap <= 0.0 {
            return Ok(None);
        }
        let spent = self.store.spend(Some(24))?;
        Ok((spent >= cap).then(|| format!("daily budget reached: ${spent:.2} of ${cap:.2} spent in the last 24h")))
    }

    /// Remove a finished task's worktree according to `project.keep_worktrees` (the branch stays).
    fn retire_worktree(&self, id: &str, status: &str) {
        let keep = match self.cfg.project.keep_worktrees.as_str() {
            "all" => true,
            "none" => false,
            _ => status == "failed",
        };
        if !keep {
            self.remove_task_worktree(id);
        }
    }

    fn remove_task_worktree(&self, id: &str) {
        if let Ok(t) = self.store.task(id)
            && let Some(ws) = &t.workspace
        {
            let _g = self.git_lock.lock().unwrap();
            if gitops::remove_worktree(&self.root, Path::new(ws)).is_ok() {
                let _ = self.store.clear_workspace(id);
            }
        }
    }

    pub(crate) fn prompt_extra(&self) -> String {
        let mut extra = self.cfg.agent.instructions.trim().to_string();
        let file = self.cfg.agent.prompt_file.trim();
        if !file.is_empty() {
            let p = self.root.join(file);
            match std::fs::read_to_string(&p) {
                Ok(text) => {
                    if !extra.is_empty() {
                        extra.push_str("\n\n");
                    }
                    extra.push_str(text.trim());
                }
                Err(e) => eprintln!("[forgetrain] warning: cannot read agent.prompt_file {}: {e}", p.display()),
            }
        }
        match self.store.rules_prompt() {
            Ok(rules) if !rules.is_empty() => {
                if !extra.is_empty() {
                    extra.push_str("\n\n");
                }
                extra.push_str(&rules);
            }
            Ok(_) => {}
            Err(e) => eprintln!("[forgetrain] warning: cannot read the learned rules: {e:#}"),
        }
        extra
    }

    // ---------------------------------------------------------------- sandbox

    /// Tasks whose work counts as imported for `agent.sandbox`: they, or an epic above them, came from
    /// a ticket, or they once ran on top of such work.
    fn imported(tasks: &[Task], id: &str) -> bool {
        let find = |id: &str| tasks.iter().find(|t| t.id == id);
        let mut at = find(id);
        // As many steps as there are tasks: a cycle ends.
        for _ in 0..=tasks.len() {
            let Some(t) = at else { return false };
            if t.source.is_some() || t.recovery.sandboxed {
                return true;
            }
            at = t.parent_id.as_deref().and_then(find);
        }
        false
    }

    /// Whether what runs for `task` (None: a train) in the worktree `ws` must be sandboxed.
    fn must_sandbox(&self, task: Option<&str>, ws: &Path) -> Result<bool> {
        match self.cfg.agent.sandbox.as_str() {
            "off" => return Ok(false),
            "all" => return Ok(true),
            _ => {}
        }
        let tasks = self.store.tasks(None)?;
        if let Some(id) = task
            && Self::imported(&tasks, id)
        {
            return Ok(true);
        }
        // Imported work that has not landed may be in there: from a dependency, a chained candidate, a
        // train or a merge in progress.
        let mut revs = vec![gitops::rev(ws, "HEAD")?];
        revs.extend(gitops::rev(ws, "MERGE_HEAD").ok());
        for t in tasks.iter().filter(|t| t.status != "merged") {
            let Some(head) = &t.head_commit else { continue };
            if Self::imported(&tasks, &t.id) && revs.iter().any(|r| gitops::may_contain(ws, r, head)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Run `spec` for `task`, in the sandbox if `agent.sandbox` asks for it. Fails rather than running
    /// without when it cannot be sandboxed.
    fn run_spec(
        &self,
        spec: procs::Spec,
        task: Option<&str>,
        needs: &sandbox::Needs,
        stop: &dyn Fn() -> bool,
        say: &mut dyn FnMut() -> procs::Say,
    ) -> Result<procs::Outcome> {
        if !self.must_sandbox(task, &spec.cwd)? {
            return procs::run_talking(spec, stop, say);
        }
        if let Some(id) = task
            && self.cfg.agent.sandbox == "imported"
            && !self.store.task(id)?.recovery.sandboxed
        {
            // From now on its worktree is not to be trusted, whatever its history says.
            self.store.update_recovery(id, |r| r.sandboxed = true)?;
        }
        let log = spec.log.clone();
        let (spec, run) = sandbox::enter(&self.cfg, &self.root, spec, needs)?;
        procs::log_line(&log, "--- sandboxed");
        let outcome = procs::run_talking(spec, stop, say);
        for note in run.finish()? {
            procs::log_line(&log, &format!("--- sandbox: {note}"));
        }
        outcome
    }

    /// Why sandboxed tasks cannot run, if `agent.sandbox` is on.
    pub fn sandbox_problem(&self) -> Option<String> {
        if self.cfg.agent.sandbox == "off" {
            return None;
        }
        const KEPT: Duration = Duration::from_secs(20);
        let mut last = self.sandbox_checked.lock().unwrap();
        if let Some((at, problem)) = &*last
            && at.elapsed() < KEPT
        {
            return problem.clone();
        }
        let problem = sandbox::problem(&self.root);
        *last = Some((Instant::now(), problem.clone()));
        problem
    }

    /// Git in the worktrees must not run what sandboxed tasks left there.
    fn harden_git(&self) {
        if self.cfg.agent.sandbox != "off" {
            gitops::harden(&self.cfg.work_root(&self.root));
        }
    }

    /// Run the agent of `cfg` once on `task`: pick an account, record cost and usage, and park an
    /// account that hit its usage limit.
    #[allow(clippy::too_many_arguments)]
    fn run_agent(
        &self,
        cfg: &AgentConfig,
        task: &Task,
        ws: &Path,
        prompt: &str,
        prompt_file: &Path,
        log: &Path,
        limits: agent::RunLimits,
        resume: Option<&Session>,
        stop: &dyn Fn() -> bool,
        what: &str,
    ) -> Result<AgentRun> {
        self.run_worker(cfg, task, ws, prompt, prompt_file, log, limits, resume, stop, None, what)
    }

    /// [`Engine::run_agent`] for the agent that does the work, which the user can write to meanwhile:
    /// `told` are the messages that `prompt` has already, and `what` says on the dashboard what it is for.
    #[allow(clippy::too_many_arguments)]
    fn run_worker(
        &self,
        cfg: &AgentConfig,
        task: &Task,
        ws: &Path,
        prompt: &str,
        prompt_file: &Path,
        log: &Path,
        limits: agent::RunLimits,
        resume: Option<&Session>,
        stop: &dyn Fn() -> bool,
        told: Option<&[String]>,
        what: &str,
    ) -> Result<AgentRun> {
        let mut limits = limits;
        limits.resume = resume.map(|s| s.id.clone());
        if limits.model.is_none() && cfg.provider == "opencode" {
            // OpenCode without a configured model: use one of its free models (no account needed).
            limits.model = accounts::opencode_free_model();
        }
        // Agent account: the one of this provider with the most usage left.
        let mut account: Option<(accounts::Account, accounts::Usage)> = None;
        if let Some(session) = resume {
            // A session only exists for the account it was started with.
            if let Some(id) = &session.account {
                match accounts::Accounts::open_default()?.available(&cfg.provider, id)? {
                    Some(c) => account = Some(c),
                    None => return Ok(AgentRun::Deferred("the account of the session is not available".into())),
                }
            }
        } else if accounts::ACCOUNT_PROVIDERS.contains(&cfg.provider.as_str()) {
            match accounts::Accounts::open_default()?.pick(&cfg.provider)? {
                accounts::Pick::Default => {}
                accounts::Pick::Chosen(c) => account = Some(*c),
                accounts::Pick::Exhausted(why) => return Ok(AgentRun::Deferred(why)),
            }
        }
        let _running = account.as_ref().map(|(a, _)| accounts::RunGuard::new(&a.id));
        self.store.set_account(&task.id, account.as_ref().map(|(a, _)| a.name.as_str()))?;
        let mut spec = agent::spec(cfg, &self.root, ws, task, prompt, prompt_file, log, &limits)?;
        spec.env.extend(self.cfg.project.env.iter().map(|(k, v)| (k.clone(), v.clone())));
        spec.args.extend(agent::check_args(cfg, self.cfg.validation.task_checks()).into_iter().map(Into::into));
        if let Some((a, u)) = &account {
            spec.env_remove.extend(accounts::env_remove_for(a));
            spec.env.extend(accounts::env_for(a));
            spec.args.splice(0..0, accounts::args_for(a).into_iter().map(Into::into));
            procs::log_line(
                log,
                &format!(
                    "--- account: {} ({}{})",
                    a.name,
                    a.provider,
                    u.remaining_pct.map(|r| format!(", {r:.0}% of its usage left")).unwrap_or_default()
                ),
            );
        }
        if account.is_none() {
            spec.env_remove.extend(accounts::env_remove_default(&cfg.provider));
        }
        if told.is_some() {
            agent::take_messages(&mut spec, cfg, prompt);
        }
        procs::log_line(
            log,
            &format!(
                "--- agent: {} {:?}{}{}",
                Path::new(&spec.program).display(),
                spec.args,
                limits.model.as_ref().map(|m| format!(" [model {m}]")).unwrap_or_default(),
                limits.budget_usd.map(|b| format!(" [budget left {}]", usd(b))).unwrap_or_default()
            ),
        );
        // About four characters per token: enough to compare prompts.
        let size = prompt.chars().count();
        procs::log_line(log, &format!("--- prompt: {size} characters (about {} tokens)", size.div_ceil(4)));
        let offset = log_len(log);
        let config = account.as_ref().map(|(a, _)| a.clone()).unwrap_or_else(|| accounts::current_login(&cfg.provider));
        let needs = sandbox::Needs {
            agent: Some((cfg.provider.as_str(), accounts::config_dir(&config))),
            read: vec![prompt_file.to_path_buf()],
            write: agent::usage_file(&cfg.provider, log).into_iter().collect(),
            keep: true,
        };
        let _doing = self.doing.start(Doing {
            task: Some(task.id.clone()),
            what: what.into(),
            place: activity::HERE,
            provider: Some(cfg.provider.clone()),
            model: limits.model.clone(),
            account: account.as_ref().map(|(a, _)| a.name.clone()),
            ..Default::default()
        });
        let start = Instant::now();
        let outcome = match told {
            Some(told) => {
                let account = account.as_ref().map(|(a, _)| a.id.as_str());
                self.run_open(spec, cfg, account, &task.id, told, &needs, stop)?
            }
            None => self.run_spec(spec, Some(&task.id), &needs, stop, &mut || procs::Say::End)?,
        };
        machines::record(machines::SERVER, Did::Agent, start.elapsed());
        let output = read_from(log, offset);
        let mut result = agent::parse_result(&output);
        let mut session = agent::session_id(&cfg.provider, &output).map(|id| Session {
            id,
            provider: cfg.provider.clone(),
            account: account.as_ref().map(|(a, _)| a.id.clone()),
            model: limits.model.clone(),
            reported_usd: resume.map_or(0.0, |s| s.reported_usd),
            ..Default::default()
        });
        // A resumed Claude session reports the cost of all of it: only what this run added counts. An
        // estimate (the run was killed) covers this run alone.
        if cfg.provider == "claude"
            && let Some(r) = result.as_mut().filter(|r| r.subtype.as_deref() != Some(agent::INCOMPLETE))
            && let Some(total) = r.cost_usd
        {
            if let Some(before) = resume.map(|s| s.reported_usd).filter(|before| total >= *before) {
                r.cost_usd = Some(total - before);
            }
            if let Some(s) = &mut session {
                s.reported_usd = total;
            }
        }
        let report = agent::take_usage_report(&cfg.provider, log);
        if let Some(note) = agent::copilot_usage_note(&output).filter(|_| cfg.provider == "copilot") {
            procs::log_line(log, &format!("--- {note}"));
        }
        let tokens = report.as_deref().and_then(agent::parse_tokens).or_else(|| agent::parse_tokens(&output));
        if let Some(tokens) = tokens {
            procs::log_line(log, &format!("--- tokens used by attempt {}: {tokens}", task.attempts));
        }
        if let Some((a, _)) = &account {
            let tokens = tokens.unwrap_or(0);
            let cost = result.as_ref().and_then(|r| r.cost_usd).unwrap_or(0.0);
            let project = self.root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let model = limits.model.as_deref().unwrap_or("");
            let recorded = accounts::Accounts::open_default().and_then(|s| {
                s.record(&a.id, &project, &task.id, model, tokens, cost)?;
                s.check_in_background(a);
                Ok(())
            });
            if let Err(e) = recorded {
                procs::log_line(log, &format!("--- forgetrain: could not record account usage: {e:#}"));
            }
        }
        if let Some(r) = &result {
            if let Some(cost) = r.cost_usd {
                self.store.add_cost(&task.id, task.attempts, limits.model.as_deref(), cost)?;
            }
            procs::log_line(
                log,
                &format!(
                    "--- agent result{}: {}",
                    r.cost_usd
                        .map(|c| {
                            let estimated =
                                if r.subtype.as_deref() == Some(agent::INCOMPLETE) { "estimated " } else { "" };
                            format!(" ({estimated}cost ${c:.4})")
                        })
                        .unwrap_or_default(),
                    r.text.as_deref().unwrap_or("").trim()
                ),
            );
        }
        let reported_error = result.as_ref().filter(|r| r.is_error).map(|r| {
            if r.subtype.as_deref() == Some("error_max_budget_usd") {
                format!(
                    "agent stopped: the remaining budget ({}) is exhausted",
                    usd(limits.budget_usd.unwrap_or_default())
                )
            } else {
                r.text.clone().or_else(|| r.subtype.clone()).unwrap_or_else(|| "agent reported an error".into())
            }
        });
        // The account ran out of usage: park it and run the task again on another account.
        if let Some((a, u)) = &account
            && !matches!(outcome, procs::Outcome::Exited(Some(0)) if reported_error.is_none())
            && !matches!(outcome, procs::Outcome::Cancelled)
        {
            let exited = matches!(outcome, procs::Outcome::Exited(_));
            if let Some(said) = agent::usage_limit_error(&cfg.provider, &output, result.as_ref(), exited) {
                let until = [u.five_hour.as_ref(), u.weekly.as_ref()]
                    .into_iter()
                    .flatten()
                    .filter(|w| w.used_pct >= 90.0)
                    .filter_map(|w| w.resets_at.as_deref().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()))
                    .map(|t| t.with_timezone(&chrono::Utc))
                    .min()
                    .unwrap_or_else(|| chrono::Utc::now() + chrono::Duration::hours(1));
                accounts::Accounts::open_default()?.block(&a.id, until, &said)?;
                self.store.read_messages(&task.id, told.unwrap_or_default(), false)?;
                return Ok(AgentRun::LimitHit(format!(
                    "account '{}' hit its usage limit ({})",
                    a.name,
                    said.chars().take(160).collect::<String>()
                )));
            }
        }
        Ok(AgentRun::Ran(Box::new(AgentOutput { outcome, result, reported_error, offset, session })))
    }

    // ---------------------------------------------------------------- warm retries

    /// A later run can still resume `session`.
    fn can_resume(&self, cfg: &AgentConfig, session: &Session) -> Result<bool> {
        let provider = cfg.provider.as_str();
        if cfg.fix_rounds == 0 || !agent::resumable(provider) || session.provider != provider {
            return Ok(false);
        }
        Ok(match &session.account {
            Some(id) => accounts::Accounts::open_default()?.available(provider, id)?.is_some(),
            None => true,
        })
    }

    /// Resume the session of an attempt with `prompt` (`why`: what it is about). None if that is not
    /// possible: no session, no rounds or budget left, or no usable account.
    fn warm_round(&self, w: &mut Warm, prompt: &str, why: &str) -> Result<Option<Box<AgentOutput>>> {
        if w.left == 0 { Ok(None) } else { self.resume_round(w, prompt, why, true) }
    }

    /// [`Engine::warm_round`], where only those that are fixes count (`counts`). The messages of the user
    /// that wait are told after `prompt`.
    fn resume_round(&self, w: &mut Warm, prompt: &str, why: &str, counts: bool) -> Result<Option<Box<AgentOutput>>> {
        if (w.stop)() {
            return Ok(None);
        }
        let Some(session) = w.session.clone() else { return Ok(None) };
        if !self.can_resume(w.cfg, &session)? {
            return Ok(None);
        }
        let task = self.store.task(&w.task.id)?;
        let (task_limits, _) = self.limits_for(&task);
        let spent = task.cost_usd - w.task.cost_usd;
        let cap = w.cap.map(|c| (c - spent).max(0.0));
        let budget_usd = [cap, task_limits.budget_usd].into_iter().flatten().reduce(f64::min);
        let skip = match budget_usd {
            Some(left) if left <= 0.0 => Some("the budget is spent".to_string()),
            _ => self.daily_budget_reached()?,
        };
        if let Some(skip) = skip {
            procs::log_line(w.log, &format!("--- no warm retry: {skip}"));
            return Ok(None);
        }
        if counts {
            w.left -= 1;
            let note = format!("resuming session {} ({} left after this): {why}", session.id, w.left);
            procs::log_line(w.log, &format!("--- warm retry: {note}"));
            self.store.event(Some(&task.id), None, "warm_retry", &note)?;
        } else {
            let note = format!("continuing session {}: {why}", session.id);
            procs::log_line(w.log, &format!("--- {note}"));
            self.store.event(Some(&task.id), None, "resumed", &note)?;
        }
        let prompt = &with_messages(prompt, &task);
        let told = task.recovery.unread_ids();
        let prompt_file = state_dir(&self.root).join("logs").join(format!("{}.warm.prompt.md", task.id));
        std::fs::write(&prompt_file, prompt)?;
        let limits = agent::RunLimits { model: self.warm_model(&task, &session), budget_usd, resume: None };
        let run = self.run_worker(
            w.cfg,
            &task,
            w.ws,
            prompt,
            &prompt_file,
            w.log,
            limits,
            Some(&session),
            w.stop,
            Some(&told),
            "work",
        )?;
        match run {
            AgentRun::Deferred(why) | AgentRun::LimitHit(why) => {
                procs::log_line(w.log, &format!("--- warm retry not possible: {why}"));
                Ok(None)
            }
            AgentRun::Ran(run) => {
                // A run killed early may not have named its session: it is still the same one.
                w.session = run.session.clone().or(Some(session));
                Ok(Some(run))
            }
        }
    }

    /// See `run` to its end: while a timeout, the budget or a message of the user stops it, continue its session.
    fn finish_run(&self, w: &mut Warm, mut run: Box<AgentOutput>) -> Result<Finished> {
        let minutes = w.cfg.timeout_minutes;
        loop {
            let error = match run.check(w.log, minutes) {
                Ok(done) => match self.message_round(w)? {
                    Some(next) => {
                        run = next;
                        continue;
                    }
                    None if done => return Ok(Finished::Done(run)),
                    None => return Ok(Finished::Stopped),
                },
                Err(e) => e,
            };
            let limit = run.stopped_by_limit(minutes);
            if let Some(why) = &limit {
                let prompt = agent::continue_prompt(why, self.cfg.validation.task_checks(), self.cfg.agent.auto_commit);
                if let Some(next) = self.warm_round(w, &prompt, why)? {
                    run = next;
                    continue;
                }
            }
            if (w.stop)() {
                return Ok(Finished::Stopped);
            }
            return Ok(Finished::Failed { error, offset: run.offset, limit });
        }
    }

    /// Keep the session of a full attempt stopped by `limit` or a question, so that the next one continues it.
    fn keep_session(&self, w: &Warm, limit: Option<String>) -> Result<()> {
        if let (Some(why), Some(session)) = (limit, &w.session) {
            let session = Session { stopped: why, text: task_text(w.task), ..session.clone() };
            self.store.update_recovery(&w.task.id, |r| r.session = Some(session))?;
        }
        Ok(())
    }

    /// If a full attempt ended with a question for the user (in `said`, or else in the log from
    /// `offset`), keep its work and its session for when they answer.
    fn asked(&self, w: &Warm, said: Option<&str>, offset: u64) -> Result<Option<End>> {
        if !w.cfg.questions {
            return Ok(None);
        }
        let question = match said {
            Some(said) => agent::question(said, true),
            None => agent::question(&read_from(w.log, offset), false),
        };
        let Some(question) = question else { return Ok(None) };
        // Without auto_commit it stays uncommitted in the worktree, which is kept.
        if self.cfg.agent.auto_commit {
            let message = format!("WIP: {}\n\nForgeTrain task {}", w.task.title, w.task.id);
            self.commit_leftovers(w.ws, &message, "the work done before asking", w.log)?;
        }
        self.keep_session(w, Some(ASKED.into()))?;
        Ok(Some(End::Asked(question)))
    }

    /// Commit what an agent left uncommitted, an unfinished merge included.
    fn commit_leftovers(&self, ws: &Path, message: &str, what: &str, log: &Path) -> Result<()> {
        if gitops::merging(ws) || gitops::is_dirty(ws)? {
            if !self.cfg.agent.auto_commit {
                bail!("agent left uncommitted changes (auto_commit = false)");
            }
            gitops::commit_all(ws, message)?;
            procs::log_line(log, &format!("--- forgetrain: committed {what}"));
        }
        Ok(())
    }

    /// A "save to repository" of a chat artifact: ForgeTrain writes the file itself and checks it
    /// like any other work. No agent runs, so a failing check is final.
    fn save_run(&self, task: &Task, path: &str, ws: &Path, start: &str, log: &Path) -> Result<End> {
        self.store.set_ran(&task.id, cloud::LOCAL, "ForgeTrain writes the file itself, without an agent")?;
        artifacts::write_saved(&self.saved_file(&task.id), ws, path)?;
        procs::log_line(log, &format!("--- forgetrain: writing {path}"));
        // Also when git ignores the path: the user asked for it.
        gitops::git(ws, &["--literal-pathspecs", "add", "-f", "--", path])?;
        if !gitops::git_ok(ws, &["diff", "--cached", "--quiet"]) {
            gitops::commit_all(ws, &format!("{}\n\nForgeTrain task {}", task.title, task.id))?;
        }
        if gitops::commits_ahead(ws, start, "HEAD")? == 0 {
            return Ok(End::NoChange(format!("{path} already has this content")));
        }
        let head = gitops::rev(ws, "HEAD")?;
        let stop = || self.stopping() || self.store.cancel_requested(&task.id);
        match self.validate(Some(&task.id), ws, log, &stop, self.cfg.validation.task_checks(), Stage::Task)? {
            Check::Pass => Ok(End::Completed(head)),
            Check::Fail(f) => bail!("{}", f.why),
            Check::Stopped => Ok(self.stop_reason(&task.id)),
        }
    }

    fn execute(&self, id: &str) -> Result<End> {
        let task = self.store.task(id)?;
        let log = self.log_path(id);
        let base_ref = self.cfg.project.base_ref().to_string();
        procs::log_line(
            &log,
            &format!("\n=== forgetrain: attempt {} started {} ===", task.attempts, crate::store::now()),
        );
        let branch = format!("forgetrain/task-{}", task.id);
        let ws = self.cfg.work_root(&self.root).join(&task.id);
        if let Some(work) = &task.repair {
            self.store.set_ran(id, cloud::LOCAL, "conflicts are repaired on this machine")?;
            return self.merge_run(id, work, &branch, &ws, &log, None);
        }
        if let Some(fix) = &task.recovery.fix {
            self.store.set_ran(id, cloud::LOCAL, "targeted fixes run on this machine")?;
            return self.merge_run(id, &fix.work, &branch, &ws, &log, Some(fix));
        }
        let process = self.steps_of(&task)?;
        // With a message to follow, the work is not done yet.
        if task.recovery.unread().next().is_none()
            && let Some(head) = self.work_in_review(&task, &branch)?
        {
            procs::log_line(&log, &format!("--- the work {} is done; going on with its reviews", short(&head)));
            return Ok(End::Completed(head));
        }
        if !task.depends_on.is_empty()
            && let Some(why) = self.preflight(&task, &branch, &ws, &log)?
        {
            return Ok(End::Deferred(why));
        }
        let fresh = !gitops::branch_exists(&self.root, &branch);
        let start = {
            let _g = self.git_lock.lock().unwrap();
            if !gitops::is_worktree(&ws) {
                if ws.exists() {
                    gitops::remove_worktree(&self.root, &ws)?;
                }
                if fresh {
                    // New work starts on top of accepted-but-unlanded candidates so it cannot conflict with them.
                    let (start, from) = self.start_for(&task)?;
                    let what = match &from {
                        Some(t) => format!("candidate of train {t} (not landed yet)"),
                        None => base_ref.clone(),
                    };
                    procs::log_line(&log, &format!("--- worktree from {what} @ {}", short(&start)));
                    self.store.set_start(id, &start)?;
                }
                let start = self.store.task(id)?.start_commit.unwrap_or_else(|| base_ref.clone());
                gitops::add_worktree(&self.root, &ws, &branch, &start).context("creating task worktree")?;
            }
            self.store.task(id)?.start_commit.unwrap_or_else(|| base_ref.clone())
        };
        self.store.set_workspace(id, &branch, &ws.to_string_lossy())?;
        if let Some(path) = &task.recovery.save {
            return self.save_run(&task, path, &ws, &start, &log);
        }

        let stop = || self.stopping() || self.store.cancel_requested(id);
        let cfg = &self.agent_for(&task);
        let extra = self.prompt_extra_for(&task);
        let mut plan = String::new();
        if let Some(p) = &process {
            match self.before_work(&task, p, &ws, &log)? {
                Ok(said) => plan = said,
                Err(end) => return Ok(end),
            }
        }
        // Where this attempt runs; classifying may spend part of the task's budget.
        // An automatic model needs the task's complexity first: from heuristics, else from the agent
        // that also classifies where the task runs.
        let mut rate = false;
        if task.complexity.is_none()
            && task.execution.as_deref() != Some(cloud::CLOUD)
            && self.auto_applies(&task, None)
            && self.limits_for(&task).0.budget_usd.is_none_or(|left| left > 0.0)
        {
            match automodel::heuristic(&task) {
                Some((tier, why)) => {
                    self.store.set_complexity(id, Some((tier, &why)))?;
                }
                None => rate = true,
            }
        }
        let (place, why) = match self.placement(&task, &log, &stop, rate)? {
            Placement::Run(place, why) => (place, why),
            Placement::Deferred(why) => return Ok(End::Deferred(why)),
            Placement::Stopped => return Ok(self.stop_reason(id)),
        };
        self.store.set_ran(id, place, &why)?;
        let task = self.store.task(id)?;
        let port = task.recovery.port.as_deref().and_then(|work| review::port_notes(&self.root, id, &start, work));
        let ctx = agent::PromptContext {
            provider: &cfg.provider,
            port: port.as_deref(),
            plan: &plan,
            target: &self.cfg.project.target_branch,
            task_checks: self.cfg.validation.task_checks(),
            train_checks: self.cfg.validation.train_checks(),
            auto_commit: cfg.auto_commit,
            questions: cfg.questions,
            extra: &extra,
            fresh,
            retriage: cfg.retriage && task.parent_id.is_some(),
        };
        let ahead_before = gitops::commits_ahead(&ws, &start, "HEAD")? > 0;
        let kept_work_rule = format!(
            "\nThis branch already has commits of an earlier attempt, and an attempt that changes nothing fails. \
             If that work is complete and correct as it is, say so with one line `{} <reason>`.\n",
            agent::NO_CHANGE_MARKER
        );
        // Told in the prompt; those that come later reach the agent while it works.
        let told = task.recovery.unread_ids();
        let mut cold = agent::prompt(&task, &ctx);
        if ahead_before {
            cold.push_str(&kept_work_rule);
        }
        // A session stopped by a timeout, the budget or a question goes on instead of starting cold.
        let mut resume = None;
        if let Some(s) = &task.recovery.session
            && place == cloud::LOCAL
            && !fresh
            && port.is_none()
            && s.text == task_text(&task)
            && self.can_resume(cfg, s)?
        {
            resume = Some(s.clone());
        }
        let prompt = match &resume {
            Some(s) => {
                let answered = task
                    .recovery
                    .questions
                    .last()
                    .filter(|q| s.stopped == ASKED && !q.answer.is_empty() && q.step.is_empty());
                let mut p = match answered {
                    Some(q) => agent::answer_prompt(&q.answer, ctx.task_checks, ctx.auto_commit),
                    None if s.stopped == MESSAGED && !told.is_empty() => String::new(),
                    None => agent::continue_prompt(&s.stopped, ctx.task_checks, ctx.auto_commit),
                };
                p = with_messages(&p, &task);
                if ahead_before {
                    p.push_str(&kept_work_rule);
                }
                p
            }
            None => cold.clone(),
        };
        let prompt_file = state_dir(&self.root).join("logs").join(format!("{}.prompt.md", task.id));
        std::fs::write(&prompt_file, &prompt)?;
        let kind = match task.full_runs() {
            _ if port.is_some() => AttemptType::Port,
            ..=1 => AttemptType::First,
            _ => AttemptType::Redo,
        };
        // After a failure on quality, this attempt goes a tier up.
        self.store.update_recovery(id, |r| {
            if std::mem::take(&mut r.quality_failed) {
                r.escalation = (r.escalation + 1).min(2);
            }
        })?;
        let task = self.store.task(id)?;
        let (mut limits, total_budget) = self.full_limits(&task, kind);
        // A resumed session keeps its model.
        if place == cloud::LOCAL && kind != AttemptType::Port && self.auto_applies(&task, Some(kind)) {
            let choice = self.auto_choice(&task, true);
            if let Some(why) = &choice.wait
                && resume.is_none()
            {
                return Ok(End::Deferred(why.clone()));
            }
            let model = match &resume {
                Some(s) => self.warm_model(&task, s),
                None => choice.model.clone(),
            };
            // A resumed run takes the session's model instead; a new one, if it is gone, this one.
            limits.model = choice.model.clone();
            let run = AutoRun {
                run: task.attempts,
                complexity: choice.complexity,
                tier: choice.tier,
                model: model.unwrap_or_default(),
                label: choice.label(),
            };
            procs::log_line(&log, &format!("--- model {}", run.label));
            self.store.event(Some(id), None, "auto_model", &run.label)?;
            self.store.update_recovery(id, |r| r.auto = Some(run))?;
        }
        // Re-applying finished work does not need the task's model.
        if kind == AttemptType::Port {
            limits.model = self.typed_model(&task, kind).or_else(|| self.mid_model(&task));
        }
        if let Some(total) = total_budget
            && task.cost_usd >= total
        {
            bail!(
                "budget exhausted: {} of {} spent over {} attempt(s); raise it with \
                 'forgetrain task edit {} --budget <usd>'",
                usd(task.cost_usd),
                usd(total),
                task.attempts - 1,
                task.id
            );
        }
        // The work of earlier attempts: this one has to add to it.
        let before = gitops::tree(&ws, "HEAD")?;
        let mut in_cloud = None;
        if place == cloud::CLOUD {
            let offset = log_len(&log);
            self.store.read_messages(id, &told, true)?;
            let run = match self.run_cloud(&task, &ws, &branch, &prompt, &log, &stop) {
                Ok(run) => run,
                Err(e) => return Ok(self.agent_failed(&ws, &start, &log, offset, e)),
            };
            match run {
                CloudRun::Done(said) => in_cloud = Some(said),
                CloudRun::Deferred(why) => return Ok(End::Deferred(why)),
                CloudRun::Stopped => return Ok(self.stop_reason(id)),
                CloudRun::Unavailable(why) => {
                    procs::log_line(&log, &format!("--- cloud unavailable, running locally: {why}"));
                    self.store.event(Some(id), None, "cloud_fallback", &why)?;
                    self.store.set_ran(id, cloud::LOCAL, &format!("fell back from cloud: {why}"))?;
                }
            }
        }
        let mut warm =
            Warm { cfg, task: &task, ws: &ws, log: &log, stop: &stop, left: cfg.fix_rounds, cap: None, session: None };
        // What the agent answered, and where its output starts in the log.
        // A run only for a message may leave the work as it was.
        let mut may_keep = false;
        let (said, offset) = match in_cloud {
            Some(said) => (Some(said), 0),
            None => {
                let mut run = None;
                if let Some(session) = &resume {
                    let note = format!("continuing session {}: {}", session.id, session.stopped);
                    procs::log_line(&log, &format!("--- {note}"));
                    self.store.event(Some(id), None, "resumed", &note)?;
                    let limits = agent::RunLimits { model: self.warm_model(&task, session), ..limits.clone() };
                    let resumed = self.run_worker(
                        cfg,
                        &task,
                        &ws,
                        &prompt,
                        &prompt_file,
                        &log,
                        limits,
                        Some(session),
                        &stop,
                        Some(&told),
                        "work",
                    )?;
                    let r = match resumed {
                        AgentRun::Deferred(why) => return Ok(End::Deferred(why)),
                        AgentRun::LimitHit(why) => {
                            return Ok(End::Deferred(format!("{why}; requeued for another account")));
                        }
                        AgentRun::Ran(r) => r,
                    };
                    // It failed at once, without cost or changes: the session is gone.
                    let gone = r.never_started(cfg.timeout_minutes)
                        && !gitops::is_dirty(&ws)?
                        && gitops::tree(&ws, "HEAD")? == before;
                    if gone {
                        procs::log_line(&log, "--- could not resume the session; starting a new one");
                        std::fs::write(&prompt_file, &cold)?;
                    } else {
                        may_keep = session.stopped == MESSAGED;
                        run = Some(r);
                    }
                }
                let run = match run {
                    Some(mut r) => {
                        r.session = r.session.take().or_else(|| resume.clone());
                        r
                    }
                    None => {
                        let run = self.run_worker(
                            cfg,
                            &task,
                            &ws,
                            &cold,
                            &prompt_file,
                            &log,
                            limits,
                            None,
                            &stop,
                            Some(&told),
                            "work",
                        )?;
                        match run {
                            AgentRun::Deferred(why) => return Ok(End::Deferred(why)),
                            AgentRun::LimitHit(why) => {
                                return Ok(End::Deferred(format!("{why}; requeued for another account")));
                            }
                            AgentRun::Ran(run) => run,
                        }
                    }
                };
                // This run supersedes the session kept by an earlier one.
                self.store.update_recovery(id, |r| r.session = None)?;
                warm.session = run.session.clone();
                match self.finish_run(&mut warm, run)? {
                    Finished::Done(run) => (run.result.and_then(|r| r.text), run.offset),
                    Finished::Stopped => {
                        self.keep_session(&warm, Some(MESSAGED.into()))?;
                        return Ok(self.stop_reason(id));
                    }
                    Finished::Failed { error, offset, limit } => {
                        self.keep_session(&warm, limit)?;
                        return Ok(self.agent_failed(&ws, &start, &log, offset, error));
                    }
                }
            }
        };

        if let Some(end) = self.asked(&warm, said.as_deref(), offset)? {
            return Ok(end);
        }
        let message = format!("{}\n\nForgeTrain task {}", task.title, task.id);
        self.commit_leftovers(&ws, &message, "changes left in the worktree", &log)?;
        // Not told in this run: whatever it did or not, it is not over.
        if self.store.has_messages(id) {
            self.keep_session(&warm, Some(MESSAGED.into()))?;
            return Ok(End::Messaged);
        }
        let ahead = gitops::commits_ahead(&ws, &start, "HEAD")?;
        if ahead > 0 && gitops::tree(&ws, "HEAD")? == before {
            let answer = said.clone().unwrap_or_else(|| read_from(&log, offset));
            let kept = || may_keep.then(|| "your message needed no change".to_string());
            let Some(reason) = agent::no_change_reason(&answer).or_else(kept) else {
                let mut why = "agent finished without changing the work of the previous attempt".to_string();
                if let Some(text) = said.as_deref().map(excerpt).filter(|t| !t.is_empty()) {
                    why.push_str(&format!("; the agent said: {text}"));
                }
                return Ok(End::Failed(Box::new(Failure {
                    why,
                    output: review::tail(&answer),
                    work: Some(gitops::rev(&ws, "HEAD")?),
                    ..Default::default()
                })));
            };
            let note = format!("the agent kept the previous work as it is: {reason}");
            procs::log_line(&log, &format!("--- {note}"));
            self.store.event(Some(id), None, "kept_work", &note)?;
        }
        if ahead == 0 {
            let answer = said.clone().unwrap_or_else(|| read_from(&log, offset));
            if let Some(reason) = agent::no_change_reason(&answer) {
                return Ok(End::NoChange(reason));
            }
            let why = match said.as_deref().map(excerpt).filter(|t| !t.is_empty()) {
                Some(text) => format!(
                    "agent finished without producing any change (if that is right, mark it with \
                     'forgetrain task resolve {}'); the agent said: {text}",
                    task.id
                ),
                None => "agent finished without producing any change".to_string(),
            };
            return Ok(End::Failed(Box::new(Failure { why, output: review::tail(&answer), ..Default::default() })));
        }
        let halt = || self.interrupted(id);
        // Until the end, the user may write: the session goes on then, now or in the next run.
        loop {
            let checks = self.cfg.validation.task_checks();
            let f = match self.validate(Some(id), &ws, &log, &halt, checks, Stage::Task)? {
                Check::Pass => break,
                Check::Fail(f) => f,
                Check::Stopped => {
                    let run = match stop() {
                        true => None,
                        false => self.message_round(&mut warm)?,
                    };
                    let done = match run {
                        Some(run) => self.finish_run(&mut warm, run)?,
                        None => Finished::Stopped,
                    };
                    match done {
                        Finished::Done(run) => {
                            let said = run.result.and_then(|r| r.text);
                            if let Some(end) = self.asked(&warm, said.as_deref(), run.offset)? {
                                return Ok(end);
                            }
                            self.commit_leftovers(&ws, &message, "what the message asked for", &log)?;
                        }
                        Finished::Stopped => {
                            self.keep_session(&warm, Some(MESSAGED.into()))?;
                            return Ok(self.stop_reason(id));
                        }
                        Finished::Failed { error, offset, limit } => {
                            self.keep_session(&warm, limit)?;
                            return Ok(self.agent_failed(&ws, &start, &log, offset, error));
                        }
                    }
                    continue;
                }
            };
            let mut failure = Failure {
                why: f.why.clone(),
                check: Some(f.command.clone()),
                output: f.output.clone(),
                work: Some(gitops::rev(&ws, "HEAD")?),
                rerun: true,
                ..Default::default()
            };
            let prompt = agent::resume_prompt(&failure.describe(), checks, cfg.auto_commit);
            let Some(run) = self.warm_round(&mut warm, &prompt, &f.why)? else {
                self.quality_failed(id)?;
                return Ok(End::Failed(Box::new(failure)));
            };
            match self.finish_run(&mut warm, run)? {
                Finished::Done(run) => {
                    let said = run.result.and_then(|r| r.text);
                    if let Some(end) = self.asked(&warm, said.as_deref(), run.offset)? {
                        return Ok(end);
                    }
                    self.commit_leftovers(&ws, &message, "the warm retry", &log)?;
                }
                Finished::Stopped => {
                    self.keep_session(&warm, Some(MESSAGED.into()))?;
                    return Ok(self.stop_reason(id));
                }
                Finished::Failed { error, offset, limit } => {
                    self.keep_session(&warm, limit)?;
                    // Commits what the retry left.
                    if let End::Failed(retry) = self.agent_failed(&ws, &start, &log, offset, error) {
                        failure.why = format!("{}; warm retry failed: {}", failure.why, retry.why);
                        (failure.work, failure.rerun) = (retry.work, false);
                    }
                    self.quality_failed(id)?;
                    return Ok(End::Failed(Box::new(failure)));
                }
            }
        }
        self.keep_session(&warm, Some(MESSAGED.into()))?;
        Ok(End::Completed(gitops::rev(&ws, "HEAD")?))
    }

    // ---------------------------------------------------------------- placement and cloud

    /// Decide where this attempt of `task` runs. An automatic task not classified yet is classified
    /// first, but only when the answer matters: the default is cloud and the cloud is usable. With
    /// `rate`, the same classification also estimates the task's complexity.
    fn placement(&self, task: &Task, log: &Path, stop: &dyn Fn() -> bool, rate: bool) -> Result<Placement> {
        let default = self.cfg.agent.default_execution.as_str();
        let mut task = task.clone();
        let undecided = task.execution.is_none() && task.execution_reason.is_none();
        let (mut decide, mut fallback) = (false, None);
        if undecided && default == cloud::CLOUD {
            match Cloud::detect(&self.cfg, &self.root, &task.labels) {
                Ok(_) => decide = true,
                Err(why) => {
                    self.store.event(Some(&task.id), None, "cloud_fallback", &why)?;
                    procs::log_line(log, &format!("--- cloud unavailable, running locally: {why}"));
                    fallback = Some(why);
                }
            }
        }
        if decide || rate {
            let answer = match self.classify(&task, log, stop) {
                Ok(Ok(said)) => Ok(said),
                Ok(Err(stopped)) => return Ok(stopped),
                Err(_) if stop() => return Ok(Placement::Stopped),
                Err(e) => Err(e),
            };
            let rated = answer.as_ref().ok().and_then(|said| cloud::parse_complexity(said));
            if let Some((tier, why)) = &rated {
                let why = format!("classification: {}", why.as_deref().unwrap_or("no reason given").trim());
                task = self.store.set_complexity(&task.id, Some((*tier, &why)))?;
                let note = format!("complexity {}: {why}", tier.name());
                procs::log_line(log, &format!("--- {note}"));
                self.store.event(Some(&task.id), None, "rated", &note)?;
            }
            match answer.and_then(|said| cloud::parse_classification(&said)) {
                // Kept even when only the complexity was needed, so one call answers both.
                Ok((needs_local, why)) if undecided && fallback.is_none() => {
                    let (execution, reason) = cloud::classified("classification", needs_local, why.as_deref());
                    procs::log_line(log, &format!("--- {reason}"));
                    self.store.event(Some(&task.id), None, "classified", &reason)?;
                    task = self.store.set_execution(&task.id, execution, Some(&reason))?;
                }
                // When in doubt, this machine: it can do everything.
                Err(e) if decide => {
                    let why = format!("could not classify the task: {e:#}");
                    procs::log_line(log, &format!("--- {why}"));
                    self.store.event(Some(&task.id), None, "classify_failed", &why)?;
                    return Ok(Placement::Run(cloud::LOCAL, why));
                }
                Err(e) if rated.is_none() => {
                    let why = format!("could not estimate the complexity, using standard: {e:#}");
                    procs::log_line(log, &format!("--- {why}"));
                    self.store.event(Some(&task.id), None, "classify_failed", &why)?;
                }
                _ => {}
            }
        }
        if let Some(why) = fallback {
            return Ok(Placement::Run(cloud::LOCAL, format!("fell back from cloud: {why}")));
        }
        let (place, why) = cloud::route(task.execution.as_deref(), task.execution_reason.as_deref(), default);
        Ok(Placement::Run(place, why))
    }

    /// Ask a cheap read-only agent, in a throwaway worktree, whether the task needs this machine and
    /// how complex it is: its answer. `Ok(Err(_))` means the attempt cannot go on now.
    fn classify(
        &self,
        task: &Task,
        log: &Path,
        stop: &dyn Fn() -> bool,
    ) -> Result<std::result::Result<String, Placement>> {
        let prompt = cloud::classify_prompt(task);
        let prompt_file = state_dir(&self.root).join("logs").join(format!("{}.classify.prompt.md", task.id));
        std::fs::write(&prompt_file, &prompt)?;
        let ws = self.cfg.work_root(&self.root).join(format!("classify-{}", task.id));
        {
            let _g = self.git_lock.lock().unwrap();
            let (tip, _) = self.integration_tip()?;
            gitops::add_detached_worktree(&self.root, &ws, &tip).context("creating classification worktree")?;
        }
        let cfg = agent::read_only(&self.agent_for(task));
        let (mut limits, _) = self.limits_for(task);
        if let Some(model) = self.cheap_model(&cfg) {
            limits.model = Some(model);
        }
        let run = self.run_agent(&cfg, task, &ws, &prompt, &prompt_file, log, limits, None, stop, "classify");
        {
            let _g = self.git_lock.lock().unwrap();
            if let Err(e) = gitops::remove_worktree(&self.root, &ws) {
                procs::log_line(log, &format!("--- forgetrain: could not remove the classification worktree: {e:#}"));
            }
        }
        let run = match run? {
            AgentRun::Deferred(why) | AgentRun::LimitHit(why) => return Ok(Err(Placement::Deferred(why))),
            AgentRun::Ran(run) => run,
        };
        if !run.check(log, cfg.timeout_minutes)? {
            return Ok(Err(Placement::Stopped));
        }
        let said = run.result.and_then(|r| r.text).unwrap_or_else(|| {
            let output = read_from(log, run.offset);
            split::unwrap_message(&output).unwrap_or(output)
        });
        Ok(Ok(said))
    }

    /// Run an attempt in the provider's cloud: publish the task branch, start a session, wait for its
    /// work and bring it into the task worktree.
    fn run_cloud(
        &self,
        task: &Task,
        ws: &Path,
        branch: &str,
        prompt: &str,
        log: &Path,
        stop: &dyn Fn() -> bool,
    ) -> Result<CloudRun> {
        let cloud = match Cloud::detect(&self.cfg, &self.root, &task.labels) {
            Ok(c) => c,
            Err(why) => return Ok(CloudRun::Unavailable(why)),
        };
        let mut env: Vec<(String, String)> = self.cfg.project.env.clone().into_iter().collect();
        let mut account = None;
        let mut _check = None;
        match accounts::Accounts::open_default()?.pick(cloud.provider.id())? {
            accounts::Pick::Default => {}
            accounts::Pick::Chosen(c) => {
                env.extend(accounts::env_for(&c.0));
                account = Some(c.0.name.clone());
                _check = Some(accounts::CheckAfter(c.0));
            }
            accounts::Pick::Exhausted(why) => return Ok(CloudRun::Deferred(why)),
        }
        self.store.set_account(&task.id, account.as_deref())?;
        if gitops::is_dirty(ws)? {
            if !self.cfg.agent.auto_commit {
                return Ok(CloudRun::Unavailable("the worktree has uncommitted changes".into()));
            }
            gitops::commit_all(ws, &format!("{}\n\nForgeTrain task {}", task.title, task.id))?;
        }
        let from = gitops::rev(ws, "HEAD")?;
        let refspec = format!("{from}:refs/heads/{branch}");
        if let Err(e) = gitops::git(ws, &["push", "--force", &cloud.remote, &refspec]) {
            return Ok(CloudRun::Unavailable(format!("could not push the task branch: {e:#}")));
        }
        // The remote copy only serves the session; the task branch lives here.
        let unpublish = || {
            if let Err(e) = gitops::delete_remote_branch(&self.root, &cloud.remote, branch) {
                procs::log_line(log, &format!("--- forgetrain: could not delete the remote task branch: {e:#}"));
            }
        };
        let token = format!("{}-{}-{}", task.id, task.attempts, crate::store::short_id());
        let scratch = state_dir(&self.root).join("logs").join(format!("{}.cloud", task.id));
        let call = cloud::Call { cwd: ws, env: &env, scratch: &scratch, stop };
        let session = match cloud.submit(&call, branch, &cloud.prompt(prompt, branch, &token)) {
            Ok(s) => s,
            Err(_) if stop() => return Ok(CloudRun::Stopped),
            Err(e) => {
                unpublish();
                return Ok(CloudRun::Unavailable(format!("{e:#}")));
            }
        };
        let note = format!("{} session {}: {}", cloud.name(), session.id, session.url);
        procs::log_line(log, &format!("--- {note} (its cost is not reported to ForgeTrain)"));
        self.store.event(Some(&task.id), None, "cloud_started", &note)?;

        let _doing = self.doing.start(Doing {
            task: Some(task.id.clone()),
            what: "work".into(),
            place: activity::CLOUD,
            provider: Some(cloud.provider.id().into()),
            ..Default::default()
        });
        let started = std::time::Instant::now();
        let limit = self.cfg.agent.timeout_minutes * 60;
        let mut failures = 0;
        let work = loop {
            let wait = std::time::Instant::now();
            while !stop() && wait.elapsed().as_secs() < self.cfg.agent.cloud_poll_seconds.max(1) {
                std::thread::sleep(Duration::from_millis(100));
            }
            if stop() {
                let note = format!(
                    "stopped waiting for {}; the CLI cannot cancel it, stop it there if it is still running",
                    session.url
                );
                procs::log_line(log, &format!("--- {note}"));
                self.store.event(Some(&task.id), None, "cloud_abandoned", &note)?;
                return Ok(CloudRun::Stopped);
            }
            match cloud.poll(&call, &session, branch, &from, &token) {
                Ok(Poll::Running) => failures = 0,
                Ok(Poll::Done(work)) => break work,
                Ok(Poll::Failed(why)) => bail!("{why} (see {})", session.url),
                Err(_) if stop() => continue,
                Err(e) => {
                    failures += 1;
                    procs::log_line(log, &format!("--- could not check the cloud session: {e:#}"));
                    if failures >= 20 {
                        bail!("could not check the cloud session {}: {e:#}", session.url);
                    }
                }
            }
            if limit > 0 && started.elapsed().as_secs() >= limit {
                bail!(
                    "cloud session not finished after {} minutes (agent.timeout_minutes); see {}",
                    self.cfg.agent.timeout_minutes,
                    session.url
                );
            }
        };
        procs::log_line(log, "--- cloud session finished");
        match work {
            Work::Pushed { head, message } => {
                if !gitops::is_ancestor(ws, &from, &head) {
                    bail!("the branch pushed by {} does not build on {}", session.url, short(&from));
                }
                // An empty commit only carries the answer.
                if !gitops::git_ok(ws, &["diff", "--quiet", &from, &head]) {
                    gitops::git(ws, &["reset", "--hard", &head])?;
                }
                unpublish();
                Ok(CloudRun::Done(message))
            }
            Work::Patch(diff) => {
                let file = scratch.with_extension("patch");
                std::fs::write(&file, diff)?;
                gitops::git(ws, &["apply", "--index", "--3way", "--whitespace=nowarn", &file.to_string_lossy()])
                    .with_context(|| format!("applying the diff of {}", session.url))?;
                gitops::commit_all(ws, &format!("{}\n\nForgeTrain task {}", task.title, task.id))?;
                unpublish();
                Ok(CloudRun::Done(String::new()))
            }
        }
    }

    // ---------------------------------------------------------------- repair

    /// The agent of a full attempt failed, or ran out of time or budget. What it left in the
    /// worktree is committed, so that the next attempt (or a targeted fix) can build on it.
    fn agent_failed(&self, ws: &Path, start: &str, log: &Path, offset: u64, error: anyhow::Error) -> End {
        let output = review::tail(&read_from(log, offset));
        if self.cfg.agent.auto_commit
            && gitops::is_dirty(ws).unwrap_or(false)
            && let Err(e) = gitops::commit_all(ws, "WIP: unfinished work of a failed ForgeTrain attempt")
        {
            procs::log_line(log, &format!("--- forgetrain: could not commit the unfinished work: {e:#}"));
        }
        let work =
            gitops::commits_ahead(ws, start, "HEAD").ok().filter(|&n| n > 0).and_then(|_| gitops::rev(ws, "HEAD").ok());
        End::Failed(Box::new(Failure { why: format!("{error:#}"), output, work, ..Default::default() }))
    }

    // ---------------------------------------------------------------- conflict repairs and targeted fixes

    /// A run that does not redo the task: it merges its `work` into the integration tip and has an
    /// agent resolve the conflicts (a repair) or apply what a review asked for (`fix`), with a short
    /// prompt. A failure leaves the task with the branch holding `work` again.
    fn merge_run(
        &self,
        id: &str,
        work: &str,
        branch: &str,
        ws: &Path,
        log: &Path,
        fix: Option<&FixStep>,
    ) -> Result<End> {
        let task = self.store.task(id)?;
        let offset = log_len(log);
        let result = self.merge_in(&task, work, branch, ws, log, fix);
        // A deferred or interrupted run does not count, just as it is no attempt.
        if !matches!(result, Ok(End::Deferred(_) | End::Interrupted | End::Messaged)) {
            match fix {
                None => self.store.count_repair(id)?,
                Some(_) => self.store.update_recovery(id, |r| r.fix_runs += 1)?,
            }
        }
        let spent = self.store.task(id)?.cost_usd - task.cost_usd;
        if fix.is_some() && spent > 0.0 {
            self.store.update_recovery(id, |r| r.fix_cost_usd += spent)?;
        }
        let cost = if spent > 0.0 { format!(" ({})", usd(spent)) } else { String::new() };
        let record = |kind: &str, note: String| {
            procs::log_line(log, &format!("--- {note}"));
            self.store.event(Some(id), None, kind, &note)
        };
        let (what, done, done_note, stopped, failed) = match fix {
            None => ("conflict repair", "repaired", "repaired conflict", "repair_stopped", "repair_failed"),
            Some(f) if f.check.is_some() => (
                "integration repair",
                "integration_repaired",
                "repaired the combined failure",
                "integration_repair_stopped",
                "integration_repair_failed",
            ),
            Some(_) => ("targeted fix", "fixed", "applied the targeted fix", "fix_stopped", "fix_failed"),
        };
        let failure = match result {
            Ok(End::Failed(failure)) => *failure,
            Ok(end) => {
                if matches!(end, End::Completed(_)) {
                    self.store.set_repair(id, None)?;
                    self.store.update_recovery(id, |r| (r.fix, r.second_repair) = (None, false))?;
                    record(done, format!("{done_note}{cost}"))?;
                } else if spent > 0.0 {
                    record(stopped, format!("{what} stopped{cost}"))?;
                }
                return Ok(end);
            }
            Err(e) => {
                Failure { why: format!("{e:#}"), output: review::tail(&read_from(log, offset)), ..Default::default() }
            }
        };
        let error = &failure.why;
        record(failed, format!("{what} failed{cost}: {error}"))?;
        let why = match task.previous_failure() {
            Some(before) => format!("{before}; {what} failed: {error}"),
            None => format!("{what} failed: {error}"),
        };
        // A stronger model gets one go at the conflict before anything is redone.
        let escalate = fix.is_none()
            && !task.recovery.second_repair
            && self.cfg.integration.conflict_retries > 0
            && !self.store.cancel_requested(id)
            && self.limits_for(&self.store.task(id)?).0.budget_usd.is_none_or(|left| left > 0.0);
        if fix.is_none() {
            self.store.update_recovery(id, |r| r.second_repair = escalate)?;
        }
        {
            let _g = self.git_lock.lock().unwrap();
            gitops::remove_worktree(&self.root, ws)?;
            gitops::delete_branch(&self.root, branch)?;
        }
        self.store.reset_branch(id)?;
        self.store.clear_workspace(id)?;
        if escalate {
            self.keep_work(id, work)?;
            self.keep_output(id, Some(&failure))?;
            self.store.set_repair(id, Some(work))?;
            return Ok(End::Requeue(why, "conflict repair failed; trying again with a stronger model".into()));
        }
        {
            let _g = self.git_lock.lock().unwrap();
            gitops::git(&self.root, &["update-ref", &format!("refs/heads/{branch}"), work])?;
        }
        self.store.restore_branch(id, branch, work)?;
        Ok(End::Failed(Box::new(Failure {
            why,
            conflict: fix.is_none_or(|f| f.conflict),
            work: Some(work.to_string()),
            rerun: false,
            repair_failed: fix.is_none(),
            ..failure
        })))
    }

    /// Any error (or [`End::Failed`]) means the repair or fix failed.
    fn merge_in(
        &self,
        task: &Task,
        work: &str,
        branch: &str,
        ws: &Path,
        log: &Path,
        fix: Option<&FixStep>,
    ) -> Result<End> {
        let id = &task.id;
        // An integration repair is validated with the train check that failed on the combination.
        let combined = fix.and_then(|f| f.check.as_deref());
        let (kind, message) = match fix {
            None => ("repair", format!("{}\n\nRepair the merge conflict of ForgeTrain task {id}", task.title)),
            Some(_) if combined.is_some() => {
                ("integration", format!("{}\n\nIntegration repair of ForgeTrain task {id}", task.title))
            }
            Some(_) => ("fix", format!("{}\n\nFix of ForgeTrain task {id}", task.title)),
        };
        self.write_union_attributes()?;
        // An interrupted run starts over: the tip may have moved.
        let (tip, files) = {
            let _g = self.git_lock.lock().unwrap();
            let (tip, from) = self.start_for(task)?;
            let missing = self.unavailable_dependencies(task, &self.store.tasks(None)?, &[&tip, work]);
            if !missing.is_empty() {
                return Ok(End::Deferred(needs_work_of(&missing)));
            }
            let what = match &from {
                Some(t) => format!("candidate of train {t} (not landed yet)"),
                None => self.cfg.project.base_ref().to_string(),
            };
            // The worktree of an interrupted run is in the way.
            gitops::remove_worktree(&self.root, ws)?;
            gitops::delete_branch(&self.root, branch)?;
            procs::log_line(log, &format!("--- {kind}: worktree from {what} @ {}", short(&tip)));
            self.store.set_start(id, &tip)?;
            gitops::add_worktree(&self.root, ws, branch, &tip).context(format!("creating {kind} worktree"))?;
            self.store.set_workspace(id, branch, &ws.to_string_lossy())?;
            let attributes = (!self.cfg.integration.union_files.is_empty()).then(|| self.union_attributes());
            let options = gitops::repair_options(&self.root, attributes.as_deref());
            let files = gitops::merge_leaving_conflicts(ws, &options, work, &message)?;
            (tip, files)
        };
        let stop = || self.stopping() || self.store.cancel_requested(id);
        let parents = [tip.as_str(), work];
        if let Some(f) = files.iter().find(|f| !gitops::has_conflict_markers(ws, f, &parents)) {
            bail!("{f} conflicts without markers (a binary, deleted or renamed file)");
        }
        // A fix of a clean merge has to change it (or say why not): the same work would only be
        // rejected again.
        let unfixed = match fix {
            Some(f) if files.is_empty() && !f.conflict => Some(gitops::snapshot(ws)?),
            _ => None,
        };
        let cfg = &self.agent_for(task);
        let mut warm = Warm { cfg, task, ws, log, stop: &stop, left: cfg.fix_rounds, cap: None, session: None };
        // Markers left in the conflicted files, and spending over the cap of a CLI that ignores it.
        let verify = |cap: Option<f64>| -> Result<()> {
            let spent = self.store.task(id)?.cost_usd - task.cost_usd;
            if let Some(b) = cap
                && !agent::enforces_budget(&cfg.provider)
                && spent > b + 1e-9
            {
                bail!("the agent spent {}, over the {kind} budget of {}", usd(spent), usd(b));
            }
            let left: Vec<&str> =
                files.iter().filter(|f| gitops::has_conflict_markers(ws, f, &parents)).map(String::as_str).collect();
            if !left.is_empty() {
                bail!("conflict markers left in: {}", left.join(", "));
            }
            Ok(())
        };
        let mut said = None;
        // A merge without conflicts needs no repair agent.
        if fix.is_some() || !files.is_empty() {
            let extra = self.prompt_extra_for(task);
            let ctx = agent::PromptContext {
                provider: &cfg.provider,
                port: None,
                plan: "",
                target: &self.cfg.project.target_branch,
                task_checks: self.cfg.validation.task_checks(),
                train_checks: self.cfg.validation.train_checks(),
                auto_commit: cfg.auto_commit,
                questions: false,
                extra: &extra,
                fresh: false,
                retriage: false,
            };
            let prompt = match (fix, combined) {
                (None, _) => agent::repair_prompt(task, &files, &ctx),
                (Some(fix), Some(check)) => agent::integration_prompt(task, fix, check, &files, &ctx),
                (Some(fix), None) => agent::fix_prompt(task, fix, &files, &ctx),
            };
            let prompt_file = state_dir(&self.root).join("logs").join(format!("{id}.{kind}.prompt.md"));
            std::fs::write(&prompt_file, &prompt)?;
            let limits = match fix {
                None if task.recovery.second_repair => {
                    self.mid_limits(task, self.cfg.integration.second_repair_budget_usd)?
                }
                // It may be more than the small correction a reviewer asks for.
                Some(f) if f.by_user => self.mid_limits(task, self.cfg.integration.second_repair_budget_usd)?,
                _ => self.repair_limits(task)?,
            };
            warm.cap = limits.budget_usd;
            // A repair has its hands full with the conflict: it hears of the messages after that.
            let told = if fix.is_some() { task.recovery.unread_ids() } else { vec![] };
            let run =
                self.run_worker(cfg, task, ws, &prompt, &prompt_file, log, limits, None, &stop, Some(&told), kind)?;
            let run = match run {
                AgentRun::Deferred(why) => return Ok(End::Deferred(why)),
                AgentRun::LimitHit(why) => {
                    return Ok(End::Deferred(format!("{why}; requeued for another account")));
                }
                AgentRun::Ran(run) => run,
            };
            warm.session = run.session.clone();
            let run = match self.finish_run(&mut warm, run)? {
                Finished::Done(run) => run,
                Finished::Stopped => return Ok(self.stop_reason(id)),
                Finished::Failed { error, .. } => return Err(error),
            };
            verify(warm.cap)?;
            let answer = run.result.and_then(|r| r.text);
            said = Some(answer.unwrap_or_else(|| read_from(log, run.offset)));
        }
        let what = format!("the {kind}");
        self.commit_leftovers(ws, &message, &what, log)?;
        let merged = || -> Result<()> {
            if !gitops::is_ancestor(ws, work, "HEAD") || !gitops::is_ancestor(ws, &tip, "HEAD") {
                bail!("the merge of the task's work was not committed");
            }
            if fix.is_some() && gitops::tree(ws, "HEAD")? == gitops::tree(ws, &tip)? {
                bail!("nothing is left of the task's change");
            }
            Ok(())
        };
        merged()?;
        if let Some(before) = unfixed
            && gitops::tree(ws, "HEAD")? == before
            && said.as_deref().and_then(agent::no_change_reason).is_none()
        {
            bail!("the agent changed nothing");
        }
        let checks = self.cfg.validation.task_checks();
        // What a warm retry is asked to make pass.
        let mut wanted = checks.to_vec();
        if let Some(check) = combined.filter(|c| !checks.iter().any(|t| t == c)) {
            wanted.push(check.to_string());
        }
        // A message stops the checks only if the session can go on with it. Otherwise the work is finished
        // first, for the next run to go on from, instead of merging again.
        let mut open = warm.session.is_some();
        loop {
            let halt = || if open { self.interrupted(id) } else { stop() };
            let mut result = self.validate(Some(id), ws, log, &halt, checks, Stage::Task)?;
            if let (Check::Pass, Some(check)) = (&result, combined) {
                let command = [check.to_string()];
                result = self.validate(Some(id), ws, log, &halt, &command, self.stage_of(check))?;
            }
            let f = match result {
                Check::Pass => break,
                Check::Fail(f) => f,
                Check::Stopped if stop() => return Ok(self.stop_reason(id)),
                Check::Stopped => {
                    let Some(run) = self.message_round(&mut warm)? else {
                        open = false;
                        continue;
                    };
                    match self.finish_run(&mut warm, run)? {
                        Finished::Done(_) => {}
                        Finished::Stopped => return Ok(self.stop_reason(id)),
                        Finished::Failed { error, .. } => return Err(error),
                    }
                    verify(warm.cap)?;
                    self.commit_leftovers(ws, &message, &what, log)?;
                    merged()?;
                    continue;
                }
            };
            let failure =
                Failure { why: f.why.clone(), check: Some(f.command), output: f.output, ..Default::default() };
            let prompt = agent::resume_prompt(&failure.describe(), &wanted, cfg.auto_commit);
            let Some(run) = self.warm_round(&mut warm, &prompt, &f.why)? else {
                return Ok(End::Failed(Box::new(failure)));
            };
            match self.finish_run(&mut warm, run)? {
                Finished::Done(_) => {}
                Finished::Stopped => return Ok(self.stop_reason(id)),
                Finished::Failed { error, .. } => {
                    bail!("{}; warm retry failed: {error:#}", failure.why);
                }
            }
            verify(warm.cap)?;
            self.commit_leftovers(ws, &message, &what, log)?;
            merged()?;
        }
        Ok(End::Completed(gitops::rev(ws, "HEAD")?))
    }

    /// Model and budget of a small job on `task`: `model` (or a cheap model of the provider) and
    /// `cap` (USD, 0 = none), within what is left of the task's own budget.
    fn small_limits(&self, task: &Task, model: &str, cap: f64) -> Result<agent::RunLimits> {
        let (task_limits, _) = self.limits_for(task);
        let cfg = &self.agent_for(task);
        let provider = cfg.provider.as_str();
        let model = Some(model.trim().to_string())
            .filter(|m| !m.is_empty() && m != AUTO)
            .or_else(|| self.cheap_model(cfg))
            // OpenCode without a model picks a free one.
            .or_else(|| task_limits.model.filter(|_| provider != "opencode"));
        if task_limits.budget_usd.is_some_and(|left| left <= 0.0) {
            bail!("the task's budget is exhausted");
        }
        let cap = Some(cap).filter(|b| *b > 0.0);
        let budget_usd = [cap, task_limits.budget_usd].into_iter().flatten().reduce(f64::min);
        Ok(agent::RunLimits { model, budget_usd, resume: None })
    }

    /// The cheap model of the provider; with `agent.model = "auto"` and none known, the simple tier's.
    fn cheap_model(&self, cfg: &AgentConfig) -> Option<String> {
        agent::cheap_model(&cfg.provider)
            .map(str::to_string)
            .or_else(|| (cfg.model == AUTO).then(|| automodel::tier_model(cfg, Tier::Simple)).flatten())
    }

    /// Limits of a conflict repair, integration repair or targeted fix: the model of a `repair`
    /// route, else `integration.repair_model`; at most `integration.repair_budget_usd`.
    fn repair_limits(&self, task: &Task) -> Result<agent::RunLimits> {
        let i = &self.cfg.integration;
        let own = || if self.other_provider(task) { String::new() } else { i.repair_model.clone() };
        let model = self.typed_model(task, AttemptType::Repair).unwrap_or_else(own);
        self.small_limits(task, &model, i.repair_budget_usd)
    }

    /// `integration.mid_model`, else the mid-tier model of the provider, else the task's.
    fn mid_model(&self, task: &Task) -> Option<String> {
        Some(self.cfg.integration.mid_model.trim().to_string())
            .filter(|m| !m.is_empty() && m != AUTO && !self.other_provider(task))
            .or_else(|| agent::mid_model(&self.agent_for(task).provider).map(str::to_string))
            .or_else(|| self.limits_for(task).0.model)
    }

    /// Like [`Engine::small_limits`], with the mid-tier model.
    fn mid_limits(&self, task: &Task, cap: f64) -> Result<agent::RunLimits> {
        let limits = self.small_limits(task, "", cap)?;
        Ok(agent::RunLimits { model: self.mid_model(task), ..limits })
    }

    // ---------------------------------------------------------------- judging

    /// Look at the finished work `head` of task `id` before a train takes it: did it weaken its tests,
    /// and does it do what was asked? Returns what follows and whether the judge found it lacking.
    /// With `validation.judge = "report"`, and whenever the judge cannot run, the work goes on.
    /// `before` is the task as this run found it.
    fn accept(&self, id: &str, head: String, before: &Task) -> Result<(Result<End>, bool)> {
        let v = &self.cfg.validation;
        let r = &before.recovery;
        // Repairs put work already judged together with other work; a saved file is what the user wrote.
        let judged = before.repair.is_some() || r.fix.as_ref().is_some_and(|f| f.check.is_some());
        let task = self.store.task(id)?;
        self.look_for_risks(&task, &head);
        let (Some(start), false) = (task.start_commit.clone(), judged || r.save.is_some()) else {
            return Ok((Ok(End::Completed(head)), false));
        };
        let log = self.log_path(id);
        let record = |kind: &str, note: &str| {
            procs::log_line(&log, &format!("--- {kind}: {note}"));
            self.store.event(Some(id), None, kind, note)
        };
        if self.store.has_messages(id) {
            return Ok((Ok(End::Messaged), false));
        }
        let checks = v.task_checks();
        let mut j = Judgement::default();
        // Its steps already began on this work in an earlier run.
        let known = r.flow.as_ref().is_some_and(|f| f.head.as_ref() == Some(&head));
        if v.test_guard {
            let mut all = checks.to_vec();
            all.extend_from_slice(v.train_checks());
            match judge::weakened(&self.root, &start, &head, &all) {
                Ok(found) => j.tests = found,
                Err(e) => procs::log_line(&log, &format!("--- could not look for weakened tests: {e:#}")),
            }
            if !j.tests.is_empty() && !known {
                record("tests_weakened", &j.tests.join("; "))?;
            }
        }
        let steps = match self.steps_of(&task) {
            Ok(Some(p)) if p.name != crate::flow::STANDARD => return self.after_work(id, &p, head, &start, j),
            Ok(None) => {
                self.store.update_recovery(id, |r| r.flow = None)?;
                None
            }
            Ok(some) => some,
            Err(e) => return Ok((Err(e), false)),
        };
        // Only what follows the judge is left to do: its verdict stands.
        let judged = r.judgement.clone().filter(|j| known && j.verdict.is_some());
        if let Some(said) = judged {
            j = Judgement { tests: j.tests, ..said };
        } else if v.judge != "off" {
            let skip = match self.limits_for(&task).0.budget_usd {
                Some(left) if left <= 0.0 => Some("the task's budget is exhausted".to_string()),
                _ => self.daily_budget_reached()?,
            };
            match skip {
                Some(why) => record("judge_skipped", &why)?,
                None => {
                    let cfg = self.agent_for(&task);
                    let said = self.small_limits(&task, &v.judge_model, v.judge_budget_usd).and_then(|limits| {
                        let model = match v.judge_model.trim() {
                            "" => judge::default_model(&cfg.provider, self.mid_model(&task)),
                            _ => limits.model.clone(),
                        };
                        let prompt = judge::prompt(&self.root, &task, &start, &head, checks, &j.tests, None, "");
                        let said = self.ask(
                            &cfg,
                            &task,
                            "judge",
                            &head,
                            &prompt,
                            agent::RunLimits { model, ..limits },
                            &mut 0.0,
                        )?;
                        judge::parse(&said).context("the judge's answer has no usable JSON verdict")
                    });
                    let spent = self.store.task(id)?.cost_usd - task.cost_usd;
                    let cost = if spent > 0.0 { format!(" ({})", usd(spent)) } else { String::new() };
                    self.store.update_recovery(id, |r| r.judge_cost_usd += spent.max(0.0))?;
                    match said {
                        Ok(said) => {
                            j = Judgement { tests: j.tests, ..said };
                            let kind = if j.verdict == Some(Unmet) { "judged_unmet" } else { "judged" };
                            record(kind, &format!("{}{cost}", j.note()))?;
                        }
                        // A server that stops is no reason to let work through unjudged.
                        Err(_) if v.judge == "enforce" && self.stopping() => return Ok((Ok(End::Interrupted), false)),
                        Err(_) if self.store.has_messages(id) => return Ok((Ok(self.stop_reason(id)), false)),
                        Err(e) => {
                            let why = format!("{e:#}");
                            let hint = match why.contains("the remaining budget") {
                                true => {
                                    "; raise validation.judge_budget_usd or choose a cheaper validation.judge_model"
                                }
                                false => "",
                            };
                            record("judge_failed", &format!("no verdict{cost}: {why}{hint}"))?
                        }
                    }
                }
            }
        }
        let unmet = j.verdict == Some(Unmet);
        self.store.update_recovery(id, |r| r.judgement = Some(j.clone()))?;
        if self.store.cancel_requested(id) {
            return Ok((Ok(End::Cancelled), unmet));
        }
        if !unmet || v.judge != "enforce" {
            if let Some(p) = steps {
                let (end, lacking) = self.after_work(id, &p, head, &start, j)?;
                return Ok((end, lacking || unmet));
            }
            return Ok((Ok(End::Completed(head)), unmet));
        }
        // Kept as the task's work, so that the user can take it as it is (re-validate without an agent).
        self.store.set_head(id, &head)?;
        self.keep_output(id, None)?;
        let why = format!("the work {}", j.note());
        if task.recovery.judge_fixes >= FIX_LIMIT {
            self.quality_failed(id)?;
            return Ok((Err(anyhow!("{why} (after {FIX_LIMIT} fixes)")), true));
        }
        self.store.update_recovery(id, |r| r.judge_fixes += 1)?;
        let failure = Failure { why, work: Some(head), ..Default::default() };
        let fix = Decision { action: Action::Fix, reason: j.reason.clone(), instruction: j.notes(), tier: None };
        let end = self.apply(id, &failure, &fix, "judge: ").and_then(|verdict| match verdict {
            Verdict::Requeue(why, note) => Ok(End::Requeue(why, note)),
            Verdict::Fail(why) => bail!("{why}"),
            _ => bail!("{}", failure.why),
        });
        Ok((end, true))
    }

    // ---------------------------------------------------------------- reviews

    /// Deal with a failed run: ask a reviewer what to do and do it. Without a usable decision the
    /// task fails, or is redone if the failure involves a merge conflict and retries are left.
    fn handle_failure(&self, id: &str, mut failure: Failure) -> Result<End> {
        let log = self.log_path(id);
        let stop = || self.stopping() || self.store.cancel_requested(id);
        loop {
            self.keep_output(id, Some(&failure))?;
            let decision = self.review(id, &failure, None, "");
            if self.store.cancel_requested(id) {
                return Ok(End::Cancelled);
            }
            let Some(decision) = decision else { return self.without_review(id, failure) };
            let verdict = self
                .apply(id, &failure, &decision, "review: ")
                .with_context(|| format!("{}; applying the review's decision", failure.why))?;
            match verdict {
                Verdict::Requeue(why, note) => return Ok(End::Requeue(why, note)),
                Verdict::Fail(why) => bail!("{why}"),
                Verdict::NoChange(reason) => return Ok(End::NoChange(reason)),
                Verdict::RunChecks => {
                    let ws = self.store.task(id)?.workspace.context("the task has no worktree to check")?;
                    let ws = Path::new(&ws);
                    procs::log_line(&log, "--- forgetrain: running the checks again without changes");
                    match self.validate(Some(id), ws, &log, &stop, self.cfg.validation.task_checks(), Stage::Task)? {
                        Check::Pass => return Ok(End::Completed(gitops::rev(ws, "HEAD")?)),
                        Check::Stopped => return Ok(self.stop_reason(id)),
                        Check::Fail(f) => {
                            failure.why = format!("{} (again when run a second time)", f.why);
                            failure.check = Some(f.command);
                            failure.output = f.output;
                        }
                    }
                }
            }
        }
    }

    fn without_review(&self, id: &str, failure: Failure) -> Result<End> {
        let task = self.store.task(id)?;
        if failure.conflict && task.full_runs() <= self.cfg.integration.conflict_retries as i64 {
            let port = failure.work.clone().filter(|_| failure.repair_failed);
            if let Some(work) = &port {
                self.keep_work(id, work)?;
            }
            self.discard_workspace(&task)?;
            self.store.reset_branch(id)?;
            let note = match port {
                Some(_) => "merge conflict; porting the work to the current code",
                None => "merge conflict; retrying from the current code",
            };
            self.store.update_recovery(id, |r| r.port = port)?;
            return Ok(End::Requeue(failure.why, note.into()));
        }
        bail!("{}", failure.why)
    }

    /// Ask a cheap read-only agent what to do about a failure of task `id`, on top of `base` (None:
    /// the integration tip). The decision, or why there is none, is recorded. None means the old
    /// behaviour applies: reviews are off or not affordable, or the answer cannot be used.
    fn review(&self, id: &str, failure: &Failure, base: Option<&str>, others: &str) -> Option<Decision> {
        if !self.cfg.integration.review {
            return None;
        }
        let log = self.log_path(id);
        let record = |kind: &str, note: String| {
            procs::log_line(&log, &format!("--- {kind}: {note}"));
            if let Err(e) = self.store.event(Some(id), None, kind, &note) {
                eprintln!("[forgetrain] task {id}: {e:#}");
            }
        };
        let task = match self.store.task(id) {
            Ok(t) => t,
            Err(e) => {
                record("review_failed", format!("{e:#}"));
                return None;
            }
        };
        let skip = if task.recovery.reviews >= REVIEW_LIMIT {
            Some(format!("the task was reviewed {} times already", task.recovery.reviews))
        } else if self.limits_for(&task).0.budget_usd.is_some_and(|left| left <= 0.0) {
            Some("the task's budget is exhausted".to_string())
        } else {
            self.daily_budget_reached().unwrap_or_else(|e| Some(format!("{e:#}")))
        };
        if let Some(why) = skip {
            record("review_skipped", why);
            return None;
        }
        let result = self.run_review(&task, failure, base, others);
        let spent = self.store.task(id).map(|t| t.cost_usd - task.cost_usd).unwrap_or(0.0);
        if spent > 0.0
            && let Err(e) = self.store.update_recovery(id, |r| r.review_cost_usd += spent)
        {
            eprintln!("[forgetrain] task {id}: {e:#}");
        }
        let cost = if spent > 0.0 { format!(" ({})", usd(spent)) } else { String::new() };
        match result {
            Ok(d) => {
                let mut note = format!("{}{cost}", d.action.name());
                for (label, text) in [("reason", &d.reason), ("instruction", &d.instruction)] {
                    if !text.is_empty() {
                        note.push_str(&format!("; {label}: {text}"));
                    }
                }
                record("review", note);
                Some(d)
            }
            Err(e) => {
                record("review_failed", format!("no decision{cost}: {e:#}"));
                None
            }
        }
    }

    /// One run of the reviewer, in a throwaway worktree of the base. Its output goes to a log of its
    /// own (`review-<id>`), apart from the task's.
    fn run_review(&self, task: &Task, failure: &Failure, base: Option<&str>, others: &str) -> Result<Decision> {
        let i = &self.cfg.integration;
        let limits = self.small_limits(task, &i.review_model, i.review_budget_usd)?;
        let has_work = failure.work.is_some();
        let actions: Vec<Action> = Action::ALL
            .into_iter()
            .filter(|a| match a {
                // The branch alone cannot reproduce a combined failure.
                Action::Fix => has_work && !failure.combined,
                Action::IntegrationRepair => has_work && failure.combined,
                Action::RepairConflict => {
                    has_work && failure.conflict && i.conflict_repair && task.repairs <= i.conflict_retries as i64
                }
                Action::Flaky => failure.rerun && failure.check.is_some() && !task.recovery.flaky_used,
                Action::Redo | Action::GiveUp | Action::NoChange => true,
            })
            .collect();
        let base = match base {
            Some(b) => b.to_string(),
            None => {
                let _g = self.git_lock.lock().unwrap();
                self.start_for(task)?.0
            }
        };
        let diff = review::diff_summary(&self.root, &base, failure.work.as_deref());
        let mut prompt = review::prompt(&Case {
            task,
            failure,
            actions: &actions,
            base_ref: self.cfg.project.base_ref(),
            base: &base,
            diff: &diff,
            others,
        });
        if self.auto_applies(task, Some(AttemptType::Redo)) {
            prompt.push_str(review::TIER_HINT);
        }
        let said = self.ask(&self.agent_for(task), task, "review", &base, &prompt, limits, &mut 0.0)?;
        let mut decision = review::parse(&said).context("the reviewer's answer has no usable JSON decision")?;
        if failure.combined && decision.action == Action::Fix {
            decision.action = Action::IntegrationRepair;
        }
        if !actions.contains(&decision.action) {
            bail!("'{}' is not possible for this failure", decision.action.name());
        }
        Ok(decision)
    }

    /// Ask a read-only agent something about `task`, in a throwaway worktree of commit `at`: a "review",
    /// a "judge", a "refine" or a step of its process. Its output goes to a log of its own
    /// (`<what>-<id>`), apart from the task's. Those that judge may propose a rule for future agents along with their answer.
    /// `cfg` is the agent asked; what it costs is added to `spent`.
    #[allow(clippy::too_many_arguments)]
    fn ask(
        &self,
        cfg: &AgentConfig,
        task: &Task,
        what: &str,
        at: &str,
        prompt: &str,
        limits: agent::RunLimits,
        spent: &mut f64,
    ) -> Result<String> {
        let id = &task.id;
        let ws = self.cfg.work_root(&self.root).join(format!("{what}-{id}"));
        {
            let _g = self.git_lock.lock().unwrap();
            gitops::remove_worktree(&self.root, &ws)?;
            gitops::add_detached_worktree(&self.root, &ws, at).with_context(|| format!("creating {what} worktree"))?;
        }
        let log = self.log_path(&format!("{what}-{id}"));
        // It works on what the task says and not on its work.
        let on_text = matches!(what, "refine" | "scenarios");
        let learn = self.cfg.agent.learn_rules && !on_text && !what.starts_with("plan-");
        let prompt = &if learn { format!("{prompt}{}", self.store.rules_hint()?) } else { prompt.to_string() };
        let result = (|| {
            let prompt_file = state_dir(&self.root).join("logs").join(format!("{id}.{what}.prompt.md"));
            procs::log_line(&log, &format!("\n=== forgetrain: {what} started {} ===", crate::store::now()));
            // After the first log line, which creates the folder.
            std::fs::write(&prompt_file, prompt)?;
            if what == "review" {
                self.store.update_recovery(id, |r| r.reviews += 1)?;
            }
            let cfg = agent::read_only(cfg);
            // The task does not run meanwhile: closing it changes its status at once.
            let closed =
                || on_text && self.store.task(id).is_ok_and(|t| !crate::refine::STATUSES.contains(&t.status.as_str()));
            // A plan or a verdict made without what the user just said is of no use.
            let heeds = what == "judge" || what.starts_with("step-") || what.starts_with("plan-");
            let outdated = || heeds && self.store.has_messages(id);
            let stop = || self.stopping() || self.store.cancel_requested(id) || closed() || outdated();
            let run = match self.run_agent(&cfg, task, &ws, prompt, &prompt_file, &log, limits, None, &stop, what)? {
                AgentRun::Deferred(why) | AgentRun::LimitHit(why) => return Err(PutOff(why).into()),
                AgentRun::Ran(run) => run,
            };
            *spent += run.result.as_ref().and_then(|r| r.cost_usd).unwrap_or(0.0).max(0.0);
            if !run.check(&log, cfg.timeout_minutes)? {
                bail!("the {what} was stopped");
            }
            Ok(run.result.and_then(|r| r.text).unwrap_or_else(|| {
                let output = read_from(&log, run.offset);
                split::unwrap_message(&output).unwrap_or(output)
            }))
        })();
        {
            let _g = self.git_lock.lock().unwrap();
            if let Err(e) = gitops::remove_worktree(&self.root, &ws) {
                procs::log_line(&log, &format!("--- forgetrain: could not remove the {what} worktree: {e:#}"));
            }
        }
        if learn
            && let Ok(said) = &result
            && let Some((rule, why)) = crate::rules::proposed(said)
            && let Err(e) = self.store.propose_rule(id, &rule, &why)
        {
            procs::log_line(&log, &format!("--- forgetrain: could not note the proposed rule: {e:#}"));
        }
        result
    }

    /// Prepare what a review decided (or what follows without one, if reviews are off); the caller
    /// changes the task's status accordingly. `by` says who decided.
    fn apply(&self, id: &str, failure: &Failure, d: &Decision, by: &str) -> Result<Verdict> {
        let task = self.store.task(id)?;
        let why = &failure.why;
        let reason = if d.reason.is_empty() { "(no reason given)" } else { &d.reason };
        let notes = if d.instruction.is_empty() { reason } else { &d.instruction };
        let (next, note) = match d.action {
            Action::GiveUp => return Ok(Verdict::Fail(format!("{why}; review: gave up: {reason}"))),
            Action::NoChange => return Ok(Verdict::NoChange(format!("review: {reason}"))),
            Action::Flaky => {
                self.store.update_recovery(id, |r| r.flaky_used = true)?;
                return Ok(Verdict::RunChecks);
            }
            Action::Fix => (format!("targeted fix: {notes}"), "applying a targeted fix"),
            Action::RepairConflict => ("repair the conflict".to_string(), "repairing the merge conflict"),
            Action::IntegrationRepair => (
                format!("integration repair on the current code: {notes}"),
                "repairing the combined failure on the integration tip",
            ),
            Action::Redo if failure.repair_failed && failure.work.is_some() => (
                format!("port the work to the current code. Reviewer notes: {notes}"),
                "porting the work to the current code",
            ),
            Action::Redo => (format!("redo from scratch. Reviewer notes: {notes}"), "redoing it from the current code"),
        };
        if self.limits_for(&task).0.budget_usd.is_some_and(|left| left <= 0.0) {
            let name = d.action.name();
            return Ok(Verdict::Fail(format!("{why}; {by}{name}, but the task's budget is exhausted")));
        }
        let mut why = format!("{why}; {by}{next}");
        // The branch is discarded, so another ref keeps the work reachable.
        if let Some(work) = &failure.work {
            let kept = self.keep_work(id, work)?;
            why.push_str(&format!("; the previous work is kept in branch {kept}"));
        }
        self.discard_workspace(&task)?;
        self.store.reset_branch(id)?;
        match (d.action, &failure.work) {
            (Action::Fix, Some(work)) => {
                let step = FixStep {
                    work: work.clone(),
                    instruction: d.instruction.clone(),
                    failure: failure.describe(),
                    conflict: failure.conflict,
                    ..Default::default()
                };
                self.store.update_recovery(id, |r| r.fix = Some(step))?;
            }
            (Action::IntegrationRepair, Some(work)) => {
                let step = FixStep {
                    work: work.clone(),
                    instruction: d.instruction.clone(),
                    failure: failure.describe(),
                    conflict: failure.conflict,
                    check: failure.check.clone(),
                    by_user: false,
                };
                self.store.update_recovery(id, |r| (r.fix, r.combined_used) = (Some(step), true))?;
            }
            (Action::RepairConflict, Some(work)) => self.store.set_repair(id, Some(work))?,
            (Action::Redo, work) => {
                // The reviewer found the work wanting: the new attempt goes up, or where it says.
                if self.cfg.integration.review && !failure.conflict && !failure.repair_failed {
                    self.store.update_recovery(id, |r| (r.quality_failed, r.recommended) = (true, d.tier))?;
                }
                let port = work.clone().filter(|_| failure.repair_failed);
                self.store.update_recovery(id, |r| r.port = port)?;
            }
            _ => {}
        }
        Ok(Verdict::Requeue(why, format!("{by}{note}")))
    }

    // ---------------------------------------------------------------- split

    /// Break a task into subtasks with a read-only triage agent (`ready` queues them).
    pub fn split(&self, id: &str, ready: bool) -> Result<SplitOutcome> {
        self.split_run(self.split_begin(id)?, ready)
    }

    /// Check that a task can be split now and lock it.
    pub fn split_begin(&self, id: &str) -> Result<SplitJob> {
        let id = self.store.task(id)?.id;
        let lock = self.store.split_lock(&id)?;
        let task = self.store.task(&id)?;
        self.check_triage(&task, "split")?;
        Ok(SplitJob { task, _lock: lock })
    }

    /// Whether a read-only agent may work on the text of `task` now: `done` to it.
    fn check_triage(&self, task: &Task, done: &str) -> Result<()> {
        let id = &task.id;
        if !crate::refine::STATUSES.contains(&task.status.as_str()) {
            bail!("only backlog, ready or failed tasks can be {done} (task {id} is {})", task.status);
        }
        if task.progress.is_some() {
            bail!("task {id} already has subtasks");
        }
        if let Some(why) = self.daily_budget_reached()? {
            bail!("{why}");
        }
        if let (_, Some(total)) = self.limits_for(task)
            && task.cost_usd >= total
        {
            bail!(
                "budget exhausted: {} of {} spent; raise it with 'forgetrain task edit {id} --budget <usd>'",
                usd(task.cost_usd),
                usd(total)
            );
        }
        Ok(())
    }

    /// Run a split in a fresh worktree of the integration tip. Whatever the agent changes there is
    /// discarded. A failure leaves the task as it was, with the reason in its history and log.
    pub fn split_run(&self, job: SplitJob, ready: bool) -> Result<SplitOutcome> {
        let task = &job.task;
        let log = self.log_path(&task.id);
        procs::log_line(&log, &format!("\n=== forgetrain: split started {} ===", crate::store::now()));
        let ws = self.cfg.work_root(&self.root).join(format!("split-{}", task.id));
        let result = (|| {
            let sha = {
                let _g = self.git_lock.lock().unwrap();
                let (tip, _) = self.integration_tip()?;
                gitops::add_detached_worktree(&self.root, &ws, &tip).context("creating split worktree")?;
                tip
            };
            procs::log_line(&log, &format!("--- read-only worktree @ {}", short(&sha)));
            self.split_in(task, &ws, &sha, &log, ready)
        })();
        {
            let _g = self.git_lock.lock().unwrap();
            if let Err(e) = gitops::remove_worktree(&self.root, &ws) {
                procs::log_line(&log, &format!("--- forgetrain: could not remove the split worktree: {e:#}"));
            }
        }
        match &result {
            Ok(o) => {
                let ids: Vec<&str> = o.created.iter().map(|t| t.id.as_str()).collect();
                let note = format!(
                    "{} subtask(s) created [{}], {} point(s) already done",
                    ids.len(),
                    ids.join(", "),
                    o.done.len()
                );
                procs::log_line(&log, &format!("=== forgetrain: split finished: {note} ==="));
                self.store.event(Some(&task.id), None, "split", &note)?;
            }
            Err(e) => {
                let msg = format!("{e:#}");
                procs::log_line(&log, &format!("=== forgetrain: split failed: {msg} ==="));
                self.store.event(Some(&task.id), None, "split_failed", &msg)?;
            }
        }
        result
    }

    fn split_in(&self, task: &Task, ws: &Path, sha: &str, log: &Path, ready: bool) -> Result<SplitOutcome> {
        let prompt = split::prompt(task, sha, &self.agent_for(task).provider, &self.prompt_extra());
        let prompt_file = state_dir(&self.root).join("logs").join(format!("{}.split.prompt.md", task.id));
        std::fs::write(&prompt_file, &prompt)?;
        // The user closed the task while it was being split.
        let closed = || {
            self.store
                .task(&task.id)
                .is_ok_and(|t| t.status != task.status && !matches!(t.status.as_str(), "backlog" | "ready" | "failed"))
        };
        let stop = || self.stopping() || closed();
        let cfg = agent::read_only(&self.agent_for(task));
        let (limits, _) = self.limits_for(task);
        let run = match self.run_agent(&cfg, task, ws, &prompt, &prompt_file, log, limits, None, &stop, "split")? {
            AgentRun::Deferred(why) | AgentRun::LimitHit(why) => bail!("{why}"),
            AgentRun::Ran(run) => run,
        };
        if !run.check(log, cfg.timeout_minutes)? || closed() {
            bail!("split stopped before creating any subtask");
        }
        if gitops::is_dirty(ws)? {
            procs::log_line(log, "--- forgetrain: discarding the files the split agent changed");
        }
        let said = run.result.as_ref().and_then(|r| r.text.clone()).unwrap_or_else(|| {
            let output = read_from(log, run.offset);
            split::unwrap_message(&output).unwrap_or(output)
        });
        let points = split::parse(&said)?;

        // Positions among the subtasks to create; dependencies on points already done are satisfied.
        let mut position = Vec::with_capacity(points.len());
        let mut next = 0;
        for p in &points {
            position.push(p.done_in().is_none().then_some(next));
            next += usize::from(p.done_in().is_none());
        }
        let subtasks: Vec<NewSubtask> = points
            .iter()
            .filter(|p| p.done_in().is_none())
            .map(|p| {
                let (execution, execution_reason) = match p.needs_local {
                    Some(needs) => {
                        let (e, why) = cloud::classified("triage", needs, p.local_reason.as_deref());
                        (e, Some(why))
                    }
                    None => (None, None),
                };
                let complexity = p.complexity.as_deref().and_then(Tier::parse);
                NewSubtask {
                    complexity: complexity.map(|c| (c, "triage estimate".to_string())),
                    execution,
                    execution_reason,
                    title: p.title.clone(),
                    description: p.description.clone().unwrap_or_default(),
                    priority: p.priority,
                    depends_on: p.depends_on.iter().flatten().filter_map(|&d| position[d]).collect(),
                }
            })
            .collect();
        // Subtasks do not inherit their epic's dependencies, so each one gets them.
        let shared = self.store.task(&task.id)?.depends_on;
        let created = if subtasks.is_empty() {
            vec![]
        } else {
            self.store.create_subtasks(&task.id, &subtasks, &shared, ready)?
        };
        let done: Vec<(String, String)> =
            points.iter().filter_map(|p| Some((p.title.clone(), p.done_in()?.to_string()))).collect();
        for (title, commit) in &done {
            let note = format!("'{title}' is already done in {commit}");
            procs::log_line(log, &format!("--- {note}"));
            self.store.event(Some(&task.id), None, "split_done", &note)?;
        }
        Ok(SplitOutcome { created, done })
    }

    /// Server: run a split in the background, using one of the parallel slots.
    pub fn spawn_split(self: &Arc<Self>, job: SplitJob, ready: bool, finished: impl FnOnce() + Send + 'static) {
        let me = Arc::clone(self);
        let id = job.task.id.clone();
        self.active.lock().unwrap().insert(id.clone());
        std::thread::spawn(move || {
            if let Err(e) = me.split_run(job, ready) {
                eprintln!("[forgetrain] split of task {id}: {e:#}");
            }
            me.active.lock().unwrap().remove(&id);
            finished();
        });
    }

    // ---------------------------------------------------------------- improving a task's text

    /// Have a read-only agent propose a better text for a task; the user decides on it.
    pub fn refine(&self, id: &str) -> Result<Task> {
        self.refine_run(self.refine_begin(id)?)
    }

    /// Check that a task can be improved now and lock it.
    pub fn refine_begin(&self, id: &str) -> Result<RefineJob> {
        let id = self.store.task(id)?.id;
        let locks = self.store.refine_lock(&id)?;
        let task = self.store.task(&id)?;
        self.check_triage(&task, "improved")?;
        Ok(RefineJob { task, _locks: locks })
    }

    /// A failure leaves the task as it was, with the reason in its history.
    pub fn refine_run(&self, job: RefineJob) -> Result<Task> {
        let task = &job.task;
        let id = &task.id;
        self.store.update_recovery(id, |r| r.refine_error = None)?;
        let propose = || -> Result<()> {
            let limits = self.mid_limits(task, self.cfg.integration.review_budget_usd)?;
            let tip = {
                let _g = self.git_lock.lock().unwrap();
                self.integration_tip()?.0
            };
            let prompt = crate::refine::prompt(task, &self.agent_for(task).provider, &self.prompt_extra());
            let said = self.ask(&self.agent_for(task), task, "refine", &tip, &prompt, limits, &mut 0.0)?;
            let proposal = crate::refine::parse(&said, task)?;
            // The user closed the task meanwhile.
            if !crate::refine::STATUSES.contains(&self.store.task(id)?.status.as_str()) {
                bail!("the task was closed meanwhile");
            }
            let title = proposal.title.clone();
            self.store.update_recovery(id, |r| r.proposal = Some(proposal))?;
            self.store.event(Some(id), None, "improve_proposed", &title)
        };
        if let Err(e) = propose() {
            let why = format!("{e:#}");
            self.store.event(Some(id), None, "improve_failed", &why)?;
            self.store.update_recovery(id, |r| r.refine_error = Some(why))?;
            return Err(e);
        }
        self.store.task(id)
    }

    /// Server: improve a task's text in the background, using one of the parallel slots.
    pub fn spawn_refine(self: &Arc<Self>, job: RefineJob, finished: impl FnOnce() + Send + 'static) {
        let me = Arc::clone(self);
        let id = job.task.id.clone();
        self.active.lock().unwrap().insert(id.clone());
        std::thread::spawn(move || {
            if let Err(e) = me.refine_run(job) {
                eprintln!("[forgetrain] improving task {id}: {e:#}");
            }
            me.active.lock().unwrap().remove(&id);
            finished();
        });
    }

    /// Why the run of task `id` had to stop.
    fn stop_reason(&self, id: &str) -> End {
        if self.stopping() {
            End::Interrupted
        } else if !self.store.cancel_requested(id) && self.store.has_messages(id) {
            End::Messaged
        } else {
            End::Cancelled
        }
    }

    /// Run the checks, those that may on a helper with nothing to do. A helper may lack something this
    /// computer has, or a check may need what an earlier one left behind: work only fails for what
    /// fails here, with every check run here.
    fn validate(
        &self,
        task: Option<&str>,
        dir: &Path,
        log: &Path,
        stop: &dyn Fn() -> bool,
        commands: &[String],
        stage: Stage,
    ) -> Result<Check> {
        let may = |c: &String| helpers::may_run(&self.cfg.validation.helper_commands, c);
        // Helpers have no sandbox, and get commits only.
        let away = helpers::any()
            && commands.iter().any(may)
            && !self.must_sandbox(task, dir)?
            && !gitops::is_dirty(dir).unwrap_or(true);
        if away {
            match self.validate_with_helpers(task, dir, log, stop, commands, stage)? {
                Some(check) => return Ok(check),
                None => procs::log_line(log, "--- running every check on this computer, to be sure"),
            }
        }
        self.validate_here(task, dir, log, stop, commands, stage)
    }

    /// None: something failed after a helper took part, which says nothing yet.
    fn validate_with_helpers(
        &self,
        task: Option<&str>,
        dir: &Path,
        log: &Path,
        stop: &dyn Fn() -> bool,
        commands: &[String],
        stage: Stage,
    ) -> Result<Option<Check>> {
        let v = &self.cfg.validation;
        let commit = gitops::rev(dir, "HEAD")?;
        let mut env: Vec<(String, String)> = self
            .cfg
            .project
            .env
            .iter()
            .filter(|(k, _)| v.helper_env.contains(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        env.push(("FORGETRAIN_STAGE".into(), stage.env().into()));
        let mut helper = None;
        let mut helped = false;
        for command in commands {
            if helpers::may_run(&v.helper_commands, command) {
                let request = helpers::Request {
                    root: &self.root,
                    commit: &commit,
                    command,
                    shell: &v.shell,
                    env: env.clone(),
                    timeout: (v.timeout_minutes > 0).then(|| Duration::from_secs(v.timeout_minutes * 60)),
                    log,
                    board: &self.doing,
                    doing: check_on(task, log, command),
                };
                procs::log_line(log, &format!("--- {} check: {command}", stage.env()));
                // Trouble with a helper is no trouble with the work.
                let ran = helpers::run(&request, &mut helper, stop).unwrap_or_else(|e| {
                    procs::log_line(log, &format!("--- no helper: {e:#}"));
                    None
                });
                match ran {
                    Some((_, procs::Outcome::Exited(Some(0)))) => {
                        helped = true;
                        continue;
                    }
                    Some((_, procs::Outcome::Cancelled)) => return Ok(Some(Check::Stopped)),
                    Some((name, outcome)) => {
                        let how = match outcome {
                            procs::Outcome::Exited(code) => format!("failed with {}", fmt_code(code)),
                            _ => "timed out".into(),
                        };
                        procs::log_line(log, &format!("--- '{command}' {how} on the helper '{name}'"));
                        return Ok(None);
                    }
                    None => {}
                }
            }
            match self.validate_here(task, dir, log, stop, std::slice::from_ref(command), stage)? {
                Check::Pass => {}
                Check::Fail(_) if helped => return Ok(None),
                other => return Ok(Some(other)),
            }
        }
        Ok(Some(Check::Pass))
    }

    fn validate_here(
        &self,
        task: Option<&str>,
        dir: &Path,
        log: &Path,
        stop: &dyn Fn() -> bool,
        commands: &[String],
        stage: Stage,
    ) -> Result<Check> {
        let v = &self.cfg.validation;
        for command in commands {
            let _doing = self.doing.start(check_on(task, log, command));
            let mut attempt = 0;
            loop {
                procs::log_line(log, &format!("--- {} check: {command}", stage.env()));
                let offset = log_len(log);
                let mut spec = procs::shell_spec(&v.shell, command, dir, log);
                spec.env.extend(self.cfg.project.env.iter().map(|(k, v)| (k.clone(), v.clone())));
                spec.env.push(("FORGETRAIN_STAGE".into(), stage.env().into()));
                if v.timeout_minutes > 0 {
                    spec.timeout = Some(Duration::from_secs(v.timeout_minutes * 60));
                }
                let start = Instant::now();
                let outcome = self.run_spec(spec, task, &sandbox::Needs::default(), stop, &mut || procs::Say::End)?;
                let did = match outcome {
                    procs::Outcome::Exited(Some(0)) => Did::Passed,
                    procs::Outcome::Cancelled => Did::Stopped,
                    _ => Did::Failed,
                };
                machines::record(machines::SERVER, did, start.elapsed());
                let failure = match outcome {
                    procs::Outcome::Exited(Some(0)) => {
                        if attempt > 0 {
                            procs::log_line(log, &format!("--- '{command}' passed on retry {attempt} (flaky?)"));
                            let _ = self.store.event(None, None, "flaky_check", command);
                        }
                        break;
                    }
                    procs::Outcome::Exited(code) => format!("check '{command}' failed with {}", fmt_code(code)),
                    procs::Outcome::TimedOut => {
                        format!("check '{command}' timed out after {} minutes", v.timeout_minutes)
                    }
                    procs::Outcome::Cancelled => return Ok(Check::Stopped),
                };
                if attempt >= v.flaky_retries {
                    let output = review::tail(&read_from(log, offset));
                    return Ok(Check::Fail(CheckFailure { why: failure, command: command.clone(), output }));
                }
                attempt += 1;
                procs::log_line(log, &format!("--- {failure}; retrying ({attempt}/{})", v.flaky_retries));
            }
        }
        Ok(Check::Pass)
    }

    /// Retry on request of the user: the task gets its full allowance of reviews again.
    pub fn retry(&self, id: &str, fresh: bool) -> Result<Task> {
        let t = self.retryable(id)?;
        let fresh = fresh || self.set_aside_stale_branch(&t)?;
        self.store.update_recovery(&t.id, |r| {
            (r.reviews, r.flaky_used, r.second_repair, r.combined_used) = (0, false, false, false);
            r.judge_fixes = 0;
            match &mut r.flow {
                flow if fresh => *flow = None,
                Some(f) => f.fixes = 0,
                None => {}
            }
            if fresh {
                r.port = None;
            }
        })?;
        self.requeue(&t.id, fresh)
    }

    fn retryable(&self, id: &str) -> Result<Task> {
        let t = self.store.task(id)?;
        if !matches!(t.status.as_str(), "failed" | "cancelled" | "no_change") {
            bail!("only failed, cancelled or no_change tasks can be retried (task {} is {})", t.id, t.status);
        }
        Ok(t)
    }

    fn requeue(&self, id: &str, fresh: bool) -> Result<Task> {
        let t = self.retryable(id)?;
        if fresh {
            self.discard_workspace(&t)?;
            self.store.reset_branch(&t.id)?;
        }
        self.store.transition(&t.id, "ready", None)
    }

    /// Close a task that needs no change (already solved, obsolete...). It is not retried.
    pub fn resolve(&self, id: &str, reason: Option<&str>) -> Result<Task> {
        let t = self.store.task(id)?;
        if !matches!(t.status.as_str(), "backlog" | "ready" | "failed" | "cancelled") {
            bail!(
                "only backlog, ready, failed or cancelled tasks can be closed as not needed (task {} is {})",
                t.id,
                t.status
            );
        }
        if t.progress.is_some() {
            bail!(
                "task {} has subtasks; its status follows theirs (close the subtasks as not needed, or cancel it)",
                t.id
            );
        }
        let reason = reason.map(str::trim).filter(|r| !r.is_empty()).unwrap_or("closed by the user as not needed");
        let t = self.store.transition(&t.id, "no_change", Some(reason))?;
        self.retire_worktree(&t.id, "no_change");
        self.store.task(&t.id)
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
            let eligible = matches!(t.status.as_str(), "integrable" | "merged" | "cancelled" | "no_change")
                || (include_failed && t.status == "failed");
            if let (true, Some(ws)) = (eligible, &t.workspace) {
                let _g = self.git_lock.lock().unwrap();
                gitops::remove_worktree(&self.root, Path::new(ws))?;
                self.store.clear_workspace(&t.id)?;
                n += 1;
            }
            let images = self.scenario_images(&t.id);
            if matches!(t.status.as_str(), "merged" | "cancelled" | "no_change") && images.exists() {
                std::fs::remove_dir_all(images)?;
            }
        }
        Ok(n)
    }

    // ---------------------------------------------------------------- trains

    /// Where new work starts: the newest accepted candidate that has not landed yet (when chaining),
    /// otherwise the base. Returns (commit, train id it came from).
    pub fn integration_tip(&self) -> Result<(String, Option<String>)> {
        let base = self.base_commit(false)?;
        if self.cfg.integration.chain
            && let Some(p) = self.chain_parent(&base)?
            && let Some(head) = p.head_commit
        {
            return Ok((head, Some(p.id)));
        }
        Ok((base, None))
    }

    /// Accepted candidate that has not landed in the base yet; the next train stacks on it.
    fn chain_parent(&self, base: &str) -> Result<Option<Train>> {
        for t in self.store.trains(50)? {
            if !is_pending(&t.status) {
                continue;
            }
            let Some(head) = t.head_commit.as_deref() else { continue };
            if gitops::rev(&self.root, head).is_err() || gitops::is_ancestor(&self.root, head, base) {
                continue;
            }
            let pending =
                t.accepted.iter().any(|id| self.store.task(id).map(|x| x.status == "integrable").unwrap_or(false));
            if pending {
                return Ok(Some(t));
            }
        }
        Ok(None)
    }

    /// The accepted candidate the next train stacks on, if any, and a note when that is not possible.
    fn train_parent(&self, base: &str, no_chain: bool) -> Result<(Option<Train>, String)> {
        if !self.cfg.integration.chain || no_chain {
            return Ok((None, String::new()));
        }
        let Some(p) = self.chain_parent(base)? else { return Ok((None, String::new())) };
        let head = p.head_commit.clone().unwrap_or_default();
        if !gitops::is_ancestor(&self.root, base, &head)
            && gitops::merge_tree_with(&self.root, &self.merge_options(), &head, base).is_none()
        {
            let note = format!("; not chained on train {} (it conflicts with the updated base)", p.id);
            return Ok((None, note));
        }
        Ok((Some(p), String::new()))
    }

    /// Completed tasks a train starting at `floor` can take, in queue order. A deferred task waits
    /// until the tasks it conflicted with are no longer pending in a candidate outside `floor`.
    fn train_queue(&self, floor: &str) -> Result<Vec<Task>> {
        let mut queue = vec![];
        for t in self.store.tasks(Some("completed"))? {
            // It goes into the pull request it fixes.
            if self.fixed_train(&t).is_some() {
                continue;
            }
            let waits = self.store.deferred_on(&t.id)?.iter().any(|id| {
                self.store.task(id).is_ok_and(|other| {
                    other.status == "integrable"
                        && other.head_commit.is_some_and(|h| !gitops::is_ancestor(&self.root, &h, floor))
                })
            });
            if !waits && self.train_may_take(&t, floor)? {
                queue.push(t);
            }
        }
        Ok(queue)
    }

    fn union_attributes(&self) -> PathBuf {
        state_dir(&self.root).join("union.attributes")
    }

    /// Write the attributes file that applies `integration.union_files` to train merges. Git ignores
    /// `info/attributes` of a linked worktree, and the shared one would affect the user's own merges.
    fn write_union_attributes(&self) -> Result<()> {
        let patterns = &self.cfg.integration.union_files;
        if patterns.is_empty() {
            return Ok(());
        }
        let mut text = gitops::global_attributes(&self.root);
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        for p in patterns {
            // Patterns with blanks (or looking like comments) are quoted, C style.
            if p.contains(char::is_whitespace) || p.starts_with(['#', '"']) {
                let escaped = p.replace('\\', "\\\\").replace('"', "\\\"").replace('\t', "\\t");
                text.push_str(&format!("\"{escaped}\" merge=union\n"));
            } else {
                text.push_str(&format!("{p} merge=union\n"));
            }
        }
        let file = self.union_attributes();
        if std::fs::read_to_string(&file).ok().as_deref() != Some(text.as_str()) {
            std::fs::write(&file, text).with_context(|| format!("writing {}", file.display()))?;
        }
        Ok(())
    }

    fn merge_options(&self) -> Vec<String> {
        let attributes = (!self.cfg.integration.union_files.is_empty()).then(|| self.union_attributes());
        gitops::merge_options(&self.root, attributes.as_deref())
    }

    /// Integrate a batch of completed tasks in a candidate branch on top of the base (or of the
    /// previous accepted candidate, when chaining). Failing tasks are isolated and rejected.
    pub fn train(&self, batch: Option<usize>, no_chain: bool) -> Result<Option<Train>> {
        let Some(_busy) = Busy::claim(&self.train_busy) else {
            bail!("an integration train is already running");
        };

        // Refresh the base and retire work that already landed, so it is neither re-integrated nor chained on.
        self.sync_landed(true)?;
        // Waiting trains go first, so the new one builds on what they landed.
        if let Err(e) = self.land_pending() {
            eprintln!("[forgetrain] landing: {e:#}");
        }
        self.guard_delicate()?;
        let base = self.base_commit(false)?;
        self.write_union_attributes()?;
        let (parent, chain_note) = self.train_parent(&base, no_chain)?;
        let start = parent.as_ref().and_then(|p| p.head_commit.clone()).unwrap_or_else(|| base.clone());
        let n = batch.unwrap_or(self.cfg.integration.max_batch).max(1);
        let mut tasks = self.train_queue(&start)?;
        tasks.truncate(n);
        if tasks.is_empty() {
            return Ok(None);
        }

        let tid = short_id();
        let branch = format!("forgetrain/train-{tid}");
        let ws = self.cfg.work_root(&self.root).join(format!("train-{tid}"));
        let log = self.log_path(&format!("train-{tid}"));
        self.store.create_train(&tid, &branch, &base, parent.as_ref().map(|p| p.id.as_str()))?;
        procs::log_line(
            &log,
            &format!(
                "=== train {tid}: base {} @ {}{}, {} task(s), isolation = {} ===",
                self.cfg.project.base_ref(),
                short(&base),
                parent.as_ref().map(|p| format!(", stacked on train {}", p.id)).unwrap_or_default(),
                tasks.len(),
                self.cfg.integration.isolation
            ),
        );

        let setup = (|| {
            {
                let _g = self.git_lock.lock().unwrap();
                gitops::add_worktree(&self.root, &ws, &branch, &start)?;
            }
            if parent.is_some() && !gitops::is_ancestor(&ws, &base, "HEAD") {
                let msg = format!("Update ForgeTrain train {tid} with {}", self.cfg.project.base_ref());
                gitops::merge(&ws, &self.merge_options(), &base, &msg)
                    .map_err(|c| anyhow!("merging the updated base into the chained candidate: {}", c.error))?;
            }
            Ok(())
        })();
        let outcome = setup.and_then(|_| self.assemble(&ws, &tasks, &log)).and_then(|out| self.still_as_seen(out));
        let head = gitops::rev(&ws, "HEAD").ok();
        {
            let _g = self.git_lock.lock().unwrap();
            let _ = gitops::remove_worktree(&self.root, &ws);
        }

        let assembly = match outcome {
            Ok(Some(r)) => r,
            Ok(None) => {
                self.store.finish_train(&tid, "interrupted", head.as_deref(), &[], &[], None, "stopped by shutdown")?;
                return Ok(Some(self.store.train(&tid)?));
            }
            Err(e) => {
                let msg = format!("{e:#}");
                procs::log_line(&log, &format!("=== train error: {msg} ==="));
                self.store.finish_train(&tid, "error", head.as_deref(), &[], &[], None, &msg)?;
                return Err(e);
            }
        };

        let Settled { requeued, reviewed, reintegrated, combined } =
            self.settle(&tid, &assembly, head.as_deref().unwrap_or(&start))?;
        let Assembly { accepted, rejected, redundant, deferred, .. } = assembly;
        for t in &accepted {
            self.store.set_train(&t.id, &tid)?;
            self.store.transition(&t.id, "integrable", None)?;
        }
        let status = match (accepted.is_empty(), rejected.is_empty()) {
            (false, true) => "passed",
            (false, false) => "partial",
            (true, false) => "failed",
            (true, true) => "empty",
        };
        let mut details = format!("{} accepted, {} rejected", accepted.len(), rejected.len());
        if !redundant.is_empty() {
            details.push_str(&format!(", {} already in base", redundant.len()));
        }
        if !deferred.is_empty() {
            details.push_str(&format!(", {} deferred", deferred.len()));
        }
        if requeued > 0 {
            details.push_str(&format!(", {requeued} requeued after a merge conflict"));
        }
        if reviewed > 0 {
            details.push_str(&format!(", {reviewed} requeued by a review"));
        }
        if reintegrated > 0 {
            details.push_str(&format!(", {reintegrated} re-validated"));
        }
        if combined > 0 {
            details.push_str(&format!(", {combined} queued for an integration repair"));
        }
        if let Some(p) = &parent {
            details.push_str(&format!("; stacked on train {}", p.id));
        }
        details.push_str(&chain_note);
        let mut pr_url = None;
        if accepted.is_empty() {
            let _ = gitops::delete_branch(&self.root, &branch);
        } else if self.cfg.integration.push_candidates || self.delivery_connector().is_some() {
            // With land = "pr", a failed publication is tried again while the train is landing.
            let held = match (self.held_among(&accepted)?, &parent) {
                // Its branch also has the work of the trains below it.
                (None, Some(p)) => self.held(p)?,
                (held, _) => held,
            };
            let published = match held {
                Some(why) => Err(anyhow!("{why}")),
                None => self.publish(&branch, &tid, &accepted, parent.as_ref()),
            };
            match published {
                Ok(url) => pr_url = url,
                Err(e) => details.push_str(&format!("; publish failed: {e:#}")),
            }
        }
        procs::log_line(&log, &format!("=== train {tid} {status}: {details} ==="));
        let acc: Vec<String> = accepted.iter().map(|t| t.id.clone()).collect();
        let rej: Vec<String> = rejected.iter().map(|(t, _)| t.id.clone()).collect();
        self.store.finish_train(&tid, status, head.as_deref(), &acc, &rej, pr_url.as_deref(), &details)?;
        if !acc.is_empty()
            && let Err(e) = self.land_pending()
        {
            eprintln!("[forgetrain] landing: {e:#}");
        }
        Ok(Some(self.store.train(&tid)?))
    }

    /// Apply what an assembly decided about the tasks it did not accept: reject (and maybe requeue,
    /// as a review of the failure on top of `tip` says), re-integrate, defer, or mark as already
    /// merged.
    fn settle(&self, tid: &str, out: &Assembly, tip: &str) -> Result<Settled> {
        let (mut requeued, mut reviewed, mut reintegrated, mut combined) = (0, 0, 0, 0);
        // The candidate is the integration tip once the train is recorded, if new work stacks on it.
        let onto = (self.cfg.integration.chain && !out.accepted.is_empty()).then_some(tip);
        let others: Vec<String> = out.accepted.iter().map(|t| format!("{} {}", t.id, t.title)).collect();
        let others = others.join("\n");
        for (t, why) in &out.rejected {
            let mut why = format!("rejected by train {tid}: {why}");
            let conflict = out.conflicted.contains_key(&t.id);
            let check = out.failures.get(&t.id);
            if self.may_reintegrate(t)
                && (conflict || out.passing_alone.contains(&t.id))
                && self.auto_reintegrate(tid, t, onto, &why)?
            {
                // Rebased, the branch holds the other work too: remember that it passed without it.
                let alone = check.filter(|_| out.passing_alone.contains(&t.id)).map(|f| f.command.clone());
                self.store.update_recovery(&t.id, |r| r.alone_check = alone)?;
                reintegrated += 1;
                continue;
            }
            let failure = Failure {
                why: why.clone(),
                check: check.map(|f| f.command.clone()).filter(|c| !c.is_empty()),
                output: check.map(|f| f.output.clone()).unwrap_or_default(),
                conflicts: out.conflicted.get(&t.id).cloned().unwrap_or_default(),
                conflict,
                work: t.head_commit.clone(),
                rerun: check.is_some(),
                repair_failed: false,
                combined: !conflict
                    && self.fails_only_combined(t, check, out).unwrap_or_else(|e| {
                        let note = format!("--- forgetrain: could not check the task's branch alone: {e:#}");
                        procs::log_line(&self.log_path(&t.id), &note);
                        false
                    }),
            };
            self.keep_output(&t.id, Some(&failure))?;
            // A check of its own work failed: a new attempt goes a tier up.
            if failure.check.is_some() && !failure.conflict && !failure.combined {
                self.quality_failed(&t.id)?;
            }
            let mut decision = self.review(&t.id, &failure, Some(tip), &others);
            let reviews = self.cfg.integration.review;
            // Without reviews, a combined failure is repaired like a conflict is.
            if !reviews && failure.combined {
                decision = Some(Decision {
                    action: Action::IntegrationRepair,
                    reason: "the check fails only combined with other work".into(),
                    instruction: String::new(),
                    tier: None,
                });
            }
            if let Some(decision) = decision {
                let by = if reviews { "review: " } else { "" };
                let verdict = self.apply(&t.id, &failure, &decision, by).unwrap_or_else(|e| {
                    Verdict::Fail(format!("{why}; the review's decision could not be applied: {e:#}"))
                });
                match verdict {
                    Verdict::Fail(why) => {
                        self.store.transition(&t.id, "failed", Some(&why))?;
                    }
                    Verdict::NoChange(reason) => {
                        self.store.transition_requeuing(&t.id, "failed", Some(&why))?;
                        self.store.transition(&t.id, "no_change", Some(&reason))?;
                        self.retire_worktree(&t.id, "no_change");
                    }
                    Verdict::RunChecks => {
                        self.store.transition_requeuing(&t.id, "failed", Some(&why))?;
                        self.store.transition(&t.id, "completed", None)?;
                        let note = "review: flaky check; a later train runs it again";
                        self.store.event(Some(&t.id), Some(tid), "requeued", note)?;
                        reviewed += 1;
                    }
                    Verdict::Requeue(next, note) => {
                        self.store.transition_requeuing(&t.id, "failed", Some(&why))?;
                        self.store.transition(&t.id, "ready", Some(&next))?;
                        self.store.event(Some(&t.id), Some(tid), "requeued", &note)?;
                        if !reviews {
                            combined += 1;
                        } else if conflict {
                            requeued += 1;
                        } else {
                            reviewed += 1;
                        }
                    }
                }
                continue;
            }
            // A conflict is not the agent's fault: repair it, or redo the task on top of the code it
            // conflicted with.
            let retries = self.cfg.integration.conflict_retries as i64;
            let mut repair = conflict && self.cfg.integration.conflict_repair && t.repairs <= retries;
            let mut requeue = repair || (conflict && t.full_runs() <= retries);
            let mut work = None;
            if requeue {
                // Requeuing discards the branch, so another ref keeps the work reachable.
                match self.keep_previous(t) {
                    Ok((kept, head)) => {
                        why.push_str(&format!("; the previous work is kept in branch {kept}"));
                        work = Some(head);
                    }
                    Err(e) => {
                        (requeue, repair) = (false, false);
                        why.push_str(&format!("; not requeued, its branch could not be kept: {e:#}"));
                    }
                }
            }
            if requeue {
                self.store.transition_requeuing(&t.id, "failed", Some(&why))?;
                let note = if repair {
                    // Marked before it is ready, so that a scheduler cannot start it as a redo.
                    self.discard_workspace(t)?;
                    self.store.reset_branch(&t.id)?;
                    self.store.set_repair(&t.id, work.as_deref())?;
                    self.store.transition(&t.id, "ready", None)?;
                    "merge conflict; repairing it"
                } else {
                    self.requeue(&t.id, true)?;
                    "merge conflict; retrying from the current code"
                };
                self.store.event(Some(&t.id), Some(tid), "requeued", note)?;
                requeued += 1;
            } else {
                self.store.transition(&t.id, "failed", Some(&why))?;
            }
        }
        for (t, others) in &out.deferred {
            self.store.set_deferred_on(&t.id, others)?;
            let why = format!("conflicts with {} in this batch", others.join(", "));
            self.store.event(Some(&t.id), Some(tid), "deferred", &why)?;
        }
        let base = self.base_commit(false)?;
        for t in &out.redundant {
            self.store.transition(&t.id, "merged", None)?;
            self.store.event(Some(&t.id), Some(tid), "merged", "changes already present in the base")?;
            // Redundant with an earlier task of the batch only: its branch stays until that one lands.
            if t.head_commit.as_deref().is_some_and(|h| gitops::already_contains(&self.root, &base, h)) {
                self.retire_merged(t, &base);
            }
        }
        Ok(Settled { requeued, reviewed, reintegrated, combined })
    }

    /// The stage a train check or isolation check runs as.
    fn stage_of(&self, check: &str) -> Stage {
        match self.cfg.validation.train_checks().iter().any(|c| c == check) {
            true => Stage::Train,
            false => Stage::Isolation,
        }
    }

    /// Did a train reject `t` for a check that fails only combined with other work, as the task passes
    /// it alone? Only asked when an integration repair could follow.
    fn fails_only_combined(&self, t: &Task, failure: Option<&CheckFailure>, out: &Assembly) -> Result<bool> {
        let i = &self.cfg.integration;
        let (Some(command), Some(head)) = (failure.map(|f| &f.command).filter(|c| !c.is_empty()), &t.head_commit)
        else {
            return Ok(false);
        };
        if !i.combined_repair || t.recovery.combined_used || (i.review && t.recovery.reviews >= REVIEW_LIMIT) {
            return Ok(false);
        }
        let passed_before =
            t.recovery.reintegrated_run == Some(t.attempts) && t.recovery.alone_check.as_ref() == Some(command);
        if passed_before || out.passing_alone.contains(&t.id) {
            return Ok(true);
        }
        // Its branch holds all the train started from and fails alone on top of that.
        if out.failing_alone.contains(&t.id) && gitops::is_ancestor(&self.root, &out.floor, head) {
            return Ok(false);
        }
        let ws = self.cfg.work_root(&self.root).join(format!("alone-{}", t.id));
        {
            let _g = self.git_lock.lock().unwrap();
            gitops::remove_worktree(&self.root, &ws)?;
            gitops::add_detached_worktree(&self.root, &ws, head).context("creating a worktree of the task alone")?;
        }
        let log = self.log_path(&t.id);
        procs::log_line(&log, "--- forgetrain: running the failed train check on the task's branch alone");
        let result = self.validate(
            Some(&t.id),
            &ws,
            &log,
            &|| self.stopping(),
            std::slice::from_ref(command),
            self.stage_of(command),
        );
        {
            let _g = self.git_lock.lock().unwrap();
            if let Err(e) = gitops::remove_worktree(&self.root, &ws) {
                procs::log_line(&log, &format!("--- forgetrain: could not remove that worktree: {e:#}"));
            }
        }
        Ok(matches!(result?, Check::Pass))
    }

    /// `integration.auto_reintegrate` applies to `t`: its latest agent run was not re-integrated yet.
    fn may_reintegrate(&self, t: &Task) -> bool {
        self.cfg.integration.auto_reintegrate && t.recovery.reintegrated_run != Some(t.attempts)
    }

    /// Among the rejected tasks of `out` that broke a check, those that pass that check alone on top
    /// of `floor` (only tasks that could then be re-integrated are tried; `failing` are known not to).
    /// The worktree is left where it was. Returns true if stopped by shutdown.
    fn test_alone(
        &self,
        ws: &Path,
        floor: &str,
        out: &mut Assembly,
        failing: &HashSet<String>,
        stage: Stage,
        log: &Path,
    ) -> Result<bool> {
        let end = gitops::rev(ws, "HEAD")?;
        let train_checks = self.cfg.validation.train_checks();
        for (t, _) in &out.rejected {
            let Some(failure) = out.failures.get(&t.id) else { continue };
            if !self.may_reintegrate(t) || failing.contains(&t.id) || failure.command.is_empty() {
                continue;
            }
            if self.build(ws, floor, std::slice::from_ref(t))?.is_some() {
                continue;
            }
            procs::log_line(log, &format!("--- testing {} alone", t.id));
            let stage = if train_checks.contains(&failure.command) { Stage::Train } else { stage };
            let check = std::slice::from_ref(&failure.command);
            match self.validate(None, ws, log, &|| self.stopping(), check, stage)? {
                Check::Pass => {
                    procs::log_line(log, &format!("--- {}: the failure disappears alone", t.id));
                    out.passing_alone.insert(t.id.clone());
                }
                Check::Fail(_) => {
                    out.failing_alone.insert(t.id.clone());
                }
                Check::Stopped => return Ok(true),
            }
        }
        gitops::git(ws, &["reset", "--hard", "-q", &end])?;
        Ok(false)
    }

    /// Returns None when interrupted by shutdown.
    fn assemble(&self, ws: &Path, tasks: &[Task], log: &Path) -> Result<Option<Assembly>> {
        let stop = || self.stopping();
        let floor = gitops::rev(ws, "HEAD")?;
        let mut out = Assembly {
            accepted: vec![],
            rejected: vec![],
            redundant: vec![],
            conflicted: HashMap::new(),
            failures: HashMap::new(),
            deferred: vec![],
            passing_alone: HashSet::new(),
            failing_alone: HashSet::new(),
            floor: floor.clone(),
        };

        // 1. Merge everything. Conflicts are deterministic and need no tests to attribute.
        let mut merged = vec![];
        for t in tasks {
            let prev = gitops::rev(ws, "HEAD")?;
            match self.merge(ws, t) {
                Err(conflict) => {
                    gitops::git(ws, &["reset", "--hard", "-q", &prev])?;
                    if let Err(e) = self.record_conflicts(ws, &prev, t, &conflict.files) {
                        procs::log_line(log, &format!("--- could not record the conflicting files: {e:#}"));
                    }
                    // Only a task that also conflicts without the rest of the batch is to blame.
                    let found = if merged.is_empty() {
                        Err(conflict)
                    } else {
                        let found = self.conflicting_with(ws, &floor, &merged, t);
                        gitops::git(ws, &["reset", "--hard", "-q", &prev])?;
                        found?
                    };
                    match found {
                        Ok(others) => {
                            let ids = others.join(", ");
                            procs::log_line(log, &format!("--- defer {}: conflicts with {ids} in this batch", t.id));
                            out.deferred.push((t.clone(), others));
                        }
                        Err(c) => {
                            procs::log_line(log, &format!("--- reject {}: merge conflict ({})", t.id, c.error));
                            let mut why = MERGE_CONFLICT.to_string();
                            if !c.files.is_empty() {
                                why.push_str(&format!(" in: {}", c.files.join(", ")));
                            }
                            out.conflicted.insert(t.id.clone(), c.files.clone());
                            out.rejected.push((t.clone(), why));
                        }
                    }
                }
                Ok(()) if gitops::tree(ws, "HEAD")? == gitops::tree(ws, &prev)? => {
                    procs::log_line(log, &format!("--- {}: changes already in the base", t.id));
                    gitops::git(ws, &["reset", "--hard", "-q", &prev])?;
                    out.redundant.push(t.clone());
                }
                Ok(()) => merged.push(t.clone()),
            }
        }
        if merged.is_empty() {
            return Ok(Some(out));
        }

        // 2. One full run of the train checks for the whole batch.
        let train_checks = self.cfg.validation.train_checks();
        let failure = match self.validate(None, ws, log, &stop, train_checks, Stage::Train)? {
            Check::Pass => {
                out.accepted = merged;
                return Ok(Some(out));
            }
            Check::Stopped => return Ok(None),
            Check::Fail(failure) => failure,
        };
        let (why, failed_cmd) = (failure.why.clone(), failure.command.clone());
        procs::log_line(log, &format!("--- batch failed: {why}"));

        // 3. Find the culprits.
        let mode = self.cfg.integration.isolation.as_str();
        if mode == "none" || merged.len() == 1 {
            let reason =
                if merged.len() == 1 { why.clone() } else { format!("batch failed ({why}); isolation = none") };
            out.failures.extend(merged.iter().map(|t| (t.id.clone(), failure.clone())));
            let alone = merged.len() == 1;
            if alone {
                out.failing_alone.extend(merged.iter().map(|t| t.id.clone()));
            }
            out.rejected.extend(merged.into_iter().map(|t| (t, reason.clone())));
            if !alone && self.test_alone(ws, &floor, &mut out, &HashSet::new(), Stage::Train, log)? {
                return Ok(None);
            }
            gitops::git(ws, &["reset", "--hard", "-q", &floor])?;
            return Ok(Some(out));
        }
        // By default only the check that failed is re-run while looking for culprits; the checks that
        // passed for the whole batch are re-run once, at the end, on the accepted set.
        let explicit = self.cfg.integration.isolation_checks.clone();
        let iso_checks: Vec<String> = explicit.clone().unwrap_or_else(|| vec![failed_cmd.clone()]);
        let same_checks = iso_checks.as_slice() == train_checks;
        let known_to_fail = same_checks || iso_checks == [failed_cmd.clone()];
        let mut st = Isolation {
            ws,
            floor: floor.clone(),
            log,
            order: merged.iter().enumerate().map(|(i, t)| (t.id.clone(), i)).collect(),
            memo: HashMap::new(),
            accepted: vec![],
            rejected: vec![],
            last_failure: failure,
            failures: HashMap::new(),
            runs: 0,
            stage: if explicit.is_some() && !same_checks { Stage::Isolation } else { Stage::Train },
        };
        if known_to_fail {
            st.memo.insert(Isolation::key(&merged), false);
        }
        procs::log_line(log, &format!("--- isolating culprits ({mode}) among {} task(s)", merged.len()));
        let stopped = if mode == "linear" {
            let mut stopped = false;
            for t in &merged {
                let mut candidate = st.accepted.clone();
                candidate.push(t.clone());
                match self.iso_test(&mut st, &candidate, &iso_checks)? {
                    None => {
                        stopped = true;
                        break;
                    }
                    Some(true) => st.accepted.push(t.clone()),
                    Some(false) => {
                        let reason = st.last_failure.why.clone();
                        procs::log_line(log, &format!("--- reject {}: {reason}", t.id));
                        st.failures.insert(t.id.clone(), st.last_failure.clone());
                        st.rejected.push((t.clone(), reason));
                    }
                }
            }
            stopped
        } else if mode == "parallel" {
            self.isolate_parallel(&mut st, &merged, &iso_checks)?
        } else {
            self.bisect(&mut st, merged.clone(), &iso_checks)?
        };
        if stopped {
            return Ok(None);
        }
        procs::log_line(
            log,
            &format!(
                "--- isolation done after {} check run(s): {} accepted, {} rejected",
                st.runs,
                st.accepted.len(),
                st.rejected.len()
            ),
        );

        // Leave the worktree at the accepted set; re-check with the full suite if isolation used cheaper checks.
        let accepted = std::mem::take(&mut st.accepted);
        let mut rejected = std::mem::take(&mut st.rejected);
        if self.build(ws, &floor, &accepted)?.is_some() {
            bail!("could not rebuild the accepted set after isolation");
        }
        if !accepted.is_empty() && !same_checks {
            match self.validate(None, ws, log, &stop, train_checks, Stage::Train)? {
                Check::Pass => out.accepted = accepted,
                Check::Stopped => return Ok(None),
                Check::Fail(f) => {
                    let reason = format!(
                        "full train checks failed after isolation ({}); the failure may come from an \
                         interaction between tasks or a flaky test",
                        f.why
                    );
                    st.failures.extend(accepted.iter().map(|t| (t.id.clone(), f.clone())));
                    rejected.extend(accepted.into_iter().map(|t| (t, reason.clone())));
                    gitops::git(ws, &["reset", "--hard", "-q", &floor])?;
                }
            }
        } else {
            out.accepted = accepted;
        }
        out.rejected.extend(rejected);
        out.failures = st.failures;
        let failing: HashSet<String> = st.memo.iter().filter(|(_, ok)| !**ok).map(|(key, _)| key.clone()).collect();
        out.failing_alone.extend(out.rejected.iter().map(|(t, _)| t.id.clone()).filter(|id| failing.contains(id)));
        // A batch of one was tested alone already.
        if st.order.len() > 1 && self.test_alone(st.ws, &floor, &mut out, &failing, st.stage, log)? {
            return Ok(None);
        }
        Ok(Some(out))
    }

    /// Remember which files `t` conflicted on when merged into `ours` (see
    /// [`Engine::union_suggestions`]).
    fn record_conflicts(&self, ws: &Path, ours: &str, t: &Task, files: &[String]) -> Result<()> {
        let Some(branch) = &t.branch else { return Ok(()) };
        let head = gitops::rev(ws, &format!("refs/heads/{branch}"))?;
        for file in files {
            let additive = gitops::both_only_add(ws, ours, &head, file)?;
            self.store.add_conflict(file, &head, &t.id, additive)?;
        }
        Ok(())
    }

    /// Why `t` did not merge after `earlier`: the conflict it has with `floor` alone (Err), or the
    /// ids of the earlier tasks it conflicts with (all of them if only their combination does).
    /// Moves the workspace; the caller resets it.
    fn conflicting_with(
        &self,
        ws: &Path,
        floor: &str,
        earlier: &[Task],
        t: &Task,
    ) -> Result<std::result::Result<Vec<String>, Conflict>> {
        gitops::git(ws, &["reset", "--hard", "-q", floor])?;
        if let Err(c) = self.merge(ws, t) {
            return Ok(Err(c));
        }
        let mut ids = vec![];
        for e in earlier {
            gitops::git(ws, &["reset", "--hard", "-q", floor])?;
            if self.merge(ws, e).is_ok() && self.merge(ws, t).is_err() {
                ids.push(e.id.clone());
            }
        }
        if ids.is_empty() {
            ids = earlier.iter().map(|e| e.id.clone()).collect();
        }
        Ok(Ok(ids))
    }

    /// isolation = "parallel": test every task alone on top of the floor, several at once in their
    /// own worktrees; then check the passing ones together and bisect if they interact.
    /// Returns true if stopped by shutdown.
    fn isolate_parallel(&self, st: &mut Isolation, merged: &[Task], checks: &[String]) -> Result<bool> {
        let workers = self.cfg.integration.isolation_workers.min(merged.len()).max(1);
        let base_dir = st.ws.to_path_buf();
        let dirs: Vec<PathBuf> =
            (0..workers).map(|k| PathBuf::from(format!("{}-iso-{k}", base_dir.to_string_lossy()))).collect();
        {
            let _g = self.git_lock.lock().unwrap();
            for d in &dirs {
                gitops::add_detached_worktree(&self.root, d, &st.floor)?;
            }
        }
        procs::log_line(st.log, &format!("--- testing {} task(s) alone, {workers} at a time", merged.len()));
        let queue = Mutex::new(merged.iter().cloned().collect::<std::collections::VecDeque<Task>>());
        // Per task: None = stopped by shutdown, Some(Err(reason)) = fails alone.
        type Alone = Option<std::result::Result<(), CheckFailure>>;
        let results: Mutex<Vec<(Task, Alone)>> = Mutex::new(vec![]);
        let floor = st.floor.clone();
        let log = st.log.to_path_buf();
        let stage = st.stage;
        let outcome: Result<()> = std::thread::scope(|scope| {
            let handles: Vec<_> = dirs
                .iter()
                .map(|dir| {
                    let (queue, results, floor, log) = (&queue, &results, &floor, &log);
                    scope.spawn(move || -> Result<()> {
                        loop {
                            let Some(t) = queue.lock().unwrap().pop_front() else { return Ok(()) };
                            if self.stopping() {
                                results.lock().unwrap().push((t, None));
                                continue;
                            }
                            let r = match self.build(dir, floor, std::slice::from_ref(&t))? {
                                Some(_) => {
                                    let why = "merge conflict with the base".to_string();
                                    Some(Err(CheckFailure { why, ..Default::default() }))
                                }
                                None => match self.validate(None, dir, log, &|| self.stopping(), checks, stage)? {
                                    Check::Pass => Some(Ok(())),
                                    Check::Fail(f) => Some(Err(f)),
                                    Check::Stopped => None,
                                },
                            };
                            procs::log_line(
                                log,
                                &format!(
                                    "--- alone [{}]: {}",
                                    t.id,
                                    match &r {
                                        Some(Ok(())) => "pass",
                                        Some(Err(_)) => "fail",
                                        None => "stopped",
                                    }
                                ),
                            );
                            results.lock().unwrap().push((t, r));
                        }
                    })
                })
                .collect();
            for h in handles {
                h.join().map_err(|_| anyhow!("isolation worker panicked"))??;
            }
            Ok(())
        });
        {
            let _g = self.git_lock.lock().unwrap();
            for d in &dirs {
                let _ = gitops::remove_worktree(&self.root, d);
            }
        }
        outcome?;
        let results = results.into_inner().unwrap();
        st.runs += results.iter().filter(|(_, r)| r.is_some()).count();
        if results.iter().any(|(_, r)| r.is_none()) {
            return Ok(true);
        }
        let mut passing = vec![];
        for (t, r) in results {
            match r {
                Some(Ok(())) => passing.push(t),
                Some(Err(f)) => {
                    procs::log_line(st.log, &format!("--- reject {}: {}", t.id, f.why));
                    st.memo.insert(t.id.clone(), false);
                    st.rejected.push((t.clone(), f.why.clone()));
                    st.failures.insert(t.id, f);
                }
                None => unreachable!(),
            }
        }
        let passing = st.sorted(passing);
        if passing.len() <= 1 {
            st.accepted = passing;
            return Ok(false);
        }
        // Each task passes alone; make sure they also pass together.
        match self.iso_test(st, &passing, checks)? {
            None => Ok(true),
            Some(true) => {
                st.accepted = passing;
                Ok(false)
            }
            Some(false) => {
                procs::log_line(st.log, "--- tasks pass alone but fail together; bisecting");
                self.bisect(st, passing, checks)
            }
        }
    }

    /// Reset to `floor` and merge `set` in order. Returns the id of a conflicting task, if any.
    fn build(&self, ws: &Path, floor: &str, set: &[Task]) -> Result<Option<String>> {
        gitops::git(ws, &["reset", "--hard", "-q", floor])?;
        for t in set {
            if self.merge(ws, t).is_err() {
                gitops::git(ws, &["reset", "--hard", "-q", floor])?;
                return Ok(Some(t.id.clone()));
            }
        }
        Ok(None)
    }

    /// Does floor + `set` pass the isolation checks? None = stopped by shutdown.
    fn iso_test(&self, st: &mut Isolation, set: &[Task], checks: &[String]) -> Result<Option<bool>> {
        let key = Isolation::key(set);
        if let Some(&known) = st.memo.get(&key) {
            return Ok(Some(known));
        }
        let ids = set.iter().map(|t| t.id.as_str()).collect::<Vec<_>>().join(" + ");
        let floor = st.floor.clone();
        if let Some(conflict) = self.build(st.ws, &floor, set)? {
            procs::log_line(st.log, &format!("--- test [{ids}]: merge conflict at {conflict}"));
            let why = format!("merge conflict at task {conflict}");
            st.last_failure = CheckFailure { why, ..Default::default() };
            st.memo.insert(key, false);
            return Ok(Some(false));
        }
        st.runs += 1;
        procs::log_line(st.log, &format!("--- test [{ids}]"));
        let result = match self.validate(None, st.ws, st.log, &|| self.stopping(), checks, st.stage)? {
            Check::Pass => true,
            Check::Stopped => return Ok(None),
            Check::Fail(f) => {
                st.last_failure = f;
                false
            }
        };
        procs::log_line(st.log, &format!("--- test [{ids}]: {}", if result { "pass" } else { "fail" }));
        st.memo.insert(key, result);
        Ok(Some(result))
    }

    /// Precondition: accepted + `set` fails. Accepts the good tasks of `set` and rejects culprits,
    /// using O(k log n) check runs for k culprits. Returns true if stopped by shutdown.
    fn bisect(&self, st: &mut Isolation, set: Vec<Task>, checks: &[String]) -> Result<bool> {
        if set.len() == 1 {
            let reason = st.last_failure.why.clone();
            let t = set.into_iter().next().unwrap();
            procs::log_line(st.log, &format!("--- reject {}: {reason}", t.id));
            st.failures.insert(t.id.clone(), st.last_failure.clone());
            st.rejected.push((t, reason));
            return Ok(false);
        }
        let mid = set.len() / 2;
        let (left, right) = (set[..mid].to_vec(), set[mid..].to_vec());
        for half in [left, right] {
            let candidate = st.sorted(st.accepted.iter().cloned().chain(half.iter().cloned()).collect());
            match self.iso_test(st, &candidate, checks)? {
                None => return Ok(true),
                Some(true) => st.accepted = candidate,
                Some(false) => {
                    if self.bisect(st, half, checks)? {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    fn merge(&self, ws: &Path, t: &Task) -> std::result::Result<(), Conflict> {
        let branch = t.branch.as_deref().ok_or_else(|| anyhow!("task {} has no branch", t.id))?;
        let msg = format!("Merge ForgeTrain task {}: {}", t.id, t.title);
        gitops::merge_branch(ws, &self.merge_options(), branch, &msg)
    }

    /// Point `forgetrain/prev-<id>` at the task's branch, so a redo does not lose the work.
    fn keep_previous(&self, t: &Task) -> Result<(String, String)> {
        let branch = t.branch.as_deref().ok_or_else(|| anyhow!("task {} has no branch", t.id))?;
        let head = gitops::rev(&self.root, branch)?;
        let kept = self.keep_work(&t.id, &head)?;
        Ok((kept, head))
    }

    /// Point `forgetrain/prev-<id>` at `commit`.
    fn keep_work(&self, id: &str, commit: &str) -> Result<String> {
        let kept = format!("forgetrain/prev-{id}");
        let _g = self.git_lock.lock().unwrap();
        gitops::git(&self.root, &["update-ref", &format!("refs/heads/{kept}"), commit])?;
        Ok(kept)
    }

    /// Discard an accepted candidate (and every train stacked on it): its tasks go back to
    /// `completed` so a later train integrates them again.
    pub fn drop_train(&self, id: &str) -> Result<Vec<String>> {
        if self.train_running() {
            bail!("an integration train is running; try again when it finishes");
        }
        let target = self.store.train(id)?;
        if !is_pending(&target.status) {
            bail!(
                "train {} is '{}'; only passed (even with rejections) or landing trains can be dropped",
                target.id,
                target.status
            );
        }
        let note = format!("dropped (requested on train {})", target.id);
        self.drop_candidates(vec![target.id], &[], &note)
    }

    /// Drop these candidates and every train stacked on them. `lost` are tasks leaving a rebuilt
    /// candidate: work started on top of them is redone too. Nothing changes if that cannot be done.
    fn drop_candidates(&self, mut dropped: Vec<String>, lost: &[&Task], note: &str) -> Result<Vec<String>> {
        loop {
            let more: Vec<Train> = self
                .store
                .trains(500)?
                .into_iter()
                .filter(|t| is_pending(&t.status))
                .filter(|t| !dropped.contains(&t.id) && t.parent.as_ref().is_some_and(|p| dropped.contains(p)))
                .collect();
            if more.is_empty() {
                break;
            }
            dropped.extend(more.into_iter().map(|t| t.id));
        }
        // Tasks that were started on top of a dropped candidate carry its commits: redo them from scratch.
        let heads: Vec<String> =
            dropped.iter().filter_map(|id| self.store.train(id).ok().and_then(|t| t.head_commit)).collect();
        let base = self.base_commit(false)?;
        let lost_heads: Vec<&str> = lost.iter().filter_map(|t| t.head_commit.as_deref()).collect();
        // Whether `commit` includes work of a lost task that is not in the base.
        let carries_lost = |commit: &str| {
            lost_heads
                .iter()
                .any(|h| !gitops::is_ancestor(&self.root, h, &base) && gitops::is_ancestor(&self.root, h, commit))
        };
        // Candidates that stay: what they share with a dropped one is not tainted, nor are their tasks.
        let staying: Vec<Train> =
            self.store.trains(500)?.into_iter().filter(|t| is_pending(&t.status) && !dropped.contains(&t.id)).collect();
        let dropped_only = |commit: &str| {
            !gitops::is_ancestor(&self.root, commit, &base)
                && !staying
                    .iter()
                    .filter_map(|t| t.head_commit.as_deref())
                    .any(|h| gitops::is_ancestor(&self.root, commit, h))
        };
        let tainted = |t: &Task| {
            // Includes the lost tasks themselves, which the rebuild settles.
            if staying.iter().any(|s| s.accepted.contains(&t.id)) {
                return false;
            }
            t.start_commit.as_deref().is_some_and(carries_lost)
                || t.pending_work().is_some_and(carries_lost)
                || t.start_commit.as_deref().is_some_and(|s| {
                    dropped_only(s) && heads.iter().any(|h| gitops::is_ancestor(&self.root, s, h))
                })
                // Work waiting for a repair or fix has no start commit: look at what it shares with the candidates.
                || t.pending_work().is_some_and(|work| {
                    heads.iter().any(|h| {
                        gitops::git(&self.root, &["merge-base", work, h]).is_ok_and(|shared| dropped_only(&shared))
                    })
                })
        };
        let all = self.store.tasks(None)?;
        if let Some(t) = all.iter().find(|t| t.status == "running" && tainted(t)) {
            bail!("task {} is running on top of this candidate; wait for it to finish or cancel it first", t.id);
        }
        self.drop_fixes(&dropped)?;
        for tid in &dropped {
            let t = self.store.train(tid)?;
            for task in &t.accepted {
                if self.store.task(task)?.status == "integrable" {
                    self.store.transition(task, "completed", Some(&format!("train {tid} dropped")))?;
                }
            }
            self.store.set_train_status(tid, "dropped", note)?;
        }
        for t in all.iter().filter(|t| tainted(t)) {
            let reason = "started on top of a dropped candidate; redone from scratch";
            let current = self.store.task(&t.id)?;
            match current.status.as_str() {
                "completed" | "integrable" => {
                    if current.status == "integrable" {
                        self.store.transition(&t.id, "completed", Some(reason))?;
                    }
                    self.store.transition_requeuing(&t.id, "failed", Some(reason))?;
                    self.requeue(&t.id, true)?;
                }
                "failed" | "cancelled" | "ready" | "backlog" => {
                    self.discard_workspace(&current)?;
                    self.store.reset_branch(&t.id)?;
                }
                // "nothing to do" may have relied on the dropped work: check again
                "no_change" => {
                    self.discard_workspace(&current)?;
                    self.store.reset_branch(&t.id)?;
                    self.store.transition(&t.id, "ready", Some(reason))?;
                }
                _ => continue,
            }
            self.store.event(Some(&t.id), None, "reset", reason)?;
        }
        Ok(dropped)
    }

    /// Connector that opens pull/merge requests: `integration.delivery`, or the built-in github
    /// connector when the `create_pr = true` shorthand is used.
    fn delivery_connector(&self) -> Option<ConnectorConfig> {
        let name = self.cfg.integration.delivery.trim();
        if !name.is_empty() {
            return self.cfg.connectors.iter().find(|c| c.name == name).cloned();
        }
        (self.cfg.integration.create_pr || self.cfg.integration.land == "pr").then(|| ConnectorConfig {
            name: "github".into(),
            builtin: "github".into(),
            import: false,
            ..Default::default()
        })
    }

    fn publish(&self, branch: &str, tid: &str, tasks: &[Task], parent: Option<&Train>) -> Result<Option<String>> {
        let remote = &self.cfg.integration.remote;
        gitops::git(&self.root, &["push", "-u", remote, branch]).map_err(|e| {
            let url = gitops::git(&self.root, &["remote", "get-url", "--push", remote]).unwrap_or_default();
            crate::github::push_error(&url, e)
        })?;
        let Some(cfg) = self.delivery_connector() else { return Ok(None) };
        let title = if tasks.len() == 1 {
            format!("ForgeTrain: {}", tasks[0].title)
        } else {
            format!("ForgeTrain train {tid}: {} tasks", tasks.len())
        };
        let mut body = String::from("Integration candidate assembled and validated by ForgeTrain.\n\n");
        for t in tasks {
            let link = t.ext_url.as_deref().map(|u| format!(" ({u})")).unwrap_or_default();
            body.push_str(&format!("- `{}` {}{link}\n", t.id, t.title));
        }
        if let Some(p) = parent {
            body.push_str(&format!(
                "\nStacked on train `{}` (`{}`), which is not in the base yet. Merging this also merges that one.\n",
                p.id, p.branch
            ));
        }
        let request = json!({
            "branch": branch,
            "base": self.cfg.project.target_branch,
            "remote": remote,
            "title": title,
            "body": body,
            "train": { "id": tid, "parent": parent.map(|p| p.id.clone()) },
            "tasks": tasks.iter().map(task_json).collect::<Vec<_>>(),
            "dry_run": false,
        });
        let url = Connector::new(&cfg, &self.root).deliver(request)?;
        self.store.event(None, Some(tid), "pr_requested", url.as_deref().unwrap_or("no URL returned"))?;
        Ok(url)
    }

    // ---------------------------------------------------------------- tickets

    pub fn connector(&self, name: &str) -> Option<&ConnectorConfig> {
        self.cfg.connectors.iter().find(|c| c.name == name)
    }

    /// Import new tickets from every importing connector (or only `only`).
    /// Returns (connector, imported count or error) per connector.
    pub fn import_tickets(&self, only: Option<&str>) -> Result<Vec<(String, Result<usize>)>> {
        if let Some(n) = only
            && self.connector(n).is_none()
        {
            bail!("no connector named '{n}' in ForgeTrain.toml");
        }
        let mut results = vec![];
        for cfg in self.cfg.connectors.iter().filter(|c| c.import && only.is_none_or(|n| n == c.name)) {
            let r = (|| {
                let _guard = self.tickets.lock().unwrap();
                let mut tickets = Connector::new(cfg, &self.root).list()?;
                // Oldest first, so the queue follows the order tickets were filed in.
                if tickets.iter().all(|t| t.created_at.is_some()) {
                    tickets.sort_by_cached_key(|t| {
                        let c = t.created_at.as_deref().unwrap_or_default();
                        chrono::DateTime::parse_from_rfc3339(c).map(|d| d.timestamp_millis()).unwrap_or(i64::MAX)
                    });
                }
                let mut n = 0;
                // Epics wait in the backlog until their subtasks are linked, so none is run itself.
                let epics: HashSet<String> = tickets.iter().filter_map(|t| t.parent.clone()).collect();
                let mut new = HashSet::new();
                let mut links = vec![];
                for t in tickets {
                    let mut description = t.body.trim().to_string();
                    if let Some(u) = &t.url {
                        description.push_str(&format!("\n\nTicket: {u}"));
                    }
                    let ready = cfg.import_as == "ready" && !epics.contains(&t.id);
                    if let Some(p) = &t.parent {
                        links.push((t.id.clone(), p.clone()));
                    }
                    if let Some(task) = self.store.import_ticket(
                        &cfg.name,
                        &t.id,
                        t.url.as_deref(),
                        &t.title,
                        &description,
                        &t.labels,
                        ready,
                    )? {
                        if let Some(p) = cfg.priority_labels.iter().position(|l| t.labels.contains(l)) {
                            self.store.set_priority(&task.id, Some(p as i64))?;
                        }
                        n += 1;
                        new.insert(t.id);
                    }
                }
                self.link_tickets(&cfg.name, &links, &new)?;
                if cfg.import_as == "ready" {
                    for id in new.intersection(&epics) {
                        if let Some(t) = self.store.ticket_task(&cfg.name, id)?
                            && t.status == "backlog"
                            // Without subtasks (links refused) it stays for the user to review.
                            && t.derived_status.is_some()
                        {
                            self.store.transition(&t.id, "ready", None)?;
                        }
                    }
                }
                Ok(n)
            })();
            if let Err(e) = &r {
                let _ = self.store.event(None, None, "import_failed", &format!("{}: {e:#}", cfg.name));
            }
            self.last_import.lock().unwrap().insert(cfg.name.clone(), Instant::now());
            results.push((cfg.name.clone(), r));
        }
        Ok(results)
    }

    /// Apply the (child, parent) ticket relations of an import. Only relations involving a newly
    /// imported ticket are applied, so later manual changes are not undone.
    fn link_tickets(&self, source: &str, links: &[(String, String)], new: &HashSet<String>) -> Result<()> {
        for (child, parent) in links.iter().filter(|(c, p)| new.contains(c) || new.contains(p)) {
            let (Some(c), Some(p)) = (self.store.ticket_task(source, child)?, self.store.ticket_task(source, parent)?)
            else {
                continue;
            };
            if c.parent_id.is_none()
                && let Err(e) = self.store.set_parent(&c.id, Some(&p.id))
            {
                let why = format!("{source} #{child} under #{parent}: {e:#}");
                self.store.event(Some(&c.id), None, "link_failed", &why)?;
            }
        }
        Ok(())
    }

    /// Have the connector of an imported epic create a ticket for its new subtask `t`, if it is
    /// configured to (`create_subissues`). Returns whether a ticket was created.
    fn create_sub_ticket(&self, t: &Task) -> Result<bool> {
        let _guard = self.tickets.lock().unwrap();
        // Re-read under the lock.
        let t = &self.store.task(&t.id)?;
        if t.source.is_some() {
            return Ok(false);
        }
        let Some(epic) = t.parent_id.as_deref().map(|p| self.store.task(p)).transpose()? else { return Ok(false) };
        let (Some(source), Some(ext_id)) = (&epic.source, &epic.ext_id) else { return Ok(false) };
        let Some(cfg) = self
            .connector(source)
            .filter(|c| c.options.get("create_subissues").and_then(toml::Value::as_bool) == Some(true))
        else {
            return Ok(false);
        };
        let mut task = task_json(t);
        task["description"] = json!(t.description);
        let ticket = json!({ "id": ext_id, "url": epic.ext_url });
        let message = "ForgeTrain: create a ticket for this subtask.";
        let r = Connector::new(cfg, &self.root).update(&ticket, "split", message, task, false)?;
        let id = match &r["ticket"]["id"] {
            Value::String(s) if !s.is_empty() => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => bail!("connector '{source}' (split) answered without ticket.id"),
        };
        self.store.set_ticket(&t.id, source, &id, r["ticket"]["url"].as_str())?;
        Ok(true)
    }

    fn report_message(&self, item: &OutboxItem, t: &Task) -> String {
        let train = item.train_id.as_deref().and_then(|id| self.store.train(id).ok());
        if let Some(p) = &t.progress
            && let Some(m) = self.epic_message(&item.event, p, train.as_ref())
        {
            return m;
        }
        match item.event.as_str() {
            "started" => format!(
                "ForgeTrain started working on this (task `{}`, attempt {}, branch `forgetrain/task-{}`).",
                t.id, t.attempts, t.id
            ),
            "completed" => {
                "ForgeTrain: implemented and passed the task checks; waiting for an integration train.".into()
            }
            "integrable" => {
                let mut m = match &train {
                    Some(tr) => format!(
                        "ForgeTrain: validated (not landed) in candidate branch `{}` (train `{}`), which passed the train checks.",
                        tr.branch, tr.id
                    ),
                    None => {
                        "ForgeTrain: validated (not landed) in a candidate branch that passed the train checks.".into()
                    }
                };
                if let Some(url) = train.as_ref().and_then(|tr| tr.pr_url.clone()) {
                    m.push_str(&format!(" Review: {url}"));
                }
                m
            }
            "merged" => format!("ForgeTrain: the change landed in `{}`.", self.cfg.project.base_ref()),
            "failed" => format!(
                "ForgeTrain: attempt {} failed: {}",
                t.attempts,
                t.last_error.as_deref().unwrap_or("see the task log")
            ),
            "no_change" => format!(
                "ForgeTrain: no change needed: {}",
                t.last_error.as_deref().unwrap_or("the task is already done")
            ),
            "cancelled" => "ForgeTrain: the task was cancelled.".into(),
            other => format!("ForgeTrain: {other}"),
        }
    }

    /// Report for an epic's derived status; None for events that read like any task's.
    fn epic_message(&self, event: &str, p: &Progress, train: Option<&Train>) -> Option<String> {
        Some(match event {
            "started" => format!("ForgeTrain started working on the {} subtask(s) of this epic.", p.total),
            "integrable" => {
                let mut m = format!("ForgeTrain: all {} subtask(s) are validated or have nothing to do.", p.total);
                if let Some(tr) = train {
                    m.push_str(&format!(" Latest candidate branch: `{}` (train `{}`).", tr.branch, tr.id));
                    if let Some(url) = &tr.pr_url {
                        m.push_str(&format!(" Review: {url}"));
                    }
                }
                m
            }
            "merged" => format!(
                "ForgeTrain: all {} subtask(s) landed in `{}` or had nothing to do.",
                p.total,
                self.cfg.project.base_ref()
            ),
            "failed" => format!(
                "ForgeTrain: this epic is blocked: {} of {} subtask(s) done, {} failed or cancelled.",
                p.done, p.total, p.failed
            ),
            _ => return None,
        })
    }

    /// Deliver pending progress reports to ticket connectors. Returns (sent, failed).
    pub fn flush_reports(&self) -> Result<(usize, usize)> {
        if self.reporting.swap(true, Ordering::SeqCst) {
            return Ok((0, 0));
        }
        struct Reset<'a>(&'a AtomicBool);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::SeqCst);
            }
        }
        let _reset = Reset(&self.reporting);
        let (mut sent, mut failed) = (0, 0);
        for item in self.store.outbox_due(REPORT_ATTEMPTS)? {
            let Ok(t) = self.store.task(&item.task_id) else {
                self.store.outbox_done(item.id, Some("task no longer exists"))?;
                continue;
            };
            if item.event == "split" {
                match self.create_sub_ticket(&t) {
                    Ok(created) => {
                        let note = (!created).then_some("no ticket to create");
                        self.store.outbox_done(item.id, note)?;
                        sent += usize::from(created);
                    }
                    Err(e) => {
                        let msg = format!("{e:#}");
                        self.store.outbox_failed(item.id, &msg)?;
                        self.store.event(Some(&t.id), None, "report_failed", &format!("split: {msg}"))?;
                        failed += 1;
                    }
                }
                continue;
            }
            let (Some(source), Some(ext_id)) = (t.source.clone(), t.ext_id.clone()) else {
                self.store.outbox_done(item.id, Some("task has no ticket"))?;
                continue;
            };
            let Some(cfg) = self.connector(&source) else {
                self.store.outbox_done(item.id, Some("connector no longer configured"))?;
                continue;
            };
            if !cfg.report.iter().any(|e| e == &item.event) {
                self.store.outbox_done(item.id, Some("event not reported by this connector"))?;
                continue;
            }
            let message = self.report_message(&item, &t);
            let mut ticket = json!({ "id": ext_id, "url": t.ext_url });
            if let Some(p) = t.parent_id.as_deref().and_then(|p| self.store.task(p).ok())
                && p.source.as_ref() == Some(&source)
            {
                ticket["parent"] = json!(p.ext_id);
            }
            match Connector::new(cfg, &self.root).update(&ticket, &item.event, &message, task_json(&t), false) {
                Ok(_) => {
                    self.store.outbox_done(item.id, None)?;
                    sent += 1;
                }
                Err(e) => {
                    let msg = format!("{e:#}");
                    self.store.outbox_failed(item.id, &msg)?;
                    self.store.event(Some(&t.id), None, "report_failed", &format!("{}: {msg}", item.event))?;
                    failed += 1;
                }
            }
        }
        Ok((sent, failed))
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
            // Its pull request need not wait for the next regular look.
            if me.store.task(&id).is_ok_and(|t| t.status == "completed" && t.recovery.pull_fix.is_some()) {
                *me.last_sync.lock().unwrap() = None;
            }
        }))
    }

    /// One scheduler step: start ready tasks up to the parallel limit, retire landed work,
    /// then maybe start a train.
    pub fn tick(self: &Arc<Self>, auto_train: bool) -> Result<()> {
        if self.stopping() {
            return Ok(());
        }
        self.skip_blocked(None)?;
        let running = self.active.lock().unwrap().len();
        let mut free = self.cfg.project.max_parallel.saturating_sub(running);
        let mut only_fixes = false;
        if free > 0
            && let Some(why) = self.daily_budget_reached()?
        {
            free = 0;
            let mut last = self.last_pause_note.lock().unwrap();
            if last.is_none_or(|t| t.elapsed() >= Duration::from_secs(1800)) {
                *last = Some(Instant::now());
                eprintln!("[forgetrain] not starting new tasks: {why}");
                let _ = self.store.event(None, None, "budget_paused", &why);
            }
        }
        if free > 0
            && !self.store.runnable()?.is_empty()
            && let Some(pause) = self.unlanded_pause()?
        {
            // What gets a pull request merged is not to wait for pull requests to be merged.
            only_fixes = true;
            let mut last = self.last_unlanded_note.lock().unwrap();
            if last.is_none_or(|t| t.elapsed() >= Duration::from_secs(1800)) {
                *last = Some(Instant::now());
                eprintln!("[forgetrain] not starting new tasks: {}", pause.reason);
                let _ = self.store.event(None, None, "unlanded_paused", &pause.reason);
            }
        }
        if free > 0
            && !self.store.runnable()?.is_empty()
            && let Some(why) = self.accounts_exhausted(false)
        {
            free = 0;
            let mut last = self.last_pause_note.lock().unwrap();
            if last.is_none_or(|t| t.elapsed() >= Duration::from_secs(1800)) {
                *last = Some(Instant::now());
                eprintln!("[forgetrain] not starting new tasks: {why}");
                let _ = self.store.event(None, None, "accounts_exhausted", &why);
            }
        }
        if free > 0 {
            for id in self.pick_tasks(free, only_fixes)? {
                self.spawn_task(id);
            }
        }
        // Ticket connectors run in the background so a slow tracker never delays scheduling.
        let poll_due: Vec<String> = {
            let last = self.last_import.lock().unwrap();
            self.cfg
                .connectors
                .iter()
                .filter(|c| c.import)
                .filter(|c| {
                    last.get(&c.name).is_none_or(|t| t.elapsed() >= Duration::from_secs(c.poll_minutes.max(1) * 60))
                })
                .map(|c| c.name.clone())
                .collect()
        };
        if !poll_due.is_empty() && !self.importing.swap(true, Ordering::SeqCst) {
            let me = Arc::clone(self);
            std::thread::spawn(move || {
                for name in poll_due {
                    match me.import_tickets(Some(&name)) {
                        Ok(r) => {
                            for (n, res) in r {
                                if let Err(e) = res {
                                    eprintln!("[forgetrain] import from {n}: {e:#}");
                                }
                            }
                        }
                        Err(e) => eprintln!("[forgetrain] import: {e:#}"),
                    }
                }
                me.importing.store(false, Ordering::SeqCst);
            });
        }
        if !self.cfg.connectors.is_empty() && !self.reporting.load(Ordering::SeqCst) {
            let me = Arc::clone(self);
            std::thread::spawn(move || {
                if let Err(e) = me.flush_reports() {
                    eprintln!("[forgetrain] reports: {e:#}");
                }
            });
        }
        if !self.train_running() {
            if let Err(e) = self.guard_delicate() {
                eprintln!("[forgetrain] delicate changes: {e:#}");
            }
            let due = self.last_sync.lock().unwrap().is_none_or(|t| t.elapsed() >= SYNC_INTERVAL);
            if due && self.cfg.integration.lands() {
                // Landing talks to the remote and may re-run checks: never on the scheduler thread.
                *self.last_sync.lock().unwrap() = Some(Instant::now());
                let me = Arc::clone(self);
                std::thread::spawn(move || {
                    if let Err(e) = me.land() {
                        eprintln!("[forgetrain] landing: {e:#}");
                    }
                });
                // A train starting now would find the slot taken; the next tick looks again.
                return Ok(());
            }
            if due && let Err(e) = self.sync_landed(false) {
                eprintln!("[forgetrain] sync: {e:#}");
            }
        }
        if auto_train && !self.train_running() && self.store.count("completed")? > 0 {
            // Deferred tasks that cannot be integrated yet do not start trains.
            let completed = self.train_queue(&self.integration_tip()?.0)?.len();
            // Waiting for more would only keep dependent and overlapping tasks waiting longer.
            if completed > 0 {
                let me = Arc::clone(self);
                std::thread::spawn(move || {
                    if let Err(e) = me.train(None, false) {
                        eprintln!("[forgetrain] train: {e:#}");
                    }
                });
            }
        }
        Ok(())
    }

    /// Up to `free` runnable tasks to start now, in queue order. A task whose dependencies' work is
    /// not in the code it would start from is held. With `scheduler.avoid_overlap`, so is a task
    /// expected to touch the same files as a running or unlanded one, until that one fails or lands,
    /// or for `scheduler.overlap_max_wait_minutes`. Conflict repairs, fixes of pull requests
    /// and tasks with a message to read never wait for overlaps; with `only_fixes`, only the latter are picked.
    fn pick_tasks(&self, free: usize, only_fixes: bool) -> Result<Vec<String>> {
        let active = self.active_tasks();
        let mut ready: Vec<Task> = self.store.runnable()?.into_iter().filter(|t| !active.contains(&t.id)).collect();
        ready.retain(|t| !only_fixes || t.recovery.pull_fix.is_some());
        if ready.is_empty() {
            return Ok(vec![]);
        }
        let tasks = self.store.tasks(None)?;
        // Without the tip (it cannot be read now), the check before the run still applies.
        let tip = match ready.iter().any(|t| !t.depends_on.is_empty()) {
            true => self.integration_tip().map_err(|e| eprintln!("[forgetrain] integration tip: {e:#}")).ok(),
            false => None,
        };
        let mut blockers = vec![];
        if self.cfg.scheduler.avoid_overlap {
            // A failing check must not stop the queue.
            blockers = self.blockers(&tasks, &active).unwrap_or_else(|e| {
                eprintln!("[forgetrain] not checking for overlapping tasks: {e:#}");
                vec![]
            });
        }
        let mut picked = vec![];
        let mut quota = None;
        let mut fixing: HashSet<String> = tasks
            .iter()
            .filter(|t| matches!(t.status.as_str(), "running" | "completed") || active.contains(&t.id))
            .filter_map(|t| t.recovery.pull_fix.clone())
            .collect();
        for t in ready {
            // One after another, each on top of what the one before changed.
            if let Some(train) = &t.recovery.pull_fix
                && fixing.contains(train)
                && self.fixed_train(&t).is_some()
            {
                self.hold(&t, "another fix of the same pull request goes first", false)?;
                continue;
            }
            // A hard task waits for quota rather than running on a weaker model.
            if t.repair.is_none()
                && t.recovery.fix.is_none()
                && t.recovery.port.is_none()
                && t.recovery.session.is_none()
                && self.auto_applies(&t, None)
                && let Some(why) = self.choice_with(&t, quota.get_or_insert_with(|| self.quota(false))).wait
            {
                self.hold(&t, &why, false)?;
                continue;
            }
            if let Some(tip) = tip.as_ref().filter(|_| !t.depends_on.is_empty()) {
                let mut commits = vec![tip.0.as_str()];
                commits.extend(t.pending_work().into_iter().chain(t.branch.as_deref()));
                let missing = self.unavailable_dependencies(&t, &tasks, &commits);
                if !missing.is_empty() {
                    self.hold(&t, &needs_work_of(&missing), false)?;
                    continue;
                }
            }
            let files = predicted_files(&t, &tasks);
            // A conflict repair finishes work already paid for: holding it back only lets it fall
            // further behind.
            let repairs = t.repair.is_some()
                || t.recovery.pull_fix.is_some()
                || t.recovery.fix.as_ref().is_some_and(|f| f.conflict);
            // So does a task back only for a message of the user, who waits for it.
            let goes_on = repairs || t.recovery.unread().next().is_some();
            let found = blockers.iter().filter(|_| !goes_on).find_map(|(id, other)| {
                overlap::first_overlap(&files, other).map(|file| (id.clone(), file.to_string()))
            });
            if let Some((other, file)) = &found
                && !self.waited_too_long(&t)
            {
                self.hold(&t, &format!("overlaps {other} on {file}"), true)?;
                continue;
            }
            if picked.len() < free {
                fixing.extend(t.recovery.pull_fix.clone());
                if self.cfg.scheduler.avoid_overlap {
                    blockers.push((t.id.clone(), files));
                }
                picked.push(t.id);
            } else if t.waiting.is_some() {
                self.store.set_waiting(&t.id, None, false)?;
            }
        }
        Ok(picked)
    }

    /// Show why a ready task is held back, and record it in its history when the reason changes.
    fn hold(&self, t: &Task, why: &str, timed: bool) -> Result<()> {
        if t.waiting.as_deref() == Some(why) {
            return Ok(());
        }
        self.store.set_waiting(&t.id, Some(why), timed)?;
        self.store.event(Some(&t.id), None, "waiting", why)
    }

    /// Whether `t` was held for overlaps as long as `scheduler.overlap_max_wait_minutes` allows.
    fn waited_too_long(&self, t: &Task) -> bool {
        let max = self.cfg.scheduler.overlap_max_wait_minutes;
        let since = t.waiting_since.as_deref().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok());
        max > 0
            && since.is_some_and(|s| (chrono::Utc::now() - s.with_timezone(&chrono::Utc)).num_minutes() >= max as i64)
    }

    /// The tasks a new one should not overlap with, each with its files: those running (predicted)
    /// and those finished whose changes a new task would not start from. Files merged with
    /// `merge=union` never conflict, so they are left out.
    fn blockers(&self, tasks: &[Task], active: &[String]) -> Result<Vec<(String, Vec<FileRef>)>> {
        let mut tip = None;
        let mut blockers = vec![];
        for t in tasks {
            let files = match t.status.as_str() {
                "running" => predicted_files(t, tasks),
                // Spawned, but not claimed yet.
                "ready" if active.contains(&t.id) && !self.store.is_splitting(&t.id) => predicted_files(t, tasks),
                "completed" => t.files.iter().map(|f| FileRef::changed(f)).collect(),
                // In a candidate: no obstacle if new work starts on top of it.
                "integrable" if !t.files.is_empty() => {
                    if tip.is_none() {
                        tip = Some(self.integration_tip()?.0);
                    }
                    let (Some(head), Some(tip)) = (&t.head_commit, &tip) else { continue };
                    if gitops::is_ancestor(&self.root, head, tip) {
                        continue;
                    }
                    t.files.iter().map(|f| FileRef::changed(f)).collect()
                }
                _ => continue,
            };
            blockers.push((t.id.clone(), files));
        }
        let mut paths: Vec<&str> = blockers.iter().flat_map(|(_, f)| f.iter().map(|f| f.path.as_str())).collect();
        paths.sort_unstable();
        paths.dedup();
        if !paths.is_empty() {
            self.write_union_attributes()?;
            let options = self.merge_options();
            // In chunks, to stay within the length limit of a command line.
            let mut union = HashSet::new();
            for chunk in paths.chunks(100) {
                union.extend(gitops::union_merged(&self.root, &options, chunk)?);
            }
            for (_, files) in &mut blockers {
                files.retain(|f| !union.contains(&f.path));
            }
        }
        Ok(blockers)
    }

    /// CLI one-shot: run up to `limit` of the tasks that are ready now, with the configured
    /// parallelism. A task waiting for dependencies runs if they get satisfied during the batch.
    pub fn run_batch(self: &Arc<Self>, limit: usize) -> Result<Vec<(String, String)>> {
        self.skip_blocked(None)?;
        // Work merged by hand since the last look no longer waits to land.
        if self.unlanded_pause()?.is_some() {
            self.sync_landed(false)?;
        }
        let pending: Vec<String> = self.store.tasks(Some("ready"))?.into_iter().map(|t| t.id).collect();
        let workers = self.cfg.project.max_parallel.min(limit).min(pending.len());
        let queue = Arc::new(Mutex::new(BatchQueue { pending, started: vec![], running: 0 }));
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let me = Arc::clone(self);
                let q = Arc::clone(&queue);
                std::thread::spawn(move || {
                    loop {
                        if me.stopping() {
                            break;
                        }
                        if let Ok(Some(why)) = me.daily_budget_reached() {
                            println!("[forgetrain] not starting more tasks: {why}");
                            break;
                        }
                        if let Ok(Some(pause)) = me.unlanded_pause() {
                            println!("[forgetrain] not starting more tasks: {}", pause.reason);
                            break;
                        }
                        let id = {
                            let mut q = q.lock().unwrap();
                            if q.started.len() >= limit {
                                break;
                            }
                            let runnable = match me.store.runnable() {
                                Ok(r) => r,
                                Err(e) => {
                                    eprintln!("[forgetrain] queue: {e:#}");
                                    break;
                                }
                            };
                            match runnable.into_iter().find(|t| q.pending.contains(&t.id)) {
                                Some(t) => {
                                    q.pending.retain(|id| id != &t.id);
                                    q.started.push(t.id.clone());
                                    q.running += 1;
                                    Some(t.id)
                                }
                                None if q.running == 0 => break,
                                None => None,
                            }
                        };
                        // A running task may still unblock others (by finding nothing to change).
                        let Some(id) = id else {
                            std::thread::sleep(Duration::from_millis(100));
                            continue;
                        };
                        let _running = BatchSlot(&q);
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
        let started = queue.lock().unwrap().started.clone();
        started.iter().map(|id| Ok((id.clone(), self.store.task(id)?.status))).collect()
    }

    /// Why no agent account can take a task now, when accounts are configured and all are used up.
    /// With `cached`, from the usage already known, without waiting for a provider.
    pub fn accounts_exhausted(&self, cached: bool) -> Option<String> {
        let provider = &self.cfg.agent.provider;
        if !accounts::ACCOUNT_PROVIDERS.contains(&provider.as_str()) {
            return None;
        }
        let pick = accounts::Accounts::open_default()
            .and_then(|a| if cached { a.pick_cached(provider) } else { a.pick(provider) });
        match pick {
            Ok(accounts::Pick::Exhausted(why)) => Some(why),
            _ => None,
        }
    }

    pub fn wait_idle(&self, max: Duration) {
        let start = std::time::Instant::now();
        while start.elapsed() < max
            && (!self.active.lock().unwrap().is_empty() || self.train_running() || self.chats.busy())
        {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Why a task waits for the work of its dependencies `ids`.
fn needs_work_of(ids: &[String]) -> String {
    format!("needs the work of {}, which is not in the code it would start from", ids.join(", "))
}

/// `prompt` for a session that knows the task, with the messages it has not been told.
fn with_messages(prompt: &str, task: &Task) -> String {
    let unread: Vec<&str> = task.recovery.unread().map(|m| m.text.as_str()).collect();
    match (unread.is_empty(), prompt.is_empty()) {
        (true, _) => prompt.to_string(),
        (_, true) => agent::message_prompt(&unread),
        _ => format!("{prompt}\n{}", agent::message_prompt(&unread)),
    }
}

/// Files `task` is expected to change: those its text names, those its earlier runs changed, and
/// those changed by the other subtasks of its epic.
/// What an agent session was told the task is: it is not resumed once that was edited.
fn task_text(task: &Task) -> String {
    format!("{}\n{}", task.title, task.description)
}

fn predicted_files(task: &Task, tasks: &[Task]) -> Vec<FileRef> {
    let siblings =
        tasks.iter().filter(|s| s.id != task.id && task.parent_id.is_some() && s.parent_id == task.parent_id);
    let changed = task.touched_files.iter().chain(siblings.flat_map(|s| &s.files));
    let mentioned = overlap::mentioned_paths(&format!("{}\n{}", task.title, task.description));
    changed.map(|f| FileRef::changed(f)).chain(mentioned.iter().map(|f| FileRef::mentioned(f))).collect()
}

/// Task as sent to connectors.
pub fn task_json(t: &Task) -> Value {
    json!({
        "id": t.id,
        "title": t.title,
        "status": t.effective_status(),
        "parent_id": t.parent_id,
        "branch": t.branch,
        "attempts": t.attempts,
        "last_error": t.last_error,
        "train": t.train_id,
        "ticket": t.source.as_ref().map(|s| json!({ "connector": s, "id": t.ext_id, "url": t.ext_url })),
    })
}

/// Log contents written after byte `offset` (lossy UTF-8).
fn log_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn read_from(path: &Path, offset: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = File::open(path) else { return String::new() };
    let _ = f.seek(SeekFrom::Start(offset));
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// Dollar amount with enough precision for small values.
pub fn usd(v: f64) -> String {
    if v != 0.0 && v.abs() < 0.01 { format!("${v:.4}") } else { format!("${v:.2}") }
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(10)]
}

/// Last meaningful line the agent printed, to surface the reason for a failure.
/// First 600 characters of an agent's final message, on one line.
fn excerpt(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(600) {
        Some((i, _)) => format!("{}…", &flat[..i]),
        None => flat,
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_repairs_do_not_wait_for_overlapping_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        gitops::git(root, &["init", "-q", "-b", "main"]).unwrap();
        gitops::git(root, &["config", "user.name", "t"]).unwrap();
        gitops::git(root, &["config", "user.email", "t@example.com"]).unwrap();
        gitops::git(root, &["commit", "-q", "--allow-empty", "-m", "init"]).unwrap();
        let engine = Engine::with_config(root, Config::default()).unwrap();
        let add = |title: &str| engine.store.add_task(title, "", true).unwrap().id;
        let done = add("done");
        assert!(engine.store.claim(&done).unwrap());
        engine.store.set_files(&done, &["shared.txt".to_string()]).unwrap();
        engine.store.transition(&done, "completed", None).unwrap();

        let repair = add("repair `shared.txt`");
        let other = add("unrelated");
        assert_eq!(engine.pick_tasks(1, false).unwrap(), [other], "a full attempt waits");
        engine.store.set_repair(&repair, Some("HEAD")).unwrap();
        assert_eq!(engine.pick_tasks(1, false).unwrap(), [repair]);
    }

    #[test]
    fn fixes_of_a_pull_request_go_one_after_another_and_are_not_paused_with_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        gitops::git(root, &["init", "-q", "-b", "main"]).unwrap();
        gitops::git(root, &["config", "user.name", "t"]).unwrap();
        gitops::git(root, &["config", "user.email", "t@example.com"]).unwrap();
        gitops::git(root, &["commit", "-q", "--allow-empty", "-m", "init"]).unwrap();
        let mut cfg = Config::default();
        cfg.integration.land = "pr".into();
        let engine = Engine::with_config(root, cfg).unwrap();
        engine.store.create_train("aaaa", "forgetrain/train-aaaa", "HEAD", None).unwrap();
        engine.store.set_train_status("aaaa", "landing", "").unwrap();
        let add = |title: &str| engine.store.add_task(title, "", true).unwrap().id;
        let _other = add("unrelated");
        let fixes = [add("one"), add("two")];
        for id in &fixes {
            engine.store.update_recovery(id, |r| r.pull_fix = Some("aaaa".into())).unwrap();
        }
        assert_eq!(engine.pick_tasks(3, true).unwrap(), [fixes[0].clone()]);
        assert_eq!(engine.store.task(&fixes[1]).unwrap().status, "ready");
        // Done, but not in the pull request yet.
        assert!(engine.store.claim(&fixes[0]).unwrap());
        engine.store.transition(&fixes[0], "completed", None).unwrap();
        assert!(engine.pick_tasks(3, true).unwrap().is_empty());
        assert!(engine.train_queue("HEAD").unwrap().is_empty(), "it needs no train of its own");
        engine.store.transition(&fixes[0], "integrable", None).unwrap();
        assert_eq!(engine.pick_tasks(3, true).unwrap(), [fixes[1].clone()]);
    }

    #[test]
    fn a_task_back_for_a_message_does_not_wait_for_overlapping_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        gitops::git(root, &["init", "-q", "-b", "main"]).unwrap();
        gitops::git(root, &["config", "user.name", "t"]).unwrap();
        gitops::git(root, &["config", "user.email", "t@example.com"]).unwrap();
        gitops::git(root, &["commit", "-q", "--allow-empty", "-m", "init"]).unwrap();
        let engine = Engine::with_config(root, Config::default()).unwrap();
        let add = |title: &str| engine.store.add_task(title, "", true).unwrap().id;
        let done = add("done");
        assert!(engine.store.claim(&done).unwrap());
        engine.store.set_files(&done, &["shared.txt".to_string()]).unwrap();
        engine.store.transition(&done, "completed", None).unwrap();

        let told = add("change `shared.txt`");
        assert!(engine.pick_tasks(1, false).unwrap().is_empty());
        assert!(engine.store.claim(&told).unwrap());
        engine.store.tell_agent(&told, "x").unwrap();
        engine.store.put_off(&told, MESSAGED).unwrap();
        assert_eq!(engine.pick_tasks(1, false).unwrap(), [told]);
    }

    #[test]
    fn overlapping_tasks_are_held_until_the_blocker_is_gone_or_the_wait_is_over() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        gitops::git(root, &["init", "-q", "-b", "main"]).unwrap();
        gitops::git(root, &["config", "user.name", "t"]).unwrap();
        gitops::git(root, &["config", "user.email", "t@example.com"]).unwrap();
        gitops::git(root, &["commit", "-q", "--allow-empty", "-m", "init"]).unwrap();
        let engine = Engine::with_config(root, Config::default()).unwrap();
        let add = |title: &str| engine.store.add_task(title, "", true).unwrap().id;
        let blocker = add("change `shared.txt`");
        let held = add("document `shared.txt`");
        // Picked in the same step, the first one already holds the second, even with slots to spare.
        assert_eq!(engine.pick_tasks(3, false).unwrap(), std::slice::from_ref(&blocker));
        assert!(engine.store.claim(&blocker).unwrap());
        assert!(engine.pick_tasks(3, false).unwrap().is_empty(), "held while the blocker runs");
        let why = format!("overlaps {blocker} on shared.txt");
        assert_eq!(engine.store.task(&held).unwrap().waiting.as_deref(), Some(why.as_str()));
        engine.store.set_files(&blocker, &["shared.txt".to_string()]).unwrap();
        engine.store.transition(&blocker, "completed", None).unwrap();
        assert!(engine.pick_tasks(3, false).unwrap().is_empty(), "held while it has not landed");

        // The default maximum wait is two hours.
        let waited = |minutes: i64| {
            let since = (chrono::Utc::now() - chrono::Duration::minutes(minutes)).to_rfc3339();
            let c = engine.store.conn().unwrap();
            c.execute("UPDATE tasks SET waiting_since=?2 WHERE id=?1", [held.as_str(), since.as_str()]).unwrap();
        };
        waited(119);
        assert!(engine.pick_tasks(3, false).unwrap().is_empty());
        waited(121);
        assert_eq!(engine.pick_tasks(3, false).unwrap(), std::slice::from_ref(&held));

        waited(0);
        assert!(engine.pick_tasks(3, false).unwrap().is_empty());
        engine.store.transition(&blocker, "failed", Some("rejected")).unwrap();
        assert_eq!(
            engine.pick_tasks(3, false).unwrap(),
            std::slice::from_ref(&held),
            "released when the blocker fails"
        );
        assert!(engine.store.claim(&held).unwrap());
        assert!(engine.store.task(&held).unwrap().waiting.is_none());
    }
}
