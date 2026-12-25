//! Keeping delicate work (see [`crate::risk`]) from landing before the user approved it, with
//! `validation.risk = "approve"`. There are two gates. A train does not take such work: it waits as a
//! checked task, so it holds up nothing else. And no train lands with it: that one also stops what was
//! validated before the settings asked for an approval. When landing is done by hand and nothing is
//! published, only the second one applies: the user is told what is delicate when they land.

use super::flow::one_line;
use super::*;
use crate::risk::{self, Risk, Rules, Sign};
use crate::store::Question;

/// Files named when asking for an approval of work that is not reviewed by a process.
const FILES_SHOWN: usize = 15;

impl Engine {
    fn holds_delicate(&self) -> bool {
        self.cfg.validation.risk == "approve"
    }

    /// The user approves by landing: nothing leaves this repository before they do.
    fn approved_when_landing(&self) -> bool {
        let i = &self.cfg.integration;
        i.land == "manual" && !i.push_candidates && self.delivery_connector().is_none()
    }

    fn with_rules<T>(&self, f: impl FnOnce(&Rules) -> T) -> T {
        let v = &self.cfg.validation;
        let mut checks = v.task_checks().to_vec();
        checks.extend_from_slice(v.train_checks());
        f(&Rules { also: &v.risk_paths, fine: &v.risk_ignore, checks: &checks })
    }

    /// What is known about the finished work of `t`, if that is still its work and the settings are the same.
    fn known_risk(&self, t: &Task) -> Option<Risk> {
        let key = self.with_rules(|r| r.key());
        t.recovery.risk.clone().filter(|r| Some(&r.of) == t.head_commit.as_ref() && r.rules == key)
    }

    fn risk_now(&self, t: &Task) -> Result<Risk> {
        match (self.known_risk(t), &t.head_commit) {
            // What the user is asked about must be what the branch has now.
            (Some(r), _) if !(r.unapproved() && t.status == "completed") => Ok(r),
            (_, Some(head)) => self.assess(t, head, None),
            (_, None) => Ok(Risk::default()),
        }
    }

    /// Look at the work `head` of `t` and remember what is delicate in it. `onto`: the commit a train is
    /// about to merge its branch into; what counts is then all that merging it brings.
    pub(super) fn assess(&self, t: &Task, head: &str, onto: Option<&str>) -> Result<Risk> {
        let root = &self.root;
        let old = t.recovery.risk.clone().unwrap_or_default();
        // A train merges the branch, which may have moved on. In a candidate is what was seen then.
        let branch = t.branch.as_ref().filter(|b| gitops::branch_exists(root, b));
        let tip = match branch {
            Some(b) if onto.is_some() || t.status == "completed" => gitops::rev(root, &format!("refs/heads/{b}"))?,
            _ if t.status == "integrable" && old.of == head && !old.head.is_empty() => old.head.clone(),
            _ => head.to_string(),
        };
        let brought = |onto: &str| t.start_commit.as_ref().is_some_and(|s| gitops::already_contains(root, onto, s));
        let covered = onto.is_none_or(brought);
        let key = self.with_rules(|r| r.key());
        if covered && old.of == head && old.head == tip && old.rules == key {
            return Ok(old);
        }
        let look = || -> Result<(String, Vec<Sign>)> {
            let target = match onto {
                Some(c) => c.to_string(),
                None => self.base_commit(false)?,
            };
            let shared = gitops::git(root, &["merge-base", &target, &tip])?;
            let from = match &t.start_commit {
                // An agent may have merged the target into its branch: that is not its work.
                Some(s) if covered && !gitops::is_ancestor(root, s, &shared) => s.clone(),
                _ => shared,
            };
            self.with_rules(|r| risk::look(root, &from, &tip, r))
        };
        // What cannot be looked at is not let through unseen.
        let (print, found) = look().unwrap_or_else(|e| {
            let why =
                Sign { what: "changes ForgeTrain could not look at".into(), files: vec![format!("{e:#}")], count: 1 };
            (format!("unseen {tip}"), vec![why])
        });
        let new = Risk { head: tip, of: head.to_string(), rules: key, print, found, approved: String::new() };
        let mut out = new.clone();
        self.store.update_recovery(&t.id, |r| {
            out.approved = r.risk.take().unwrap_or_default().approved;
            r.risk = Some(out.clone());
        })?;
        if !new.found.is_empty() && old.print != new.print {
            self.store.event(Some(&t.id), None, "delicate", &new.summary())?;
        }
        Ok(out)
    }

