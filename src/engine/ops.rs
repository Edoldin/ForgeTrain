//! Maintenance operations a user asks for (dashboard buttons, CLI): smart retry, re-integration
//! without an agent, manual landing and the removal of merged branches.

use super::{Busy, Engine, is_pending, short};
use crate::gitops;
use crate::procs;
use crate::store::{Task, Train};
use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// How a train words the rejection of a task that does not merge.
pub(super) const MERGE_CONFLICT: &str = "merge conflict with the base";

/// The best way to retry a task, and what else is possible.
#[derive(Debug, Clone, Serialize)]
pub struct RetryAdvice {
    /// The suggested task action: `reintegrate`, `retry-keep-branch`, `retry-fresh`, or `retry`
    /// when there is no branch to keep or discard.
    pub action: &'static str,
    pub reason: String,
    /// It was rejected for a merge conflict.
    pub conflict: bool,
    /// It has a branch that re-integration can try.
    pub can_reintegrate: bool,
}

/// A task put back to work, and how.
#[derive(Debug, Clone)]
pub struct Retried {
    pub task: Task,
    /// One line saying what was chosen, e.g. "keeping the branch: ...".
    pub chosen: String,
}

/// What happened to one task of a bulk action.
#[derive(Debug, Clone, Serialize)]
pub struct BulkResult {
    pub id: String,
    pub ok: bool,
    /// The action taken (or tried).
    pub action: String,
    pub message: String,
}

/// Work waiting to land, when there is so much that no new agent run starts.
#[derive(Debug, Clone, Serialize)]
pub struct Unlanded {
    /// Tasks that are integrable but not landed.
    pub count: usize,
    pub max: usize,
    /// The newest candidate holding some of them; landing it by hand lands those below it too.
    pub train: Option<String>,
    /// Why no new run starts.
    pub reason: String,
}

/// A file worth adding to `integration.union_files`.
#[derive(Debug, Clone, Serialize)]
pub struct UnionSuggestion {
    pub path: String,
    /// Conflicts it caused, all with both sides only adding lines.
    pub conflicts: i64,
}

/// Merged ForgeTrain branches and worktrees: those that would be removed, or those that were.
#[derive(Debug, Clone, Default, Serialize)]
pub struct CleanReport {
    pub local_branches: Vec<String>,
    pub remote_branches: Vec<String>,
    pub worktrees: Vec<String>,
    pub warnings: Vec<String>,
    pub total: usize,
}

/// Who a ForgeTrain branch belongs to, when that owner no longer needs it.
struct Finished<'a> {
    task: Option<&'a Task>,
    train: Option<&'a Train>,
    /// Commit known to have landed (the base may have changed the same lines since).
    landed_head: Option<&'a str>,
}

struct Survey {
    base: String,
    tasks: Vec<Task>,
    trains: Vec<Train>,
}

impl Survey {
    fn in_base(&self, root: &Path, commit: &str) -> bool {
        gitops::rev(root, commit).is_ok() && gitops::already_contains(root, &self.base, commit)
    }

    /// None for branches that must stay: unknown ones, and those of work that is not finished.
    /// Failed and cancelled tasks keep theirs, as they can be retried.
    fn finished(&self, root: &Path, branch: &str) -> Option<Finished<'_>> {
        if let Some(id) = branch.strip_prefix("forgetrain/task-") {
            let t = self.tasks.iter().find(|t| t.id == id)?;
            let done = match t.status.as_str() {
                "merged" | "no_change" => true,
                // About to be marked merged: its work is in the base already.
                "completed" | "integrable" => t.head_commit.as_deref().is_some_and(|h| self.in_base(root, h)),
                _ => false,
            };
            let landed = t.status == "merged"
                && t.train_id
                    .as_ref()
                    .is_some_and(|id| self.trains.iter().any(|x| &x.id == id && x.status == "landed"));
            let landed_head = t.head_commit.as_deref().filter(|_| landed);
            return done.then_some(Finished { task: Some(t), train: None, landed_head });
        }
        let id = branch.strip_prefix("forgetrain/train-")?;
        let t = self.trains.iter().find(|t| t.id == id)?;
        let waiting =
            |t: &Train| is_pending(&t.status) && !t.head_commit.as_deref().is_some_and(|h| self.in_base(root, h));
        let needed = t.status == "running"
            || waiting(t)
            || self.trains.iter().any(|c| c.parent.as_deref() == Some(id) && (c.status == "running" || waiting(c)));
        let landed_head = t.head_commit.as_deref().filter(|_| t.status == "landed");
        (!needed).then_some(Finished { task: None, train: Some(t), landed_head })
    }

    /// `finished`, and the branch tip has nothing the base lacks.
    fn removable(&self, root: &Path, branch: &str, tip: &str) -> Option<Finished<'_>> {
        self.finished(root, branch).filter(|f| f.landed_head == Some(tip) || self.in_base(root, tip))
    }
}

