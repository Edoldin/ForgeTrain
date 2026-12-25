//! Running the steps of a task's process (see [`crate::flow`]) around the work itself.

use super::*;
use crate::flow::{self, APPROVAL, CHECK, FlowState, PLAN, ProcessConfig, SCENARIOS, State, StepConfig, StepState};
use std::collections::VecDeque;

/// Files named when asking for an approval.
const FILES_SHOWN: usize = 15;

/// What stops an agent now and not later: the task goes back to the queue instead of failing.
#[derive(Debug)]
pub(super) struct PutOff(pub String);

impl std::fmt::Display for PutOff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PutOff {}

/// What the steps of one phase look at.
pub(super) struct Job<'a> {
    /// Commit their agents see.
    pub(super) at: &'a str,
    /// The work they judge, as recorded with their results (empty before the work).
    pub(super) head: &'a str,
    start: &'a str,
    tests: &'a [String],
    log: &'a Path,
    /// A message of the user stops them: they plan or judge without it.
    heeds: bool,
}

/// How far the steps of a phase got.
enum Walk {
    Done,
    /// Turned down, by the step and why.
    Rejected(Vec<(String, Judgement)>),
    /// This step waits for the user.
    Approval(String),
    Stopped(End),
    Failed(String),
}

impl Engine {
    /// The process `task` uses, see [`flow::of`].
    pub fn process_of(&self, task: &Task) -> Result<Option<ProcessConfig>> {
        Ok(flow::of(&self.cfg.agent.process, task)?.cloned())
    }

    /// The steps `task` goes through: those of its process and, if it has scenarios, one that tries them.
    /// Without a process they are called [`flow::STANDARD`].
    pub fn steps_of(&self, task: &Task) -> Result<Option<ProcessConfig>> {
        let process = self.process_of(task)?;
        if self.store.scenarios(&task.id)?.list.is_empty() {
            return Ok(process);
        }
        Ok(Some(process.map_or_else(flow::only_scenarios, ProcessConfig::with_scenarios)))
    }

    /// Fails if tasks cannot use the process `name` ("" or "auto": by their labels).
    pub fn check_process(&self, name: &str) -> Result<()> {
        let name = name.trim();
        let all = &self.cfg.agent.process;
        let known = ["", "auto", flow::STANDARD].iter().any(|n| name.eq_ignore_ascii_case(n));
        if !known && all.iter().all(|p| !p.name.eq_ignore_ascii_case(name)) {
            let names: Vec<&str> = all.iter().map(|p| p.name.as_str()).chain([flow::STANDARD, "auto"]).collect();
            bail!("unknown process '{name}' (expected {})", names.join(", "));
        }
        Ok(())
    }

    /// The agent settings for `task`: the project's, with those of its process.
    pub(super) fn agent_for(&self, task: &Task) -> AgentConfig {
        let cfg = self.cfg.agent.clone();
        let Ok(Some(p)) = flow::of(&self.cfg.agent.process, task) else { return cfg };
        let mut cfg = with_provider(cfg, &p.provider);
        if !p.model.trim().is_empty() {
            cfg.model = p.model.trim().to_string();
            // Rules for single kinds of cheap runs stay.
            let cheap = ["warm_fix", "repair", "port"];
            for r in &mut cfg.route {
                if r.attempts.is_empty() || r.attempts.iter().any(|a| !cheap.contains(&a.as_str())) {
                    r.model.clear();
                }
            }
        }
        if p.max_budget_usd > 0.0 {
            cfg.max_budget_usd = p.max_budget_usd;
            cfg.route.iter_mut().for_each(|r| r.max_budget_usd = 0.0);
        }
        if !p.permissions.is_empty() {
            cfg.permissions = p.permissions.clone();
        }
        if p.timeout_minutes > 0 {
            cfg.timeout_minutes = p.timeout_minutes;
        }
        cfg.questions = p.questions.unwrap_or(cfg.questions);
        cfg
    }

    /// `task` uses another provider than the project: the models set for the project are not its own.
    pub(super) fn other_provider(&self, task: &Task) -> bool {
        self.agent_for(task).provider != self.cfg.agent.provider
    }

    /// The project's instructions for agents, with those of the task's process.
    pub(super) fn prompt_extra_for(&self, task: &Task) -> String {
        let mut extra = self.prompt_extra();
        if let Ok(Some(p)) = flow::of(&self.cfg.agent.process, task)
            && !p.instructions.trim().is_empty()
        {
            if !extra.is_empty() {
                extra.push_str("\n\n");
            }
            extra.push_str(p.instructions.trim());
        }
        extra
    }

