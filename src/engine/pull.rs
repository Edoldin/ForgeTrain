//! Following the pull request of a train (`integration.land = "pr"`): failed checks and comments on it
//! become tasks that start from its branch. What such a task did joins the branch only after the train
//! checks passed on the result, and is pushed without ever forcing.

use super::{Assembly, Check, Engine, Stage, is_pending, short};
use crate::pull::{self, Candidate, Comment, PullRef, ROUNDS, View};
use crate::review::Failure;
use crate::store::{Task, Train};
use crate::{cloud, gitops, procs};
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::sync::Mutex;

/// Held while a fix is queued, so that the scheduler and the dashboard do not ask for the same twice.
static QUEUEING: Mutex<()> = Mutex::new(());

/// A fix that may still change its pull request.
fn is_active(status: &str) -> bool {
    matches!(status, "backlog" | "ready" | "running" | "completed")
}

impl Engine {
    /// Where a task starts: the branch of the pull request it fixes, with whatever others pushed to it,
    /// else the integration tip.
    pub(super) fn start_for(&self, task: &Task) -> Result<(String, Option<String>)> {
        if let Some(t) = self.fixed_train(task)
            && let Some(head) = &t.head_commit
        {
            let at = match self.remote_head(&t) {
                Ok(remote) if gitops::is_ancestor(&self.root, head, &remote) => remote,
                Ok(_) => head.clone(),
                Err(e) => {
                    eprintln!("[forgetrain] warning: starting from the last known state of {}: {e:#}", t.branch);
                    head.clone()
                }
            };
            return Ok((at, Some(t.id)));
        }
        self.integration_tip()
    }

    /// The train whose open pull request `task` fixes. Once that is merged, what the task did goes into
    /// a new train like any other work.
    pub(super) fn fixed_train(&self, task: &Task) -> Option<Train> {
        let t = self.store.train(task.recovery.pull_fix.as_deref()?).ok()?;
        (self.cfg.integration.land == "pr" && is_pending(&t.status)).then_some(t)
    }

    fn fixes_of(&self, train: &str) -> Result<Vec<Task>> {
        let mut all = self.store.tasks(None)?;
        all.retain(|t| t.recovery.pull_fix.as_deref() == Some(train));
        Ok(all)
    }

    /// The commit the train's branch is at on the remote.
    fn remote_head(&self, t: &Train) -> Result<String> {
        let remote = &self.cfg.integration.remote;
        let tracking = format!("refs/remotes/{remote}/{}", t.branch);
        let spec = format!("+refs/heads/{}:{tracking}", t.branch);
        gitops::git(&self.root, &["fetch", "--quiet", "--no-tags", remote, &spec])?;
        gitops::rev(&self.root, &tracking)
    }

    /// Say on the train that its pull request waits for the user, and tell them once per reason.
    fn needs_you(&self, id: &str, why: &str) -> Result<()> {
        self.store.update_pull(id, |p| (p.note, p.needs_you) = (why.to_string(), true))?;
        if self.store.last_train_event(id, "pr_needs_you")?.as_deref() != Some(why) {
            self.store.event(None, Some(id), "pr_needs_you", why)?;
        }
        Ok(())
    }

    fn note(&self, id: &str, note: &str) -> Result<()> {
        self.store.update_pull(id, |p| (p.note, p.needs_you) = (note.to_string(), false))?;
        Ok(())
    }

    /// Act on one look at the open pull request of train `id`. Requires the train slot.
    pub(super) fn follow_pull(&self, id: &str, view: &View) -> Result<()> {
        let t = self.store.train(id)?;
        let Some(pr) = t.pr_url.as_deref().and_then(PullRef::parse) else { return Ok(()) };
        if view.head.is_empty() {
            return Ok(());
        }
        let known = t.pull.clone().unwrap_or_default();
        // A failure to read the comments must not keep the checks from being looked at.
        let read = match view.updated != known.updated {
            true => pr.comments(&self.root, &known.updated).map(Some),
            false => Ok(None),
        };
        let compared = self.compare_with_base(&pr, view, &known);
        let mut new = vec![];
        let p = self.store.update_pull(id, |p| {
            (p.head, p.checks, p.passed) = (view.head.clone(), view.checks.clone(), view.passed);
            match &compared {
                Ok((key, on_base)) => {
                    p.checks.iter_mut().for_each(|c| c.on_base = on_base.contains(&c.name));
                    p.compared = key.clone();
                }
                Err(_) => p.compared.clear(),
            }
            if let Ok(Some(read)) = &read {
                new = p.add(read.clone());
                p.updated = view.updated.clone();
            }
        })?;
        let names = |checks: &[pull::Check]| -> Vec<String> {
            checks.iter().filter(|c| c.state == "failed").map(|c| c.name.clone()).collect()
        };
        let failed = names(&p.checks);
        if !failed.is_empty() && (known.head != p.head || names(&known.checks) != failed) {
            let what = format!("pull request #{} at {}: {}", pr.number, short(&p.head), failed.join(", "));
            self.store.event(None, Some(id), "pr_checks_failed", &what)?;
        }
        self.tell_comments(id, &pr, &new)?;

        if !self.push_fixes(id, &pr, false)? {
            self.start_fix(id, &pr, view)?;
        }
        read?;
        compared.map(|_| ())
    }