/// `(commit, branch)` of the ForgeTrain branches listed by a git command printing `commit<TAB>ref`.
fn branch_list(root: &Path, args: &[&str]) -> Result<Vec<(String, String)>> {
    Ok(gitops::git(root, args)?
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter_map(|(sha, r)| Some((sha.to_string(), r.strip_prefix("refs/heads/")?.to_string())))
        .collect())
}

fn local_branches(root: &Path) -> Result<Vec<(String, String)>> {
    branch_list(root, &["for-each-ref", "--format=%(objectname)%09%(refname)", "refs/heads/forgetrain/"])
}

fn remote_branches(root: &Path, remote: &str) -> Result<Vec<(String, String)>> {
    branch_list(root, &["ls-remote", "--heads", remote, "refs/heads/forgetrain/*"])
}

impl Engine {
    // ---------------------------------------------------------------- automatic savers

    /// Set while `integration.max_unlanded` stops new agent runs.
    pub fn unlanded_pause(&self) -> Result<Option<Unlanded>> {
        let max = self.cfg.integration.max_unlanded;
        let count = self.store.count("integrable")? as usize;
        if max == 0 || count <= max {
            return Ok(None);
        }
        let waiting: Vec<Train> = self.store.trains(200)?.into_iter().filter(|t| self.awaits_landing(t)).collect();
        let lands = self.cfg.integration.lands();
        if lands {
            let mut failing = false;
            for t in &waiting {
                for kind in ["land_failed", "auto_merge_failed"] {
                    failing |= self.store.last_train_event(&t.id, kind)?.is_some();
                }
            }
            if !failing {
                return Ok(None);
            }
        }
        let why = if lands { "automatic landing is failing" } else { "land them to continue" };
        Ok(Some(Unlanded {
            count,
            max,
            train: waiting.first().map(|t| t.id.clone()),
            reason: format!("{count} tasks waiting to land (integration.max_unlanded = {max}); {why}"),
        }))
    }

    /// Files to suggest for `integration.union_files` (see `integration.suggest_union_files`): not
    /// merged that way already, by that setting or by git attributes.
    pub fn union_suggestions(&self) -> Result<Vec<UnionSuggestion>> {
        if !self.cfg.integration.suggest_union_files {
            return Ok(vec![]);
        }
        // Paths that would not mean themselves as patterns are left out.
        let mut hot = self.store.additive_conflicts(2)?;
        hot.retain(|(p, _)| !p.starts_with(['!', '[']) && !p.contains(['*', '?', '[', '\\', '\n', '\r']));
        if hot.is_empty() {
            return Ok(vec![]);
        }
        self.write_union_attributes()?;
        let paths: Vec<&str> = hot.iter().map(|(p, _)| p.as_str()).collect();
        let union = gitops::union_merged(&self.root, &self.merge_options(), &paths)?;
        Ok(hot
            .into_iter()
            .filter(|(p, _)| !union.contains(p))
            .map(|(path, conflicts)| UnionSuggestion { path, conflicts })
            .collect())
    }

    /// With `scheduler.skip_blocked`, move the ready tasks that cannot start because of a dependency
    /// (only task `only`, if given) back to the backlog.
    pub(super) fn skip_blocked(&self, only: Option<&str>) -> Result<()> {
        // A train changes several statuses in turn: a task it is about to requeue looks failed.
        if !self.cfg.scheduler.skip_blocked || self.train_running() {
            return Ok(());
        }
        for (id, deps) in self.store.blocked_ready()? {
            if only.is_some_and(|o| o != id) {
                continue;
            }
            self.store.transition(&id, "backlog", None)?;
            let why = format!(
                "moved back to the backlog: it cannot start, as {} failed, was cancelled or is blocked",
                deps.join(", ")
            );
            self.store.event(Some(&id), None, "skipped", &why)?;
        }
        Ok(())
    }

    /// Move the work of a task a train is rejecting (`why`) to the integration tip (or `onto`)
    /// without an agent, so that the next train takes it again. False if that is not possible.
    pub(super) fn auto_reintegrate(&self, tid: &str, t: &Task, onto: Option<&str>, why: &str) -> Result<bool> {
        let moved = self.write_union_attributes().and_then(|_| {
            let _g = self.git_lock.lock().unwrap();
            self.move_to_tip(&self.store.task(&t.id)?, onto)
        });
        match moved {
            Ok(note) => {
                self.store.update_recovery(&t.id, |r| r.reintegrated_run = Some(t.attempts))?;
                let note = format!("{why}; re-validated without an agent: {note}");
                self.store.event(Some(&t.id), Some(tid), "reintegrated", &note)?;
                self.record_files(&t.id)?;
                Ok(true)
            }
            Err(e) => {
                self.store.event(Some(&t.id), Some(tid), "auto_reintegrate_failed", &format!("{e:#}"))?;
                Ok(false)
            }
        }
    }