    /// Finished work of `task` whose process stopped at a step after it: nothing has to be done again.
    pub(super) fn work_in_review(&self, task: &Task, branch: &str) -> Result<Option<String>> {
        let Some(f) = &task.recovery.flow else { return Ok(None) };
        let Some(head) = f.head.clone().filter(|_| f.text == task_text(task)) else { return Ok(None) };
        let same = gitops::branch_exists(&self.root, branch)
            && gitops::rev(&self.root, &format!("refs/heads/{branch}"))? == head;
        Ok(same.then_some(head))
    }

    /// Run the steps of `p` before the work: the plan the agent follows, or how this run ends.
    pub(super) fn before_work(
        &self,
        task: &Task,
        p: &ProcessConfig,
        ws: &Path,
        log: &Path,
    ) -> Result<std::result::Result<String, End>> {
        let id = &task.id;
        let text = task_text(task);
        self.store.update_recovery(id, |r| {
            let f = r.flow.get_or_insert_default();
            if f.process != p.name || f.text != text {
                *f = FlowState { process: p.name.clone(), text, fixes: f.fixes, ..Default::default() };
            }
            f.head = None;
        })?;
        let steps = p.phase(true);
        if steps.is_empty() {
            return Ok(Ok(String::new()));
        }
        let at = gitops::rev(ws, "HEAD")?;
        // Before there is a plan (or an approval of it), messages are for those who make it.
        let heeds = steps.iter().any(|s| s.kind == PLAN);
        let job = Job { at: &at, head: "", start: &at, tests: &[], log, heeds };
        loop {
            let walk = self.walk(id, p, &steps, &job)?;
            let unread = self.store.task(id)?.recovery.unread_ids();
            if !unread.is_empty() && matches!(walk, Walk::Stopped(End::Messaged) | Walk::Approval(_)) {
                self.store.read_messages(id, &unread, true)?;
                // Every plan and every work prompt has it from now on.
                if heeds {
                    procs::log_line(log, "--- planning again with the user's message");
                    self.store.update_recovery(id, |r| {
                        r.flow.get_or_insert_default().steps.retain(|step, _| steps.iter().all(|s| s.id != *step));
                    })?;
                    continue;
                }
            }
            match walk {
                Walk::Done => {
                    let flow = self.store.task(id)?.recovery.flow.unwrap_or_default();
                    return Ok(Ok(flow::plans(p, &flow)));
                }
                Walk::Approval(step) => {
                    let flow = self.store.task(id)?.recovery.flow.unwrap_or_default();
                    let plan = flow::plans(p, &flow);
                    let own = p.step(&step).map_or("", |s| s.prompt.trim());
                    let ask = if own.is_empty() { "Approve this plan?" } else { own };
                    let ask =
                        if plan.is_empty() { format!("{ask}\n\n{}", task.title) } else { format!("{ask}\n\n{plan}") };
                    return Ok(Err(End::Approval(step, ask)));
                }
                Walk::Rejected(why) => {
                    // Only the user turns down a plan: it is made again with their remarks.
                    let ids: Vec<String> = steps.iter().map(|s| s.id.clone()).collect();
                    self.store.update_recovery(id, |r| {
                        let f = r.flow.get_or_insert_default();
                        f.remarks.extend(why.into_iter().map(|(_, j)| j.notes()));
                        f.steps.retain(|step, _| !ids.contains(step));
                    })?;
                }
                Walk::Stopped(end) => return Ok(Err(end)),
                Walk::Failed(why) => bail!("{why}"),
            }
        }
    }