    /// Look at finished work, unless `validation.risk` is off.
    pub(super) fn look_for_risks(&self, t: &Task, head: &str) {
        if self.cfg.validation.risk != "off"
            && let Err(e) = self.assess(t, head, None)
        {
            procs::log_line(&self.log_path(&t.id), &format!("--- could not look for delicate changes: {e:#}"));
        }
    }

    /// Ask the user to approve what waits for that, and withdraw what is no longer asked: the settings
    /// or the work may have changed.
    pub(super) fn guard_delicate(&self) -> Result<()> {
        for status in ["completed", "integrable"] {
            for t in self.store.tasks(Some(status))? {
                self.guard_task(&t)?;
            }
        }
        Ok(())
    }

    pub(super) fn guard_task(&self, t: &Task) -> Result<()> {
        let open = t.recovery.open_question().filter(|q| q.step == risk::STEP);
        let risk = if self.cfg.validation.risk == "off" { Risk::default() } else { self.risk_now(t)? };
        let asks = self.holds_delicate()
            && match t.status.as_str() {
                "completed" => !self.approved_when_landing(),
                // By hand, the user is asked when landing it.
                "integrable" => self.cfg.integration.lands(),
                _ => return Ok(()),
            };
        if !(asks && risk.unapproved()) {
            return if open.is_some() { self.store.withdraw_approval(&t.id) } else { Ok(()) };
        }
        if open.is_some_and(|q| q.print == risk.print) {
            return Ok(());
        }
        let question = self.delicate_text(t, &risk);
        let asked = Question { question, step: risk::STEP.into(), print: risk.print, ..Default::default() };
        self.store.ask_to_approve(&t.id, asked)?;
        procs::log_line(&self.log_path(&t.id), "=== forgetrain: delicate changes: waiting for the user's approval ===");
        Ok(())
    }

    fn delicate_text(&self, t: &Task, risk: &Risk) -> String {
        let mut text = format!("Delicate changes: {}. Let them land?\n\n{}", risk.summary(), risk.list());
        if !risk.approved.is_empty() {
            text.push_str("\nThe work changed since you approved it, so it asks again.\n");
        }
        if !t.files.is_empty() {
            text.push_str(&format!("\nAll files changed ({}):\n", t.files.len()));
            for f in t.files.iter().take(FILES_SHOWN) {
                text.push_str(&format!("- {f}\n"));
            }
            if t.files.len() > FILES_SHOWN {
                text.push_str(&format!("- and {} more\n", t.files.len() - FILES_SHOWN));
            }
        }
        text.push_str(&format!("\nCommit {}", short(&risk.head)));
        text
    }

    /// Whether a train starting at `onto` may take the checked task `t`.
    pub(super) fn train_may_take(&self, t: &Task, onto: &str) -> Result<bool> {
        if !self.holds_delicate() {
            return Ok(true);
        }
        let waits = !self.approved_when_landing();
        if waits && self.known_risk(t).is_some_and(|r| r.unapproved()) {
            return Ok(false);
        }
        let Some(head) = &t.head_commit else { return Ok(true) };
        Ok(!(self.assess(t, head, Some(onto))?.unapproved() && waits))
    }

    /// Fails if work of `tasks`, about to be merged into `onto` again, waits for an approval.
    pub(super) fn may_rebuild(&self, tasks: &[Task], onto: &str) -> Result<()> {
        for t in tasks.iter().filter(|_| self.holds_delicate()) {
            if let Some(head) = &t.head_commit
                && self.assess(t, head, Some(onto))?.unapproved()
            {
                bail!("delicate changes of task {} wait for your approval", t.id);
            }
        }
        Ok(())
    }

    /// Fails if the branch of an accepted task moved after it was looked at: what was merged may not be
    /// what the user approved.
    pub(super) fn still_as_seen(&self, out: Option<Assembly>) -> Result<Option<Assembly>> {
        for t in out.iter().flat_map(|a| &a.accepted).filter(|_| self.holds_delicate()) {
            let seen = self.store.task(&t.id)?.recovery.risk.map(|r| r.head);
            let tip = t.branch.as_ref().map(|b| gitops::rev(&self.root, &format!("refs/heads/{b}"))).transpose()?;
            if seen.is_some() && seen != tip {
                bail!("the branch of task {} changed while the train ran; it is looked at again", t.id);
            }
        }
        Ok(out)
    }

