//! "Why isn't it running?": one answer for the dashboard, the CLI, MCP and `status`.

use super::Engine;
use crate::epics::{self, Graph};
use crate::failure;
use crate::store::Task;
use anyhow::Result;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

/// Why a backlog or ready task does not run now.
#[derive(Debug, Clone, Serialize)]
pub struct Waiting {
    /// question | approval | proposal | scenarios | blocked | splitting | improving | epic | dependency | overlap | unlanded | budget | accounts | slot
    pub kind: &'static str,
    pub reason: String,
    /// When a pause is expected to end (RFC 3339), if known.
    pub until: Option<String>,
    /// For `blocked`: the failed or cancelled tasks in the way.
    pub blocked_by: Vec<String>,
}

impl Waiting {
    fn new(kind: &'static str, reason: String) -> Self {
        Self { kind, reason, until: None, blocked_by: vec![] }
    }
}

/// Something that currently stops every new agent run.
#[derive(Debug, Clone, Serialize)]
pub struct Pause {
    /// unlanded | budget | accounts
    pub kind: &'static str,
    pub reason: String,
    /// When it is expected to end by itself (RFC 3339), if known.
    pub until: Option<String>,
}

/// Tasks a train validated that are not in the base yet.
#[derive(Debug, Clone, Serialize)]
pub struct Validated {
    pub count: i64,
    /// The newest candidate waiting to land: landing it lands those below it too.
    pub train: Option<String>,
}

/// "<what> until <local time>", or just "<what>" when the end is not known.
fn paused(kind: &'static str, what: &str, until: Option<DateTime<Utc>>, why: &str) -> Pause {
    let end = until.map(|t| format!(" until {}", t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M")));
    Pause {
        kind,
        reason: format!("{what}{}: {why}", end.unwrap_or_default()),
        until: until.map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, true)),
    }
}

/// The failed or cancelled tasks behind task `id` not being able to start.
fn blocking_roots(graph: &mut Graph, all: &[Task], id: &str, seen: &mut HashSet<String>, out: &mut Vec<String>) {
    for dep in graph.blocking_dependencies(id) {
        root(graph, all, &dep, seen, out);
    }
}

fn root(graph: &mut Graph, all: &[Task], id: &str, seen: &mut HashSet<String>, out: &mut Vec<String>) {
    if !seen.insert(id.to_string()) {
        return;
    }
    match graph.status(id).as_str() {
        "failed" | "cancelled" => out.push(id.to_string()),
        // A blocked epic: what blocks it is among its subtasks.
        epics::BLOCKED => {
            for c in all.iter().filter(|c| c.parent_id.as_deref() == Some(id)) {
                root(graph, all, &c.id, seen, out);
            }
        }
        _ => blocking_roots(graph, all, id, seen, out),
    }
}

impl Engine {
    /// What stops new agent runs now, from what is already known (no provider is asked).
    pub fn pauses(&self) -> Result<Vec<Pause>> {
        let mut found = vec![];
        if let Some(u) = self.unlanded_pause()? {
            found.push(Pause { kind: "unlanded", reason: u.reason, until: None });
        }
        if let Some(why) = self.daily_budget_reached()? {
            let until = self.store.budget_resumes_at(self.cfg.agent.daily_budget_usd)?;
            found.push(paused("budget", "budget paused", until, &why));
        }
        if let Some(why) = self.accounts_exhausted(true) {
            let until = crate::accounts::Accounts::open_default()
                .and_then(|a| a.resumes_at(&self.cfg.agent.provider))
                .ok()
                .flatten();
            found.push(paused("accounts", "accounts exhausted", until, &why));
        }
        Ok(found)
    }

    /// Tasks validated by a train and not in the base yet, if any.
    pub fn validated(&self) -> Result<Option<Validated>> {
        let count = self.store.count("integrable")?;
        if count == 0 {
            return Ok(None);
        }
        let train = self.store.trains(200)?.into_iter().find(|t| self.awaits_landing(t)).map(|t| t.id);
        Ok(Some(Validated { count, train }))
    }