    /// Run the steps of `p` after the work `head`: what follows, and whether they found it lacking.
    /// `j` holds the signs of weakened tests.
    pub(super) fn after_work(
        &self,
        id: &str,
        p: &ProcessConfig,
        head: String,
        start: &str,
        j: Judgement,
    ) -> Result<(Result<End>, bool)> {
        let log = self.log_path(id);
        let text = task_text(&self.store.task(id)?);
        self.store.update_recovery(id, |r| {
            let f = r.flow.get_or_insert_default();
            if f.process != p.name || f.text != text {
                *f = FlowState { process: p.name.clone(), text, fixes: f.fixes, ..Default::default() };
            }
            // Results on earlier work say nothing about this one.
            f.steps.retain(|step, s| p.step(step).is_some() && (s.head.is_empty() || s.head == head));
            f.head = Some(head.clone());
        })?;
        let steps = p.phase(false);
        let job = Job { at: &head, head: &head, start, tests: &j.tests, log: &log, heeds: true };
        let walk = self.walk(id, p, &steps, &job)?;
        let task = self.store.task(id)?;
        let flow = task.recovery.flow.clone().unwrap_or_default();
        // The dashboard shows the verdict on the task itself as that of the judge.
        let accepts = steps.iter().filter(|s| s.kind == flow::REVIEW && s.focus == flow::ACCEPTANCE);
        let said = accepts.filter_map(|s| flow.steps.get(&s.id)?.judgement.clone()).next();
        let judgement = Judgement { tests: j.tests.clone(), ..said.unwrap_or(j.clone()) };
        self.store.update_recovery(id, |r| r.judgement = Some(judgement))?;
        if self.store.cancel_requested(id) {
            return Ok((Ok(End::Cancelled), false));
        }
        let over = |refused: Option<String>| {
            self.store.update_recovery(id, |r| {
                let f = r.flow.get_or_insert_default();
                (f.head, f.refused) = (None, refused);
            })
        };
        let why = match walk {
            Walk::Done => {
                over(None)?;
                let lacks = |j: &Judgement| j.verdict == Some(Unmet);
                let noted =
                    flow.steps.values().any(|s| s.state == State::Noted && s.judgement.as_ref().is_some_and(lacks));
                return Ok((Ok(End::Completed(head)), noted));
            }
            Walk::Approval(step) => {
                let ask = self.approval_text(&task, p, &step, &flow, &head, start);
                return Ok((Ok(End::Approval(step, ask)), false));
            }
            Walk::Stopped(end) => return Ok((Ok(end), false)),
            // Its work is kept: a retry goes on at the steps that did not run.
            Walk::Failed(why) => return Ok((Err(anyhow!("{why}")), false)),
            Walk::Rejected(why) => why,
        };
        over(Some(head.clone()))?;
        self.keep_output(id, None)?;
        // The user can take turned down work as it is (re-validate), except past their own approval.
        if steps.iter().all(|s| s.kind != APPROVAL) {
            self.store.set_head(id, &head)?;
        }
        let by_user = why.iter().any(|(step, _)| p.step(step).is_some_and(|s| s.kind == APPROVAL));
        let reasons: Vec<String> = why
            .iter()
            .map(|(step, j)| {
                let what = if j.missing.is_empty() { j.reason.clone() } else { j.missing.join(", ") };
                format!("{step}: {}", one_line(&what))
            })
            .collect();
        let reason = format!("{} {}", flow::TURNED_DOWN, reasons.join(" | "));
        if !by_user && flow.fixes >= p.max_fixes {
            self.quality_failed(id)?;
            return Ok((Err(anyhow!("{reason} (after {} fixes)", flow.fixes)), true));
        }
        if !by_user {
            self.store.update_recovery(id, |r| r.flow.get_or_insert_default().fixes += 1)?;
        }
        let instruction = match &why[..] {
            [(_, j)] => j.notes(),
            _ => {
                why.iter().map(|(step, j)| format!("From \"{step}\":\n{}", j.notes())).collect::<Vec<_>>().join("\n\n")
            }
        };
        let failure = Failure { why: reason.clone(), work: Some(head), ..Default::default() };
        let fix = Decision { action: Action::Fix, reason, instruction, tier: None };
        let end = self.apply(id, &failure, &fix, "process: ").and_then(|verdict| match verdict {
            Verdict::Requeue(why, note) => Ok(End::Requeue(why, note)),
            Verdict::Fail(why) => bail!("{why}"),
            _ => bail!("{}", failure.why),
        });
        Ok((end, true))
    }

    /// What the user sees when asked to approve finished work.
    fn approval_text(
        &self,
        task: &Task,
        p: &ProcessConfig,
        step: &str,
        flow: &FlowState,
        head: &str,
        start: &str,
    ) -> String {
        let own = p.step(step).map_or("", |s| s.prompt.trim());
        let mut text = if own.is_empty() { format!("Approve this work? {}", task.title) } else { own.to_string() };
        let mut found = String::new();
        for s in p.phase(false).iter().filter(|s| s.kind != APPROVAL) {
            if let Some(r) = flow.steps.get(&s.id).filter(|r| r.settled(s, head)) {
                found.push_str(&format!("\n- {}: {}", s.id, r.note));
            }
        }
        if !found.is_empty() {
            text.push_str(&format!("\n\nReviewed:{found}"));
        }
        if let Some(risk) = task.recovery.risk.as_ref().filter(|r| r.head == head && !r.found.is_empty()) {
            text.push_str(&format!("\n\nDelicate changes, which this approves too:\n{}", risk.list().trim_end()));
        }
        if let Ok(files) = gitops::changed_files(&self.root, start, head) {
            text.push_str(&format!("\n\nFiles changed ({}):", files.len()));
            for f in files.iter().take(FILES_SHOWN) {
                text.push_str(&format!("\n- {f}"));
            }
            if files.len() > FILES_SHOWN {
                text.push_str(&format!("\n- and {} more", files.len() - FILES_SHOWN));
            }
        }
        text
    }

