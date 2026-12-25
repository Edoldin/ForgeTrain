//! Processes: how a task gets done, as a graph of steps with settings of its own (`[[agent.process]]`).
//! Steps before the work plan it; those after it check, review or approve it, and what they turn down
//! goes back to the agent. Steps that do not depend on each other run at the same time.

use crate::judge::{Judgement, Verdict};
use crate::store::Task;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};

pub const PLAN: &str = "plan";
pub const WORK: &str = "work";
pub const CHECK: &str = "check";
pub const REVIEW: &str = "review";
pub const APPROVAL: &str = "approval";
/// Tries the task's hidden scenarios on the finished program (see [`crate::scenarios`]).
pub const SCENARIOS: &str = "scenarios";
pub const KINDS: &[&str] = &[PLAN, WORK, CHECK, REVIEW, SCENARIOS, APPROVAL];

/// `Task::process` of a task that uses no process, whatever its labels.
pub const STANDARD: &str = "standard";

pub const ACCEPTANCE: &str = "acceptance";
const CUSTOM: &str = "custom";
/// What a review looks at: name, title and what its agent is told.
pub const FOCUSES: &[(&str, &str, &str)] = &[
    (ACCEPTANCE, "Does what was asked", ""),
    (
        "security",
        "Security",
        "security: input that is not validated or escaped, missing permission checks, secrets in code or logs, \
         unsafe use of files, commands, queries or the network, risky new dependencies",
    ),
    (
        "tests",
        "Tests",
        "tests: whether the changed behaviour is tested, whether each new test would fail if the change were \
         wrong, and whether important edge cases and errors are left out",
    ),
    (
        "quality",
        "Code quality",
        "code quality: bugs, unhandled errors, needless complexity, duplicated code and departures from how the \
         rest of this repository does things",
    ),
    (
        "performance",
        "Performance",
        "performance: work repeated in loops, queries or requests per item, unbounded memory, and slow work where \
         users wait",
    ),
    (CUSTOM, "Your own instructions", ""),
];

/// How the error of work its process turned down starts.
pub const TURNED_DOWN: &str = "the work was turned down:";

const MAX_STEPS: usize = 20;
/// Longest plan kept with a task, in characters.
const PLAN_MAX: usize = 8000;

const STEP_BUDGET: f64 = 0.3;
/// Of trying scenarios without a step of the user's: using a program takes more turns than reading it.
const TRYING_BUDGET: f64 = 1.0;

fn is_step_budget(v: &f64) -> bool {
    *v == STEP_BUDGET
}

fn is_default<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
}

/// One process.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProcessConfig {
    pub name: String,
    #[serde(skip_serializing_if = "is_default")]
    pub description: String,
    /// Tasks with any of these labels use it, unless they name another.
    #[serde(skip_serializing_if = "is_default")]
    pub labels: Vec<String>,
    /// Tasks that name no process and match no labels use this one.
    #[serde(skip_serializing_if = "is_default")]
    pub default: bool,
    /// Provider, model, permissions and budget of the agent that does the work (empty = the project's).
    #[serde(skip_serializing_if = "is_default")]
    pub provider: String,
    #[serde(skip_serializing_if = "is_default")]
    pub model: String,
    #[serde(skip_serializing_if = "is_default")]
    pub permissions: String,
    /// Spending limit of a task, all its steps included (0 = the project's).
    #[serde(skip_serializing_if = "is_default")]
    pub max_budget_usd: f64,
    /// Minutes per agent run (0 = the project's).
    #[serde(skip_serializing_if = "is_default")]
    pub timeout_minutes: u64,
    /// Whether its agents may ask you (unset = the project's setting).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub questions: Option<bool>,
    /// Added to the project's instructions.
    #[serde(skip_serializing_if = "is_default")]
    pub instructions: String,
    /// How often the work goes back to be corrected before the task fails.
    pub max_fixes: u32,
    /// Reviews running at the same time, per task.
    pub parallel: u32,
    #[serde(rename = "step")]
    pub steps: Vec<StepConfig>,
}

impl Default for ProcessConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            description: String::new(),
            labels: vec![],
            default: false,
            provider: String::new(),
            model: String::new(),
            permissions: String::new(),
            max_budget_usd: 0.0,
            timeout_minutes: 0,
            questions: None,
            instructions: String::new(),
            max_fixes: 2,
            parallel: 3,
            steps: vec![],
        }
    }
}