    /// Which failed checks of `view` fail on the target branch as well, asked again only when either
    /// side changed: (what was compared, their names).
    fn compare_with_base(&self, pr: &PullRef, view: &View, known: &pull::Pull) -> Result<(String, Vec<String>)> {
        let failed: Vec<&str> = view.checks.iter().filter(|c| c.state == "failed").map(|c| c.name.as_str()).collect();
        if failed.is_empty() {
            return Ok(Default::default());
        }
        let base = self.base_commit(false)?;
        let key = format!("{base} {}", failed.join("\n"));
        if known.compared == key {
            let on_base = known.checks.iter().filter(|c| c.on_base).map(|c| c.name.clone()).collect();
            return Ok((key, on_base));
        }
        let on_base = pr.failing_on(&self.root, &base).context("reading the checks of the target branch")?;
        Ok((key, on_base.into_iter().collect()))
    }

    /// Comments that wait for the user are worth a notification; those of strangers only a line in the
    /// history.
    fn tell_comments(&self, id: &str, pr: &PullRef, new: &[Comment]) -> Result<()> {
        let waiting = self.cfg.integration.pr_fixes != "all";
        for trusted in [true, false] {
            let of: Vec<&Comment> = new.iter().filter(|c| c.trusted == trusted).collect();
            let Some(last) = of.last() else { continue };
            let said: String = last.body.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
            let more = if of.len() > 1 { format!(" (and {} more)", of.len() - 1) } else { String::new() };
            let what = format!("pull request #{}: {}{more}: {said}", pr.number, last.author);
            let kind = if trusted && waiting && !last.approval { "pr_comment_waits" } else { "pr_comment" };
            self.store.event(None, Some(id), kind, &what)?;
        }
        Ok(())
    }