    /// Run `steps`, each once those before it are done, until all are or something stops them.
    fn walk(&self, id: &str, p: &ProcessConfig, steps: &[&StepConfig], job: &Job) -> Result<Walk> {
        loop {
            let task = self.store.task(id)?;
            let flow = task.recovery.flow.clone().unwrap_or_default();
            // They may have been changed while they were tried.
            let scenarios = self.store.scenarios(id)?.version;
            let done = |s: &StepConfig| {
                let r = flow.steps.get(&s.id).filter(|r| r.settled(s, job.head))?;
                (s.kind != SCENARIOS || r.scenarios == scenarios).then_some(r)
            };
            // Once all is planned, messages are for the agent that does the work.
            let planned = job.head.is_empty() && steps.iter().all(|s| done(s).is_some());
            if self.halts(id, job) && !(planned && !self.stopping() && !task.cancel_requested) {
                return Ok(Walk::Stopped(self.stop_reason(id)));
            }
            let rejected: Vec<(String, Judgement)> = steps
                .iter()
                .filter_map(|s| done(s).filter(|r| r.state == State::Rejected).map(|r| (s, r)))
                .map(|(s, r)| (s.id.clone(), r.judgement.clone().unwrap_or_default()))
                .collect();
            if !rejected.is_empty() {
                return Ok(Walk::Rejected(rejected));
            }
            let next: Vec<&StepConfig> = steps
                .iter()
                .copied()
                .filter(|s| done(s).is_none())
                .filter(|s| {
                    let mut before = steps.iter().filter(|o| s.after.contains(&o.id));
                    before.all(|o| done(o).is_some())
                })
                .collect();
            let (asks, runs): (Vec<&StepConfig>, Vec<&StepConfig>) = next.into_iter().partition(|s| s.kind == APPROVAL);
            if runs.is_empty() {
                let Some(ask) = asks.first() else { return Ok(Walk::Done) };
                self.set_step(id, ask, StepState::new(ask, job.head, State::Waiting))?;
                return Ok(Walk::Approval(ask.id.clone()));
            }
            if let Some(why) = self.daily_budget_reached()? {
                return Ok(Walk::Stopped(End::Deferred(why)));
            }
            // Checks share the task's worktree, so they take turns; each agent has a worktree of its own.
            let (checks, agents): (Vec<&StepConfig>, Vec<&StepConfig>) =
                runs.into_iter().partition(|s| s.kind == CHECK);
            let count = agents.len();
            let mut queue: VecDeque<Vec<&StepConfig>> = agents.into_iter().map(|s| vec![s]).collect();
            if !checks.is_empty() {
                queue.push_front(checks);
            }
            let workers = queue.len().min(p.parallel.max(1) as usize);
            let queue = Mutex::new(queue);
            let results: Vec<Result<()>> = std::thread::scope(|scope| {
                let work = || -> Result<()> {
                    loop {
                        // Not in the condition: the lock would be held while the steps run.
                        let steps = queue.lock().unwrap().pop_front();
                        let Some(steps) = steps else { return Ok(()) };
                        for s in steps {
                            self.run_step(&task, p, &flow, s, job, count)?;
                        }
                    }
                };
                let threads: Vec<_> = (0..workers).map(|_| scope.spawn(work)).collect();
                threads.into_iter().map(|t| t.join().unwrap_or_else(|_| bail!("a step crashed"))).collect()
            });
            let mut failed = None;
            for r in results {
                if let Err(e) = r {
                    match e.downcast_ref::<PutOff>() {
                        Some(PutOff(why)) => return Ok(Walk::Stopped(End::Deferred(why.clone()))),
                        None => failed = Some(format!("{e:#}")),
                    }
                }
            }
            if failed.is_some() && self.halts(id, job) {
                return Ok(Walk::Stopped(self.stop_reason(id)));
            }
            if let Some(why) = failed {
                return Ok(Walk::Failed(why));
            }
        }
    }