    // ---------------------------------------------------------------- retry

    /// The dependencies whose work the branch of `t` was started without, although a run starting now
    /// would have it.
    fn stale_dependencies(&self, t: &Task) -> Result<Vec<String>> {
        let (Some(branch), Some(start)) = (&t.branch, &t.start_commit) else { return Ok(vec![]) };
        if !self.cfg.scheduler.fresh_on_stale_start
            || t.depends_on.is_empty()
            || !gitops::branch_exists(&self.root, branch)
        {
            return Ok(vec![]);
        }
        let all = self.store.tasks(None)?;
        let head = gitops::rev(&self.root, &format!("refs/heads/{branch}"))?;
        let missing = self.missing_dependencies(t, &all, &[start, &head]);
        if missing.is_empty() {
            return Ok(vec![]);
        }
        let (tip, _) = self.integration_tip()?;
        let unavailable = self.missing_dependencies(t, &all, &[&tip]);
        Ok(missing.into_iter().filter(|m| !unavailable.contains(m)).map(|(id, _)| id).collect())
    }

    /// For a retry that keeps the branch: if it is stale, keep its work aside and say that the retry
    /// has to start from scratch. Not when that would lose uncommitted changes.
    pub(super) fn set_aside_stale_branch(&self, t: &Task) -> Result<bool> {
        let missing = self.stale_dependencies(t)?;
        let (false, Some(branch), Some(start)) = (missing.is_empty(), &t.branch, &t.start_commit) else {
            return Ok(false);
        };
        if let Some(ws) = t.workspace.as_deref().map(Path::new)
            && gitops::is_worktree(ws)
            && gitops::is_dirty(ws)?
        {
            if !self.cfg.agent.auto_commit {
                return Ok(false);
            }
            gitops::commit_all(ws, "WIP: unfinished work of an earlier ForgeTrain attempt")?;
        }
        let head = gitops::rev(&self.root, &format!("refs/heads/{branch}"))?;
        let mut note =
            format!("retrying from scratch: its branch was started without the work of {}", missing.join(", "));
        if gitops::commits_ahead(&self.root, start, &head)? > 0 {
            let kept = self.keep_work(&t.id, &head)?;
            note.push_str(&format!("; the previous work is kept in branch {kept}"));
        }
        self.store.event(Some(&t.id), None, "fresh_start", &note)?;
        Ok(true)
    }