    /// Why each backlog or ready task among `tasks` does not run now, by id. Tasks with no entry are
    /// not waiting for anything (or, in the backlog, only to be queued).
    pub fn waiting_reasons(&self, tasks: &[Task]) -> Result<HashMap<String, Waiting>> {
        let mut found = HashMap::new();
        for t in tasks.iter().filter(|t| matches!(t.status.as_str(), "completed" | "integrable")) {
            if t.recovery.open_question().is_some_and(|q| q.step == crate::risk::STEP) {
                let what = t.recovery.risk.as_ref().map(|r| r.summary()).unwrap_or_default();
                let why = format!("waiting for your approval of delicate changes: {what}");
                found.insert(t.id.clone(), Waiting::new("approval", why));
            }
        }
        let queued = |t: &&Task| matches!(t.status.as_str(), "backlog" | "ready");
        if !tasks.iter().any(|t| queued(&t)) {
            return Ok(found);
        }
        let all = self.store.tasks(None)?;
        let mut graph = self.store.graph()?;
        let scenarios = self.store.all_scenarios()?;
        let max = self.cfg.project.max_parallel;
        let active = self.active_tasks();
        let running = all.iter().filter(|t| t.status == "running" || active.contains(&t.id)).count();
        let free = max.saturating_sub(running);
        // Tasks that could start now, in queue order: the first `free` of them do.
        let startable: Vec<String> = self
            .store
            .runnable()?
            .into_iter()
            .filter(|t| t.waiting.is_none() && !active.contains(&t.id))
            .map(|t| t.id)
            .collect();
        let pause = match tasks.iter().any(|t| t.status == "ready") {
            true => self.pauses()?.into_iter().next(),
            false => None,
        };
        for t in tasks.iter().filter(queued) {
            let ready = t.status == "ready";
            if graph.is_container(&t.id) {
                if ready {
                    let why = "an epic never runs itself; its subtasks do".to_string();
                    found.insert(t.id.clone(), Waiting::new("epic", why));
                }
                continue;
            }
            if self.store.is_refining(&t.id) {
                found.insert(t.id.clone(), Waiting::new("improving", "an agent is improving its text".into()));
                continue;
            }
            if self.store.is_writing_scenarios(&t.id) {
                let why = "an agent is writing scenarios for it".to_string();
                found.insert(t.id.clone(), Waiting::new("improving", why));
                continue;
            }
            if self.store.is_splitting(&t.id) {
                found.insert(t.id.clone(), Waiting::new("splitting", "being split into subtasks".into()));
                continue;
            }
            if let Some(q) = t.recovery.open_question().filter(|q| !q.step.is_empty()) {
                let why = format!("waiting for your approval ({})", q.step);
                found.insert(t.id.clone(), Waiting::new("approval", why));
                continue;
            }
            if let Some(q) = t.recovery.open_question() {
                let why = format!("waiting for your answer: {}", q.question);
                found.insert(t.id.clone(), Waiting::new("question", why));
                continue;
            }
            if ready && t.open_proposal().is_some() {
                let why = "waiting for you to accept or discard its improved text".to_string();
                found.insert(t.id.clone(), Waiting::new("proposal", why));
                continue;
            }
            if ready && scenarios.get(&t.id).is_some_and(|s| !s.proposed.is_empty()) {
                let why = "waiting for you to accept or discard its proposed scenarios".to_string();
                found.insert(t.id.clone(), Waiting::new("scenarios", why));
                continue;
            }
            let mut roots = vec![];
            blocking_roots(&mut graph, &all, &t.id, &mut HashSet::new(), &mut roots);
            if !roots.is_empty() {
                let list: Vec<String> =
                    roots.iter().map(|id| format!("dependency {id} {}", graph.status(id))).collect();
                let mut w = Waiting::new("blocked", format!("blocked: {}", list.join(", ")));
                w.blocked_by = roots;
                found.insert(t.id.clone(), w);
                continue;
            }
            if !ready {
                continue;
            }
            let open: Vec<String> = t
                .depends_on
                .iter()
                .map(|d| (d, graph.status(d)))
                .filter(|(_, status)| !epics::is_done(status))
                .map(|(d, status)| format!("{d} ({status})"))
                .collect();
            let waiting = if !open.is_empty() {
                Waiting::new("dependency", format!("waiting for dependency {}", open.join(", ")))
            } else if !graph.dependencies_satisfied(&t.id) {
                let deps = t.depends_on.join(", ");
                Waiting::new("dependency", format!("waiting for the train integrating {deps}"))
            } else if let Some(p) = pause.as_ref().filter(|p| p.kind != "unlanded" || t.recovery.pull_fix.is_none()) {
                let mut w = Waiting::new(p.kind, p.reason.clone());
                w.until = p.until.clone();
                w
            } else if let Some(why) = &t.waiting {
                let kind = match why {
                    w if w.starts_with("overlaps") => "overlap",
                    w if w.starts_with(crate::automodel::WAIT_PREFIX) => "accounts",
                    _ => "dependency",
                };
                Waiting::new(kind, why.clone())
            } else {
                match startable.iter().position(|id| id == &t.id) {
                    Some(at) if at >= free => {
                        let ahead = at - free;
                        let queue = if ahead > 0 { format!(", {ahead} task(s) ahead") } else { String::new() };
                        let why = format!("no free slot ({running} of {max} agents running{queue})");
                        Waiting::new("slot", why)
                    }
                    _ => continue,
                }
            };
            found.insert(t.id.clone(), waiting);
        }
        Ok(found)
    }

