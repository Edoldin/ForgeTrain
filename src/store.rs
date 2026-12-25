use crate::automodel::Tier;
use crate::epics::{self, Graph, Progress};
use crate::pull::Pull;
use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const STATUSES: &[&str] =
    &["backlog", "ready", "running", "completed", "integrable", "merged", "no_change", "failed", "cancelled"];

/// How a task status reads to people. The API, the database and connectors keep the values themselves.
pub fn status_label(status: &str) -> &str {
    match status {
        "completed" => "checked",
        "integrable" => "validated (not landed)",
        "merged" => "landed",
        "no_change" => "nothing to do",
        other => other,
    }
}

/// The details of a "state" event ("completed -> integrable: why") with the statuses as people read them.
pub fn state_label(details: &str) -> String {
    let Some((from, rest)) = details.split_once(" -> ") else { return details.to_string() };
    let (to, why) = rest.split_at(rest.find(':').unwrap_or(rest.len()));
    format!("{} -> {}{why}", status_label(from), status_label(to))
}

/// Statuses in which a task's title and description can be edited.
pub const EDITABLE: &[&str] = &["backlog", "ready", "running", "failed", "cancelled"];

/// The answer of an approval that was given.
pub const APPROVED: &str = "approved";
/// Longest answer to an agent's question, in characters.
const ANSWER_MAX: usize = 10_000;
/// The `step` of a [`Question`] that only holds what the user asked to change in the work.
pub const COMMENTS: &str = "your comments";

/// Refusal of [`Store::tell_agent`] once the run of a task is ending.
const HUNG_UP: &str = "its agent has just finished; see how the task ends first";

/// Shown after editing the title or description of a running task.
pub const RUNNING_EDIT_NOTE: &str = "The task is running: the change applies to its next attempt.";

pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_string()
}

/// A subtask to create with [`Store::create_subtasks`].
#[derive(Debug, Clone)]
pub struct NewSubtask {
    pub title: String,
    pub description: String,
    pub priority: Option<i64>,
    /// Positions, in the same list, of the subtasks this one depends on.
    pub depends_on: Vec<usize>,
    /// See [`Task::execution`] and [`Task::execution_reason`].
    pub execution: Option<&'static str>,
    pub execution_reason: Option<String>,
    /// Complexity estimated by the triage, and why (see [`Task::complexity`]).
    pub complexity: Option<(Tier, String)>,
}

/// The model `agent.model = "auto"` chose for an agent run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoRun {
    /// The agent run (`attempts`) it was chosen for.
    pub run: i64,
    pub complexity: Tier,
    pub tier: Tier,
    /// Empty: the CLI's default model.
    pub model: String,
    pub label: String,
}

/// How the attempts of one complexity went on one model.
#[derive(Debug, Clone, Serialize)]
pub struct ModelStats {
    pub complexity: String,
    pub model: String,
    pub runs: i64,
    pub successes: i64,
    /// Average cost of an attempt (USD).
    pub avg_cost: f64,
}

/// What reviews of a task's failures did and left to do.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Recovery {
    /// A "save to repository" of a chat artifact: the file ForgeTrain writes itself instead of
    /// running an agent.
    pub save: Option<String>,
    /// Agent run (`attempts`) whose rejected work was re-integrated automatically.
    pub reintegrated_run: Option<i64>,
    /// Reviews since the user last retried the task.
    pub reviews: u32,
    /// A review already had the checks run again.
    pub flaky_used: bool,
    /// Runs of the task that were targeted fixes (they are counted in `attempts` too).
    pub fix_runs: i64,
    /// Set while the task's next run is a targeted fix instead of a full attempt.
    pub fix: Option<FixStep>,
    /// Part of the task's cost spent on reviews, on targeted fixes and on judging its work (USD).
    pub review_cost_usd: f64,
    pub fix_cost_usd: f64,
    pub judge_cost_usd: f64,
    /// What is known about its latest finished work.
    pub judgement: Option<crate::judge::Judgement>,
    /// Fixes the judge asked for since the user last retried the task.
    pub judge_fixes: u32,
    /// The latest run was put off (deferred or interrupted): `last_error` only says why.
    pub put_off: bool,
    /// While `put_off`: how the last run that counted ended, if one did.
    pub failure_before: Option<String>,
    /// Last lines of the check the latest run failed on, for the next one.
    pub output: String,
    /// That check passes on the task's work alone: only the combination with other work fails it.
    pub combined: bool,
    /// The next conflict repair is the second one, with a stronger model.
    pub second_repair: bool,
    /// Commit holding work that could not be repaired or rebased: the next full attempts port it.
    pub port: Option<String>,
    /// Agent session stopped by a timeout or the budget: the next full attempt continues it.
    pub session: Option<Session>,
    /// The check a train failed on although the task passed it alone, before the task was
    /// re-integrated automatically (for the run in `reintegrated_run`).
    pub alone_check: Option<String>,
    /// An integration repair was queued since the user last retried the task.
    pub combined_used: bool,
    /// The latest attempt failed on the quality of its work: the next full one goes a tier up.
    pub quality_failed: bool,
    /// Tiers up from the task's complexity (`agent.model = "auto"`).
    pub escalation: u32,
    /// Tier the latest review recommended for the next attempt.
    pub recommended: Option<Tier>,
    /// The latest model chosen automatically.
    pub auto: Option<AutoRun>,
    /// What its agents asked the user, oldest first. Only the last one can be unanswered: the task
    /// then waits for the answer.
    pub questions: Vec<Question>,
    /// What the user told its agent while it worked, oldest first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<Message>,
    /// The current run ends and takes no more messages.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hung_up: bool,
    /// A better text for the task, until the user accepts or discards it.
    pub proposal: Option<crate::refine::Proposal>,
    /// Why the latest try to improve its text gave none.
    pub refine_error: Option<String>,
    /// `agent.sandbox` applied to it as imported: it does until its work landed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub sandboxed: bool,
    /// The train whose pull request this task fixes: it starts from its branch, and its work goes there
    /// instead of into a new train.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pull_fix: Option<String>,
    /// How far it is in its process.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flow: Option<crate::flow::FlowState>,
    /// What is delicate in its finished work.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk: Option<crate::risk::Risk>,
}

impl Recovery {
    /// The question the task is waiting for the user to answer.
    pub fn open_question(&self) -> Option<&Question> {
        self.questions.last().filter(|q| q.answer.is_empty())
    }

    /// The messages of the user that no agent has read yet.
    pub fn unread(&self) -> impl Iterator<Item = &Message> {
        self.messages.iter().filter(|m| m.delivered.is_none())
    }

    pub fn unread_ids(&self) -> Vec<String> {
        self.unread().map(|m| m.id.clone()).collect()
    }
}

/// What the user told the agent of a running task.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Message {
    /// A UUID, which Claude repeats when it has read the message.
    pub id: String,
    pub text: String,
    pub sent: String,
    /// When an agent got it.
    pub delivered: Option<String>,
}

/// A question of an agent to the user, see [`crate::agent::QUESTION_MARKER`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Question {
    pub question: String,
    /// Empty until the user answers.
    pub answer: String,
    /// The approval step asking, if it is not an agent: see [`Store::decide`].
    #[serde(skip_serializing_if = "String::is_empty")]
    pub step: String,
    /// Fingerprint of the delicate changes it names, which approving it approves (see [`crate::risk`]).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub print: String,
}

/// A session of an agent CLI that a later run can resume.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Session {
    pub id: String,
    pub provider: String,
    /// Id of the agent account holding it (None: the CLI's current login).
    pub account: Option<String>,
    pub model: Option<String>,
    /// Cost the CLI reported for the whole session so far (USD): a resumed run reports it again.
    pub reported_usd: f64,
    /// Why it was stopped (empty if it ended by itself).
    pub stopped: String,
    /// The task's title and description it was given.
    pub text: String,
}

/// A targeted fix a review asked for.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FixStep {
    /// Commit holding the work to fix.
    pub work: String,
    /// What the reviewer said to change.
    pub instruction: String,
    /// What failed, with the last lines of its output.
    pub failure: String,
    /// The work has a merge conflict, so a failed fix may still be followed by a redo.
    pub conflict: bool,
    /// Set for an integration repair: the train check that fails when the work is combined with
    /// other work, which validates the repair.
    pub check: Option<String>,
    /// The user asked for it, after reading what the work changes.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub by_user: bool,
}

/// A task of [`Store::create_tree`]: its parent and dependencies are other tasks of the same call
/// (by position) or existing ones (by id).
pub struct NewTreeTask<'a> {
    pub title: &'a str,
    pub description: &'a str,
    pub parent_index: Option<usize>,
    pub parent_id: Option<&'a str>,
    pub depends_on_index: Vec<usize>,
    pub depends_on_id: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Task {
    pub id: String,
    pub title: String,
    pub description: String,
    pub status: String,
    pub branch: Option<String>,
    pub workspace: Option<String>,
    pub head_commit: Option<String>,
    pub train_id: Option<String>,
    pub attempts: i64,
    pub last_error: Option<String>,
    pub cancel_requested: bool,
    pub created_at: String,
    pub updated_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    /// Commit the task branch was created from (the base or an unlanded candidate).
    pub start_commit: Option<String>,
    /// Connector the task was imported from, with the ticket id and URL there.
    pub source: Option<String>,
    pub ext_id: Option<String>,
    pub ext_url: Option<String>,
    /// Model for this task (overrides routes and agent.model).
    pub model: Option<String>,
    /// Spending limit over all attempts (USD; overrides routes and agent.max_budget_usd).
    pub max_budget_usd: Option<f64>,
    /// The process it uses, "standard" for none. Unset: by its labels, see [`crate::flow::of`].
    pub process: Option<String>,
    pub labels: Vec<String>,
    /// Agent cost reported so far, summed over attempts (USD).
    pub cost_usd: f64,
    /// Agent account used by the latest attempt (see `forgetrain account`).
    pub account: Option<String>,
    /// Scheduling priority: lower runs first; tasks without one run after prioritized ones.
    pub priority: Option<i64>,
    /// Epic this task is a subtask of.
    pub parent_id: Option<String>,
    /// Tasks that must be integrable, merged or no_change before this one starts.
    pub depends_on: Vec<String>,
    /// Set while the task's next run only repairs a merge conflict: the commit holding its work.
    pub repair: Option<String>,
    /// Runs of the task that were conflict repairs (they are counted in `attempts` too).
    pub repairs: i64,
    pub recovery: Recovery,
    /// Why the scheduler is holding this ready task back.
    pub waiting: Option<String>,
    /// Since when the scheduler has been holding it for overlapping another task.
    #[serde(skip)]
    pub waiting_since: Option<String>,
    /// Files its branch changed, as of the latest run that changed any.
    pub files: Vec<String>,
    /// Files changed by any of its runs, to predict what the next one touches.
    #[serde(skip)]
    pub touched_files: Vec<String>,
    /// Where it must run: local | cloud, or None to follow `agent.default_execution`.
    pub execution: Option<String>,
    /// Who decided `execution` (or that it can stay automatic) and why.
    pub execution_reason: Option<String>,
    /// Where its latest attempt ran, and why.
    pub ran_on: Option<String>,
    pub ran_reason: Option<String>,
    /// How complex it is (simple | standard | hard), which `agent.model = "auto"` chooses the model
    /// from; None until estimated.
    pub complexity: Option<String>,
    /// Who estimated `complexity` and why.
    pub complexity_reason: Option<String>,
    /// Tasks with subtasks only: status computed from them (see [`crate::epics::derived_status`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub derived_status: Option<String>,
    /// Tasks with subtasks only: counts over them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<Progress>,
}

impl Task {
    /// Runs that were a full attempt at the task: neither conflict repairs nor targeted fixes.
    pub fn full_runs(&self) -> i64 {
        self.attempts - self.repairs - self.recovery.fix_runs
    }

    /// How the last run that counted ended: what the next attempt is told. Why a run was deferred
    /// or interrupted is not part of it.
    pub fn previous_failure(&self) -> Option<&str> {
        match self.recovery.put_off {
            true => self.recovery.failure_before.as_deref(),
            false => self.last_error.as_deref(),
        }
    }

    /// Commit holding work that the next run builds on (a conflict repair or a targeted fix).
    pub fn pending_work(&self) -> Option<&str> {
        self.repair.as_deref().or_else(|| self.recovery.fix.as_ref().map(|f| f.work.as_str()))
    }

    /// The derived status of an epic, the stored one for other tasks.
    pub fn effective_status(&self) -> &str {
        self.derived_status.as_deref().unwrap_or(&self.status)
    }
}

/// A pending progress report for a ticket connector.
#[derive(Debug, Clone, Serialize)]
pub struct OutboxItem {
    pub id: i64,
    pub task_id: String,
    pub event: String,
    pub train_id: Option<String>,
    pub attempts: i64,
    pub last_error: Option<String>,
    pub created_at: String,
}