    /// Put the finished fixes of train `id` (and the current target branch, with `refresh`) on top of the
    /// pull request's branch as it is on GitHub, run the train checks on that and push it. Commits of
    /// others stay below; if the branch was rewritten it is left alone. True if there was something to do.
    fn push_fixes(&self, id: &str, pr: &PullRef, refresh: bool) -> Result<bool> {
        let t = self.store.train(id)?;
        let mut fixes = self.fixes_of(id)?;
        fixes.retain(|f| f.status == "completed");
        if fixes.is_empty() && !refresh {
            return Ok(false);
        }
        let ours = t.head_commit.clone().context("the train has no candidate commit")?;
        let remote = self.remote_head(&t)?;
        let onto = if gitops::is_ancestor(&self.root, &ours, &remote) {
            remote
        } else if gitops::is_ancestor(&self.root, &remote, &ours) {
            ours
        } else {
            let why = format!(
                "the branch of pull request #{} was rewritten on GitHub: ForgeTrain never forces a push, so it \
                 leaves it alone",
                pr.number
            );
            self.needs_you(id, &why)?;
            return Ok(true);
        };
        // A push may be all that is missing for GitHub to merge it: delicate work waits for the user, here too.
        let mut allowed = vec![];
        for f in fixes {
            if self.train_may_take(&f, &onto)? {
                allowed.push(f);
            }
        }
        let fixes = allowed;
        if fixes.is_empty() && !refresh {
            return Ok(false);
        }
        let ids: Vec<String> = fixes.iter().map(|f| f.id.clone()).collect();
        let known = t.pull.as_ref().and_then(|p| p.candidate.clone());
        // A push that failed is tried again without running the checks again.
        let ready = match known.filter(|c| c.onto == onto && c.tasks == ids && !refresh) {
            Some(c) => c,
            None => {
                let Some(c) = self.validate_fixes(&t, pr, &onto, &fixes, refresh)? else { return Ok(!refresh) };
                // It took a while: a pull request merged meanwhile takes nothing more.
                if View::read(&self.root, t.pr_url.as_deref().unwrap_or_default())?.0.state != "OPEN" {
                    return Ok(true);
                }
                self.store.update_pull(id, |p| p.candidate = Some(c.clone()))?;
                c
            }
        };
        let to = format!("{}:refs/heads/{}", ready.head, t.branch);
        if let Err(e) = gitops::git(&self.root, &["push", "--quiet", &self.cfg.integration.remote, &to]) {
            let why = format!("could not push to the branch of pull request #{}, trying again: {e:#}", pr.number);
            self.needs_you(id, &why)?;
            return Ok(true);
        }
        let mut accepted = t.accepted.clone();
        accepted.extend(ready.tasks.iter().filter(|x| !t.accepted.contains(x)).cloned());
        {
            let _g = self.git_lock.lock().unwrap();
            gitops::git(&self.root, &["update-ref", &format!("refs/heads/{}", t.branch), &ready.head])?;
        }
        let done = match ready.tasks.is_empty() {
            true => format!("updated with {}", self.cfg.project.base_ref()),
            false => format!("pull request fixed by {}", ready.tasks.join(", ")),
        };
        self.store.advance_train(id, &ready.base, &ready.head, &accepted, &done)?;
        for f in &ready.tasks {
            self.store.set_train(f, id)?;
            self.store.transition(f, "integrable", None)?;
        }
        self.store.update_pull(id, |p| {
            (p.candidate, p.note, p.needs_you) = (None, String::new(), false);
        })?;
        let what = format!("pull request #{} is now at {}: {done}", pr.number, short(&ready.head));
        procs::log_line(&self.log_path(&format!("train-{id}")), &format!("=== train {id}: {what} ==="));
        self.store.event(None, Some(id), "pr_updated", &what)?;
        Ok(true)
    }

    /// Merge `fixes` on top of `onto` and run the train checks. Fixes that conflict or break a check
    /// fail. None if nothing is left to push.
    fn validate_fixes(
        &self,
        t: &Train,
        pr: &PullRef,
        onto: &str,
        fixes: &[Task],
        refresh: bool,
    ) -> Result<Option<Candidate>> {
        let log = self.log_path(&format!("train-{}", t.id));
        procs::log_line(&log, &format!("=== train {}: updating pull request #{} ===", t.id, pr.number));
        let ws = self.cfg.work_root(&self.root).join(format!("train-{}", t.id));
        self.write_union_attributes()?;
        {
            let _g = self.git_lock.lock().unwrap();
            gitops::add_detached_worktree(&self.root, &ws, onto)?;
        }
        let built = self.build_fixes(&ws, t, fixes, refresh, &log);
        let head = gitops::rev(&ws, "HEAD");
        {
            let _g = self.git_lock.lock().unwrap();
            let _ = gitops::remove_worktree(&self.root, &ws);
        }
        let Some((base, out)) = built? else { return Ok(None) };
        for (f, why) in &out.rejected {
            let failed = out.failures.get(&f.id);
            let failure = Failure {
                check: failed.map(|x| x.command.clone()).filter(|c| !c.is_empty()),
                output: failed.map(|x| x.output.clone()).unwrap_or_default(),
                ..Default::default()
            };
            self.keep_output(&f.id, Some(&failure))?;
            self.store.transition(&f.id, "failed", Some(&format!("rejected by train {}: {why}", t.id)))?;
        }
        let head = head?;
        // What the branch has already counts as done.
        let tasks: Vec<String> = out.accepted.iter().chain(&out.redundant).map(|f| f.id.clone()).collect();
        if tasks.is_empty() && !refresh {
            return Ok(None);
        }
        Ok(Some(Candidate { onto: onto.to_string(), head, base, tasks }))
    }