    /// The delicate work a train brings that has not landed yet.
    pub fn delicate_in(&self, train: &Train) -> Result<Vec<(Task, Risk)>> {
        let mut found = vec![];
        if self.cfg.validation.risk == "off" {
            return Ok(found);
        }
        for id in &train.accepted {
            let t = self.store.task(id)?;
            if t.status == "integrable" {
                let risk = self.risk_now(&t)?;
                if !risk.found.is_empty() {
                    found.push((t, risk));
                }
            }
        }
        Ok(found)
    }

    /// Why `train` must not land now, if it or a train below it has work that waits for the user's approval.
    pub(super) fn held(&self, train: &Train) -> Result<Option<String>> {
        let (mut tasks, mut next, mut seen) = (vec![], Some(train.clone()), vec![]);
        while let Some(t) = next.take().filter(|t| self.holds_delicate() && !seen.contains(&t.id)) {
            for id in &t.accepted {
                tasks.push(self.store.task(id)?);
            }
            next = t.parent.as_ref().map(|p| self.store.train(p)).transpose()?;
            seen.push(t.id);
        }
        self.held_among(&tasks)
    }

    pub(super) fn held_among(&self, tasks: &[Task]) -> Result<Option<String>> {
        let mut named = vec![];
        for t in tasks.iter().filter(|_| self.holds_delicate()) {
            // Read again: what is known about it changes while a train is assembled.
            let t = self.store.task(&t.id)?;
            let risk = if t.status == "integrable" { self.risk_now(&t)? } else { Risk::default() };
            if risk.unapproved() {
                named.push(format!("task {} ({})", t.id, risk.summary()));
            }
        }
        Ok((!named.is_empty()).then(|| format!("delicate changes wait for your approval: {}", named.join("; "))))
    }

    /// The user lands `chain` by hand having seen the changes with these fingerprints: that approves
    /// them. Fails, naming them, if there are others.
    pub fn approve_landing(&self, chain: &[String], seen: &[String]) -> Result<()> {
        if !self.holds_delicate() {
            return Ok(());
        }
        let mut waiting = vec![];
        for id in chain {
            waiting.extend(self.delicate_in(&self.store.train(id)?)?);
        }
        waiting.retain(|(_, r)| r.unapproved());
        let unseen: Vec<String> = waiting
            .iter()
            .filter(|(_, r)| !seen.contains(&r.print))
            .map(|(t, r)| format!("{} {}:\n{}", t.id, t.title, r.list()))
            .collect();
        if !unseen.is_empty() {
            bail!("it has delicate changes you have not approved. Look at them first:\n{}", unseen.join("\n"));
        }
        for (t, r) in &waiting {
            self.store.approve_changes(&t.id, &r.print)?;
        }
        Ok(())
    }

    /// The user approves what task `id` waits for, or sends it back saying what to change.
    pub fn decide(&self, id: &str, changes: Option<&str>) -> Result<Task> {
        let t = self.store.task(id)?;
        let delicate = t.recovery.open_question().is_some_and(|q| q.step == risk::STEP);
        let (true, Some(wanted)) = (delicate, changes) else {
            let t = self.store.decide(id, changes)?;
            // Landing may go on right away.
            *self.last_sync.lock().unwrap() = None;
            return Ok(t);
        };
        if t.status == "integrable" {
            bail!(
                "train {} has this work already: drop that train first, then send it back",
                t.train_id.as_deref().unwrap_or("?")
            );
        }
        self.store.decide(id, changes)?;
        let why = format!("you sent it back: {}", one_line(wanted));
        let failure = Failure { why: why.clone(), work: t.head_commit.clone(), ..Default::default() };
        let fix = Decision {
            action: Action::Fix,
            reason: "the user wants changes".into(),
            instruction: wanted.trim().to_string(),
            tier: None,
        };
        let verdict = self
            .apply(&t.id, &failure, &fix, "")
            .unwrap_or_else(|e| Verdict::Fail(format!("{why}; it could not be sent back: {e:#}")));
        match verdict {
            Verdict::Requeue(next, note) => {
                self.store.transition_requeuing(&t.id, "failed", Some(&why))?;
                self.store.transition(&t.id, "ready", Some(&next))?;
                self.store.event(Some(&t.id), None, "requeued", &note)?;
            }
            Verdict::Fail(why) => drop(self.store.transition(&t.id, "failed", Some(&why))?),
            _ => bail!("{why}"),
        }
        self.store.task(&t.id)
    }
}