    /// Tasks as JSON with what users need to act on them: `retry` (advice), `waiting_reason` (with
    /// `waiting_kind`, `waiting_until` and `blocked_by`) and `failure` (see [`failure::explain`]).
    /// What waits for the user in unfinished tasks: a question, an approval or a text to review.
    pub fn asks_you(&self) -> Result<Vec<Value>> {
        let scenarios = self.store.all_scenarios()?;
        let open = ["backlog", "ready", "completed", "integrable", "failed"];
        let mut found = vec![];
        for t in self.store.tasks(None)?.iter().filter(|t| open.contains(&t.status.as_str())) {
            let (kind, text) = if let Some(q) = t.recovery.open_question().filter(|_| t.status != "failed") {
                (if q.step.is_empty() { "question" } else { "approval" }, q.question.lines().next().unwrap_or_default())
            } else if let Some(p) = t.open_proposal() {
                ("proposal", p.title.as_str())
            } else if scenarios.get(&t.id).is_some_and(|s| !s.proposed.is_empty()) {
                ("scenarios", "")
            } else {
                continue;
            };
            found.push(json!({ "kind": kind, "task": t.id, "title": t.title, "text": text }));
        }
        for t in self.store.trains(50)?.iter().filter(|t| matches!(t.status.as_str(), "passed" | "partial" | "landing"))
        {
            if let Some(p) = t.pull.as_ref().filter(|p| p.needs_you) {
                found
                    .push(json!({ "kind": "pull", "train": t.id, "title": format!("Train {}", t.id), "text": p.note }));
            }
        }
        Ok(found)
    }

    pub fn describe_tasks(&self, tasks: &[Task]) -> Result<Vec<Value>> {
        let mut waiting = self.waiting_reasons(tasks)?;
        let scenarios = self.store.all_scenarios()?;
        // Usage is only looked up if a queued task needs a prediction.
        let mut quota = None;
        Ok(tasks
            .iter()
            .map(|t| {
                let mut v = json!(t);
                if self.cfg.validation.risk == "off"
                    && let Some(r) = v["recovery"].as_object_mut()
                {
                    r.remove("risk");
                }
                if !self.cfg.agent.process.is_empty() || t.process.is_some() {
                    v["process_used"] = match self.process_of(t) {
                        Ok(p) => json!(p.map(|p| p.name)),
                        // It cannot run until another is chosen.
                        Err(_) => json!(t.process),
                    };
                }
                // The model the next attempt would get, or the one the latest attempt got.
                if !matches!(t.status.as_str(), "backlog" | "ready") {
                    if let Some(run) = &t.recovery.auto {
                        v["auto"] = json!(run);
                    }
                } else if self.auto_applies(t, None) {
                    let c = self.choice_with(t, quota.get_or_insert_with(|| self.quota(false)));
                    v["auto"] = json!({ "tier": c.tier, "model": c.model, "label": c.label(), "predicted": true });
                }
                let advice = self.retry_advice(t);
                if let Some(why) = failure::explain(t, advice.as_ref()) {
                    v["failure"] = json!(why);
                }
                if let Some(advice) = advice {
                    v["retry"] = json!(advice);
                }
                // Failed tasks can be improved too, and do not wait for anything.
                if crate::refine::STATUSES.contains(&t.status.as_str()) && self.store.is_refining(&t.id) {
                    v["improving"] = json!(true);
                }
                if crate::refine::STATUSES.contains(&t.status.as_str()) && self.store.is_writing_scenarios(&t.id) {
                    v["writing_scenarios"] = json!(true);
                }
                // Only how many: agents read this too.
                if let Some(s) = scenarios.get(&t.id) {
                    v["scenarios"] = s.summary();
                }
                if let Some(w) = waiting.remove(&t.id) {
                    v["waiting_reason"] = json!(w.reason);
                    v["waiting_kind"] = json!(w.kind);
                    if let Some(until) = w.until {
                        v["waiting_until"] = json!(until);
                    }
                    if !w.blocked_by.is_empty() {
                        v["blocked_by"] = json!(w.blocked_by);
                    }
                }
                v
            })
            .collect())
    }
}