    /// The target commit the result contains, and what became of the fixes. None if stopped, or if the
    /// target branch does not go in cleanly.
    fn build_fixes(
        &self,
        ws: &Path,
        t: &Train,
        fixes: &[Task],
        refresh: bool,
        log: &Path,
    ) -> Result<Option<(String, Assembly)>> {
        if !refresh {
            return Ok(self.still_as_seen(self.assemble(ws, fixes, log)?)?.map(|out| (t.base_commit.clone(), out)));
        }
        let base = self.base_commit(false)?;
        let message = format!("Update ForgeTrain train {} with {}", t.id, self.cfg.project.base_ref());
        if let Err(c) = gitops::merge(ws, &self.merge_options(), &base, &message) {
            procs::log_line(log, &format!("--- the target branch does not merge cleanly: {}", c.error));
            return Ok(None);
        }
        let checks = self.cfg.validation.train_checks();
        match self.validate(None, ws, log, &|| self.stopping(), checks, Stage::Train)? {
            Check::Pass => Ok(self.assemble(ws, &[], log)?.map(|out| (base, out))),
            Check::Fail(f) => {
                procs::log_line(log, &format!("--- not pushed: {}", f.why));
                Ok(None)
            }
            Check::Stopped => Ok(None),
        }
    }

    /// Start a fix, if `integration.pr_fixes` allows one without the user, or say what it waits for.
    fn start_fix(&self, id: &str, pr: &PullRef, view: &View) -> Result<()> {
        let t = self.store.train(id)?;
        let p = t.pull.clone().unwrap_or_default();
        let fixes = self.fixes_of(id)?;
        if fixes.iter().any(|f| is_active(&f.status)) {
            return self.note(id, "");
        }
        let failed: Vec<String> = p.failed().iter().map(|c| c.name.clone()).collect();
        let mode = self.cfg.integration.pr_fixes.as_str();
        let comments: Vec<String> = p
            .comments
            .iter()
            .filter(|c| mode == "all" && c.trusted && !c.approval && c.task.is_none())
            .map(|c| c.id.clone())
            .collect();
        let named = format!("pull request #{}: {} failed", pr.number, failed.join(", "));
        let checks = !failed.is_empty() && view.settled && p.tried != p.head;
        if !checks && comments.is_empty() {
            if failed.is_empty() {
                return self.note(id, "");
            }
            if p.tried == p.head
                && let Some(f) = fixes.iter().find(|f| Some(&f.id) == p.fix.as_ref())
            {
                return match f.status.as_str() {
                    "no_change" => {
                        let why = f.last_error.as_deref().unwrap_or("no reason given");
                        self.needs_you(id, &format!("{named}; the agent found nothing to change: {why}"))
                    }
                    // The task itself tells the user how it ended.
                    "failed" => self.note(id, &format!("task {} could not fix the checks", f.id)),
                    _ => self.note(id, ""),
                };
            }
            return Ok(());
        }
        if mode == "ask" {
            return self.needs_you(id, &named);
        }
        if let Some(head) = t.head_commit.as_deref().filter(|h| *h != p.head) {
            // GitHub does not show yet what was just pushed, or only comments wait.
            if !checks || gitops::is_ancestor(&self.root, &p.head, head) {
                return Ok(());
            }
            let why = "its branch has commits ForgeTrain did not make, so it only fixes it if you ask";
            return self.needs_you(id, &format!("{named}; {why}"));
        }
        // Its failures may come from there, and are cured by what lands.
        if self.parent_awaits_landing(&t) {
            return self.note(id, "waiting for the pull request below it");
        }
        // The target branch may have cured the failure since: trying costs no agent.
        if checks && !p.refreshed && !gitops::is_ancestor(&self.root, &self.base_commit(false)?, &p.head) {
            self.store.update_pull(id, |p| p.refreshed = true)?;
            if self.push_fixes(id, pr, true)? {
                return Ok(());
            }
            if self.stopping() {
                return Ok(());
            }
        }
        if p.rounds >= ROUNDS {
            let what = if checks { named } else { format!("pull request #{}: new comments", pr.number) };
            return self.needs_you(id, &format!("{what}; gave up after {ROUNDS} fixes"));
        }
        self.queue_fix(&t, pr, &comments, checks, true)?;
        Ok(())
    }

    /// "Fix this": have an agent address `comments` (ids) and, with `checks`, the failed checks of the
    /// pull request of train `id`.
    pub fn fix_pull(&self, id: &str, comments: &[String], checks: bool) -> Result<Task> {
        let t = self.store.train(id)?;
        if self.cfg.integration.land != "pr" || !is_pending(&t.status) {
            bail!("train {} has no pull request that ForgeTrain follows", t.id);
        }
        let pr = t.pr_url.as_deref().and_then(PullRef::parse).context("the train has no pull request on GitHub")?;
        self.queue_fix(&t, &pr, comments, checks, false)
    }