    /// The steps of `job` must stop now.
    fn halts(&self, id: &str, job: &Job) -> bool {
        if job.heeds { self.interrupted(id) } else { self.stopping() || self.store.cancel_requested(id) }
    }

    fn set_step(&self, id: &str, step: &StepConfig, state: StepState) -> Result<()> {
        self.store.update_recovery(id, |r| {
            r.flow.get_or_insert_default().steps.insert(step.id.clone(), state);
        })
    }

    /// Run one step and record how it went. Fails if it could not run and the process needs it.
    /// `among`: how many share what is left of the task's budget.
    fn run_step(
        &self,
        task: &Task,
        p: &ProcessConfig,
        flow: &FlowState,
        step: &StepConfig,
        job: &Job,
        among: usize,
    ) -> Result<()> {
        let id = &task.id;
        if self.halts(id, job) {
            return Ok(());
        }
        // Also when it cannot run: with those of before it would run again and again.
        let scenarios = if step.kind == SCENARIOS { self.store.scenarios(id)?.version } else { 0 };
        let new = |state| StepState { scenarios, ..StepState::new(step, job.head, state) };
        self.set_step(id, step, new(State::Running))?;
        procs::log_line(job.log, &format!("--- step {} ({}) started", step.id, step.kind));
        let mut spent = 0.0;
        let result = match step.kind.as_str() {
            CHECK => self.check_step(task, step, job),
            PLAN => self.plan_step(task, p, flow, step, job, among, &mut spent),
            SCENARIOS => self.scenarios_step(task, step, job, among, &mut spent),
            _ => self.review_step(task, p, flow, step, job, among, &mut spent),
        };
        let mut failed = None;
        let mut state = match result {
            Ok(Some(state)) => state,
            // Stopped: it runs again with the task.
            Ok(None) => return Ok(()),
            Err(_) if self.halts(id, job) => return Ok(()),
            Err(e) if e.is::<PutOff>() => return Err(e),
            Err(e) => {
                let needed = step.kind == PLAN || step.blocks;
                let mut s = new(if needed { State::Failed } else { State::Skipped });
                s.note = format!("could not run: {e:#}");
                if needed {
                    failed = Some(anyhow!("step '{}' could not run: {e:#}", step.id));
                }
                s
            }
        };
        state.cost_usd = spent;
        if spent > 0.0 && step.kind != PLAN {
            self.store.update_recovery(id, |r| r.judge_cost_usd += spent)?;
        }
        let kind = match state.state {
            State::Passed => "step_passed",
            State::Rejected => "step_rejected",
            State::Noted => "step_noted",
            State::Skipped => "step_skipped",
            _ => "step_failed",
        };
        let cost = if spent > 0.0 { format!(" ({})", usd(spent)) } else { String::new() };
        let note = format!("{}: {}{cost}", step.id, state.note);
        procs::log_line(job.log, &format!("--- {kind}: {note}"));
        self.set_step(id, step, state)?;
        self.store.event(Some(id), None, kind, &note)?;
        failed.map_or(Ok(()), Err)
    }