/// Event reported to ticket connectors when a task enters `status`.
pub fn report_event(status: &str) -> Option<&'static str> {
    match status {
        "running" => Some("started"),
        "completed" => Some("completed"),
        "integrable" => Some("integrable"),
        "merged" => Some("merged"),
        "no_change" => Some("no_change"),
        "failed" => Some("failed"),
        "cancelled" => Some("cancelled"),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Train {
    pub id: String,
    pub branch: String,
    pub status: String,
    pub base_commit: String,
    /// Train this one was stacked on (chained trains).
    pub parent: Option<String>,
    pub head_commit: Option<String>,
    pub accepted: Vec<String>,
    pub rejected: Vec<String>,
    pub pr_url: Option<String>,
    /// What GitHub says about its pull request, while ForgeTrain follows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pull: Option<Pull>,
    pub details: String,
    pub created_at: String,
    pub finished_at: Option<String>,
}

impl Train {
    /// How the train's status reads to people.
    pub fn status_label(&self) -> String {
        match self.status.as_str() {
            "partial" => format!("passed, {} rejected", self.rejected.len()),
            other => other.to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub id: i64,
    pub task_id: Option<String>,
    pub train_id: Option<String>,
    pub kind: String,
    pub details: String,
    pub created_at: String,
}

/// Valid manual/automatic task state changes.
pub fn transition_allowed(from: &str, to: &str) -> bool {
    matches!(
        (from, to),
        ("backlog", "ready")
            | ("backlog", "cancelled")
            | ("ready", "backlog")
            | ("ready", "running")
            | ("ready", "cancelled")
            | ("running", "completed")
            | ("running", "failed")
            | ("running", "cancelled")
            | ("running", "ready") // recovered after an interruption
            | ("completed", "integrable")
            | ("completed", "merged") // its changes are already in the base
            | ("integrable", "merged") // its candidate landed in the base
            | ("integrable", "completed") // its candidate was dropped; integrate again
            | ("completed", "failed") // rejected by an integration train
            | ("failed", "ready")
            | ("failed", "cancelled") // closed by the user without retrying
            | ("failed" | "cancelled", "completed") // re-integrated: its work is fine; a review may blame a flaky check
            | ("cancelled", "ready")
            // nothing to do: the agent found the task already solved, or the user resolved it
            | ("running", "no_change")
            | ("backlog" | "ready" | "failed" | "cancelled", "no_change")
            | ("no_change", "ready")
    )
}

#[derive(Clone)]
pub struct Store {
    path: PathBuf,
}

const TASK_COLS: &str = "id,title,description,status,branch,workspace,head_commit,train_id,attempts,last_error,cancel_requested,created_at,updated_at,started_at,finished_at,start_commit,source,ext_id,ext_url,model,max_budget_usd,labels,cost_usd,account,priority,parent_id,(SELECT json_group_array(depends_on) FROM task_deps WHERE task_id=tasks.id),repair,repairs,files,touched_files,execution,execution_reason,ran_on,ran_reason,recovery,waiting,waiting_since,complexity,complexity_reason,process";

fn map_task(r: &Row<'_>) -> rusqlite::Result<Task> {
    Ok(Task {
        id: r.get(0)?,
        title: r.get(1)?,
        description: r.get(2)?,
        status: r.get(3)?,
        branch: r.get(4)?,
        workspace: r.get(5)?,
        head_commit: r.get(6)?,
        train_id: r.get(7)?,
        attempts: r.get(8)?,
        last_error: r.get(9)?,
        cancel_requested: r.get::<_, i64>(10)? != 0,
        created_at: r.get(11)?,
        updated_at: r.get(12)?,
        started_at: r.get(13)?,
        finished_at: r.get(14)?,
        start_commit: r.get(15)?,
        source: r.get(16)?,
        ext_id: r.get(17)?,
        ext_url: r.get(18)?,
        model: r.get(19)?,
        max_budget_usd: r.get(20)?,
        labels: r.get::<_, Option<String>>(21)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default(),
        cost_usd: r.get(22)?,
        account: r.get(23)?,
        priority: r.get(24)?,
        parent_id: r.get(25)?,
        depends_on: sorted_ids(r.get(26)?),
        repair: r.get(27)?,
        repairs: r.get(28)?,
        files: json_list(r.get(29)?),
        touched_files: json_list(r.get(30)?),
        execution: r.get(31)?,
        execution_reason: r.get(32)?,
        ran_on: r.get(33)?,
        ran_reason: r.get(34)?,
        recovery: r.get::<_, Option<String>>(35)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default(),
        waiting: r.get(36)?,
        waiting_since: r.get(37)?,
        complexity: r.get(38)?,
        complexity_reason: r.get(39)?,
        process: r.get(40)?,
        derived_status: None,
        progress: None,
    })
}

fn json_list(json: Option<String>) -> Vec<String> {
    json.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn sorted_ids(json: String) -> Vec<String> {
    let mut ids: Vec<String> = serde_json::from_str(&json).unwrap_or_default();
    ids.sort();
    ids
}

/// Whether the title and description of `t` can be changed (`title`: the new one, if it changes).
fn check_text(t: &Task, title: Option<&str>) -> Result<()> {
    if !EDITABLE.contains(&t.status.as_str()) {
        bail!(
            "task {} is '{}' and its title and description cannot be edited (only {} tasks can)",
            t.id,
            t.status,
            EDITABLE.join(", ")
        );
    }
    if title.is_some_and(|new| new.trim().is_empty()) {
        bail!("task title cannot be empty");
    }
    Ok(())
}

/// Changes to a task made by [`Store::edit`]; None keeps a value.
#[derive(Debug, Default, PartialEq)]
pub struct TaskEdit<'a> {
    pub title: Option<&'a str>,
    pub description: Option<&'a str>,
    /// Some(None) clears the priority.
    pub priority: Option<Option<i64>>,
    /// Empty clears the model.
    pub model: Option<&'a str>,
    /// Zero clears the budget.
    pub max_budget_usd: Option<f64>,
    pub labels: Option<Vec<String>>,
    /// Empty or "auto": by its labels.
    pub process: Option<&'a str>,
    /// simple | standard | hard; "auto" or empty has it estimated again.
    pub complexity: Option<&'a str>,
    /// Some(None) detaches the task from its parent.
    pub parent: Option<Option<&'a str>>,
    pub depends_on: Option<Vec<String>>,
}

/// A new subtask uses the process of its epic.
fn inherit_process(c: &Connection, id: &str) -> Result<()> {
    c.execute("UPDATE tasks SET process=(SELECT e.process FROM tasks e WHERE e.id=tasks.parent_id) WHERE id=?1", [id])?;
    Ok(())
}

/// `complexity_reason` of a complexity the user chose.
pub const SET_BY_USER: &str = "set by the user";

/// Full id of the task matching `id` (a full id or unique prefix).
fn resolve_id(c: &Connection, id: &str) -> Result<String> {
    let mut st = c.prepare("SELECT id FROM tasks WHERE id LIKE ?1 || '%' LIMIT 2")?;
    let mut found = st.query_map([id], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    match found.len() {
        0 => Err(anyhow!("unknown task '{id}'")),
        1 => Ok(found.remove(0)),
        _ => Err(anyhow!("task id prefix '{id}' is ambiguous")),
    }
}

fn has_epics(c: &Connection) -> Result<bool> {
    Ok(c.prepare("SELECT 1 FROM tasks WHERE parent_id IS NOT NULL LIMIT 1")?.exists([])?)
}

fn load_graph(c: &Connection) -> Result<Graph> {
    let mut st = c.prepare(
        "SELECT id, status, parent_id,
            (SELECT json_group_array(depends_on) FROM task_deps WHERE task_id=tasks.id),
            EXISTS(SELECT 1 FROM trains WHERE trains.id=tasks.train_id AND trains.status='running')
         FROM tasks ORDER BY created_at, rowid",
    )?;
    let nodes = st
        .query_map([], |r| {
            Ok(epics::Node {
                id: r.get(0)?,
                status: r.get(1)?,
                parent_id: r.get(2)?,
                depends_on: sorted_ids(r.get(3)?),
                integrating: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Graph::new(nodes))
}

/// Change the parent (`Some(None)` or an empty id clears it) and/or replace the dependencies of
/// task `id`. Fails, leaving the caller's transaction to be rolled back, on unknown ids and cycles.
fn apply_links(c: &Connection, id: &str, parent: Option<Option<&str>>, depends_on: Option<&[String]>) -> Result<()> {
    if let Some(parent) = parent {
        let parent = match parent.map(str::trim).filter(|p| !p.is_empty()) {
            Some(p) => Some(resolve_id(c, p)?),
            None => None,
        };
        if let Some(p) = &parent {
            if p == id {
                bail!("task {id} cannot be its own epic");
            }
            let (status, current): (String, bool) = c.query_row(
                "SELECT status, EXISTS(SELECT 1 FROM tasks WHERE id=?2 AND parent_id=?1) FROM tasks WHERE id=?1",
                params![p, id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            // A task with work of its own in flight or integrated cannot turn into a container.
            if !current && matches!(status.as_str(), "running" | "completed" | "integrable" | "merged") {
                bail!(
                    "task {p} is '{status}' and cannot get subtasks (only backlog, ready, failed, cancelled \
                     or no_change tasks can)"
                );
            }
        }
        c.execute("UPDATE tasks SET parent_id=?2, updated_at=?3 WHERE id=?1", params![id, parent, now()])?;
        // A local subtask of an imported epic may get a ticket of its own (see `create_subissues`).
        c.execute(
            "INSERT INTO outbox(task_id,event,created_at) SELECT t.id,'split',?3 FROM tasks t, tasks p
             WHERE t.id=?1 AND p.id=?2 AND t.source IS NULL AND p.source IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM outbox WHERE task_id=?1 AND event='split' AND sent_at IS NULL)",
            params![id, parent, now()],
        )?;
    }
    if let Some(list) = depends_on {
        c.execute("DELETE FROM task_deps WHERE task_id=?1", [id])?;
        for dep in list.iter().map(|d| d.trim()).filter(|d| !d.is_empty()) {
            let dep = resolve_id(c, dep)?;
            if dep == id {
                bail!("task {id} cannot depend on itself (that would be a cycle)");
            }
            c.execute("INSERT OR IGNORE INTO task_deps(task_id,depends_on) VALUES(?1,?2)", params![id, dep])?;
        }
        c.execute("UPDATE tasks SET updated_at=?2 WHERE id=?1", params![id, now()])?;
    }
    if let Some(cycle) = load_graph(c)?.cycle_through(id) {
        bail!(
            "that would create a cycle: {} (a task waits for its dependencies, an epic for its subtasks)",
            cycle.join(" -> ")
        );
    }
    Ok(())
}

fn links_note(t: &Task) -> String {
    format!("epic={} depends_on=[{}]", t.parent_id.as_deref().unwrap_or("-"), t.depends_on.join(", "))
}

fn map_train(r: &Row<'_>) -> rusqlite::Result<Train> {
    let list = |s: String| serde_json::from_str::<Vec<String>>(&s).unwrap_or_default();
    Ok(Train {
        id: r.get(0)?,
        branch: r.get(1)?,
        status: r.get(2)?,
        base_commit: r.get(3)?,
        head_commit: r.get(4)?,
        accepted: list(r.get(5)?),
        rejected: list(r.get(6)?),
        pr_url: r.get(7)?,
        details: r.get(8)?,
        created_at: r.get(9)?,
        finished_at: r.get(10)?,
        parent: r.get(11)?,
        pull: r.get::<_, Option<String>>(12)?.and_then(|s| serde_json::from_str(&s).ok()),
    })
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let s = Self { path: path.to_path_buf() };
        s.migrate()?;
        Ok(s)
    }

    pub fn conn(&self) -> Result<Connection> {
        let c = Connection::open(&self.path)?;
        c.busy_timeout(Duration::from_secs(10))?;
        c.pragma_update(None, "journal_mode", "WAL")?;
        c.pragma_update(None, "foreign_keys", "ON")?;
        Ok(c)
    }

    fn migrate(&self) -> Result<()> {
        let c = self.conn()?;
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS tasks (
                id TEXT PRIMARY KEY, title TEXT NOT NULL, description TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT 'backlog', branch TEXT, workspace TEXT,
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS events (
                id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT, event TEXT NOT NULL,
                details TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS trains (
                id TEXT PRIMARY KEY, branch TEXT NOT NULL, status TEXT NOT NULL,
                base_commit TEXT NOT NULL, head_commit TEXT, accepted TEXT NOT NULL DEFAULT '[]',
                rejected TEXT NOT NULL DEFAULT '[]', pr_url TEXT, details TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL, finished_at TEXT);",
        )?;
        // Columns added after the first MVP schema; added in place so older state files keep working.
        let add = [
            ("tasks", "head_commit", "TEXT"),
            ("tasks", "train_id", "TEXT"),
            ("tasks", "attempts", "INTEGER NOT NULL DEFAULT 0"),
            ("tasks", "last_error", "TEXT"),
            ("tasks", "cancel_requested", "INTEGER NOT NULL DEFAULT 0"),
            ("tasks", "started_at", "TEXT"),
            ("tasks", "finished_at", "TEXT"),
            ("tasks", "start_commit", "TEXT"),
            ("tasks", "source", "TEXT"),
            ("tasks", "ext_id", "TEXT"),
            ("tasks", "ext_url", "TEXT"),
            ("tasks", "model", "TEXT"),
            ("tasks", "max_budget_usd", "REAL"),
            ("tasks", "labels", "TEXT"),
            ("tasks", "cost_usd", "REAL NOT NULL DEFAULT 0"),
            ("tasks", "account", "TEXT"),
            ("tasks", "priority", "INTEGER"),
            ("tasks", "parent_id", "TEXT"),
            // Last ticket report derived for an epic (see refresh_epics).
            ("tasks", "epic_report", "TEXT"),
            // Tasks of the same train batch this completed task conflicted with.
            ("tasks", "deferred_on", "TEXT"),
            ("tasks", "repair", "TEXT"),
            ("tasks", "repairs", "INTEGER NOT NULL DEFAULT 0"),
            ("tasks", "files", "TEXT"),
            ("tasks", "touched_files", "TEXT"),
            ("tasks", "execution", "TEXT"),
            ("tasks", "execution_reason", "TEXT"),
            ("tasks", "ran_on", "TEXT"),
            ("tasks", "ran_reason", "TEXT"),
            ("tasks", "recovery", "TEXT"),
            ("tasks", "waiting", "TEXT"),
            ("tasks", "waiting_since", "TEXT"),
            ("tasks", "complexity", "TEXT"),
            ("tasks", "complexity_reason", "TEXT"),
            ("tasks", "process", "TEXT"),
            ("events", "train_id", "TEXT"),
            ("trains", "parent", "TEXT"),
            ("trains", "pull", "TEXT"),
        ];
        for (table, col, ty) in add {
            let exists: bool =
                c.prepare(&format!("SELECT 1 FROM pragma_table_info('{table}') WHERE name=?1"))?.exists([col])?;
            if !exists {
                c.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {col} {ty}"))?;
            }
        }
        c.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_tasks_status ON tasks(status);
             CREATE INDEX IF NOT EXISTS idx_events_task ON events(task_id);
             CREATE UNIQUE INDEX IF NOT EXISTS idx_tasks_ticket ON tasks(source, ext_id) WHERE source IS NOT NULL;
             CREATE TABLE IF NOT EXISTS outbox (
                id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT NOT NULL, event TEXT NOT NULL,
                train_id TEXT, created_at TEXT NOT NULL, sent_at TEXT, attempts INTEGER NOT NULL DEFAULT 0,
                last_attempt_at TEXT, last_error TEXT);
             CREATE INDEX IF NOT EXISTS idx_outbox_pending ON outbox(sent_at);
             CREATE TABLE IF NOT EXISTS costs (
                id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT NOT NULL, attempt INTEGER NOT NULL,
                model TEXT, cost_usd REAL NOT NULL, created_at TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS idx_costs_time ON costs(created_at);
             CREATE INDEX IF NOT EXISTS idx_tasks_parent ON tasks(parent_id);
             CREATE TABLE IF NOT EXISTS conflicts (
                path TEXT NOT NULL, head TEXT NOT NULL, task_id TEXT NOT NULL, additive INTEGER NOT NULL,
                created_at TEXT NOT NULL, PRIMARY KEY(path, head));
             CREATE TABLE IF NOT EXISTS outcomes (
                task_id TEXT NOT NULL, attempt INTEGER NOT NULL, complexity TEXT NOT NULL, model TEXT NOT NULL,
                success INTEGER NOT NULL, cost_usd REAL NOT NULL, created_at TEXT NOT NULL,
                PRIMARY KEY(task_id, attempt));
             CREATE TABLE IF NOT EXISTS task_deps (
                task_id TEXT NOT NULL, depends_on TEXT NOT NULL, PRIMARY KEY(task_id, depends_on));
             CREATE TABLE IF NOT EXISTS conversations (
                id TEXT PRIMARY KEY, title TEXT NOT NULL, title_auto INTEGER NOT NULL DEFAULT 1, provider TEXT,
                run_model TEXT, account TEXT, model TEXT, session_id TEXT, session_provider TEXT, session_account TEXT,
                session_cwd TEXT, session_reported_usd REAL NOT NULL DEFAULT 0, cost_usd REAL NOT NULL DEFAULT 0,
                tokens INTEGER NOT NULL DEFAULT 0, archived INTEGER NOT NULL DEFAULT 0,
                pinned INTEGER NOT NULL DEFAULT 0, allow_edits INTEGER NOT NULL DEFAULT 0, branch TEXT, workspace TEXT,
                start_commit TEXT, forked_from TEXT, forked_message INTEGER, created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT, conversation_id TEXT NOT NULL, role TEXT NOT NULL,
                content TEXT NOT NULL DEFAULT '', tool_events TEXT, status TEXT NOT NULL DEFAULT 'done', error TEXT,
                model TEXT, account TEXT, cost_usd REAL, tokens INTEGER, created_at TEXT NOT NULL, finished_at TEXT);
             CREATE INDEX IF NOT EXISTS idx_messages_conversation ON messages(conversation_id);
             CREATE TABLE IF NOT EXISTS artifacts (
                id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL, title TEXT NOT NULL, created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL, UNIQUE(conversation_id, title));
             CREATE TABLE IF NOT EXISTS artifact_versions (
                artifact_id TEXT NOT NULL, version INTEGER NOT NULL, kind TEXT NOT NULL, language TEXT,
                content TEXT NOT NULL, message_id INTEGER, created_at TEXT NOT NULL,
                PRIMARY KEY(artifact_id, version));
             CREATE TABLE IF NOT EXISTS chat_actions (
                id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL, message_id INTEGER, kind TEXT NOT NULL,
                summary TEXT NOT NULL, args TEXT NOT NULL, preview TEXT NOT NULL, status TEXT NOT NULL, result TEXT,
                links TEXT, error TEXT, created_at TEXT NOT NULL, decided_at TEXT);
             CREATE TABLE IF NOT EXISTS rules (
                id TEXT PRIMARY KEY, text TEXT NOT NULL, status TEXT NOT NULL, why TEXT NOT NULL DEFAULT '',
                task_id TEXT, seen INTEGER NOT NULL DEFAULT 1, created_at TEXT NOT NULL);",
        )?;
        crate::scenarios::migrate(&c)?;
        Ok(())
    }

    pub fn event(&self, task: Option<&str>, train: Option<&str>, kind: &str, details: &str) -> Result<()> {
        self.conn()?.execute(
            "INSERT INTO events(task_id,train_id,event,details,created_at) VALUES(?1,?2,?3,?4,?5)",
            params![task, train, kind, details, now()],
        )?;
        Ok(())
    }

    pub fn add_task(&self, title: &str, description: &str, ready: bool) -> Result<Task> {
        self.create_task(title, description, ready, None, &[])
    }

    /// Add a task with its parent and dependencies in one step, so a running scheduler can never
    /// start it before they are in place. Nothing is created if a link is invalid.
    pub fn create_task(
        &self,
        title: &str,
        description: &str,
        ready: bool,
        parent: Option<&str>,
        depends_on: &[String],
    ) -> Result<Task> {
        let title = title.trim();
        if title.is_empty() {
            bail!("task title cannot be empty");
        }
        let id = short_id();
        let stamp = now();
        let status = if ready { "ready" } else { "backlog" };
        let mut c = self.conn()?;
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO tasks(id,title,description,status,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?5)",
            params![id, title, description, status, stamp],
        )?;
        let linked = parent.is_some_and(|p| !p.trim().is_empty()) || depends_on.iter().any(|d| !d.trim().is_empty());
        if linked {
            apply_links(&tx, &id, Some(parent), Some(depends_on))?;
            inherit_process(&tx, &id)?;
        }
        tx.commit()?;
        self.event(Some(&id), None, "created", &format!("{title} [{status}]"))?;
        if linked {
            self.event(Some(&id), None, "linked", &links_note(&self.task(&id)?))?;
            self.refresh_epics(&id)?;
        }
        self.task(&id)
    }

    /// Create several tasks with their parents and dependencies in one step (all or none), in the
    /// backlog.
    pub fn create_tree(&self, tasks: &[NewTreeTask]) -> Result<Vec<Task>> {
        let stamp = now();
        let ids: Vec<String> = tasks.iter().map(|_| short_id()).collect();
        let at = |i: usize| ids.get(i).cloned().ok_or_else(|| anyhow!("invalid task index {i}"));
        let mut c = self.conn()?;
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (id, t) in ids.iter().zip(tasks) {
            if t.title.trim().is_empty() {
                bail!("task title cannot be empty");
            }
            tx.execute(
                "INSERT INTO tasks(id,title,description,status,created_at,updated_at)
                 VALUES(?1,?2,?3,'backlog',?4,?4)",
                params![id, t.title.trim(), t.description.trim(), stamp],
            )?;
        }
        for (id, t) in ids.iter().zip(tasks) {
            let parent = match t.parent_index {
                Some(i) => Some(at(i)?),
                None => t.parent_id.map(str::to_string),
            };
            let mut deps = t.depends_on_id.clone();
            for &i in &t.depends_on_index {
                deps.push(at(i)?);
            }
            if parent.is_some() || !deps.is_empty() {
                apply_links(&tx, id, Some(parent.as_deref()), Some(&deps))?;
                inherit_process(&tx, id)?;
            }
        }
        tx.commit()?;
        for id in &ids {
            let t = self.task(id)?;
            self.event(Some(id), None, "created", &format!("{} [backlog]", t.title))?;
            if t.parent_id.is_some() || !t.depends_on.is_empty() {
                self.event(Some(id), None, "linked", &links_note(&t))?;
                self.refresh_epics(id)?;
            }
        }
        ids.iter().map(|id| self.task(id)).collect()
    }

    /// Create the subtasks of `parent` in one step (all or none), each also depending on
    /// `shared_deps`. The parent must not have subtasks yet.
    pub fn create_subtasks(
        &self,
        parent: &str,
        subtasks: &[NewSubtask],
        shared_deps: &[String],
        ready: bool,
    ) -> Result<Vec<Task>> {
        let status = if ready { "ready" } else { "backlog" };
        let stamp = now();
        let ids: Vec<String> = subtasks.iter().map(|_| short_id()).collect();
        let mut c = self.conn()?;
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let parent = resolve_id(&tx, parent)?;
        let has_children: bool =
            tx.query_row("SELECT EXISTS(SELECT 1 FROM tasks WHERE parent_id=?1)", [&parent], |r| r.get(0))?;
        if has_children {
            bail!("task {parent} already has subtasks");
        }
        for (id, s) in ids.iter().zip(subtasks) {
            tx.execute(
                "INSERT INTO tasks(id,title,description,status,priority,created_at,updated_at,execution,execution_reason,
                    complexity,complexity_reason)
                 VALUES(?1,?2,?3,?4,?5,?6,?6,?7,?8,?9,?10)",
                params![
                    id,
                    s.title.trim(),
                    s.description.trim(),
                    status,
                    s.priority,
                    stamp,
                    s.execution,
                    s.execution_reason,
                    s.complexity.as_ref().map(|c| c.0.name()),
                    s.complexity.as_ref().map(|c| c.1.as_str())
                ],
            )?;
        }
        for (id, s) in ids.iter().zip(subtasks) {
            let mut deps = shared_deps.to_vec();
            for &d in &s.depends_on {
                deps.push(ids.get(d).ok_or_else(|| anyhow!("invalid depends_on index {d}"))?.clone());
            }
            apply_links(&tx, id, Some(Some(&parent)), Some(&deps))?;
            inherit_process(&tx, id)?;
        }
        tx.commit()?;
        for id in &ids {
            let t = self.task(id)?;
            self.event(Some(id), None, "created", &format!("{} [{status}]", t.title))?;
            self.event(Some(id), None, "linked", &links_note(&t))?;
        }
        if let Some(id) = ids.first() {
            self.refresh_epics(id)?;
        }
        ids.iter().map(|id| self.task(id)).collect()
    }

    fn split_lock_path(&self, id: &str) -> PathBuf {
        self.path.with_file_name(format!("split-{id}.lock"))
    }

    /// Hold the right to split task `id` (full id) until the file is dropped. While it is held, the
    /// task is not run. The lock goes away with the process, so a crash leaves nothing behind.
    pub fn split_lock(&self, id: &str) -> Result<File> {
        let f = File::options().create(true).truncate(false).write(true).open(self.split_lock_path(id))?;
        if f.try_lock().is_err() {
            bail!("an agent is already working on the text or the scenarios of task {id}");
        }
        Ok(f)
    }

    fn refine_lock_path(&self, id: &str) -> PathBuf {
        self.path.with_file_name(format!("refine-{id}.lock"))
    }

    /// Like [`Store::split_lock`], to improve the text of the task. It holds the lock of a split too,
    /// so one excludes the other and the task is not run; the second lock tells them apart.
    pub fn refine_lock(&self, id: &str) -> Result<[File; 2]> {
        let split = self.split_lock(id)?;
        let f = File::options().create(true).truncate(false).write(true).open(self.refine_lock_path(id))?;
        // Only somebody looking at it can hold it now, for an instant.
        f.lock()?;
        Ok([f, split])
    }

    fn scenarios_lock_path(&self, id: &str) -> PathBuf {
        self.path.with_file_name(format!("scenarios-{id}.lock"))
    }

    /// As [`Store::refine_lock`], to have scenarios written for the task.
    pub fn scenarios_lock(&self, id: &str) -> Result<[File; 2]> {
        let split = self.split_lock(id)?;
        let f = File::options().create(true).truncate(false).write(true).open(self.scenarios_lock_path(id))?;
        f.lock()?;
        Ok([f, split])
    }

    pub fn is_writing_scenarios(&self, id: &str) -> bool {
        File::open(self.scenarios_lock_path(id)).is_ok_and(|f| f.try_lock_shared().is_err())
    }

    pub fn is_refining(&self, id: &str) -> bool {
        File::open(self.refine_lock_path(id)).is_ok_and(|f| f.try_lock_shared().is_err())
    }

    pub fn drop_proposal(&self, id: &str) -> Result<()> {
        self.conn()?.execute(
            "UPDATE tasks SET recovery=json_remove(recovery, '$.proposal', '$.refine_error') WHERE id=?1",
            params![id],
        )?;
        Ok(())
    }

    pub fn is_splitting(&self, id: &str) -> bool {
        File::open(self.split_lock_path(id)).is_ok_and(|f| f.try_lock_shared().is_err())
    }

    /// Change a task's parent (`Some(None)` clears it) and/or replace its dependencies, atomically.
    pub fn set_links(&self, id: &str, parent: Option<Option<&str>>, depends_on: Option<&[String]>) -> Result<Task> {
        let mut c = self.conn()?;
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = resolve_id(&tx, id)?;
        apply_links(&tx, &id, parent, depends_on)?;
        tx.commit()?;
        self.event(Some(&id), None, "linked", &links_note(&self.task(&id)?))?;
        self.refresh_epics(&id)?;
        self.task(&id)
    }

    /// Make a task a subtask of `parent`, or detach it (None).
    pub fn set_parent(&self, id: &str, parent: Option<&str>) -> Result<Task> {
        self.set_links(id, Some(parent), None)
    }

    /// Replace the tasks this one depends on (empty clears them).
    pub fn set_depends_on(&self, id: &str, depends_on: &[String]) -> Result<Task> {
        self.set_links(id, None, Some(depends_on))
    }

    /// Direct subtasks, in creation order.
    pub fn children(&self, id: &str) -> Result<Vec<Task>> {
        let id = self.task(id)?.id;
        let mut found: Vec<Task> = {
            let c = self.conn()?;
            let mut st =
                c.prepare(&format!("SELECT {TASK_COLS} FROM tasks WHERE parent_id=?1 ORDER BY created_at, rowid"))?;
            st.query_map([&id], map_task)?.collect::<rusqlite::Result<Vec<_>>>()?
        };
        self.annotate(&mut found)?;
        Ok(found)
    }

    /// Ready tasks an agent may start now, in queue order: epics are never run, and tasks wait for
    /// their dependencies and for the user: an answer, or a decision on their improved text or scenarios.
    pub fn runnable(&self) -> Result<Vec<Task>> {
        let ready = self.tasks(Some("ready"))?;
        if ready.is_empty() {
            return Ok(ready);
        }
        let mut graph = load_graph(&self.conn()?)?;
        let scenarios = self.all_scenarios()?;
        Ok(ready
            .into_iter()
            .filter(|t| t.recovery.open_question().is_none() && t.open_proposal().is_none())
            .filter(|t| scenarios.get(&t.id).is_none_or(|s| s.proposed.is_empty()))
            .filter(|t| !graph.is_container(&t.id) && graph.dependencies_satisfied(&t.id) && !self.is_splitting(&t.id))
            .collect())
    }

    /// Ready tasks that cannot start because a dependency failed, was cancelled or is blocked, each
    /// with those dependencies.
    pub fn blocked_ready(&self) -> Result<Vec<(String, Vec<String>)>> {
        let ready = self.tasks(Some("ready"))?;
        if ready.iter().all(|t| t.depends_on.is_empty()) {
            return Ok(vec![]);
        }
        let mut graph = load_graph(&self.conn()?)?;
        let mut blocked = vec![];
        for t in ready {
            let deps = graph.blocking_dependencies(&t.id);
            if !deps.is_empty() && !graph.is_container(&t.id) {
                blocked.push((t.id, deps));
            }
        }
        Ok(blocked)
    }

    /// The tasks and their relations, to tell what waits for what.
    pub fn graph(&self) -> Result<Graph> {
        load_graph(&self.conn()?)
    }

    /// When spending in the last 24 hours drops below `cap` again, if it is at or above it now.
    pub fn budget_resumes_at(&self, cap: f64) -> Result<Option<chrono::DateTime<chrono::Utc>>> {
        let day = chrono::Duration::hours(24);
        let since = (chrono::Utc::now() - day).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let costs: Vec<(f64, String)> = self
            .conn()?
            .prepare("SELECT cost_usd, created_at FROM costs WHERE created_at >= ?1 ORDER BY created_at")?
            .query_map([since], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut left: f64 = costs.iter().map(|c| c.0).sum();
        if left < cap {
            return Ok(None);
        }
        for (cost, at) in costs {
            left -= cost;
            if left < cap {
                return Ok(chrono::DateTime::parse_from_rfc3339(&at).ok().map(|t| t.with_timezone(&chrono::Utc) + day));
            }
        }
        Ok(None)
    }

    /// Record that the work `head` of a task conflicted on `path` in a train; `additive` when both
    /// sides only added lines there. The same work counts once per file.
    pub fn add_conflict(&self, path: &str, head: &str, task: &str, additive: bool) -> Result<()> {
        self.conn()?.execute(
            "INSERT OR IGNORE INTO conflicts(path,head,task_id,additive,created_at) VALUES(?1,?2,?3,?4,?5)",
            params![path, head, task, additive, now()],
        )?;
        Ok(())
    }

    /// Files that conflicted at least `min` times, always with both sides only adding lines, with the
    /// number of conflicts, most frequent first.
    pub fn additive_conflicts(&self, min: i64) -> Result<Vec<(String, i64)>> {
        Ok(self
            .conn()?
            .prepare(
                "SELECT path, COUNT(*) FROM conflicts GROUP BY path HAVING COUNT(*) >= ?1 AND MIN(additive) = 1
                 ORDER BY COUNT(*) DESC, path",
            )?
            .query_map([min], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Fill in `derived_status` and `progress` of the epics among `tasks`.
    fn annotate(&self, tasks: &mut [Task]) -> Result<()> {
        let c = self.conn()?;
        if tasks.is_empty() || !has_epics(&c)? {
            return Ok(());
        }
        let mut graph = load_graph(&c)?;
        for t in tasks {
            if graph.is_container(&t.id) {
                t.derived_status = Some(graph.status(&t.id));
                t.progress = graph.progress(&t.id);
            }
        }
        Ok(())
    }

    /// Record the derived status transitions of all epics after a change to task `trigger`, and
    /// queue the matching reports for epics imported from a ticket.
    pub fn refresh_epics(&self, trigger: &str) -> Result<()> {
        let mut c = self.conn()?;
        if !has_epics(&c)? {
            return Ok(());
        }
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut graph = load_graph(&tx)?;
        let train: Option<String> =
            tx.query_row("SELECT train_id FROM tasks WHERE id=?1", [trigger], |r| r.get(0)).optional()?.flatten();
        for id in graph.containers() {
            let derived = graph.status(&id);
            let (previous, imported): (Option<String>, bool) =
                tx.query_row("SELECT epic_report, source IS NOT NULL FROM tasks WHERE id=?1", [&id], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?;
            let event = epics::report_event(&derived);
            // Work in between two children keeps "started"; anything else may be reported again.
            if event == previous.as_deref() || (event.is_none() && previous.as_deref() == Some("started")) {
                continue;
            }
            tx.execute("UPDATE tasks SET epic_report=?2 WHERE id=?1", params![id, event])?;
            let Some(event) = event else { continue };
            tx.execute(
                "INSERT INTO events(task_id,event,details,created_at) VALUES(?1,'epic',?2,?3)",
                params![id, format!("derived status: {derived}"), now()],
            )?;
            // Cancelling is a change of the epic's own status, which is already reported.
            if imported && event != "cancelled" {
                tx.execute(
                    "INSERT INTO outbox(task_id,event,train_id,created_at) VALUES(?1,?2,?3,?4)",
                    params![id, event, train, now()],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn tasks(&self, status: Option<&str>) -> Result<Vec<Task>> {
        let c = self.conn()?;
        let mut rows = match status {
            Some(s) => {
                let mut st =
                    // Queue order: priority first (lower = sooner, none = last), then creation order.
                    c.prepare(&format!(
                        "SELECT {TASK_COLS} FROM tasks WHERE status=?1 ORDER BY COALESCE(priority, 1000000), created_at, rowid"
                    ))?;
                st.query_map([s], map_task)?.collect::<rusqlite::Result<Vec<_>>>()?
            }
            None => {
                let mut st = c.prepare(&format!("SELECT {TASK_COLS} FROM tasks ORDER BY created_at, rowid"))?;
                st.query_map([], map_task)?.collect::<rusqlite::Result<Vec<_>>>()?
            }
        };
        self.annotate(&mut rows)?;
        Ok(rows)
    }

    /// Find a task by full id or unique prefix.
    pub fn task(&self, id: &str) -> Result<Task> {
        let c = self.conn()?;
        let mut st = c.prepare(&format!("SELECT {TASK_COLS} FROM tasks WHERE id LIKE ?1 || '%' LIMIT 2"))?;
        let mut found = st.query_map([id], map_task)?.collect::<rusqlite::Result<Vec<_>>>()?;
        match found.len() {
            0 => Err(anyhow!("unknown task '{id}'")),
            1 => {
                self.annotate(&mut found)?;
                Ok(found.remove(0))
            }
            _ => Err(anyhow!("task id prefix '{id}' is ambiguous")),
        }
    }

    pub fn transition(&self, id: &str, to: &str, error: Option<&str>) -> Result<Task> {
        let t = self.transition_requeuing(id, to, error)?;
        self.refresh_epics(&t.id)?;
        self.task(&t.id)
    }

    /// [`Store::transition`] without updating epics: for a failure that is requeued right away, so
    /// that its epic is not reported as blocked in between.
    pub fn transition_requeuing(&self, id: &str, to: &str, error: Option<&str>) -> Result<Task> {
        self.change_status(id, to, error, false)
    }

    /// Send a running task back to the queue without counting the run, which was deferred or
    /// interrupted: the attempt is given back, and `why` is shown on the task but not to the agent.
    pub fn put_off(&self, id: &str, why: &str) -> Result<Task> {
        let t = self.change_status(id, "ready", Some(why), true)?;
        self.refresh_epics(&t.id)?;
        self.task(&t.id)
    }

    fn change_status(&self, id: &str, to: &str, error: Option<&str>, put_off: bool) -> Result<Task> {
        let t = self.task(id)?;
        if !transition_allowed(&t.status, to) {
            bail!("task {} cannot go from '{}' to '{}'", t.id, t.status, to);
        }
        let stamp = now();
        let c = self.conn()?;
        let changed = c.execute(
            "UPDATE tasks SET status=?2, updated_at=?3,
                last_error = CASE WHEN ?2 IN ('failed','cancelled','no_change') THEN ?4 WHEN ?2='ready' THEN COALESCE(?4, last_error) ELSE NULL END,
                cancel_requested = 0, deferred_on = NULL, waiting = NULL, waiting_since = NULL,
                attempts = CASE WHEN ?6 THEN MAX(attempts - 1, 0) ELSE attempts END,
                recovery = CASE
                    WHEN ?6 THEN json_set(COALESCE(recovery, '{}'), '$.put_off', json('true'), '$.failure_before', ?7)
                    WHEN ?2='ready' AND ?4 IS NULL THEN recovery
                    ELSE json_remove(recovery, '$.put_off', '$.failure_before') END,
                finished_at = CASE WHEN ?2 IN ('completed','failed','cancelled','integrable','merged','no_change') THEN ?3 ELSE finished_at END
             WHERE id=?1 AND status=?5",
            params![t.id, to, stamp, error, t.status, put_off, t.previous_failure()],
        )?;
        if changed == 0 {
            bail!("task {} changed state concurrently; try again", t.id);
        }
        let detail = match error {
            Some(e) => format!("{} -> {}: {}", t.status, to, e),
            None => format!("{} -> {}", t.status, to),
        };
        // Out of the queue nobody waits for an answer any more: a later run starts without one.
        // Finished work only waits for the approval of its delicate changes, which starting it again makes void.
        let finished = matches!(t.status.as_str(), "completed" | "integrable");
        if (finished || !matches!(to, "ready" | "backlog")) && t.recovery.open_question().is_some() {
            self.update_recovery(&t.id, |r| drop(r.questions.pop()))?;
        }
        if !matches!(to, "ready" | "backlog") && (t.recovery.proposal.is_some() || t.recovery.refine_error.is_some()) {
            self.drop_proposal(&t.id)?;
        }
        if !matches!(to, "ready" | "backlog") {
            self.discard_scenarios(&t.id)?;
        }
        self.event(Some(&t.id), None, "state", &detail)?;
        self.enqueue_report(&t.id, to)?;
        self.task(&t.id)
    }

    /// Send a running task back to the queue until the user answers `question`. As with
    /// [`Store::put_off`], the attempt is given back: the next run goes on with it.
    pub fn ask(&self, id: &str, question: &str) -> Result<Task> {
        self.wait_for_user(id, question, "", "", "the agent asked a question")
    }

    /// As [`Store::ask`], for the approval step `step` of the task's process. `print`: that of the delicate
    /// changes the question names, if any.
    pub fn ask_approval(&self, id: &str, step: &str, question: &str, print: &str) -> Result<Task> {
        self.wait_for_user(id, question, step, print, "waiting for your approval")
    }

    /// Ask to approve delicate changes of finished work, instead of what was asked about them before. The
    /// task stays where it is.
    pub fn ask_to_approve(&self, id: &str, asked: Question) -> Result<()> {
        let question = asked.question.clone();
        let mut new = false;
        self.update_recovery(id, |r| {
            // Approved just now, or asked by another thread?
            let known = r.risk.as_ref().is_some_and(|risk| risk.approved == asked.print);
            if known || r.open_question().is_some_and(|q| q.print == asked.print) {
                return;
            }
            if r.open_question().is_some() {
                r.questions.pop();
            }
            r.questions.push(asked);
            new = true;
        })?;
        if new { self.event(Some(id), None, "asked", &question) } else { Ok(()) }
    }

    /// Nothing waits for the approval of delicate changes any more.
    pub fn withdraw_approval(&self, id: &str) -> Result<()> {
        self.update_recovery(id, |r| {
            if r.open_question().is_some_and(|q| q.step == crate::risk::STEP) {
                r.questions.pop();
            }
        })
    }

    /// The user approved the delicate changes with this fingerprint by landing them.
    pub fn approve_changes(&self, id: &str, print: &str) -> Result<()> {
        self.update_recovery(id, |r| r.risk.get_or_insert_default().approved = print.to_string())?;
        self.event(Some(id), None, "approved", "its delicate changes, when landing it")
    }

    fn wait_for_user(&self, id: &str, question: &str, step: &str, print: &str, why: &str) -> Result<Task> {
        // Before it is ready again, so that it is never started without the answer.
        let asked = Question {
            question: question.to_string(),
            answer: String::new(),
            step: step.to_string(),
            print: print.to_string(),
        };
        self.update_recovery(id, |r| r.questions.push(asked))?;
        self.put_off(id, why)?;
        self.event(Some(id), None, "asked", question)?;
        self.task(id)
    }

    /// The user's answer to what the agent of task `id` asked.
    pub fn answer(&self, id: &str, answer: &str) -> Result<Task> {
        let t = self.task(id)?;
        let answer = answer.trim();
        let not_asked = || anyhow!("task {} is not waiting for an answer", t.id);
        match t.recovery.open_question() {
            None => return Err(not_asked()),
            // A text is no yes or no, and agents may answer questions through other tools.
            Some(q) if !q.step.is_empty() => {
                bail!("task {} waits for your approval: approve it or send it back", t.id)
            }
            Some(_) => {}
        }
        if answer.is_empty() {
            bail!("the answer is empty");
        }
        if answer.chars().count() > ANSWER_MAX {
            bail!("the answer is too long (at most {ANSWER_MAX} characters)");
        }
        // Answered or cancelled elsewhere in the meantime?
        let mut open = false;
        self.update_recovery(&t.id, |r| {
            if let Some(q) = r.questions.last_mut().filter(|q| q.answer.is_empty()) {
                q.answer = answer.to_string();
                open = true;
            }
        })?;
        if !open {
            return Err(not_asked());
        }
        self.conn()?.execute("UPDATE tasks SET last_error=NULL WHERE id=?1", [&t.id])?;
        self.event(Some(&t.id), None, "answered", answer)?;
        self.task(&t.id)
    }

    /// Something the user tells the agent of task `id` while it works. It waits here until an agent
    /// gets it (see [`Store::read_messages`]), in this run or in the next one.
    pub fn tell_agent(&self, id: &str, text: &str) -> Result<Task> {
        let text = text.trim();
        if text.is_empty() {
            bail!("the message is empty");
        }
        if text.chars().count() > ANSWER_MAX {
            bail!("the message is too long (at most {ANSWER_MAX} characters)");
        }
        let id = self.task(id)?.id;
        let mut c = self.conn()?;
        // With its status checked in the same transaction, a run never ends without having seen it.
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let t = tx.query_row(&format!("SELECT {TASK_COLS} FROM tasks WHERE id=?1"), [&id], map_task)?;
        let mut r = t.recovery;
        let refuse = |why: &str| Err(anyhow!("task {id} cannot get a message: {why}"));
        if r.open_question().is_some_and(|q| q.step.is_empty()) {
            return refuse("its agent asked you something; answer that instead");
        }
        if r.open_question().is_some() {
            return refuse("it waits for your approval; send it back saying what to change");
        }
        match t.status.as_str() {
            "running" if t.cancel_requested => return refuse("it is being cancelled"),
            "running" if r.save.is_some() => return refuse("no agent works on it"),
            "running" if t.ran_on.as_deref() == Some(crate::cloud::CLOUD) => {
                return refuse(
                    "its agent runs in the cloud, where ForgeTrain cannot reach it; write in its session there",
                );
            }
            "running" if r.hung_up => return refuse(HUNG_UP),
            "running" => {}
            // Queued again for an earlier message: the next run gets both.
            "ready" if r.unread().next().is_some() => {}
            "backlog" | "ready" => return refuse("no agent works on it now; edit its text instead"),
            other => {
                let status = status_label(other);
                return refuse(&format!(
                    "no agent works on it now (it is {status}); edit its text or add another task"
                ));
            }
        }
        let stamp = now();
        let id_of = uuid::Uuid::new_v4().to_string();
        r.messages.push(Message { id: id_of, text: text.into(), sent: stamp.clone(), delivered: None });
        tx.execute(
            "UPDATE tasks SET recovery=?2, updated_at=?3 WHERE id=?1",
            params![id, serde_json::to_string(&r)?, stamp],
        )?;
        tx.execute(
            "INSERT INTO events(task_id,event,details,created_at) VALUES(?1,'message_sent',?2,?3)",
            params![id, text, stamp],
        )?;
        tx.commit()?;
        self.task(&id)
    }

    /// Whether messages of the user wait for an agent of task `id`.
    pub fn has_messages(&self, id: &str) -> bool {
        // Asked a few times per second for each running agent.
        let found = "SELECT EXISTS(SELECT 1 FROM tasks t, json_each(t.recovery, '$.messages') m
                     WHERE t.id=?1 AND json_extract(m.value, '$.delivered') IS NULL)";
        self.conn().and_then(|c| Ok(c.query_row(found, [id], |r| r.get(0))?)).unwrap_or(false)
    }

    /// Note that an agent got these messages of task `id`, or (`read` false) that it did not after all.
    pub fn read_messages(&self, id: &str, ids: &[String], read: bool) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut changed = vec![];
        self.update_recovery(id, |r| {
            for m in r.messages.iter_mut().filter(|m| ids.contains(&m.id) && m.delivered.is_none() == read) {
                m.delivered = read.then(now);
                changed.push(m.text.clone());
            }
        })?;
        for text in changed {
            self.event(Some(id), None, if read { "message_read" } else { "message_unread" }, &text)?;
        }
        Ok(())
    }

    /// Take no more messages for the current run of task `id`. False if one waits: the run may not end yet.
    pub fn hang_up(&self, id: &str) -> Result<bool> {
        let mut done = false;
        self.update_recovery(id, |r| {
            done = r.unread().next().is_none();
            r.hung_up = done;
        })?;
        Ok(done)
    }

    /// The user approves what task `id` waits for, or sends it back saying what to change.
    pub fn decide(&self, id: &str, changes: Option<&str>) -> Result<Task> {
        use crate::flow::State;
        let t = self.task(id)?;
        let changes = changes.map(str::trim);
        if changes.is_some_and(str::is_empty) {
            bail!("say what to change");
        }
        if changes.is_some_and(|c| c.chars().count() > ANSWER_MAX) {
            bail!("too long (at most {ANSWER_MAX} characters)");
        }
        let mut open = false;
        self.update_recovery(&t.id, |r| {
            let Some(q) = r.questions.last_mut().filter(|q| q.answer.is_empty() && !q.step.is_empty()) else { return };
            q.answer = changes.unwrap_or(APPROVED).to_string();
            open = true;
            if changes.is_none() && !q.print.is_empty() {
                r.risk.get_or_insert_default().approved = q.print.clone();
            }
            let Some(s) = r.flow.as_mut().and_then(|f| f.steps.get_mut(&q.step)) else { return };
            (s.state, s.note) = match changes {
                None => (State::Passed, "you approved it".into()),
                Some(c) => (State::Rejected, format!("you sent it back: {c}")),
            };
            s.judgement = changes.map(|c| crate::judge::Judgement {
                verdict: Some(crate::judge::Verdict::Unmet),
                reason: "the user wants changes".into(),
                instruction: c.to_string(),
                ..Default::default()
            });
        })?;
        if !open {
            bail!("task {} is not waiting for your approval", t.id);
        }
        self.conn()?.execute("UPDATE tasks SET last_error=NULL WHERE id=?1", [&t.id])?;
        let (kind, note) = changes.map_or(("approved", APPROVED), |c| ("sent_back", c));
        self.event(Some(&t.id), None, kind, note)?;
        self.task(&t.id)
    }

    /// The user read the work of task `id`, which is in status `from`, and wants `changes`: they are
    /// part of what the task asks for from now on. With `queue` it goes back to the queue. `then`
    /// prepares its next run.
    pub fn ask_changes(
        &self,
        id: &str,
        from: &str,
        changes: &str,
        queue: bool,
        then: impl FnOnce(&mut Recovery),
    ) -> Result<Task> {
        let t = self.task(id)?;
        let changes = changes.trim();
        if changes.is_empty() {
            bail!("say what to change");
        }
        if changes.chars().count() > ANSWER_MAX {
            bail!("too long (at most {ANSWER_MAX} characters)");
        }
        let mut c = self.conn()?;
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut r = tx
            .query_row(&format!("SELECT {TASK_COLS} FROM tasks WHERE id=?1 AND status=?2"), [&t.id, from], map_task)
            .optional()?
            .with_context(|| format!("task {} changed state meanwhile; try again", t.id))?
            .recovery;
        r.questions.push(Question {
            question: "What you asked to change in its work".into(),
            answer: changes.to_string(),
            step: COMMENTS.into(),
            ..Default::default()
        });
        // As when the user retries it: its reviews and automatic fixes start over.
        (r.reviews, r.judge_fixes, r.flaky_used, r.second_repair, r.combined_used) = (0, 0, false, false, false);
        if let Some(f) = &mut r.flow {
            f.fixes = 0;
        }
        then(&mut r);
        tx.execute(
            "UPDATE tasks SET status=?2, recovery=?3, updated_at=?4, cancel_requested=0, deferred_on=NULL, waiting=NULL,
             waiting_since=NULL, repair=CASE WHEN ?5 THEN NULL ELSE repair END WHERE id=?1",
            params![t.id, if queue { "ready" } else { from }, serde_json::to_string(&r)?, now(), queue],
        )?;
        tx.commit()?;
        self.event(Some(&t.id), None, "changes_asked", changes)?;
        if queue && from != "ready" {
            self.event(Some(&t.id), None, "state", &format!("{from} -> ready"))?;
            self.refresh_epics(&t.id)?;
        }
        self.task(&t.id)
    }

    /// Forget an approval asked by a process the task no longer uses.
    fn drop_approval(&self, id: &str) -> Result<()> {
        self.update_recovery(id, |r| {
            if r.open_question().is_some_and(|q| !q.step.is_empty() && q.step != crate::risk::STEP) {
                r.questions.pop();
            }
        })
    }

    /// Remember that a train deferred this task because it conflicts with `others`. Cleared by the
    /// task's next status change.
    pub fn set_deferred_on(&self, id: &str, others: &[String]) -> Result<()> {
        self.conn()?.execute("UPDATE tasks SET deferred_on=?2 WHERE id=?1", params![id, others.join(",")])?;
        Ok(())
    }

    /// See [`Store::set_deferred_on`].
    pub fn deferred_on(&self, id: &str) -> Result<Vec<String>> {
        let list: Option<String> =
            self.conn()?.query_row("SELECT deferred_on FROM tasks WHERE id=?1", [id], |r| r.get(0))?;
        Ok(list.unwrap_or_default().split(',').filter(|s| !s.is_empty()).map(str::to_string).collect())
    }

    /// Note why the scheduler holds a ready task back (None: it no longer does). With `timed`, the
    /// wait counts towards `scheduler.overlap_max_wait_minutes`; the count lasts until the task's
    /// status changes.
    pub fn set_waiting(&self, id: &str, why: Option<&str>, timed: bool) -> Result<()> {
        self.conn()?.execute(
            "UPDATE tasks SET waiting=?2, waiting_since = CASE WHEN ?3 THEN COALESCE(waiting_since, ?4) ELSE waiting_since END
             WHERE id=?1 AND status='ready'",
            params![id, why, timed, now()],
        )?;
        Ok(())
    }

    /// Atomically claim a ready task for execution.
    pub fn claim(&self, id: &str) -> Result<bool> {
        let t = self.task(id)?;
        if self.is_splitting(id) || t.recovery.open_question().is_some() || t.open_proposal().is_some() {
            return Ok(false);
        }
        if !self.scenarios(&t.id)?.proposed.is_empty() {
            return Ok(false);
        }
        let stamp = now();
        let n = self.conn()?.execute(
            "UPDATE tasks SET status='running', attempts=attempts+1, started_at=?2, updated_at=?2, finished_at=NULL, cancel_requested=0, waiting=NULL, waiting_since=NULL,
                ran_on=NULL, ran_reason=NULL, recovery=json_remove(recovery, '$.hung_up')
             WHERE id=?1 AND status='ready' AND NOT EXISTS (SELECT 1 FROM tasks c WHERE c.parent_id=?1)",
            params![id, stamp],
        )?;
        if n == 1 {
            self.event(Some(id), None, "state", "ready -> running")?;
            self.enqueue_report(id, "running")?;
            self.refresh_epics(id)?;
        }
        Ok(n == 1)
    }

    pub fn set_workspace(&self, id: &str, branch: &str, workspace: &str) -> Result<()> {
        self.conn()?.execute(
            "UPDATE tasks SET branch=?2, workspace=?3, updated_at=?4 WHERE id=?1",
            params![id, branch, workspace, now()],
        )?;
        Ok(())
    }

    pub fn clear_workspace(&self, id: &str) -> Result<()> {
        self.conn()?.execute("UPDATE tasks SET workspace=NULL, updated_at=?2 WHERE id=?1", params![id, now()])?;
        Ok(())
    }

    pub fn reset_branch(&self, id: &str) -> Result<()> {
        self.conn()?.execute(
            "UPDATE tasks SET branch=NULL, workspace=NULL, head_commit=NULL, start_commit=NULL, repair=NULL,
             recovery=json_remove(recovery, '$.fix', '$.session'), updated_at=?2 WHERE id=?1",
            params![id, now()],
        )?;
        Ok(())
    }

    /// Make the task's next run repair the conflict of the work in `head` (None: a normal run).
    pub fn set_repair(&self, id: &str, head: Option<&str>) -> Result<()> {
        self.conn()?.execute("UPDATE tasks SET repair=?2, updated_at=?3 WHERE id=?1", params![id, head, now()])?;
        Ok(())
    }

    /// Count a run of the task as a conflict repair.
    pub fn count_repair(&self, id: &str) -> Result<()> {
        self.conn()?.execute("UPDATE tasks SET repairs=repairs+1 WHERE id=?1", [id])?;
        Ok(())
    }

    /// Change the task's [`Recovery`] record.
    pub fn update_recovery(&self, id: &str, change: impl FnOnce(&mut Recovery)) -> Result<()> {
        let id = self.task(id)?.id;
        // The runner, the dashboard and the CLI may change it at the same time.
        let mut c = self.conn()?;
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut recovery =
            tx.query_row(&format!("SELECT {TASK_COLS} FROM tasks WHERE id=?1"), [&id], map_task)?.recovery;
        change(&mut recovery);
        tx.execute(
            "UPDATE tasks SET recovery=?2, updated_at=?3 WHERE id=?1",
            params![id, serde_json::to_string(&recovery)?, now()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Give a task back the branch holding its work, after a repair that is not followed by a redo.
    pub fn restore_branch(&self, id: &str, branch: &str, head: &str) -> Result<()> {
        self.conn()?.execute(
            "UPDATE tasks SET branch=?2, head_commit=?3, updated_at=?4 WHERE id=?1",
            params![id, branch, head, now()],
        )?;
        Ok(())
    }

    /// Create a task for an external ticket unless that ticket was already imported.
    #[allow(clippy::too_many_arguments)]
    pub fn import_ticket(
        &self,
        source: &str,
        ext_id: &str,
        ext_url: Option<&str>,
        title: &str,
        description: &str,
        labels: &[String],
        ready: bool,
    ) -> Result<Option<Task>> {
        let c = self.conn()?;
        let exists: bool =
            c.prepare("SELECT 1 FROM tasks WHERE source=?1 AND ext_id=?2")?.exists(params![source, ext_id])?;
        if exists {
            return Ok(None);
        }
        // Queued last: its labels may choose its process.
        let t = self.add_task(title, description, false)?;
        c.execute(
            "UPDATE tasks SET source=?2, ext_id=?3, ext_url=?4 WHERE id=?1",
            params![t.id, source, ext_id, ext_url],
        )?;
        if !labels.is_empty() {
            self.set_options(&t.id, None, None, Some(labels))?;
        }
        self.event(Some(&t.id), None, "imported", &format!("{source} #{ext_id}"))?;
        if ready {
            self.transition(&t.id, "ready", None)?;
        }
        Ok(Some(self.task(&t.id)?))
    }

    /// The task imported from ticket `ext_id` of connector `source`.
    pub fn ticket_task(&self, source: &str, ext_id: &str) -> Result<Option<Task>> {
        let id: Option<String> = self
            .conn()?
            .query_row("SELECT id FROM tasks WHERE source=?1 AND ext_id=?2", params![source, ext_id], |r| r.get(0))
            .optional()?;
        id.map(|id| self.task(&id)).transpose()
    }

    /// Record the ticket created for a local task. A landing that happened before is reported to it.
    pub fn set_ticket(&self, id: &str, source: &str, ext_id: &str, ext_url: Option<&str>) -> Result<()> {
        // An import may have picked the new ticket up already; its task keeps it.
        if let Some(other) = self.ticket_task(source, ext_id)? {
            // Not an error: retrying would create yet another ticket.
            let why = format!("{source} #{ext_id} already belongs to task {}", other.id);
            return self.event(Some(id), None, "ticket_conflict", &why);
        }
        self.conn()?.execute(
            "UPDATE tasks SET source=?2, ext_id=?3, ext_url=?4 WHERE id=?1",
            params![id, source, ext_id, ext_url],
        )?;
        self.event(Some(id), None, "ticket_created", &format!("{source} #{ext_id}"))?;
        let status = self.task(id)?.status;
        if matches!(status.as_str(), "merged" | "no_change") {
            self.enqueue_report(id, &status)?;
        }
        Ok(())
    }

    /// Set (or, with an empty string / zero, clear) the task's model, budget and labels.
    pub fn set_options(
        &self,
        id: &str,
        model: Option<&str>,
        max_budget_usd: Option<f64>,
        labels: Option<&[String]>,
    ) -> Result<Task> {
        let t = self.task(id)?;
        let c = self.conn()?;
        if let Some(m) = model {
            let m = m.trim();
            c.execute("UPDATE tasks SET model=?2 WHERE id=?1", params![t.id, (!m.is_empty()).then_some(m)])?;
        }
        if let Some(b) = max_budget_usd {
            if !b.is_finite() || b < 0.0 {
                bail!("budget must be a positive amount in USD (0 clears it)");
            }
            c.execute("UPDATE tasks SET max_budget_usd=?2 WHERE id=?1", params![t.id, (b > 0.0).then_some(b)])?;
        }
        if let Some(l) = labels {
            let clean: Vec<String> = l.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
            c.execute("UPDATE tasks SET labels=?2 WHERE id=?1", params![t.id, serde_json::to_string(&clean)?])?;
        }
        c.execute("UPDATE tasks SET updated_at=?2 WHERE id=?1", params![t.id, now()])?;
        self.task(&t.id)
    }

    /// Set where the task runs (None: automatic) and why. Unless it is running, the record of where
    /// its last attempt ran is cleared.
    pub fn set_execution(&self, id: &str, execution: Option<&str>, reason: Option<&str>) -> Result<Task> {
        let t = self.task(id)?;
        self.conn()?.execute(
            "UPDATE tasks SET execution=?2, execution_reason=?3, updated_at=?4,
             ran_on=CASE WHEN status='running' THEN ran_on END,
             ran_reason=CASE WHEN status='running' THEN ran_reason END WHERE id=?1",
            params![t.id, execution, reason, now()],
        )?;
        self.task(&t.id)
    }

    /// Cache the complexity of a task and why; None has it estimated again.
    pub fn set_complexity(&self, id: &str, complexity: Option<(Tier, &str)>) -> Result<Task> {
        let t = self.task(id)?;
        self.conn()?.execute(
            "UPDATE tasks SET complexity=?2, complexity_reason=?3, updated_at=?4 WHERE id=?1",
            params![t.id, complexity.map(|c| c.0.name()), complexity.map(|c| c.1), now()],
        )?;
        self.task(&t.id)
    }

    /// Learn from an attempt run on an automatically chosen model; its cost is what that model took.
    pub fn record_outcome(&self, task: &str, run: &AutoRun, success: bool) -> Result<()> {
        self.conn()?.execute(
            "INSERT OR REPLACE INTO outcomes(task_id,attempt,complexity,model,success,cost_usd,created_at)
             VALUES(?1,?2,?3,?4,?5,
                (SELECT COALESCE(SUM(cost_usd), 0.0) FROM costs
                 WHERE task_id=?1 AND attempt=?2 AND COALESCE(model, '')=?4), ?6)",
            params![task, run.run, run.complexity.name(), run.model, success, now()],
        )?;
        Ok(())
    }

    /// Success rate and average cost by complexity and model.
    pub fn model_stats(&self) -> Result<Vec<ModelStats>> {
        let c = self.conn()?;
        let mut st = c.prepare(
            "SELECT complexity, model, COUNT(*), SUM(success), AVG(cost_usd) FROM outcomes
             GROUP BY complexity, model
             ORDER BY CASE complexity WHEN 'simple' THEN 0 WHEN 'standard' THEN 1 ELSE 2 END, model",
        )?;
        let rows = st.query_map([], |r| {
            Ok(ModelStats {
                complexity: r.get(0)?,
                model: r.get(1)?,
                runs: r.get(2)?,
                successes: r.get(3)?,
                avg_cost: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Record where the current attempt runs.
    pub fn set_ran(&self, id: &str, ran_on: &str, reason: &str) -> Result<()> {
        self.conn()?.execute(
            "UPDATE tasks SET ran_on=?2, ran_reason=?3, updated_at=?4 WHERE id=?1",
            params![id, ran_on, reason, now()],
        )?;
        Ok(())
    }

    /// Record what an agent attempt cost.
    pub fn add_cost(&self, id: &str, attempt: i64, model: Option<&str>, cost: f64) -> Result<()> {
        let c = self.conn()?;
        c.execute(
            "INSERT INTO costs(task_id,attempt,model,cost_usd,created_at) VALUES(?1,?2,?3,?4,?5)",
            params![id, attempt, model, cost, now()],
        )?;
        c.execute("UPDATE tasks SET cost_usd=cost_usd+?2 WHERE id=?1", params![id, cost])?;
        Ok(())
    }

    /// Total agent spend (USD) in the last `hours` hours (or ever, with None).
    pub fn spend(&self, hours: Option<i64>) -> Result<f64> {
        let c = self.conn()?;
        let v: Option<f64> = match hours {
            Some(h) => {
                let since = (chrono::Utc::now() - chrono::Duration::hours(h))
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                c.query_row("SELECT SUM(cost_usd) FROM costs WHERE created_at >= ?1", [since], |r| r.get(0))?
            }
            None => c.query_row("SELECT SUM(cost_usd) FROM costs", [], |r| r.get(0))?,
        };
        Ok(v.unwrap_or(0.0))
    }

    fn enqueue_report(&self, task_id: &str, status: &str) -> Result<()> {
        let Some(event) = report_event(status) else { return Ok(()) };
        let c = self.conn()?;
        let row: Option<(Option<String>, Option<String>)> = c
            .query_row("SELECT source, train_id FROM tasks WHERE id=?1", [task_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((Some(_), train)) = row {
            c.execute(
                "INSERT INTO outbox(task_id,event,train_id,created_at) VALUES(?1,?2,?3,?4)",
                params![task_id, event, train, now()],
            )?;
        }
        Ok(())
    }

    /// Reports not delivered yet whose retry delay (1, 2, 4... minutes) has passed.
    pub fn outbox_due(&self, max_attempts: i64) -> Result<Vec<OutboxItem>> {
        let c = self.conn()?;
        let mut st = c.prepare(
            "SELECT id,task_id,event,train_id,attempts,last_error,created_at,last_attempt_at FROM outbox
             WHERE sent_at IS NULL AND attempts < ?1 ORDER BY id",
        )?;
        let now = chrono::Utc::now();
        let rows = st
            .query_map([max_attempts], |r| {
                Ok((
                    OutboxItem {
                        id: r.get(0)?,
                        task_id: r.get(1)?,
                        event: r.get(2)?,
                        train_id: r.get(3)?,
                        attempts: r.get(4)?,
                        last_error: r.get(5)?,
                        created_at: r.get(6)?,
                    },
                    r.get::<_, Option<String>>(7)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter(|(item, last)| {
                let Some(last) = last.as_deref().and_then(|l| chrono::DateTime::parse_from_rfc3339(l).ok()) else {
                    return true;
                };
                let wait = chrono::Duration::minutes(1 << item.attempts.clamp(0, 10));
                now.signed_duration_since(last) >= wait
            })
            .map(|(item, _)| item)
            .collect())
    }

    pub fn outbox_done(&self, id: i64, note: Option<&str>) -> Result<()> {
        self.conn()?.execute("UPDATE outbox SET sent_at=?2, last_error=?3 WHERE id=?1", params![id, now(), note])?;
        Ok(())
    }

    pub fn outbox_failed(&self, id: i64, error: &str) -> Result<()> {
        self.conn()?.execute(
            "UPDATE outbox SET attempts=attempts+1, last_attempt_at=?2, last_error=?3 WHERE id=?1",
            params![id, now(), error],
        )?;
        Ok(())
    }

    /// (pending, failed permanently) report counts.
    pub fn outbox_counts(&self, max_attempts: i64) -> Result<(i64, i64)> {
        let c = self.conn()?;
        let pending =
            c.query_row("SELECT COUNT(*) FROM outbox WHERE sent_at IS NULL AND attempts < ?1", [max_attempts], |r| {
                r.get(0)
            })?;
        let dead =
            c.query_row("SELECT COUNT(*) FROM outbox WHERE sent_at IS NULL AND attempts >= ?1", [max_attempts], |r| {
                r.get(0)
            })?;
        Ok((pending, dead))
    }

    pub fn outbox_failures(&self, limit: usize) -> Result<Vec<OutboxItem>> {
        let c = self.conn()?;
        let mut st = c.prepare(
            "SELECT id,task_id,event,train_id,attempts,last_error,created_at FROM outbox
             WHERE sent_at IS NULL AND attempts > 0 ORDER BY id DESC LIMIT ?1",
        )?;
        Ok(st
            .query_map([limit as i64], |r| {
                Ok(OutboxItem {
                    id: r.get(0)?,
                    task_id: r.get(1)?,
                    event: r.get(2)?,
                    train_id: r.get(3)?,
                    attempts: r.get(4)?,
                    last_error: r.get(5)?,
                    created_at: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Fail if [`Store::set_text`] would refuse these changes.
    pub fn check_text(&self, id: &str, title: Option<&str>) -> Result<()> {
        check_text(&self.task(id)?, title)
    }

    /// Change a task's title and/or description (None keeps it), recording the old title. A running
    /// attempt already has its instructions: the change applies to the next one.
    pub fn set_text(&self, id: &str, title: Option<&str>, description: Option<&str>) -> Result<Task> {
        self.edit(id, &TaskEdit { title, description, ..TaskEdit::default() })
    }

    /// Apply several changes to a task at once: all of them, or none if one is refused.
    pub fn edit(&self, id: &str, change: &TaskEdit) -> Result<Task> {
        let mut c = self.conn()?;
        // Everything is checked and written in one transaction.
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = resolve_id(&tx, id)?;
        let t = tx.query_row(&format!("SELECT {TASK_COLS} FROM tasks WHERE id=?1"), [&id], map_task)?;
        if change.title.is_some() || change.description.is_some() {
            check_text(&t, change.title)?;
        }
        if change.max_budget_usd.is_some_and(|b| !b.is_finite() || b < 0.0) {
            bail!("budget must be a positive amount in USD (0 clears it)");
        }
        let title = change.title.map(str::trim).filter(|new| *new != t.title);
        let description = change.description.filter(|new| *new != t.description);
        let priority = change.priority.filter(|new| *new != t.priority);
        let model = change.model.map(str::trim).filter(|new| *new != t.model.as_deref().unwrap_or(""));
        let process = change
            .process
            .map(|p| if p.trim().eq_ignore_ascii_case("auto") { "" } else { p.trim() })
            .filter(|new| *new != t.process.as_deref().unwrap_or(""));
        let budget = change.max_budget_usd.filter(|new| *new != t.max_budget_usd.unwrap_or(0.0));
        let labels: Option<Vec<String>> = change
            .labels
            .as_ref()
            .map(|l| l.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
            .filter(|new| *new != t.labels);
        let parent = match change.parent {
            Some(p) => {
                let new = match p.map(str::trim).filter(|p| !p.is_empty()) {
                    Some(p) => Some(resolve_id(&tx, p)?),
                    None => None,
                };
                (new != t.parent_id).then_some(new)
            }
            None => None,
        };
        let depends_on = match &change.depends_on {
            Some(list) => {
                let mut new = vec![];
                for dep in list.iter().map(|d| d.trim()).filter(|d| !d.is_empty()) {
                    new.push(resolve_id(&tx, dep)?);
                }
                new.sort();
                new.dedup();
                let mut old = t.depends_on.clone();
                old.sort();
                (new != old).then_some(new)
            }
            None => None,
        };
        let complexity = match change.complexity.map(str::trim) {
            None => None,
            Some("" | "auto") => t.complexity.is_some().then_some(None),
            Some(c) => {
                let new = Tier::parse(c)
                    .ok_or_else(|| anyhow!("unknown complexity '{c}' (expected simple, standard, hard or auto)"))?;
                (t.complexity.as_deref() != Some(new.name())).then_some(Some(new))
            }
        };
        // An estimate made from the old text no longer holds; one set by the user does.
        let stale = complexity.is_none()
            && (title.is_some() || description.is_some() || labels.is_some())
            && t.complexity_reason.as_deref().is_some_and(|r| r != SET_BY_USER);
        let changed: Vec<&str> = [
            ("title", title.is_some()),
            ("description", description.is_some()),
            ("priority", priority.is_some()),
            ("model", model.is_some()),
            ("budget", budget.is_some()),
            ("process", process.is_some()),
            ("labels", labels.is_some()),
            ("parent", parent.is_some()),
            ("dependencies", depends_on.is_some()),
            ("complexity", complexity.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, changed)| changed.then_some(name))
        .collect();
        let Some((last, rest)) = changed.split_last() else { return Ok(t) };
        let what = if rest.is_empty() { last.to_string() } else { format!("{} and {last}", rest.join(", ")) };
        let stamp = now();
        tx.execute(
            "UPDATE tasks SET title=COALESCE(?2, title), description=COALESCE(?3, description), updated_at=?4
             WHERE id=?1",
            params![id, title, description, stamp],
        )?;
        if let Some(p) = priority {
            tx.execute("UPDATE tasks SET priority=?2 WHERE id=?1", params![id, p])?;
        }
        if let Some(m) = model {
            tx.execute("UPDATE tasks SET model=?2 WHERE id=?1", params![id, (!m.is_empty()).then_some(m)])?;
        }
        if let Some(p) = process {
            tx.execute("UPDATE tasks SET process=?2 WHERE id=?1", params![id, (!p.is_empty()).then_some(p)])?;
        }
        if let Some(b) = budget {
            tx.execute("UPDATE tasks SET max_budget_usd=?2 WHERE id=?1", params![id, (b > 0.0).then_some(b)])?;
        }
        if let Some(l) = &labels {
            tx.execute("UPDATE tasks SET labels=?2 WHERE id=?1", params![id, serde_json::to_string(l)?])?;
        }
        if complexity.is_some() || stale {
            let new = complexity.flatten();
            tx.execute(
                "UPDATE tasks SET complexity=?2, complexity_reason=?3 WHERE id=?1",
                params![id, new.map(Tier::name), new.map(|_| SET_BY_USER)],
            )?;
        }
        if complexity.is_some() {
            // The user's word replaces what failures and reviews added to it.
            tx.execute(
                "UPDATE tasks SET recovery=json_remove(recovery, '$.escalation', '$.recommended', '$.quality_failed')
                 WHERE id=?1",
                [&id],
            )?;
        }
        let linked = parent.is_some() || depends_on.is_some();
        if linked {
            apply_links(&tx, &id, parent.as_ref().map(|p| p.as_deref()), depends_on.as_deref())?;
        }
        tx.execute(
            "INSERT INTO events(task_id,event,details,created_at) VALUES(?1,'edited',?2,?3)",
            params![id, format!("{what} changed; old title: {}", t.title), stamp],
        )?;
        tx.commit()?;
        if linked {
            self.event(Some(&id), None, "linked", &links_note(&self.task(&id)?))?;
            self.refresh_epics(&id)?;
        }
        if process.is_some() {
            self.drop_approval(&id)?;
        }
        self.task(&id)
    }

    /// Set (Some(Some(n))) or clear (Some(None)) the scheduling priority.
    pub fn set_priority(&self, id: &str, priority: Option<i64>) -> Result<Task> {
        let t = self.task(id)?;
        self.conn()?
            .execute("UPDATE tasks SET priority=?2, updated_at=?3 WHERE id=?1", params![t.id, priority, now()])?;
        self.task(&t.id)
    }

    pub fn set_account(&self, id: &str, account: Option<&str>) -> Result<()> {
        self.conn()?.execute("UPDATE tasks SET account=?2 WHERE id=?1", params![id, account])?;
        Ok(())
    }

    pub fn set_start(&self, id: &str, start: &str) -> Result<()> {
        self.conn()?.execute("UPDATE tasks SET start_commit=?2 WHERE id=?1", params![id, start])?;
        Ok(())
    }

    pub fn set_head(&self, id: &str, head: &str) -> Result<()> {
        self.conn()?.execute("UPDATE tasks SET head_commit=?2 WHERE id=?1", params![id, head])?;
        Ok(())
    }

    /// Record the files the task's branch changes; they are added to its `touched_files` too.
    pub fn set_files(&self, id: &str, files: &[String]) -> Result<()> {
        let t = self.task(id)?;
        let mut touched = t.touched_files;
        touched.extend_from_slice(files);
        touched.sort();
        touched.dedup();
        self.conn()?.execute(
            "UPDATE tasks SET files=?2, touched_files=?3 WHERE id=?1",
            params![t.id, serde_json::to_string(files)?, serde_json::to_string(&touched)?],
        )?;
        Ok(())
    }

    /// Record that a completed task's branch now goes from `start` to `head`. False if the task is
    /// no longer completed.
    pub fn set_rebased(&self, id: &str, start: &str, head: &str) -> Result<bool> {
        let n = self.conn()?.execute(
            "UPDATE tasks SET start_commit=?2, head_commit=?3, updated_at=?4 WHERE id=?1 AND status='completed'",
            params![id, start, head, now()],
        )?;
        Ok(n == 1)
    }

    pub fn set_train(&self, id: &str, train: &str) -> Result<()> {
        self.conn()?.execute("UPDATE tasks SET train_id=?2 WHERE id=?1", params![id, train])?;
        Ok(())
    }

    /// Ask a running task to stop, or cancel a queued task immediately.
    pub fn request_cancel(&self, id: &str) -> Result<Task> {
        let t = self.task(id)?;
        match t.status.as_str() {
            "running" => {
                self.conn()?
                    .execute("UPDATE tasks SET cancel_requested=1, updated_at=?2 WHERE id=?1", params![t.id, now()])?;
                self.event(Some(&t.id), None, "cancel_requested", "")?;
                self.task(&t.id)
            }
            "backlog" | "ready" => self.transition(&t.id, "cancelled", Some("cancelled by user")),
            // Its delicate changes wait for an approval that the user does not give.
            "completed" if t.recovery.open_question().is_some() => {
                self.transition_requeuing(&t.id, "failed", Some("its delicate changes were not approved"))?;
                self.transition(&t.id, "cancelled", Some("closed by user: its delicate changes were not approved"))
            }
            "failed" => {
                let why = match t.last_error.as_deref() {
                    Some(e) => format!("closed by user after failure: {e}"),
                    None => "closed by user after failure".into(),
                };
                self.transition(&t.id, "cancelled", Some(&why))
            }
            s => bail!("task {} is '{}' and cannot be cancelled", t.id, s),
        }
    }

    pub fn cancel_requested(&self, id: &str) -> bool {
        self.conn()
            .and_then(|c| {
                Ok(c.query_row("SELECT cancel_requested FROM tasks WHERE id=?1", [id], |r| r.get::<_, i64>(0))
                    .optional()?)
            })
            .map(|v| v == Some(1))
            .unwrap_or(false)
    }

    pub fn counts(&self) -> Result<Vec<(String, i64)>> {
        let c = self.conn()?;
        STATUSES
            .iter()
            .map(|s| {
                let n: i64 = c.query_row("SELECT COUNT(*) FROM tasks WHERE status=?1", [s], |r| r.get(0))?;
                Ok((s.to_string(), n))
            })
            .collect()
    }

    pub fn count(&self, status: &str) -> Result<i64> {
        Ok(self.conn()?.query_row("SELECT COUNT(*) FROM tasks WHERE status=?1", [status], |r| r.get(0))?)
    }

    pub fn events(&self, task: Option<&str>, limit: usize) -> Result<Vec<Event>> {
        let c = self.conn()?;
        let cols = "id,task_id,train_id,event,details,created_at";
        let rows = match task {
            Some(t) => c
                .prepare(&format!("SELECT {cols} FROM events WHERE task_id=?1 ORDER BY id DESC LIMIT ?2"))?
                .query_map(params![t, limit as i64], event_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            None => c
                .prepare(&format!("SELECT {cols} FROM events ORDER BY id DESC LIMIT ?1"))?
                .query_map(params![limit as i64], event_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        };
        Ok(rows)
    }

    /// Id of the newest event (0 without any).
    pub fn last_event(&self) -> Result<i64> {
        Ok(self.conn()?.query_row("SELECT COALESCE(MAX(id), 0) FROM events", [], |r| r.get(0))?)
    }

    /// The first `limit` events after event `id`, oldest first.
    pub fn events_after(&self, id: i64, limit: usize) -> Result<Vec<Event>> {
        let c = self.conn()?;
        let mut q = c.prepare(
            "SELECT id,task_id,train_id,event,details,created_at FROM events WHERE id>?1 ORDER BY id LIMIT ?2",
        )?;
        Ok(q.query_map(params![id, limit as i64], event_row)?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn create_train(&self, id: &str, branch: &str, base: &str, parent: Option<&str>) -> Result<()> {
        self.conn()?.execute(
            "INSERT INTO trains(id,branch,status,base_commit,parent,created_at) VALUES(?1,?2,'running',?3,?4,?5)",
            params![id, branch, base, parent, now()],
        )?;
        self.event(None, Some(id), "train_started", branch)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish_train(
        &self,
        id: &str,
        status: &str,
        head: Option<&str>,
        accepted: &[String],
        rejected: &[String],
        pr_url: Option<&str>,
        details: &str,
    ) -> Result<()> {
        self.conn()?.execute(
            "UPDATE trains SET status=?2, head_commit=?3, accepted=?4, rejected=?5, pr_url=?6, details=?7, finished_at=?8 WHERE id=?1",
            params![
                id,
                status,
                head,
                serde_json::to_string(accepted)?,
                serde_json::to_string(rejected)?,
                pr_url,
                details,
                now()
            ],
        )?;
        self.event(None, Some(id), &format!("train_{status}"), details)?;
        Ok(())
    }

    pub fn trains(&self, limit: usize) -> Result<Vec<Train>> {
        let c = self.conn()?;
        let mut st = c.prepare(
            "SELECT id,branch,status,base_commit,head_commit,accepted,rejected,pr_url,details,created_at,finished_at,parent,pull
             FROM trains ORDER BY created_at DESC, rowid DESC LIMIT ?1",
        )?;
        Ok(st.query_map([limit as i64], map_train)?.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn train(&self, id: &str) -> Result<Train> {
        let c = self.conn()?;
        let mut st = c.prepare(
            "SELECT id,branch,status,base_commit,head_commit,accepted,rejected,pr_url,details,created_at,finished_at,parent,pull
             FROM trains WHERE id LIKE ?1 || '%' LIMIT 2",
        )?;
        let mut found = st.query_map([id], map_train)?.collect::<rusqlite::Result<Vec<_>>>()?;
        match found.len() {
            0 => Err(anyhow!("unknown train '{id}'")),
            1 => Ok(found.remove(0)),
            _ => Err(anyhow!("train id prefix '{id}' is ambiguous")),
        }
    }

    pub fn set_train_status(&self, id: &str, status: &str, note: &str) -> Result<()> {
        self.conn()?.execute("UPDATE trains SET status=?2 WHERE id=?1", params![id, status])?;
        self.event(None, Some(id), &format!("train_{status}"), note)?;
        Ok(())
    }

    /// Replace the candidate of a train rebuilt on a newer base; it is no longer stacked on another.
    pub fn rebuild_train(
        &self,
        id: &str,
        base: &str,
        head: &str,
        accepted: &[String],
        rejected: &[String],
        details: &str,
    ) -> Result<()> {
        self.conn()?.execute(
            "UPDATE trains SET base_commit=?2, head_commit=?3, accepted=?4, rejected=?5, details=?6, parent=NULL WHERE id=?1",
            params![id, base, head, serde_json::to_string(accepted)?, serde_json::to_string(rejected)?, details],
        )?;
        self.event(None, Some(id), "train_rebuilt", details)?;
        Ok(())
    }

    pub fn set_train_pr(&self, id: &str, url: &str) -> Result<()> {
        self.conn()?.execute("UPDATE trains SET pr_url=?2 WHERE id=?1", params![id, url])?;
        Ok(())
    }

    /// Change what is known about the pull request of a train, and return it.
    pub fn update_pull(&self, id: &str, change: impl FnOnce(&mut Pull)) -> Result<Pull> {
        // The scheduler and the dashboard may change it at the same time.
        let mut c = self.conn()?;
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let old: Option<String> = tx.query_row("SELECT pull FROM trains WHERE id=?1", [id], |r| r.get(0))?;
        let mut pull: Pull = old.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        change(&mut pull);
        tx.execute("UPDATE trains SET pull=?2 WHERE id=?1", params![id, serde_json::to_string(&pull)?])?;
        tx.commit()?;
        Ok(pull)
    }

    /// The candidate of a train moved on to `head`, which holds the work of `accepted`.
    pub fn advance_train(&self, id: &str, base: &str, head: &str, accepted: &[String], note: &str) -> Result<()> {
        self.conn()?.execute(
            "UPDATE trains SET base_commit=?2, head_commit=?3, accepted=?4, details=details||'; '||?5 WHERE id=?1",
            params![id, base, head, serde_json::to_string(accepted)?, note],
        )?;
        Ok(())
    }

    /// Details of the newest event of this kind recorded for a train.
    pub fn last_train_event(&self, id: &str, kind: &str) -> Result<Option<String>> {
        Ok(self
            .conn()?
            .query_row(
                "SELECT details FROM events WHERE train_id=?1 AND event=?2 ORDER BY id DESC LIMIT 1",
                params![id, kind],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Mark trains left running by a crashed process as interrupted.
    pub fn recover_trains(&self) -> Result<usize> {
        Ok(self
            .conn()?
            .execute("UPDATE trains SET status='interrupted', finished_at=?1 WHERE status='running'", params![now()])?)
    }
}

/// An event from the columns `id,task_id,train_id,event,details,created_at`.
fn event_row(r: &Row<'_>) -> rusqlite::Result<Event> {
    Ok(Event {
        id: r.get(0)?,
        task_id: r.get(1)?,
        train_id: r.get(2)?,
        kind: r.get(3)?,
        details: r.get(4)?,
        created_at: r.get(5)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(&d.path().join("s.sqlite3")).unwrap();
        (d, s)
    }

    #[test]
    fn concurrent_changes_of_what_is_known_about_a_task_are_all_kept() {
        let (_d, s) = store();
        let id = s.add_task("t", "", true).unwrap().id;
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| (0..25).for_each(|_| s.update_recovery(&id, |r| r.reviews += 1).unwrap()));
            }
        });
        assert_eq!(s.task(&id).unwrap().recovery.reviews, 100);
    }

    #[test]
    fn a_question_is_answered_once() {
        let (_d, s) = store();
        let id = s.add_task("t", "", true).unwrap().id;
        assert!(s.claim(&id).unwrap());
        s.ask(&id, "CSV or JSON?").unwrap();
        let answered: usize = std::thread::scope(|scope| {
            let all: Vec<_> = (0..8).map(|n| (n, scope.spawn(|| s.answer(&id, "x").is_ok()))).collect();
            all.into_iter().map(|(_, t)| usize::from(t.join().unwrap())).sum()
        });
        assert_eq!(answered, 1);
    }

    #[test]
    fn asking_for_changes_queues_finished_work_once() {
        let (_d, s) = store();
        let id = s.add_task("t", "", true).unwrap().id;
        assert!(s.claim(&id).unwrap());
        s.transition(&id, "completed", None).unwrap();
        s.update_recovery(&id, |r| (r.judge_fixes, r.reviews) = (1, 2)).unwrap();
        assert!(s.ask_changes(&id, "completed", "  ", true, |_| ()).is_err(), "nothing to change");
        let fix = |r: &mut Recovery| r.fix = Some(FixStep { by_user: true, ..Default::default() });
        let t = s.ask_changes(&id, "completed", "Use CSV", true, fix).unwrap();
        assert_eq!((t.status.as_str(), t.recovery.judge_fixes, t.recovery.reviews), ("ready", 0, 0));
        let asked = t.recovery.questions.last().unwrap();
        assert_eq!((asked.step.as_str(), asked.answer.as_str()), (COMMENTS, "Use CSV"));
        assert!(t.recovery.open_question().is_none());
        // It moved on meanwhile.
        assert!(s.ask_changes(&id, "completed", "again", true, |_| ()).is_err());
        // Only this way back: a checked task is not queued again as it is.
        assert!(!transition_allowed("completed", "ready"));
    }

    #[test]
    fn a_message_is_taken_only_while_an_agent_can_still_get_it() {
        let (_d, s) = store();
        let id = s.add_task("t", "", true).unwrap().id;
        let refused = |why: &str| {
            let e = s.tell_agent(&id, "x").unwrap_err().to_string();
            assert!(e.contains(why), "{e}");
        };
        refused("no agent works on it now");
        assert!(s.claim(&id).unwrap());
        s.set_ran(&id, crate::cloud::CLOUD, "").unwrap();
        refused("in the cloud");
        s.set_ran(&id, "local", "").unwrap();
        s.tell_agent(&id, " one ").unwrap();
        assert!(s.has_messages(&id) && !s.hang_up(&id).unwrap(), "it cannot be done now");
        let ids = s.task(&id).unwrap().recovery.unread_ids();
        s.read_messages(&id, &ids, true).unwrap();
        assert!(!s.has_messages(&id) && s.hang_up(&id).unwrap());
        refused(HUNG_UP);
        // The next run takes messages again.
        s.put_off(&id, "x").unwrap();
        assert!(s.claim(&id).unwrap());
        s.tell_agent(&id, "two").unwrap();
        let t = s.task(&id).unwrap();
        assert_eq!((t.recovery.messages[0].text.as_str(), t.recovery.unread().count()), ("one", 1));
        s.ask(&id, "CSV or JSON?").unwrap();
        refused("answer that instead");
    }

    #[test]
    fn a_run_ends_or_gets_the_message_never_neither() {
        let (_d, s) = store();
        for _ in 0..25 {
            let id = s.add_task("t", "", true).unwrap().id;
            assert!(s.claim(&id).unwrap());
            let (sent, ended) = std::thread::scope(|scope| {
                let sent = scope.spawn(|| s.tell_agent(&id, "x").is_ok());
                (scope.spawn(|| s.hang_up(&id).unwrap()).join().unwrap(), sent.join().unwrap())
            });
            assert_ne!(sent, ended);
        }
    }

    #[test]
    fn runs_that_are_put_off_do_not_count() {
        let (_d, s) = store();
        let id = s.add_task("t", "", true).unwrap().id;
        let run = || {
            assert!(s.claim(&id).unwrap());
            s.task(&id).unwrap()
        };
        run();
        let t = s.put_off(&id, "no account has usage left").unwrap();
        assert_eq!((t.status.as_str(), t.attempts, t.previous_failure()), ("ready", 0, None));
        assert_eq!(t.last_error.as_deref(), Some("no account has usage left"));
        run();
        s.transition(&id, "ready", Some("the check failed")).unwrap();
        // Put off twice: the agent is still told how the run that counted ended.
        for why in ["usage limit", "interrupted"] {
            assert_eq!(run().attempts, 2);
            let t = s.put_off(&id, why).unwrap();
            assert_eq!((t.attempts, t.previous_failure()), (1, Some("the check failed")));
        }
        assert_eq!(run().previous_failure(), Some("the check failed"));
        let t = s.transition(&id, "failed", Some("another failure")).unwrap();
        assert_eq!((t.attempts, t.previous_failure()), (2, Some("another failure")));
    }

    #[test]
    fn transitions_are_constrained() {
        assert!(transition_allowed("backlog", "ready"));
        assert!(transition_allowed("ready", "running"));
        assert!(transition_allowed("completed", "failed"));
        assert!(!transition_allowed("backlog", "completed"));
        assert!(!transition_allowed("integrable", "running"));
    }

    #[test]
    fn task_lifecycle_and_prefix_lookup() {
        let (_d, s) = store();
        let t = s.add_task("Fix bug", "details", false).unwrap();
        assert_eq!(s.task(&t.id[..4]).unwrap().id, t.id);
        assert!(s.transition(&t.id, "completed", None).is_err());
        s.transition(&t.id, "ready", None).unwrap();
        assert!(s.claim(&t.id).unwrap());
        assert!(!s.claim(&t.id).unwrap(), "claim must be exclusive");
        let t2 = s.task(&t.id).unwrap();
        assert_eq!(t2.status, "running");
        assert_eq!(t2.attempts, 1);
        s.request_cancel(&t.id).unwrap();
        assert!(s.cancel_requested(&t.id));
        s.transition(&t.id, "cancelled", Some("stop")).unwrap();
        assert!(!s.cancel_requested(&t.id));
        assert_eq!(s.task(&t.id).unwrap().last_error.as_deref(), Some("stop"));
        assert!(s.events(Some(&t.id), 50).unwrap().len() >= 4);
    }

    #[test]
    fn links_are_validated_and_gate_the_queue() {
        let (_d, s) = store();
        let epic = s.add_task("Epic", "", true).unwrap();
        let a = s.create_task("A", "", true, Some(&epic.id), &[]).unwrap();
        let b = s.create_task("B", "", true, Some(&epic.id[..6]), std::slice::from_ref(&a.id)).unwrap();
        assert_eq!(b.parent_id.as_deref(), Some(epic.id.as_str()));
        assert_eq!(b.depends_on, std::slice::from_ref(&a.id));
        assert_eq!(s.children(&epic.id).unwrap().len(), 2);
        let runnable = || s.runnable().unwrap().into_iter().map(|t| t.id).collect::<Vec<_>>();
        assert_eq!(runnable(), std::slice::from_ref(&a.id));
        assert!(!s.claim(&epic.id).unwrap(), "an epic is never run");

        let before = s.tasks(None).unwrap().len();
        assert!(s.create_task("C", "", true, Some("nope"), &[]).is_err());
        assert!(s.create_task("C", "", true, Some(&epic.id), std::slice::from_ref(&epic.id)).is_err());
        assert_eq!(s.tasks(None).unwrap().len(), before, "invalid links create nothing");
        assert!(s.set_depends_on(&a.id, std::slice::from_ref(&b.id)).is_err());
        assert!(s.set_depends_on(&a.id, std::slice::from_ref(&a.id)).is_err());
        assert!(s.set_parent(&epic.id, Some(&b.id)).is_err());
        assert!(s.set_parent(&a.id, Some(&a.id)).is_err());
        assert!(s.task(&a.id).unwrap().depends_on.is_empty(), "refused changes are rolled back");
        assert_eq!(s.task(&epic.id).unwrap().parent_id, None);

        s.transition(&a.id, "no_change", None).unwrap();
        assert_eq!(runnable(), std::slice::from_ref(&b.id));
        assert!(s.set_parent(&b.id, None).unwrap().parent_id.is_none());
        assert_eq!(s.task(&epic.id).unwrap().derived_status.as_deref(), Some("merged"));
        assert!(s.set_depends_on(&b.id, &[]).unwrap().depends_on.is_empty());
    }

    #[test]
    fn edits_title_and_description_of_unfinished_tasks() {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(&d.path().join("db.sqlite3")).unwrap();
        let t = s.add_task("Old", "before", false).unwrap();
        let edits =
            || s.events(Some(&t.id), 50).unwrap().into_iter().filter(|e| e.kind == "edited").collect::<Vec<_>>();

        let new = s.set_text(&t.id, Some("  New  "), None).unwrap();
        assert_eq!((new.title.as_str(), new.description.as_str()), ("New", "before"));
        assert_eq!(edits()[0].details, "title changed; old title: Old");
        s.set_text(&t.id, Some("New"), Some("before")).unwrap();
        assert_eq!(edits().len(), 1, "nothing changed, nothing recorded");
        assert!(s.set_text(&t.id, Some(" "), Some("lost")).is_err());
        assert_eq!(s.task(&t.id).unwrap().description, "before");

        for to in ["ready", "running", "failed", "cancelled"] {
            s.transition(&t.id, to, None).unwrap();
            assert_eq!(s.set_text(&t.id, None, Some(to)).unwrap().description, to);
        }
        for to in ["completed", "integrable", "merged"] {
            s.transition(&t.id, to, None).unwrap();
            let err = s.set_text(&t.id, Some("Late"), None).unwrap_err().to_string();
            assert!(err.contains("cannot be edited"), "{err}");
        }
        assert_eq!(s.task(&t.id).unwrap().title, "New");
        let other = s.add_task("Solved", "", false).unwrap();
        s.transition(&other.id, "no_change", None).unwrap();
        assert!(s.set_text(&other.id, Some("Late"), None).is_err());
    }

    #[test]
    fn migrates_legacy_schema() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("legacy.sqlite3");
        let c = Connection::open(&p).unwrap();
        c.execute_batch(
            "CREATE TABLE tasks (id TEXT PRIMARY KEY, title TEXT NOT NULL, description TEXT NOT NULL DEFAULT '',
             status TEXT NOT NULL DEFAULT 'backlog', branch TEXT, workspace TEXT, created_at TEXT NOT NULL,
             updated_at TEXT NOT NULL, validation_log TEXT);
             INSERT INTO tasks(id,title,created_at,updated_at) VALUES('abc','old','x','x');",
        )
        .unwrap();
        drop(c);
        let s = Store::open(&p).unwrap();
        assert_eq!(s.task("abc").unwrap().attempts, 0);
    }
}

#[cfg(test)]
mod label_tests {
    use super::{state_label, status_label};

    #[test]
    fn statuses_read_as_labels_and_values_stay() {
        assert_eq!(status_label("completed"), "checked");
        assert_eq!(status_label("integrable"), "validated (not landed)");
        assert_eq!(status_label("merged"), "landed");
        assert_eq!(status_label("no_change"), "nothing to do");
        assert_eq!(status_label("ready"), "ready");
        assert_eq!(state_label("completed -> integrable: train a: b"), "checked -> validated (not landed): train a: b");
        assert_eq!(state_label("something else"), "something else");
    }
}