    fn queue_fix(&self, t: &Train, pr: &PullRef, comments: &[String], checks: bool, auto: bool) -> Result<Task> {
        let _one = QUEUEING.lock().unwrap_or_else(|e| e.into_inner());
        let p = self.store.train(&t.id)?.pull.unwrap_or_default();
        let active = |id: &str| self.store.task(id).is_ok_and(|f| is_active(&f.status));
        let mut asked = vec![];
        for id in comments {
            let c = p.comments.iter().find(|c| &c.id == id).with_context(|| format!("unknown comment '{id}'"))?;
            if !c.trusted {
                bail!("{} cannot write to the repository: what they say never reaches an agent", c.author);
            }
            if c.task.as_deref().is_some_and(active) {
                bail!("that comment is being addressed already");
            }
            asked.push(c.clone());
        }
        let mut failed: Vec<pull::Check> = vec![];
        if checks {
            if p.tried == p.head && p.fix.as_deref().is_some_and(active) {
                bail!("the failed checks are being fixed already");
            }
            failed = p.failed().into_iter().cloned().collect();
            if failed.is_empty() {
                // The user insists, although they fail on the target branch too.
                failed = p.checks.iter().filter(|c| c.state == "failed").cloned().collect();
            }
        }
        if asked.is_empty() && failed.is_empty() {
            bail!("nothing to fix: no check of the pull request fails");
        }
        let work: Vec<(String, String)> =
            t.accepted.iter().filter_map(|id| self.store.task(id).ok()).map(|t| (t.id, t.title)).collect();
        let (title, description) = pull::describe(&self.root, pr, &work, &failed, &asked);
        // In the backlog until all is set, so that no scheduler starts it before.
        let task = self.store.add_task(&title, &description, false)?;
        self.store.update_recovery(&task.id, |r| {
            r.pull_fix = Some(t.id.clone());
            // Its text comes from GitHub, as that of a ticket does.
            r.sandboxed = true;
        })?;
        let i = &self.cfg.integration;
        let model = self.mid_model(&task);
        let limits = [i.second_repair_budget_usd, self.limits_for(&task).1.unwrap_or(0.0)];
        let budget = limits.into_iter().filter(|b| *b > 0.0).reduce(f64::min);
        self.store.set_options(&task.id, model.as_deref(), budget, None)?;
        self.store.set_execution(&task.id, Some(cloud::LOCAL), Some("fixes of a pull request run on this machine"))?;
        // It finishes work already paid for.
        self.store.set_priority(&task.id, Some(0))?;
        self.store.update_pull(&t.id, |p| {
            for c in p.comments.iter_mut().filter(|c| asked.iter().any(|a| a.id == c.id)) {
                c.task = Some(task.id.clone());
            }
            if !failed.is_empty() {
                p.tried = p.head.clone();
                p.fix = Some(task.id.clone());
            }
            p.rounds += u32::from(auto);
            (p.note, p.needs_you) = (String::new(), false);
        })?;
        let task = self.store.transition(&task.id, "ready", None)?;
        self.store.event(Some(&task.id), Some(&t.id), "pr_fix_queued", &title)?;
        Ok(task)
    }

    /// Ask the running fixes of a closed pull request to stop; true while there are some.
    pub(super) fn stop_fixes(&self, id: &str) -> Result<bool> {
        let running: Vec<Task> = self.fixes_of(id)?.into_iter().filter(|f| f.status == "running").collect();
        for f in running.iter().filter(|f| !f.cancel_requested) {
            self.store.request_cancel(&f.id)?;
        }
        Ok(!running.is_empty())
    }

    /// The pull request they were for is gone: its tasks are integrated again, without these fixes.
    pub(super) fn drop_fixes(&self, dropped: &[String]) -> Result<()> {
        for id in dropped {
            for f in self.fixes_of(id)? {
                let why = format!("the pull request of train {id} it was for is gone");
                let steps: &[&str] = match f.status.as_str() {
                    "integrable" => &["completed", "failed", "cancelled"],
                    "completed" => &["failed", "cancelled"],
                    "backlog" | "ready" => &["cancelled"],
                    _ => &[],
                };
                for to in steps {
                    self.store.transition(&f.id, to, Some(&why))?;
                }
            }
        }
        Ok(())
    }
}