/// One step of a process.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StepConfig {
    pub id: String,
    /// plan | work | check | review | scenarios | approval
    pub kind: String,
    /// Steps that must be done before this one.
    #[serde(skip_serializing_if = "is_default")]
    pub after: Vec<String>,
    /// Reviews: what they look at (see [`FOCUSES`]).
    #[serde(skip_serializing_if = "is_default")]
    pub focus: String,
    /// More instructions for a plan, a review or who tries the scenarios; what to ask you, for an approval.
    #[serde(skip_serializing_if = "is_default")]
    pub prompt: String,
    /// Checks: the commands to run.
    #[serde(skip_serializing_if = "is_default")]
    pub commands: Vec<String>,
    /// Scenarios: the command that starts the program and stays in the foreground, which should listen on
    /// the port in the variable PORT; and where it then answers (`$PORT` in it is replaced).
    #[serde(skip_serializing_if = "is_default")]
    pub start: String,
    #[serde(skip_serializing_if = "is_default")]
    pub url: String,
    /// Plans, reviews and scenarios: agent CLI (empty = that of the work) and model (empty = its mid-tier one).
    #[serde(skip_serializing_if = "is_default")]
    pub provider: String,
    #[serde(skip_serializing_if = "is_default")]
    pub model: String,
    /// Plans, reviews and scenarios: spending limit of one run (USD, 0 = none).
    #[serde(skip_serializing_if = "is_step_budget")]
    pub max_budget_usd: f64,
    /// Checks, reviews and scenarios: what they turn down is corrected. Otherwise it is only noted.
    #[serde(skip_serializing_if = "Clone::clone")]
    pub blocks: bool,
}

impl Default for StepConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            kind: String::new(),
            after: vec![],
            focus: String::new(),
            prompt: String::new(),
            commands: vec![],
            start: String::new(),
            url: String::new(),
            provider: String::new(),
            model: String::new(),
            max_budget_usd: STEP_BUDGET,
            blocks: true,
        }
    }
}

impl StepConfig {
    /// What a review looks at, in words for its agent. None: whether the task was done.
    pub fn looks_at(&self) -> Option<String> {
        let own = self.prompt.trim();
        let known = FOCUSES.iter().find(|f| f.0 == self.focus).map_or("", |f| f.2);
        match (known, own) {
            ("", _) if self.focus != CUSTOM => None,
            ("", own) => Some(own.to_string()),
            (known, "") => Some(known.to_string()),
            (known, own) => Some(format!("{known}. {own}")),
        }
    }

    /// Changes with the settings of the step: a result obtained with others does not count.
    fn fingerprint(&self) -> String {
        let mut h = DefaultHasher::new();
        serde_json::to_string(self).unwrap_or_default().hash(&mut h);
        format!("{:016x}", h.finish())
    }
}

impl ProcessConfig {
    pub fn step(&self, id: &str) -> Option<&StepConfig> {
        self.steps.iter().find(|s| s.id == id)
    }

    /// Steps before the work (`before`) or after it.
    pub fn phase(&self, before: bool) -> Vec<&StepConfig> {
        let work = self.steps.iter().find(|s| s.kind == WORK).map_or("", |s| s.id.as_str());
        let plan = self.ancestors(work);
        self.steps.iter().filter(|s| s.id != work && plan.contains(s.id.as_str()) == before).collect()
    }

    /// This process with a step that tries scenarios beside its reviews, if it has none.
    pub fn with_scenarios(mut self) -> Self {
        if self.steps.iter().any(|s| s.kind == SCENARIOS) {
            return self;
        }
        let mut id = SCENARIOS.to_string();
        while self.steps.iter().any(|s| s.id.eq_ignore_ascii_case(&id)) {
            id.push('-');
        }
        let after = self.steps.iter().filter(|s| s.kind == WORK).map(|s| s.id.clone()).collect();
        let kind = SCENARIOS.to_string();
        self.steps.push(StepConfig { id, kind, after, max_budget_usd: TRYING_BUDGET, ..Default::default() });
        self
    }

