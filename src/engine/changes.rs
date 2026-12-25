//! What a task changed, for the user to read, and the corrections they ask for after reading it.

use super::*;
use crate::diff::Range;
use serde::Serialize;

/// The work of a task as it can be read now.
pub struct Changes {
    pub range: Range,
    /// Commit the work is at; with uncommitted files on top if `range.to` is None.
    pub head: String,
}

/// What comments on the work of a task lead to.
#[derive(Debug, Clone, Serialize)]
pub struct Correction {
    /// `approval` (sends it back), `fix` (the agent corrects it), `wait` (not now), `follow-up` (only as
    /// another task) or `none` (there is no work).
    pub how: &'static str,
    pub why: String,
}

impl Engine {
    /// The commit with the task's work, if a run finished it: checked, or turned down after its checks.
    fn finished_work(&self, t: &Task) -> Option<String> {
        if let Some(work) = t.pending_work() {
            return Some(work.to_string());
        }
        let tip = self.branch_tip(t)?;
        let flow = t.recovery.flow.as_ref();
        let known = [t.head_commit.as_ref(), flow.and_then(|f| f.head.as_ref()), flow.and_then(|f| f.refused.as_ref())];
        known.into_iter().flatten().any(|c| *c == tip).then_some(tip)
    }

    fn branch_tip(&self, t: &Task) -> Option<String> {
        gitops::rev(&self.root, &format!("refs/heads/{}", t.branch.as_deref()?)).ok()
    }

    /// The work of `t` against what it started from; None if it has none. Nothing is fetched or changed.
    pub fn changes(&self, t: &Task) -> Result<Option<Changes>> {
        if t.progress.is_some() {
            return Ok(None);
        }
        let ws = t.workspace.as_deref().map(Path::new).filter(|ws| gitops::is_worktree(ws));
        let in_worktree = |ws: &Path| -> Result<Option<Changes>> {
            let head = gitops::rev(ws, "HEAD")?;
            let range = Range { dir: ws.to_path_buf(), from: self.started_from(t, &head)?, to: None };
            Ok(Some(Changes { range, head }))
        };
        let work = match t.status.as_str() {
            "running" if ws.is_some() => return in_worktree(ws.unwrap()),
            "completed" | "integrable" | "merged" => t.head_commit.clone(),
            _ => match self.finished_work(t) {
                Some(work) => Some(work),
                // What a stopped run left and could not commit is work too.
                None => match ws.filter(|ws| gitops::is_dirty(ws).unwrap_or(false)) {
                    Some(ws) => return in_worktree(ws),
                    None => self.branch_tip(t).or_else(|| t.recovery.port.clone()),
                },
            },
        };
        let Some(head) = work else { return Ok(None) };
        if gitops::rev(&self.root, &head).is_err() {
            bail!("the commits of task {} are no longer in this repository", t.id);
        }
        let range = Range { dir: self.root.clone(), from: self.started_from(t, &head)?, to: Some(head.clone()) };
        Ok(Some(Changes { range, head }))
    }

    /// The commit the work in `head` started from.
    fn started_from(&self, t: &Task, head: &str) -> Result<String> {
        if let Some(start) = &t.start_commit
            && gitops::is_ancestor(&self.root, start, head)
        {
            return Ok(start.clone());
        }
        // Work set aside has no start of its own; it may be on top of a candidate that has not landed.
        let base = gitops::rev(&self.root, self.cfg.project.base_ref())?;
        let tip = match self.cfg.integration.chain {
            true => self.chain_parent(&base)?.and_then(|p| p.head_commit).unwrap_or(base),
            false => base,
        };
        gitops::git(&self.root, &["merge-base", &tip, head])
    }

    /// A train is being put together, here or by another process, and may be taking any checked task.
    fn train_at_work(&self) -> Result<bool> {
        Ok(self.train_running() || self.store.trains(50)?.iter().any(|t| t.status == "running"))
    }