    /// Agent settings and limits of a plan or review step.
    pub(super) fn step_agent(
        &self,
        task: &Task,
        step: &StepConfig,
        among: usize,
    ) -> Result<(AgentConfig, agent::RunLimits)> {
        let own = self.agent_for(task);
        let cfg = with_provider(own.clone(), &step.provider);
        let mut limits = self.small_limits(task, "", step.max_budget_usd)?;
        // Steps running together must not each spend all that is left.
        let left = self.limits_for(task).0.budget_usd.map(|left| left / among.max(1) as f64);
        limits.budget_usd = [limits.budget_usd, left].into_iter().flatten().reduce(f64::min);
        limits.model = match step.model.trim() {
            "" | AUTO if cfg.provider == own.provider => self.mid_model(task),
            "" | AUTO => agent::mid_model(&cfg.provider).map(str::to_string),
            model => Some(model.to_string()),
        };
        Ok((cfg, limits))
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_step(
        &self,
        task: &Task,
        p: &ProcessConfig,
        flow: &FlowState,
        step: &StepConfig,
        job: &Job,
        among: usize,
        spent: &mut f64,
    ) -> Result<Option<StepState>> {
        let (cfg, limits) = self.step_agent(task, step, among)?;
        let so_far = flow::plans(p, flow);
        let prompt = flow::plan_prompt(task, step, flow, &so_far, &self.prompt_extra_for(task));
        let said = self.ask(&cfg, task, &format!("plan-{}", step.id), job.at, &prompt, limits, spent)?;
        let plan = flow::clip_plan(&said);
        if plan.is_empty() {
            bail!("the agent gave no plan");
        }
        let mut s = StepState::new(step, job.head, State::Passed);
        s.note = one_line(plan.lines().map(|l| l.trim_start_matches('#').trim()).find(|l| !l.is_empty()).unwrap_or(""));
        s.plan = plan;
        Ok(Some(s))
    }

    #[allow(clippy::too_many_arguments)]
    fn review_step(
        &self,
        task: &Task,
        p: &ProcessConfig,
        flow: &FlowState,
        step: &StepConfig,
        job: &Job,
        among: usize,
        spent: &mut f64,
    ) -> Result<Option<StepState>> {
        let (cfg, limits) = self.step_agent(task, step, among)?;
        let focus = step.looks_at();
        let prompt = judge::prompt(
            &self.root,
            task,
            job.start,
            job.head,
            self.cfg.validation.task_checks(),
            // Weakened tests are for those who look at the task or at its tests.
            if focus.is_none() || step.focus == "tests" { job.tests } else { &[] },
            focus.as_deref(),
            &flow::plans(p, flow),
        );
        // Whether the task was done may come with instructions of its own too.
        let prompt = match (&focus, step.prompt.trim()) {
            (None, own) if !own.is_empty() => format!("{prompt}\nAlso, for this project: {own}\n"),
            _ => prompt,
        };
        let said = self.ask(&cfg, task, &format!("step-{}", step.id), job.at, &prompt, limits, spent)?;
        let j = judge::parse(&said).context("the answer has no usable JSON verdict")?;
        let mut s = StepState::new(step, job.head, flow::outcome(step, &j));
        s.note = match j.verdict {
            Some(judge::Verdict::Unsure) => format!("could not tell: {}", j.reason),
            _ => j.reason.clone(),
        };
        s.judgement = Some(j);
        Ok(Some(s))
    }

    fn check_step(&self, task: &Task, step: &StepConfig, job: &Job) -> Result<Option<StepState>> {
        let id = &task.id;
        let ws = self.cfg.work_root(&self.root).join(id);
        if !gitops::is_worktree(&ws) {
            let _g = self.git_lock.lock().unwrap();
            if ws.exists() {
                gitops::remove_worktree(&self.root, &ws)?;
            }
            let branch = format!("forgetrain/task-{id}");
            gitops::add_worktree(&self.root, &ws, &branch, job.start).context("creating task worktree")?;
            self.store.set_workspace(id, &branch, &ws.to_string_lossy())?;
        }
        if gitops::rev(&ws, "HEAD")? != job.head {
            bail!("the task's worktree no longer holds the work to check");
        }
        let log = self.log_path(&format!("step-{}-{id}", step.id));
        procs::log_line(&log, &format!("\n=== forgetrain: step {} started {} ===", step.id, crate::store::now()));
        let stop = || self.halts(id, job);
        Ok(match self.validate(Some(id), &ws, &log, &stop, &step.commands, Stage::Task)? {
            Check::Stopped => None,
            Check::Pass => {
                let mut s = StepState::new(step, job.head, State::Passed);
                s.note = "passes".into();
                Some(s)
            }
            Check::Fail(f) => {
                let j = Judgement {
                    verdict: Some(Unmet),
                    reason: f.why.clone(),
                    instruction: format!("Make this check pass: {}\nIts last output:\n{}", f.command, f.output),
                    ..Default::default()
                };
                let mut s = StepState::new(step, job.head, flow::outcome(step, &j));
                s.note = f.why;
                s.judgement = Some(j);
                Some(s)
            }
        })
    }
}

/// `cfg` for another provider: what was set for the first one does not fit it.
fn with_provider(cfg: AgentConfig, provider: &str) -> AgentConfig {
    if provider.is_empty() || provider == cfg.provider {
        return cfg;
    }
    let model = if cfg.model == AUTO { AUTO.to_string() } else { String::new() };
    AgentConfig {
        provider: provider.to_string(),
        executable: String::new(),
        args: vec![],
        extra_args: vec![],
        route: vec![],
        model,
        ..cfg
    }
}

pub(super) fn one_line(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(300) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line,
    }
}