    /// Steps that must be done before `id`, directly or not.
    fn ancestors<'a>(&'a self, id: &str) -> HashSet<&'a str> {
        let mut found = HashSet::new();
        let mut todo: Vec<&str> = self.step(id).into_iter().flat_map(|s| &s.after).map(String::as_str).collect();
        while let Some(id) = todo.pop() {
            if found.insert(id) {
                todo.extend(self.step(id).into_iter().flat_map(|s| &s.after).map(String::as_str));
            }
        }
        found
    }

    fn check(&self) -> Result<()> {
        let name = self.name.as_str();
        let plain = |s: &str, more: &[char], max: usize| {
            !s.is_empty() && s.len() <= max && s.chars().all(|c| c.is_ascii_alphanumeric() || more.contains(&c))
        };
        if !plain(name, &['-', '_', ' '], 40) || name.trim() != name {
            bail!("a process needs a name of letters, digits, spaces, '-' or '_' (at most 40), not '{name}'");
        }
        if [STANDARD, "auto"].iter().any(|r| name.eq_ignore_ascii_case(r)) {
            bail!("no process can be called '{name}'");
        }
        let own = |why: String| anyhow::anyhow!("process '{name}': {why}");
        if !self.provider.is_empty() && !crate::agent::PROVIDERS.contains(&self.provider.as_str()) {
            return Err(own(format!("unknown provider '{}'", self.provider)));
        }
        if !self.permissions.is_empty() && !crate::config::PERMISSIONS.contains(&self.permissions.as_str()) {
            return Err(own(format!("unknown permissions '{}' (expected edit, auto or full)", self.permissions)));
        }
        let budgets = self.steps.iter().map(|s| s.max_budget_usd).chain([self.max_budget_usd]);
        if budgets.into_iter().any(|b| !b.is_finite() || b < 0.0) {
            return Err(own("budgets must be zero (no limit) or positive amounts in USD".into()));
        }
        if !(1..=10).contains(&self.parallel) {
            return Err(own("parallel must be from 1 to 10".into()));
        }
        if self.max_fixes > 10 {
            return Err(own("max_fixes can be at most 10".into()));
        }
        if self.steps.len() > MAX_STEPS {
            return Err(own(format!("at most {MAX_STEPS} steps")));
        }
        let mut ids = HashSet::new();
        for s in &self.steps {
            let id = s.id.as_str();
            if !plain(id, &['-', '_'], 24) {
                return Err(own(format!("a step needs an id of letters, digits, '-' or '_' (at most 24), not '{id}'")));
            }
            // Ids name log files, and some file systems ignore case.
            if !ids.insert(id.to_ascii_lowercase()) {
                return Err(own(format!("two steps are called '{id}'")));
            }
            let wrong = |why: &str| own(format!("step '{id}' {why}"));
            match s.kind.as_str() {
                CHECK if s.commands.iter().all(|c| c.trim().is_empty()) => return Err(wrong("needs a command to run")),
                REVIEW => {
                    if FOCUSES.iter().all(|f| f.0 != s.focus) {
                        let known: Vec<&str> = FOCUSES.iter().map(|f| f.0).collect();
                        return Err(wrong(&format!(
                            "has an unknown focus '{}' (expected {})",
                            s.focus,
                            known.join(", ")
                        )));
                    }
                    if s.focus == CUSTOM && s.prompt.trim().is_empty() {
                        return Err(wrong("needs instructions: what to look at"));
                    }
                }
                SCENARIOS if !s.url.is_empty() && !["http://", "https://"].iter().any(|p| s.url.starts_with(p)) => {
                    return Err(wrong("needs a url that starts with http:// or https://"));
                }
                k if !KINDS.contains(&k) => {
                    return Err(wrong(&format!("has an unknown kind '{k}' (expected {})", KINDS.join(", "))));
                }
                _ => {}
            }
            if !s.provider.is_empty() && !crate::agent::PROVIDERS.contains(&s.provider.as_str()) {
                return Err(wrong(&format!("has an unknown provider '{}'", s.provider)));
            }
        }
        for s in &self.steps {
            for a in &s.after {
                if self.step(a).is_none() {
                    return Err(own(format!("step '{}' comes after '{a}', which does not exist", s.id)));
                }
            }
            if self.ancestors(&s.id).contains(s.id.as_str()) {
                return Err(own(format!("step '{}' waits for itself (the steps form a circle)", s.id)));
            }
        }
        let works: Vec<&StepConfig> = self.steps.iter().filter(|s| s.kind == WORK).collect();
        let [work] = works[..] else { return Err(own(format!("needs exactly one work step, not {}", works.len()))) };
        let plan = self.ancestors(&work.id);
        for s in self.steps.iter().filter(|s| s.id != work.id) {
            let before = plan.contains(s.id.as_str());
            if !before && !self.ancestors(&s.id).contains(work.id.as_str()) {
                return Err(own(format!("step '{}' is neither before nor after the work: connect it", s.id)));
            }
            match (s.kind.as_str(), before) {
                (PLAN, false) => return Err(own(format!("the plan '{}' must come before the work", s.id))),
                (CHECK | REVIEW | SCENARIOS, true) => {
                    return Err(own(format!(
                        "'{}' must come after the work: before it there is nothing to look at",
                        s.id
                    )));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Fails on processes that cannot run.
pub fn check(all: &[ProcessConfig]) -> Result<()> {
    let mut names = HashSet::new();
    for p in all {
        p.check()?;
        if !names.insert(p.name.to_ascii_lowercase()) {
            bail!("two processes are called '{}'", p.name);
        }
    }
    if all.iter().filter(|p| p.default).count() > 1 {
        bail!("only one process can be the default");
    }
    Ok(())
}

/// The process of `task`: the one it names, else by its labels, else the default. None: the standard way.
/// Fails if it names one that no longer exists, rather than skipping its reviews.
pub fn of<'a>(all: &'a [ProcessConfig], task: &Task) -> Result<Option<&'a ProcessConfig>> {
    match task.process.as_deref() {
        Some(STANDARD) => Ok(None),
        Some(name) => match all.iter().find(|p| p.name.eq_ignore_ascii_case(name)) {
            Some(p) => Ok(Some(p)),
            None => bail!("its process '{name}' does not exist any more: choose another for the task"),
        },
        None => Ok(all
            .iter()
            .find(|p| p.labels.iter().any(|l| task.labels.contains(l)))
            .or_else(|| all.iter().find(|p| p.default))),
    }
}

/// What tries the scenarios of a task without a process: the work and that step.
pub fn only_scenarios() -> ProcessConfig {
    let work = StepConfig { id: WORK.into(), kind: WORK.into(), ..Default::default() };
    ProcessConfig { name: STANDARD.into(), steps: vec![work], ..Default::default() }.with_scenarios()
}

// ---------------------------------------------------------------- progress

/// How far a task is in its process.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FlowState {
    pub process: String,
    /// The task's text the steps before the work were done for.
    pub text: String,
    /// Finished work still in its reviews: the next run goes on there, without an agent for the work.
    pub head: Option<String>,
    /// Work the steps turned down, until other work replaces it.
    pub refused: Option<String>,
    /// Times the steps sent the work back since the user last retried the task.
    pub fixes: u32,
    /// What the user wants changed in the plan.
    pub remarks: Vec<String>,
    pub steps: BTreeMap<String, StepState>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    #[default]
    Running,
    Passed,
    /// Turned the work down.
    Rejected,
    /// Found something, but does not block.
    Noted,
    /// Could not run, and does not block.
    Skipped,
    /// Could not run: the task failed.
    Failed,
    /// Waits for the user.
    Waiting,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StepState {
    pub state: State,
    /// The commit it looked at (empty for steps before the work).
    pub head: String,
    pub settings: String,
    /// One line on how it went.
    pub note: String,
    /// The plan, or what was found.
    pub plan: String,
    pub judgement: Option<Judgement>,
    /// The version of the scenarios it tried.
    #[serde(skip_serializing_if = "is_default")]
    pub scenarios: u64,
    pub cost_usd: f64,
}

impl StepState {
    pub fn new(step: &StepConfig, head: &str, state: State) -> Self {
        Self { state, head: head.into(), settings: step.fingerprint(), ..Default::default() }
    }

    /// It is done, for the work `head` and the present settings of `step`.
    pub fn settled(&self, step: &StepConfig, head: &str) -> bool {
        self.head == head
            && self.settings == step.fingerprint()
            && matches!(self.state, State::Passed | State::Rejected | State::Noted | State::Skipped)
    }
}

/// The state a judgement leaves a step in.
pub fn outcome(step: &StepConfig, j: &Judgement) -> State {
    match j.verdict {
        Some(Verdict::Unmet) if step.blocks => State::Rejected,
        Some(Verdict::Unmet) => State::Noted,
        // The user should know that nobody saw all of them hold.
        Some(Verdict::Unsure) if step.kind == SCENARIOS => State::Noted,
        _ => State::Passed,
    }
}

/// What the work step is told of the plans made before it.
pub fn plans(p: &ProcessConfig, flow: &FlowState) -> String {
    let plans: Vec<&str> = p
        .phase(true)
        .iter()
        .filter(|s| s.kind == PLAN)
        .filter_map(|s| flow.steps.get(&s.id))
        .map(|s| s.plan.trim())
        .filter(|s| !s.is_empty())
        .collect();
    plans.join("\n\n")
}

pub fn clip_plan(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(PLAN_MAX) {
        Some((at, _)) => format!("{}\n[... cut]", &text[..at]),
        None => text.to_string(),
    }
}

/// The prompt of a plan step, whose worktree has the code the work starts from.
pub fn plan_prompt(task: &Task, step: &StepConfig, flow: &FlowState, so_far: &str, extra: &str) -> String {
    let mut p = format!(
        "You are planning a ForgeTrain task. Another agent will carry out your plan without seeing how you got \
         to it.\n\n\
         This is READ-ONLY work: do not create, modify or delete any file and do not commit. Read the code you \
         need, and no more.\n\n\
         Task {id}: {title}\n\n{desc}\n",
        id = task.id,
        title = task.title,
        desc = if task.description.trim().is_empty() { "(no further description)" } else { task.description.trim() },
    );
    p.push_str(&crate::agent::answers(task));
    if !so_far.is_empty() {
        p.push_str(&format!("\nPlanned so far (add to it, do not repeat it):\n{so_far}\n"));
    }
    if !flow.remarks.is_empty() {
        p.push_str("\nThe user turned down an earlier plan and wants:\n");
        for r in &flow.remarks {
            p.push_str(&format!("- {r}\n"));
        }
    }
    if !step.prompt.trim().is_empty() {
        p.push_str(&format!("\nFor this plan:\n{}\n", step.prompt.trim()));
    }
    if !extra.trim().is_empty() {
        p.push_str(&format!("\nProject instructions:\n{}\n", extra.trim()));
    }
    p.push_str(
        "\nThe plan: the approach in a sentence or two, the files to change and what changes in each, the tests to \
         add or adapt, and any decision or risk worth knowing. At most 40 lines. Only what the task asks for.\n\
         Your final message must be the whole plan itself, in Markdown. Do not hand it over with a tool or a file, \
         and do not ask for confirmation.\n",
    );
    p
}

/// Ready-made processes the dashboard starts from.
pub fn templates() -> Value {
    let step = |id: &str, kind: &str, after: &[&str], more: Value| {
        let mut s = json!({ "id": id, "kind": kind, "after": after });
        if let (Some(s), Value::Object(more)) = (s.as_object_mut(), more) {
            s.extend(more);
        }
        s
    };
    json!([
        {
            "name": "reviewed", "description": "Three reviews at once: the task, code quality and tests",
            "step": [
                step("work", WORK, &[], json!({})),
                step("task", REVIEW, &["work"], json!({ "focus": ACCEPTANCE })),
                step("quality", REVIEW, &["work"], json!({ "focus": "quality" })),
                step("tests", REVIEW, &["work"], json!({ "focus": "tests" })),
            ],
        },
        {
            "name": "careful", "description": "You approve the plan and the result; security is reviewed too",
            "step": [
                step("plan", PLAN, &[], json!({})),
                step("plan-ok", APPROVAL, &["plan"], json!({})),
                step("work", WORK, &["plan-ok"], json!({})),
                step("task", REVIEW, &["work"], json!({ "focus": ACCEPTANCE })),
                step("security", REVIEW, &["work"], json!({ "focus": "security" })),
                step("quality", REVIEW, &["work"], json!({ "focus": "quality" })),
                step("result-ok", APPROVAL, &["task", "security", "quality"], json!({})),
            ],
        },
        {
            "name": "tried", "description": "A review, and your hidden scenarios are tried on the running program",
            "step": [
                step("work", WORK, &[], json!({})),
                step("task", REVIEW, &["work"], json!({ "focus": ACCEPTANCE })),
                step("scenarios", SCENARIOS, &["work"], json!({ "max_budget_usd": TRYING_BUDGET })),
            ],
        },
        {
            "name": "quick", "description": "Only the work and the project's checks",
            "step": [step("work", WORK, &[], json!({}))],
        },
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process(steps: Value) -> Result<ProcessConfig> {
        let p: ProcessConfig = serde_json::from_value(json!({ "name": "p", "step": steps }))?;
        check(std::slice::from_ref(&p))?;
        Ok(p)
    }

    #[test]
    fn the_templates_are_valid() {
        let all: Vec<ProcessConfig> = serde_json::from_value(templates()).unwrap();
        check(&all).unwrap();
        let careful = all.iter().find(|p| p.name == "careful").unwrap();
        let ids = |before| careful.phase(before).iter().map(|s| s.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(true), ["plan", "plan-ok"]);
        assert_eq!(ids(false), ["task", "security", "quality", "result-ok"]);
    }

    #[test]
    fn graphs_that_cannot_run_are_refused() {
        let w = json!({ "id": "w", "kind": "work" });
        let review = |id: &str, after: &str| json!({ "id": id, "kind": "review", "focus": "tests", "after": [after] });
        for (steps, why) in [
            (json!([]), "exactly one work step"),
            (json!([w, { "id": "x", "kind": "work", "after": ["w"] }]), "exactly one work step"),
            (json!([w, review("r", "nope")]), "does not exist"),
            (json!([w, review("a", "b"), review("b", "a")]), "circle"),
            (json!([w, { "id": "r", "kind": "review", "focus": "tests" }]), "neither before nor after"),
            (json!([w, { "id": "p", "kind": "plan", "after": ["w"] }]), "before the work"),
            (
                json!([{ "id": "w", "kind": "work", "after": ["r"] }, { "id": "r", "kind": "review", "focus": "tests" }]),
                "after the work",
            ),
            (json!([w, review("W", "w")]), "two steps"),
            (json!([w, { "id": "c", "kind": "check", "after": ["w"] }]), "needs a command"),
            (json!([w, { "id": "c", "kind": "review", "focus": "custom", "after": ["w"] }]), "needs instructions"),
            (json!([w, { "id": "c", "kind": "review", "focus": "mood", "after": ["w"] }]), "unknown focus"),
            (
                json!([{ "id": "w", "kind": "work", "after": ["s"] }, { "id": "s", "kind": "scenarios" }]),
                "after the work",
            ),
            (json!([w, { "id": "s", "kind": "scenarios", "url": "file:///x", "after": ["w"] }]), "http://"),
            (json!([w, { "id": "../x", "kind": "approval", "after": ["w"] }]), "needs an id"),
        ] {
            let e = format!("{:#}", process(steps).unwrap_err());
            assert!(e.contains(why), "{e} / {why}");
        }
        process(json!([w, review("a", "w"), review("b", "a")])).unwrap();
    }

    #[test]
    fn scenarios_are_tried_whatever_the_process() {
        let own =
            process(json!([{ "id": "w", "kind": "work" }, { "id": "Scenarios", "kind": "approval", "after": ["w"] }]));
        let p = own.unwrap().with_scenarios();
        check(std::slice::from_ref(&p)).unwrap();
        let added = &p.steps[2];
        assert_eq!(
            (added.id.as_str(), added.kind.as_str(), &added.after[..]),
            ("scenarios-", SCENARIOS, &["w".to_string()][..])
        );
        assert_eq!(p.clone().with_scenarios(), p, "once is enough");
        assert_eq!(only_scenarios().phase(false).len(), 1);
    }

    #[test]
    fn a_result_only_counts_for_the_same_work_and_settings() {
        let p = process(
            json!([{ "id": "w", "kind": "work" }, { "id": "r", "kind": "review", "focus": "tests", "after": ["w"] }]),
        )
        .unwrap();
        let r = &p.steps[1];
        let done = StepState::new(r, "abc", State::Passed);
        assert!(done.settled(r, "abc") && !done.settled(r, "abd"));
        assert!(!done.settled(&StepConfig { model: "opus".into(), ..r.clone() }, "abc"));
        assert!(!StepState::new(r, "abc", State::Running).settled(r, "abc"));
    }
}