    /// What asking for changes in the work of `t` would do now.
    pub fn correction(&self, t: &Task) -> Result<Correction> {
        let c = |how, why: &str| Ok(Correction { how, why: why.to_string() });
        let asked = t.recovery.open_question();
        if t.progress.is_some() {
            return c("none", "It is an epic: look at its subtasks.");
        }
        if t.status != "integrable" && asked.is_some_and(|q| !q.step.is_empty()) {
            return c("approval", "It waits for your approval. Your comments send it back to the agent.");
        }
        if asked.is_some_and(|q| q.step.is_empty()) {
            return c("wait", "Its agent asked you something. Answer that first; your comments are kept.");
        }
        match t.status.as_str() {
            "running" => c("wait", "An agent is working on it. Your comments are kept until it ends."),
            "integrable" => {
                let train = t.train_id.as_deref().unwrap_or("?");
                let why = format!(
                    "Its work is already in train {train} with other work, so it cannot be corrected in place. \
                     Your comments can become a follow-up task."
                );
                c("follow-up", &why)
            }
            "merged" => c("follow-up", "Its work has landed. Your comments can become a follow-up task."),
            "completed" if self.train_at_work()? => {
                c("wait", "A train is running and may be taking it. Try again when it ends; your comments are kept.")
            }
            "backlog" => c("wait", "It is in the backlog. Queue it first; your comments are kept."),
            "ready" if t.repair.is_some() || t.recovery.fix.as_ref().is_some_and(|f| f.check.is_some()) => {
                c("wait", "It is about to be combined with other work. Your comments are kept until that ends.")
            }
            "completed" | "ready" | "failed" | "cancelled" => match self.finished_work(t).is_some() {
                true => c("fix", "The agent corrects this work; then it is checked and judged again."),
                false if t.branch.is_some() => c("fix", "The agent goes on from this work with your comments."),
                false => c("none", "There is no work to correct."),
            },
            _ => c("none", "There is no work to correct."),
        }
    }

    /// The user read the work of a task and wants `changes`: its agent makes them, keeping the work,
    /// and the result is checked and judged like any other. `seen` is the commit they read, if known.
    pub fn request_changes(&self, id: &str, changes: &str, seen: Option<&str>) -> Result<Task> {
        let t = self.store.task(id)?;
        let can = self.correction(&t)?;
        if !matches!(can.how, "approval" | "fix") {
            bail!("task {} cannot be corrected now. {}", t.id, can.why);
        }
        // No train may take the task while it goes back to the queue.
        let _busy = match t.status.as_str() {
            "completed" => match Busy::claim(&self.train_busy) {
                None => bail!("an integration train is running; try again when it finishes"),
                busy => busy,
            },
            _ => None,
        };
        let _g = self.git_lock.lock().unwrap();
        let t = self.store.task(&t.id)?;
        if let Some(seen) = seen
            && self.changes(&t)?.is_none_or(|c| c.head != seen)
        {
            bail!("the work of task {} changed since you read it: look at it again", t.id);
        }
        if can.how == "approval" {
            drop(_g);
            return self.decide(&t.id, Some(changes));
        }
        if self.limits_for(&t).0.budget_usd.is_some_and(|left| left <= 0.0) {
            bail!("the budget of task {} is spent: raise it first, then ask for changes", t.id);
        }
        let Some(work) = self.finished_work(&t) else {
            // Unfinished work: a full attempt goes on with it, and is told in its prompt.
            let task = self.store.ask_changes(&t.id, &t.status, changes, false, |r| r.session = None)?;
            drop(_g);
            return if task.status == "ready" { Ok(task) } else { self.retry(&task.id, false) };
        };
        // The run replaces the branch.
        gitops::git(&self.root, &["update-ref", &format!("refs/heads/forgetrain/prev-{}", t.id), &work])?;
        let failure = Failure {
            why: t.previous_failure().unwrap_or_default().to_string(),
            output: t.recovery.output.clone(),
            ..Default::default()
        };
        let failure = failure.describe();
        let changes = changes.trim();
        self.store.ask_changes(&t.id, &t.status, changes, true, |r| match &mut r.fix {
            Some(f) if f.check.is_none() => {
                f.instruction.push_str(&format!("\n\nThe user also read the work and asks for this:\n{changes}"));
            }
            fix => {
                *fix = Some(FixStep { work, instruction: changes.into(), failure, by_user: true, ..Default::default() })
            }
        })
    }
}