    /// Dependencies of `t` (the subtasks, for an epic) whose work is in none of `commits`, as
    /// (id, status).
    fn missing_dependencies(&self, t: &Task, all: &[Task], commits: &[&str]) -> Vec<(String, String)> {
        let mut pending: Vec<&str> = t.depends_on.iter().map(String::as_str).collect();
        let mut seen = HashSet::new();
        let mut missing = vec![];
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            let subtasks: Vec<&str> =
                all.iter().filter(|c| c.parent_id.as_deref() == Some(id)).map(|c| c.id.as_str()).collect();
            if !subtasks.is_empty() {
                pending.extend(subtasks);
                continue;
            }
            let Some(dep) = all.iter().find(|d| d.id == id) else { continue };
            let has_work = matches!(dep.status.as_str(), "completed" | "integrable" | "merged");
            if let Some(head) = dep.head_commit.as_deref()
                && has_work
                && gitops::rev(&self.root, head).is_ok()
                && !commits.iter().any(|c| gitops::already_contains(&self.root, c, head))
            {
                missing.push((dep.id.clone(), dep.status.clone()));
            }
        }
        missing.sort();
        missing
    }

    /// The dependencies a run starting from `commits` (the integration tip among them) cannot have.
    /// Merged ones are in the base, even where later changes hide that.
    pub(super) fn unavailable_dependencies(&self, t: &Task, all: &[Task], commits: &[&str]) -> Vec<String> {
        let missing = self.missing_dependencies(t, all, commits);
        missing.into_iter().filter(|(_, status)| status != "merged").map(|(id, _)| id).collect()
    }

    /// Before an agent works on `t`: make sure the commit it starts from contains the work of its
    /// dependencies. A branch started without it is rebased onto the integration tip or, if that is
    /// not possible, started again from there (porting its commits). Returns why the task has to
    /// wait, if the tip does not have that work either.
    pub(super) fn preflight(&self, t: &Task, branch: &str, ws: &Path, log: &Path) -> Result<Option<String>> {
        let all = self.store.tasks(None)?;
        self.write_union_attributes()?;
        let _g = self.git_lock.lock().unwrap();
        let (tip, _) = self.integration_tip()?;
        let start = t.start_commit.as_deref().filter(|_| gitops::branch_exists(&self.root, branch));
        let full = format!("refs/heads/{branch}");
        if let Some(start) = start {
            let head = gitops::rev(&self.root, &full)?;
            if self.missing_dependencies(t, &all, &[start, &head]).is_empty() {
                return Ok(None);
            }
        }
        let missing = self.unavailable_dependencies(t, &all, &[&tip]);
        if !missing.is_empty() {
            return Ok(Some(super::needs_work_of(&missing)));
        }
        // Nothing newer than what it started from can be given to it.
        let Some(start) = start.filter(|s| *s != tip) else { return Ok(None) };
        if gitops::is_worktree(ws) && gitops::is_dirty(ws)? {
            if !self.cfg.agent.auto_commit {
                bail!("the worktree has uncommitted changes and its branch lacks the work of dependencies");
            }
            gitops::commit_all(ws, "WIP: unfinished work of an earlier ForgeTrain attempt")?;
        }
        gitops::remove_worktree(&self.root, ws)?;
        let head = gitops::rev(&self.root, &full)?;
        let commits = gitops::commits_ahead(&self.root, start, &head)?;
        // A plain rebase would drop merge commits, and conflict resolutions with them.
        if commits > 0 && gitops::git(&self.root, &["rev-list", "--merges", &format!("{start}..{head}")])?.is_empty() {
            let scratch = self.cfg.work_root(&self.root).join(format!("rebase-{}", t.id));
            gitops::add_detached_worktree(&self.root, &scratch, &head)?;
            let rebased = gitops::rebase(&scratch, &self.merge_options(), &tip, start, &head)
                .and_then(|_| gitops::rev(&scratch, "HEAD"));
            gitops::remove_worktree(&self.root, &scratch)?;
            if let Ok(new) = rebased {
                gitops::git(&self.root, &["update-ref", &full, &new, &head])?;
                self.store.set_start(&t.id, &tip)?;
                let note = format!("onto {}, to have the work of its dependencies", short(&tip));
                procs::log_line(log, &format!("--- rebased {note}"));
                self.store.event(Some(&t.id), None, "rebased", &note)?;
                return Ok(None);
            }
        }
        let mut note = "its branch was started without the work of its dependencies; starting again".to_string();
        if commits > 0 {
            gitops::git(&self.root, &["update-ref", &format!("refs/heads/forgetrain/prev-{}", t.id), &head])?;
            note.push_str(&format!(", porting the work kept in branch forgetrain/prev-{}", t.id));
        }
        gitops::delete_branch(&self.root, branch)?;
        self.store.reset_branch(&t.id)?;
        if commits > 0 {
            self.store.update_recovery(&t.id, |r| r.port = Some(head))?;
        }
        procs::log_line(log, &format!("--- {note}"));
        self.store.event(Some(&t.id), None, "fresh_start", &note)?;
        Ok(None)
    }

    /// The best way to retry `t`; None unless it is failed, cancelled or no_change.
    pub fn retry_advice(&self, t: &Task) -> Option<RetryAdvice> {
        if !matches!(t.status.as_str(), "failed" | "cancelled" | "no_change") {
            return None;
        }
        let unfinished = t.status != "no_change" && t.progress.is_none();
        // A message no agent has read needs one.
        let unread = t.recovery.unread().next().is_some();
        let can_reintegrate = unfinished && !unread && t.branch.is_some() && t.head_commit.is_some();
        let conflict = unfinished && t.last_error.as_deref().is_some_and(|e| e.contains(MERGE_CONFLICT));
        // If staleness cannot be checked now, the retry checks again.
        let stale = unfinished && self.stale_dependencies(t).is_ok_and(|m| !m.is_empty());
        // What its process turned down is only taken when the user asks for just that.
        let refused = t.recovery.flow.as_ref().is_some_and(|f| f.refused.is_some() && f.refused == t.head_commit);
        let (action, reason) = if conflict && can_reintegrate && !refused {
            ("reintegrate", "re-validate: it was rejected for a merge conflict; no agent is needed to try".into())
        } else if stale {
            ("retry-fresh", "from scratch: its branch was started without the work of its dependencies".into())
        } else if t.branch.is_some() {
            ("retry-keep-branch", "keeping the branch: the agent continues from its previous work".into())
        } else {
            ("retry", "run it again".into())
        };
        Some(RetryAdvice { action, reason, conflict, can_reintegrate })
    }

    /// Retry a task the way [`Engine::retry_advice`] suggests.
    pub fn retry_smart(&self, id: &str) -> Result<(Task, RetryAdvice)> {
        let t = self.store.task(id)?;
        let Some(mut advice) = self.retry_advice(&t) else {
            bail!("only failed, cancelled or no_change tasks can be retried (task {} is {})", t.id, t.status);
        };
        let t = match advice.action {
            "reintegrate" => self
                .reintegrate(&t.id)
                .map_err(|e| anyhow!("{e:#} (to retry with an agent instead: --keep-branch or --fresh)"))?,
            // Also for `retry-fresh`: the retry itself sets the stale branch aside, keeping its work.
            _ => self.retry(&t.id, false)?,
        };
        // A stale branch with uncommitted changes that may not be committed is kept after all.
        if advice.action == "retry-fresh" && t.branch.is_some() {
            advice.action = "retry-keep-branch";
            advice.reason = "keeping the branch: its uncommitted changes would be lost otherwise".into();
        }
        Ok((t, advice))
    }

    /// Retry a task as a user asked: `retry` (smart: [`Engine::retry_smart`]; `retry-smart` is the
    /// same), `retry-keep-branch` or `retry-fresh`.
    pub fn retry_as(&self, id: &str, action: &str) -> Result<Retried> {
        let fresh = match action {
            "retry" | "retry-smart" => {
                let (task, advice) = self.retry_smart(id)?;
                return Ok(Retried { task, chosen: advice.reason });
            }
            "retry-keep-branch" => false,
            "retry-fresh" => true,
            other => bail!("unknown retry '{other}' (retry, retry-keep-branch, retry-fresh)"),
        };
        let had_branch = self.store.task(id)?.branch.is_some();
        let task = self.retry(id, fresh)?;
        let chosen = match (fresh, had_branch, task.branch.is_some()) {
            (true, _, _) => "from scratch, as asked: the previous branch is discarded",
            (false, true, false) => {
                "from scratch: its branch was started without the work of its dependencies (the work is kept)"
            }
            (false, true, true) => "keeping the branch, as asked",
            (false, false, _) => "run it again: there is no branch to keep",
        };
        Ok(Retried { task, chosen: chosen.into() })
    }

    /// Retry the failed dependencies that block task `id` (each as [`Engine::retry_smart`] suggests).
    /// If the scheduler had moved the task to the backlog for that, it is queued again.
    pub fn retry_dependency(&self, id: &str) -> Result<Retried> {
        let t = self.store.task(id)?;
        let tasks = self.store.tasks(None)?;
        let roots = self.waiting_reasons(&tasks)?.remove(&t.id).map(|w| w.blocked_by).unwrap_or_default();
        if roots.is_empty() {
            bail!("task {} is not blocked by a failed or cancelled dependency", t.id);
        }
        let mut chosen = vec![];
        for dep in &roots {
            let (_, advice) = self.retry_smart(dep)?;
            chosen.push(format!("retried dependency {dep}: {}", advice.reason));
        }
        let skipped = t.status == "backlog"
            && self
                .store
                .events(Some(&t.id), 50)?
                .iter()
                .find(|e| matches!(e.kind.as_str(), "skipped" | "state"))
                .is_some_and(|e| e.kind == "skipped");
        if skipped {
            self.store.transition(&t.id, "ready", None)?;
            chosen.push(format!("queued task {} again", t.id));
        }
        Ok(Retried { task: self.store.task(&t.id)?, chosen: chosen.join("; ") })
    }

    /// Apply `retry-smart` or `reintegrate` to each task; one failing does not stop the others.
    pub fn bulk(&self, action: &str, ids: &[String]) -> Result<Vec<BulkResult>> {
        if !matches!(action, "retry-smart" | "reintegrate") {
            bail!("unknown bulk action '{action}' (retry-smart, reintegrate)");
        }
        Ok(ids
            .iter()
            .map(|id| {
                let done = if action == "reintegrate" {
                    self.reintegrate(id).map(|_| (action.to_string(), "checked again".to_string()))
                } else {
                    self.retry_smart(id).map(|(_, a)| (a.action.to_string(), a.reason))
                };
                match done {
                    Ok((action, message)) => BulkResult { id: id.clone(), ok: true, action, message },
                    Err(e) => {
                        BulkResult { id: id.clone(), ok: false, action: action.into(), message: format!("{e:#}") }
                    }
                }
            })
            .collect())
    }

    /// Put a failed or cancelled task whose work is fine back to `completed`, for the next train,
    /// without running an agent: its branch is rebased onto the integration tip. Nothing changes if
    /// that is not possible; the error says why (and it is recorded in the task's history).
    pub fn reintegrate(&self, id: &str) -> Result<Task> {
        let t = self.store.task(id)?;
        if !matches!(t.status.as_str(), "failed" | "cancelled") {
            bail!("only failed or cancelled tasks can be re-validated (task {} is {})", t.id, t.status);
        }
        if self.train_running() {
            bail!("an integration train is running; try again when it finishes");
        }
        if t.recovery.unread().next().is_some() {
            bail!("task {} has a message of yours that no agent has read: retry it with the agent", t.id);
        }
        match self.reintegrate_branch(&t.id) {
            Ok(note) => {
                self.store.event(Some(&t.id), None, "reintegrated", &note)?;
                self.record_files(&t.id)?;
                self.retire_worktree(&t.id, "completed");
                self.store.task(&t.id)
            }
            Err(e) => {
                let why = format!("{e:#}");
                self.store.event(Some(&t.id), None, "reintegrate_failed", &why)?;
                Err(anyhow!("task {} cannot be re-validated: {why}", t.id))
            }
        }
    }

    fn reintegrate_branch(&self, id: &str) -> Result<String> {
        // Retire what already landed and look at the current target.
        self.sync_landed(true)?;
        self.write_union_attributes()?;
        let _g = self.git_lock.lock().unwrap();
        let t = self.store.task(id)?;
        if !matches!(t.status.as_str(), "failed" | "cancelled") {
            bail!("it is {} now", t.status);
        }
        if t.progress.is_some() || self.store.is_splitting(&t.id) {
            bail!("it has (or is getting) subtasks");
        }
        let note = self.move_to_tip(&t, None)?;
        // Changes the user asked for and then did not wait for.
        self.store.update_recovery(&t.id, |r| r.fix = None)?;
        self.store.transition(&t.id, "completed", Some("re-validated without an agent"))?;
        Ok(note)
    }

    /// Rebase the checked work of `t` onto the integration tip (or `onto`) and record it as the
    /// task's. The caller holds the git lock and has written the union attributes.
    fn move_to_tip(&self, t: &Task, onto: Option<&str>) -> Result<String> {
        let (Some(branch), Some(head)) = (&t.branch, &t.head_commit) else {
            bail!("it has no branch with work that passed the task checks; retry it instead");
        };
        if !gitops::branch_exists(&self.root, branch) {
            bail!("branch {branch} no longer exists; retry it from scratch");
        }
        let full = format!("refs/heads/{branch}");
        if gitops::rev(&self.root, &full)? != *head {
            bail!("{branch} has commits that never passed the task checks; retry it keeping the branch");
        }
        let base = self.base_commit(false)?;
        let tip = match onto {
            Some(c) => c.to_string(),
            None => self.start_for(t)?.0,
        };
        let start = match &t.start_commit {
            Some(s) => {
                if !gitops::already_contains(&self.root, &tip, s) && !gitops::already_contains(&self.root, &base, s) {
                    bail!(
                        "it was started on commits that are neither in the base nor in the integration tip \
                         (a dropped or rebuilt candidate); retry it from scratch"
                    );
                }
                s.clone()
            }
            None => gitops::git(&self.root, &["merge-base", &tip, head])?,
        };
        // A kept worktree having the branch checked out moves along, if it has nothing to lose.
        let own = t
            .workspace
            .as_deref()
            .map(Path::new)
            .filter(|ws| gitops::is_worktree(ws) && gitops::current_branch(ws).as_ref() == Some(branch));
        match own {
            Some(ws) if gitops::is_dirty(ws)? => {
                bail!("its worktree {} has uncommitted changes; commit or discard them first", ws.display())
            }
            None if gitops::is_checked_out(&self.root, branch) => {
                bail!("{branch} is checked out in another worktree")
            }
            _ => {}
        }
        let new = if gitops::is_ancestor(&self.root, &tip, head) {
            head.clone()
        } else {
            // A plain rebase would drop merge commits (and conflict resolutions): merge the tip then.
            let merges = !gitops::git(&self.root, &["rev-list", "--merges", &format!("{start}..{head}")])?.is_empty();
            let scratch = self.cfg.work_root(&self.root).join(format!("rebase-{}", t.id));
            gitops::add_detached_worktree(&self.root, &scratch, head)?;
            let options = self.merge_options();
            let updated = if merges {
                let message = format!("Update ForgeTrain task {} with the integration tip", t.id);
                gitops::merge(&scratch, &options, &tip, &message)
                    .map_err(|c| anyhow!("merging {} conflicts in: {}; {}", short(&tip), c.files.join(", "), c.error))
            } else {
                gitops::rebase(&scratch, &options, &tip, &start, head)
                    .map(|_| ())
                    .with_context(|| format!("rebasing onto {} failed", short(&tip)))
            }
            .and_then(|_| gitops::rev(&scratch, "HEAD"));
            gitops::remove_worktree(&self.root, &scratch)?;
            updated?
        };
        if new != *head {
            match own {
                Some(ws) => gitops::git(ws, &["reset", "--keep", "-q", &new])?,
                None => gitops::git(&self.root, &["update-ref", &full, &new, head])?,
            };
        }
        // Set before the task is `completed`, so a train never sees it half done.
        self.store.set_start(&t.id, &tip)?;
        self.store.set_head(&t.id, &new)?;
        self.store.set_repair(&t.id, None)?;
        Ok(format!("{branch} is on the integration tip {}; waiting for the next train", short(&tip)))
    }

    // ---------------------------------------------------------------- manual landing

    /// The trains that landing `id` by hand moves into the target: those it is stacked on that have
    /// not landed (oldest first), then itself. An error says why it cannot be landed.
    pub fn landing_chain(&self, id: &str) -> Result<Vec<String>> {
        if self.cfg.integration.lands() {
            bail!(
                "landing is automatic (integration.land = {}); landing by hand needs land = \"manual\"",
                self.cfg.integration.land
            );
        }
        let train = self.store.train(id)?;
        if !is_pending(&train.status) {
            bail!(
                "train {} is '{}'; only passed (even with rejections) or landing trains can be landed",
                train.id,
                train.status
            );
        }
        if !self.awaits_landing(&train) {
            bail!("train {} has no tasks waiting to land", train.id);
        }
        let mut chain = vec![train.id.clone()];
        let mut parent = train.parent;
        while let Some(p) = parent {
            let p = self.store.train(&p)?;
            if !self.awaits_landing(&p) {
                break;
            }
            chain.push(p.id);
            parent = p.parent;
        }
        chain.reverse();
        Ok(chain)
    }

    /// Fast-forward the target with an accepted train (`integration.land = "manual"`), with the rules
    /// of automatic landing: parents first, never forced, and rebuilt and checked again if the target
    /// moved. Returns the train as it ended up. `seen`: see [`Engine::approve_landing`].
    pub fn land_train(&self, id: &str, seen: &[String]) -> Result<Train> {
        let id = self.store.train(id)?.id;
        let Some(_busy) = Busy::claim(&self.train_busy) else {
            bail!("an integration train is running; try again when it finishes");
        };
        self.landing_chain(&id)?;
        self.sync_landed(true)?;
        if self.store.train(&id)?.status == "landed" {
            return self.store.train(&id);
        }
        let chain = self.landing_chain(&id)?;
        self.approve_landing(&chain, seen)?;
        for tid in chain {
            let before = self.store.train(&tid)?;
            // Landing an earlier train may have dropped this one.
            if !self.awaits_landing(&before) {
                continue;
            }
            if before.status != "landing" {
                self.store.set_train_status(&tid, "landing", "landing requested by the user")?;
            }
            let landed = self.land_push(&tid);
            // Nothing retries a manual landing: leave a train that did not land as an accepted one.
            let after = self.store.train(&tid)?;
            if after.status == "landing" {
                let status = if after.rejected.is_empty() { "passed" } else { "partial" };
                self.store.set_train_status(&tid, status, &after.details)?;
            }
            if let Err(e) = landed {
                self.store.event(None, Some(&tid), "land_failed", &format!("{e:#}"))?;
                return Err(e.context(format!("landing train {tid}")));
            }
        }
        self.store.train(&id)
    }

    // ---------------------------------------------------------------- merged branches

    fn survey(&self) -> Result<Survey> {
        Ok(Survey {
            base: self.base_commit(true)?,
            tasks: self.store.tasks(None)?,
            trains: self.store.trains(1_000_000)?,
        })
    }

    /// The task and train branches and worktrees whose work is in the base, locally and on
    /// `integration.remote`. Nothing is changed.
    pub fn merged_branches(&self) -> Result<CleanReport> {
        let survey = self.survey()?;
        let mut report = CleanReport::default();
        let mut worktrees = BTreeSet::new();
        let work_root = self.cfg.work_root(&self.root);
        let work_root = work_root.canonicalize().unwrap_or(work_root);
        // Only worktrees ForgeTrain made, and only when nothing uncommitted would be lost.
        let disposable = |p: &Path| {
            p.canonicalize().is_ok_and(|p| p.starts_with(&work_root))
                && gitops::is_worktree(p)
                && gitops::is_dirty(p).is_ok_and(|dirty| !dirty)
        };
        for (tip, branch) in local_branches(&self.root)? {
            if survey.removable(&self.root, &branch, &tip).is_none() {
                continue;
            }
            match gitops::worktree_of(&self.root, &branch)? {
                Some(p) if disposable(&p) => {
                    worktrees.insert(p);
                }
                Some(p) if p.exists() => continue,
                _ => {}
            }
            report.local_branches.push(branch);
        }
        // Worktrees of finished tasks that no longer hold a branch of theirs.
        for t in &survey.tasks {
            let Some(ws) = t.workspace.as_deref().map(PathBuf::from) else { continue };
            if matches!(t.status.as_str(), "merged" | "no_change")
                && disposable(&ws)
                && gitops::current_branch(&ws).is_none_or(|b| report.local_branches.contains(&b))
                && gitops::rev(&ws, "HEAD").is_ok_and(|head| {
                    survey.in_base(&self.root, &head) || t.head_commit.as_deref() == Some(head.as_str())
                })
                && !worktrees.iter().any(|w| w.canonicalize().ok() == ws.canonicalize().ok())
            {
                worktrees.insert(ws);
            }
        }
        report.worktrees = worktrees.iter().map(|p| p.to_string_lossy().into_owned()).collect();

        let remote = &self.cfg.integration.remote;
        if gitops::git_ok(&self.root, &["remote", "get-url", remote]) {
            match remote_branches(&self.root, remote) {
                Ok(found) => {
                    for (tip, branch) in found {
                        if survey.finished(&self.root, &branch).is_none() {
                            continue;
                        }
                        // Someone else may have pushed commits this repository does not have yet.
                        if gitops::rev(&self.root, &tip).is_err() {
                            let full = format!("refs/heads/{branch}");
                            if let Err(e) = gitops::git(&self.root, &["fetch", "--quiet", "--no-tags", remote, &full]) {
                                report.warnings.push(format!("{branch} on {remote} is kept: {e:#}"));
                                continue;
                            }
                        }
                        if survey.removable(&self.root, &branch, &tip).is_some() {
                            report.remote_branches.push(branch);
                        }
                    }
                }
                Err(e) => report.warnings.push(format!("the branches on {remote} could not be listed: {e:#}")),
            }
        }
        report.total = report.local_branches.len() + report.remote_branches.len() + report.worktrees.len();
        Ok(report)
    }

    /// Remove what [`Engine::merged_branches`] lists, and report what was removed.
    pub fn clean_merged_branches(&self) -> Result<CleanReport> {
        let Some(_busy) = Busy::claim(&self.train_busy) else {
            bail!("an integration train is running; try again when it finishes");
        };
        let before = self.merged_branches()?;
        // Marks the tasks whose work is in the base as merged (which may delete some branches).
        self.sync_landed(false)?;
        let now = self.merged_branches()?;
        let survey = self.survey()?;
        let mut warnings = now.warnings.clone();
        let record = |branch: &str, details: String| {
            if let Some(f) = survey.finished(&self.root, branch) {
                let task = f.task.map(|t| t.id.as_str());
                let _ = self.store.event(task, f.train.map(|t| t.id.as_str()), "branch_deleted", &details);
            }
        };
        {
            let _g = self.git_lock.lock().unwrap();
            for ws in &now.worktrees {
                if let Err(e) = gitops::remove_worktree(&self.root, Path::new(ws)) {
                    warnings.push(format!("{ws}: {e:#}"));
                    continue;
                }
                for t in survey.tasks.iter().filter(|t| t.workspace.as_deref().map(Path::new) == Some(Path::new(ws))) {
                    self.store.clear_workspace(&t.id)?;
                }
            }
            // A worktree git listed under another spelling of its path is gone too: forget it.
            for t in survey.tasks.iter().filter(|t| matches!(t.status.as_str(), "merged" | "no_change")) {
                if t.workspace.as_deref().is_some_and(|ws| !Path::new(ws).exists()) {
                    self.store.clear_workspace(&t.id)?;
                }
            }
            for branch in &now.local_branches {
                if gitops::is_checked_out(&self.root, branch) {
                    continue;
                }
                match gitops::delete_branch(&self.root, branch) {
                    Ok(()) => record(branch, branch.clone()),
                    Err(e) => warnings.push(format!("{branch}: {e:#}")),
                }
            }
        }
        let remote = &self.cfg.integration.remote;
        if !now.remote_branches.is_empty() {
            let tips: HashMap<String, String> =
                remote_branches(&self.root, remote)?.into_iter().map(|(sha, b)| (b, sha)).collect();
            for branch in &now.remote_branches {
                let Some(tip) = tips.get(branch) else { continue };
                if survey.removable(&self.root, branch, tip).is_none() {
                    continue;
                }
                match gitops::delete_remote_branch_at(&self.root, remote, branch, tip) {
                    Ok(()) => record(branch, format!("{branch} on {remote}")),
                    Err(e) => warnings.push(format!("{e:#}")),
                }
            }
        }

        let union = |a: &[String], b: &[String]| a.iter().chain(b).cloned().collect::<BTreeSet<_>>();
        let local_branches: Vec<String> = union(&before.local_branches, &now.local_branches)
            .into_iter()
            .filter(|b| !gitops::branch_exists(&self.root, b))
            .collect();
        let worktrees: Vec<String> =
            union(&before.worktrees, &now.worktrees).into_iter().filter(|w| !Path::new(w).exists()).collect();
        let mut gone = union(&before.remote_branches, &now.remote_branches);
        if !gone.is_empty() {
            for (_, b) in remote_branches(&self.root, remote)? {
                gone.remove(&b);
            }
        }
        let remote_branches: Vec<String> = gone.into_iter().collect();
        let total = local_branches.len() + remote_branches.len() + worktrees.len();
        Ok(CleanReport { local_branches, remote_branches, worktrees, warnings, total })
    }
}
