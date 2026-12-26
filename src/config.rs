use crate::agent::AttemptType;
use crate::automodel::Tier;
use crate::flow::ProcessConfig;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use std::collections::BTreeMap;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use toml_edit::{DocumentMut, Item};

pub const CONFIG_FILE: &str = "ForgeTrain.toml";

pub const PERMISSIONS: &[&str] = &["edit", "auto", "full"];
pub const ISOLATION: &[&str] = &["bisect", "linear", "parallel", "none"];
const LAND: &[&str] = &["manual", "push", "pr"];
pub const KEEP_WORKTREES: &[&str] = &["failed", "all", "none"];
pub const BUILTIN_CONNECTORS: &[&str] = &["github", "files"];
/// Task events reported to ticket connectors.
pub const EVENTS: &[&str] = &["started", "completed", "integrable", "merged", "no_change", "failed", "cancelled"];

/// What the dashboard's Connectors card changes of the GitHub issues connector.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GithubImport {
    /// Import issues as tasks.
    pub import: bool,
    /// Import only issues with all of these labels (empty = every open issue).
    #[serde(default)]
    pub labels: Vec<String>,
    pub import_as: String,
    pub report: Vec<String>,
}

/// Type of a setting that can be changed from the dashboard.
#[derive(Debug, Clone, Copy)]
pub enum SettingKind {
    Text,
    /// Whole number, zero or more.
    Count,
    /// Amount in USD.
    Amount,
    Flag,
    /// List of text values.
    List,
    /// The `[[agent.route]]` rules.
    Routes,
    /// The `[[agent.process]]` tables.
    Processes,
    /// The `[agent.tiers.<provider>]` tables.
    Tiers,
}

/// This file: the doc comments of the config fields are the setting descriptions shown to users.
const SOURCE: &str = include_str!("config.rs");

/// The doc comment of the field behind a "table.key" setting, on one line.
fn field_doc(key: &str) -> String {
    let Some((table, field)) = key.split_once('.') else { return String::new() };
    let mut chars = table.chars();
    let name: String = chars.next().map(|c| c.to_ascii_uppercase()).into_iter().chain(chars).collect();
    let start = format!("pub struct {name}Config {{");
    let mut doc = vec![];
    for line in SOURCE.lines().skip_while(|l| *l != start).skip(1).take_while(|l| *l != "}") {
        let line = line.trim();
        if let Some(text) = line.strip_prefix("///") {
            doc.push(text.trim());
        } else if line.strip_prefix("pub ").and_then(|l| l.split_once(':')).is_some_and(|(name, _)| name == field) {
            return doc.join(" ").replace('`', "");
        } else if !line.starts_with("#[") {
            doc.clear();
        }
    }
    String::new()
}

/// Settings the dashboard and `/api/settings` may change, as "table.key".
pub const SETTINGS: &[(&str, SettingKind)] = &[
    ("project.target_branch", SettingKind::Text),
    ("project.base", SettingKind::Text),
    ("project.max_parallel", SettingKind::Count),
    ("project.keep_worktrees", SettingKind::Text),
    ("agent.provider", SettingKind::Text),
    ("agent.model", SettingKind::Text),
    ("agent.tiers", SettingKind::Tiers),
    ("agent.auto_low_quota_pct", SettingKind::Count),
    ("agent.auto_surplus_pct", SettingKind::Count),
    ("agent.auto_floor_pct", SettingKind::Count),
    ("agent.permissions", SettingKind::Text),
    ("agent.timeout_minutes", SettingKind::Count),
    ("agent.max_budget_usd", SettingKind::Amount),
    ("agent.daily_budget_usd", SettingKind::Amount),
    ("agent.budget_banner", SettingKind::Flag),
    ("agent.fix_rounds", SettingKind::Count),
    ("agent.questions", SettingKind::Flag),
    ("agent.learn_rules", SettingKind::Flag),
    ("agent.sandbox", SettingKind::Text),
    ("agent.sandbox_write", SettingKind::List),
    ("agent.sandbox_read", SettingKind::List),
    ("agent.sandbox_hide", SettingKind::List),
    ("agent.sandbox_env", SettingKind::List),
    ("agent.default_execution", SettingKind::Text),
    ("agent.cloud_provider", SettingKind::Text),
    ("agent.cloud_environment", SettingKind::Text),
    ("agent.instructions", SettingKind::Text),
    ("agent.route", SettingKind::Routes),
    ("agent.process", SettingKind::Processes),
    ("integration.max_batch", SettingKind::Count),
    ("integration.auto_train", SettingKind::Flag),
    ("integration.isolation", SettingKind::Text),
    ("integration.chain", SettingKind::Flag),
    ("integration.land", SettingKind::Text),
    ("integration.auto_merge", SettingKind::Flag),
    ("integration.pr_fixes", SettingKind::Text),
    ("integration.union_files", SettingKind::List),
    ("integration.suggest_union_files", SettingKind::Flag),
    ("integration.conflict_retries", SettingKind::Count),
    ("integration.max_unlanded", SettingKind::Count),
    ("integration.auto_reintegrate", SettingKind::Flag),
    ("integration.conflict_repair", SettingKind::Flag),
    ("integration.combined_repair", SettingKind::Flag),
    ("integration.repair_model", SettingKind::Text),
    ("integration.repair_budget_usd", SettingKind::Amount),
    ("integration.mid_model", SettingKind::Text),
    ("integration.second_repair_budget_usd", SettingKind::Amount),
    ("integration.review", SettingKind::Flag),
    ("integration.review_model", SettingKind::Text),
    ("integration.review_budget_usd", SettingKind::Amount),
    ("validation.task", SettingKind::List),
    ("validation.train", SettingKind::List),
    ("validation.flaky_retries", SettingKind::Count),
    ("validation.judge", SettingKind::Text),
    ("validation.judge_model", SettingKind::Text),
    ("validation.judge_budget_usd", SettingKind::Amount),
    ("validation.test_guard", SettingKind::Flag),
    ("validation.risk", SettingKind::Text),
    ("validation.risk_paths", SettingKind::List),
    ("validation.risk_ignore", SettingKind::List),
    ("validation.helper_commands", SettingKind::List),
    ("validation.helper_env", SettingKind::List),
    ("scheduler.avoid_overlap", SettingKind::Flag),
    ("scheduler.overlap_max_wait_minutes", SettingKind::Count),
    ("scheduler.fresh_on_stale_start", SettingKind::Flag),
    ("scheduler.skip_blocked", SettingKind::Flag),
    ("server.poll_seconds", SettingKind::Count),
    ("accounts.usage_refresh_minutes", SettingKind::Count),
    ("chat.max_budget_usd", SettingKind::Amount),
];

fn string_array(list: &[String]) -> toml_edit::Value {
    list.iter().map(String::as_str).collect::<toml_edit::Array>().into()
}

/// Set a key of a table, keeping a comment written on the same line.
fn set_value(table: &mut dyn toml_edit::TableLike, name: &str, mut value: toml_edit::Value) {
    match table.get_mut(name) {
        Some(item) => {
            if let Some(old) = item.as_value() {
                *value.decor_mut() = old.decor().clone();
            }
            *item = Item::Value(value);
        }
        None => {
            table.insert(name, Item::Value(value));
        }
    }
}

/// Replace the `tiers` tables of `[agent]` with `new`, keeping the comments of lines that stay.
fn write_tiers(agent: &mut dyn toml_edit::TableLike, new: &BTreeMap<String, TierConfig>) {
    if !agent.contains_key("tiers") {
        let mut tiers = toml_edit::Table::new();
        tiers.set_implicit(true);
        agent.insert("tiers", Item::Table(tiers));
    }
    let Some(tiers) = agent.get_mut("tiers").and_then(Item::as_table_like_mut) else { return };
    let old: Vec<String> = tiers.iter().map(|(k, _)| k.to_string()).collect();
    for provider in old.iter().filter(|p| !new.contains_key(*p)) {
        tiers.remove(provider);
    }
    for (provider, models) in new {
        if *models == TierConfig::default() {
            tiers.remove(provider);
            continue;
        }
        if !tiers.contains_key(provider) {
            tiers.insert(provider, Item::Table(toml_edit::Table::new()));
        }
        let Some(table) = tiers.get_mut(provider).and_then(Item::as_table_like_mut) else { continue };
        for tier in Tier::ALL {
            match models.get(tier) {
                "" => {
                    table.remove(tier.name());
                }
                model => set_value(table, tier.name(), model.into()),
            }
        }
    }
}

/// Replace the `route` tables of `[agent]` with `new`. A rule that stays the same keeps its table (with
/// its comments); a changed one is edited in the table at its place.
fn write_routes(agent: &mut dyn toml_edit::TableLike, old: &[RouteConfig], new: &[RouteConfig]) {
    let tables: Vec<toml_edit::Table> = match agent.get("route") {
        Some(Item::ArrayOfTables(a)) => a.iter().cloned().collect(),
        _ => vec![],
    };
    if new.is_empty() {
        agent.remove("route");
        return;
    }
    let mut used = vec![false; tables.len()];
    let mut from: Vec<Option<usize>> = new
        .iter()
        .map(|rule| {
            let i = (0..tables.len()).find(|&i| !used[i] && old.get(i) == Some(rule))?;
            used[i] = true;
            Some(i)
        })
        .collect();
    for (at, source) in from.iter_mut().enumerate() {
        if source.is_none() && used.get(at) == Some(&false) {
            used[at] = true;
            *source = Some(at);
        }
    }
    // All of them stay together, where the first one was.
    let position = tables.first().and_then(toml_edit::Table::position);
    let mut out = toml_edit::ArrayOfTables::new();
    for (rule, source) in new.iter().zip(from) {
        let mut table = source.map(|i| tables[i].clone()).unwrap_or_default();
        if source.and_then(|i| old.get(i)) != Some(rule) {
            for (name, list) in [("labels", &rule.labels), ("attempts", &rule.attempts)] {
                if list.is_empty() {
                    table.remove(name);
                } else {
                    set_value(&mut table, name, string_array(list));
                }
            }
            if rule.model.is_empty() {
                table.remove("model");
            } else {
                set_value(&mut table, "model", rule.model.as_str().into());
            }
            let budget = rule.max_budget_usd;
            if budget == 0.0 {
                table.remove("max_budget_usd");
            } else if budget.fract() == 0.0 && budget.abs() < 1e15 {
                set_value(&mut table, "max_budget_usd", (budget as i64).into());
            } else {
                set_value(&mut table, "max_budget_usd", budget.into());
            }
        }
        if let Some(p) = position {
            table.set_position(p);
        }
        out.push(table);
    }
    agent.insert("route", Item::ArrayOfTables(out));
}

/// Replace the `process` tables of `[agent]` with `new`. One that stays the same keeps its table, with
/// its comments.
fn write_processes(agent: &mut dyn toml_edit::TableLike, old: &[ProcessConfig], new: &[ProcessConfig]) -> Result<()> {
    let tables: Vec<toml_edit::Table> = match agent.get("process") {
        Some(Item::ArrayOfTables(a)) => a.iter().cloned().collect(),
        _ => vec![],
    };
    if new.is_empty() {
        agent.remove("process");
        return Ok(());
    }
    if old == new {
        return Ok(());
    }
    let mut out = toml_edit::ArrayOfTables::new();
    for p in new {
        let kept = old.iter().position(|o| o == p).and_then(|i| tables.get(i));
        out.push(match kept {
            Some(t) => t.clone(),
            None => {
                let text = toml::to_string(p).context("writing the process")?;
                unplaced(text.parse::<DocumentMut>().context("writing the process")?.as_table())
            }
        });
    }
    agent.insert("process", Item::ArrayOfTables(out));
    Ok(())
}

/// `table` without the places its parts had in another file: it is written where it is inserted.
fn unplaced(table: &toml_edit::Table) -> toml_edit::Table {
    let mut out = toml_edit::Table::new();
    for (key, item) in table {
        let item = match item {
            Item::ArrayOfTables(list) => Item::ArrayOfTables(list.iter().map(unplaced).collect()),
            other => other.clone(),
        };
        out.insert(key, item);
    }
    out
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub project: ProjectConfig,
    pub agent: AgentConfig,
    pub validation: ValidationConfig,
    pub integration: IntegrationConfig,
    pub scheduler: SchedulerConfig,
    pub server: ServerConfig,
    pub accounts: AccountsConfig,
    pub chat: ChatConfig,
    /// Ticket sources and delivery targets (`[[connectors]]` tables).
    pub connectors: Vec<ConnectorConfig>,
}

/// The configuration of a running engine, which saved settings replace without stopping it. Reads
/// always see the newest one; older ones are kept, as running work may still borrow them.
#[derive(Debug)]
pub struct LiveConfig(Version);

#[derive(Debug)]
struct Version {
    cfg: Config,
    next: OnceLock<Box<Version>>,
}

impl LiveConfig {
    pub fn new(cfg: Config) -> Self {
        Self(Version { cfg, next: OnceLock::new() })
    }

    /// Use `cfg` from now on.
    pub fn replace(&self, cfg: Config) {
        let mut new = Box::new(Version { cfg, next: OnceLock::new() });
        let mut at = &self.0;
        while let Err(back) = at.next.set(new) {
            new = back;
            at = at.next.get().expect("set failed, so there is a newer version");
        }
    }
}

impl Deref for LiveConfig {
    type Target = Config;
    fn deref(&self) -> &Config {
        let mut at = &self.0;
        while let Some(next) = at.next.get() {
            at = next;
        }
        &at.cfg
    }
}

impl DerefMut for LiveConfig {
    fn deref_mut(&mut self) -> &mut Config {
        let mut at = &mut self.0;
        while at.next.get().is_some() {
            at = at.next.get_mut().expect("just checked");
        }
        &mut at.cfg
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectorConfig {
    /// Name used in task records and `integration.delivery`.
    pub name: String,
    /// Built-in connector: github | files. Mutually exclusive with `command`.
    pub builtin: String,
    /// External connector: program and arguments speaking the ForgeTrain connector protocol.
    pub command: Vec<String>,
    /// Import tickets from this connector as tasks.
    pub import: bool,
    /// Status of imported tasks: backlog (review first) or ready (run right away).
    pub import_as: String,
    /// Server: how often to look for new tickets.
    pub poll_minutes: u64,
    /// Task events reported back to the ticket.
    pub report: Vec<String>,
    pub timeout_seconds: u64,
    /// Labels that set the priority of imported tasks, most urgent first
    /// (e.g. ["prio:P0", "prio:P1", "prio:P2"]); tickets with none of them run after those that have one.
    pub priority_labels: Vec<String>,
    /// Connector-specific settings, passed through verbatim.
    pub options: toml::Table,
}

impl Default for ConnectorConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            builtin: String::new(),
            command: vec![],
            import: true,
            import_as: "backlog".into(),
            poll_minutes: 5,
            report: EVENTS.iter().map(|s| s.to_string()).collect(),
            timeout_seconds: 120,
            priority_labels: vec![],
            options: toml::Table::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectConfig {
    /// Branch integration candidates are meant for (PR base).
    pub target_branch: String,
    /// Git ref tasks and trains start from. Empty = `target_branch`. E.g. "origin/main".
    pub base: String,
    /// Fetch the remote of `base` (when it is a remote-tracking ref) before creating worktrees and trains.
    pub fetch: bool,
    /// Directory for task/train worktrees (relative to the repository root, or absolute).
    pub work_dir: String,
    /// Maximum number of agents running at the same time.
    pub max_parallel: usize,
    /// Which task worktrees to keep once a task is done: failed (for inspection) | all | none.
    /// Branches are always kept; a retry recreates its worktree.
    pub keep_worktrees: String,
    /// Extra environment variables for agents and checks, e.g. a shared CARGO_TARGET_DIR.
    pub env: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    /// Coding agent CLI that runs the tasks: claude | codex | gemini | antigravity | grok | opencode |
    /// copilot | custom (which needs agent.executable).
    pub provider: String,
    /// Executable to run. Empty = provider default ("claude" / "codex").
    pub executable: String,
    /// What the agent may do without approval: edit (change files, and run the task checks with Claude Code) | auto (may also run commands) |
    /// full (no approvals at all). Ignored when `args` is set.
    pub permissions: String,
    /// Full argument list. Empty = provider defaults. The prompt is always sent on stdin.
    pub args: Vec<String>,
    /// Extra arguments appended after `args` (or the provider defaults).
    pub extra_args: Vec<String>,
    /// Hard limit per agent run, in minutes (0 = none). The whole process tree is killed when exceeded.
    pub timeout_minutes: u64,
    /// Commit leftover changes after the agent exits successfully.
    pub auto_commit: bool,
    /// Ask the agent of a subtask to first verify its point is still open on the current base.
    pub retriage: bool,
    /// Let agents ask you when only you can decide something: the task waits for your answer and then goes
    /// on. Off: they decide by themselves or fail.
    pub questions: bool,
    /// Let reviews of failures and the judge propose rules for future agents. They only apply once you
    /// accept them, and cost no extra run.
    pub learn_rules: bool,
    /// Run agents and checks in a sandbox of the operating system, which hides your credentials and lets
    /// them write only to their worktree. Linux (bubblewrap) and macOS. "imported": tasks that came from
    /// tickets, and whatever contains their work until it lands. "all": every task. A task that cannot
    /// be sandboxed does not run. The network stays open.
    pub sandbox: String,
    /// Paths sandboxed runs may also write to: absolute, `~/...` or relative to the repository.
    pub sandbox_write: Vec<String>,
    /// Paths sandboxed runs may also read although the sandbox hides them, e.g. "~/.npmrc".
    pub sandbox_read: Vec<String>,
    /// More paths to hide from sandboxed runs.
    pub sandbox_hide: Vec<String>,
    /// Environment variables sandboxed runs get although their name looks like a secret.
    pub sandbox_env: Vec<String>,
    /// Project-specific text appended to every task prompt.
    pub instructions: String,
    /// File (relative to the repository root) whose contents are appended to every task prompt.
    pub prompt_file: String,
    /// Default model. Empty = the agent's own default (or whatever extra_args says). "auto" = chosen
    /// per task from its complexity and the usage left (see agent.tiers).
    pub model: String,
    /// Models "auto" chooses from for simple, standard and hard tasks, per provider
    /// (`[agent.tiers.<provider>]`). Unset ones use ForgeTrain's defaults.
    pub tiers: BTreeMap<String, TierConfig>,
    /// Auto model: a usage window (or the daily budget) is low below this percent left, when that is
    /// also less than the share of the window still to go. Simple and standard tasks then go one tier
    /// down, never below simple.
    pub auto_low_quota_pct: u32,
    /// Auto model: standard tasks go one tier up when the percent left of the week exceeds the percent
    /// of the week still to go by this much, as it would be lost at the reset (0 = never).
    pub auto_surplus_pct: u32,
    /// Auto model: hard tasks wait, instead of running on a weaker model, while a usage window has less
    /// than this percent left (0 = never wait).
    pub auto_floor_pct: u32,
    /// Default spending limit per task, summed over all its attempts (USD, 0 = none). Passed to Claude Code only.
    pub max_budget_usd: f64,
    /// Do not start new attempts once this much was spent in the last 24 hours (USD, 0 = none).
    pub daily_budget_usd: f64,
    /// Warm retries: how many times an attempt may resume its agent session to fix failing checks, or to
    /// go on after a timeout or budget stop, while the prompt cache is warm (0 = never). Needs a provider
    /// whose CLI resumes sessions.
    pub fix_rounds: u32,
    /// Dashboard: while the daily budget is reached, show a banner with the spend, what is paused and
    /// buttons to raise or remove the cap.
    pub budget_banner: bool,
    /// Where tasks that do not need this machine run: local | cloud (Claude Code on the web or Codex cloud;
    /// needs a GitHub remote). Tasks classified as needing this machine run local.
    pub default_execution: String,
    /// Whose cloud runs cloud tasks: claude | codex, empty = `provider`. A task's `cloud:claude` or
    /// `cloud:codex` label wins.
    pub cloud_provider: String,
    /// Codex cloud environment id cloud tasks run in (see `codex cloud`). Codex only.
    pub cloud_environment: String,
    /// Seconds between checks on a task running in the cloud.
    pub cloud_poll_seconds: u64,
    /// Model/budget rules by task label and kind of run, first match wins (`[[agent.route]]`).
    pub route: Vec<RouteConfig>,
    /// Your own ways to get a task done: a graph of steps (plan, work, checks, reviews in parallel, your
    /// approval), each with its own settings. A task uses the one it names, else the first that shares a
    /// label with it, else the default one (`[[agent.process]]`).
    pub process: Vec<ProcessConfig>,
}

/// The models of one provider for `agent.model = "auto"`. Empty = the default.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TierConfig {
    pub simple: String,
    pub standard: String,
    pub hard: String,
}

impl TierConfig {
    pub fn get(&self, tier: Tier) -> &str {
        match tier {
            Tier::Simple => &self.simple,
            Tier::Standard => &self.standard,
            Tier::Hard => &self.hard,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RouteConfig {
    /// The rule applies when a task has any of these labels.
    pub labels: Vec<String>,
    /// The rule applies to these kinds of runs only: first | warm_fix | repair | port | redo
    /// (empty = full attempts).
    pub attempts: Vec<String>,
    pub model: String,
    /// Spending limit per task; not allowed with `attempts`.
    pub max_budget_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ValidationConfig {
    /// Default checks for both stages.
    pub commands: Vec<String>,
    /// Checks for each task worktree. Default: `commands`.
    pub task: Option<Vec<String>>,
    /// Checks for each integration candidate. Default: `commands`.
    pub train: Option<Vec<String>>,
    /// Shell used to run commands. Empty = `sh -c` on Linux/macOS, `cmd /C` on Windows.
    pub shell: Vec<String>,
    pub timeout_minutes: u64,
    /// Re-run a failing command this many times before treating it as a real failure.
    pub flaky_retries: u32,
    /// Ask a read-only agent whether finished work does what the task asked, before a train takes it:
    /// off | report (only say it) | enforce (work that falls short is fixed, and fails if that does not help).
    pub judge: String,
    /// Model of the judge. Empty = the mid-tier model (`integration.mid_model`).
    pub judge_model: String,
    /// Spending limit of one judgement (USD, 0 = none).
    pub judge_budget_usd: f64,
    /// Point out work with fewer or skipped tests, fewer assertions or changed checks. The judge, when on,
    /// decides whether the task justifies it. Costs nothing.
    pub test_guard: bool,
    /// Delicate changes, such as migrations, credentials, authentication, CI and deploy files, dependencies
    /// or the project's own checks: off | report (only point them out) | approve (they never land before you
    /// approve them, whatever is automatic). Read from the diff, without an agent.
    pub risk: String,
    /// More paths that are delicate in this project, as in .gitignore: `src/billing/`, `*.proto`.
    pub risk_paths: Vec<String>,
    /// Paths that are never delicate, whatever they contain.
    pub risk_ignore: Vec<String>,
    /// Checks that may run on the computers that joined with `forgetrain join`, with `*` for anything.
    pub helper_commands: Vec<String>,
    /// Names of the variables of `project.env` that go with those checks; no other does.
    pub helper_env: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IntegrationConfig {
    /// Maximum checked tasks per integration train; a train takes the whole queue up to this.
    /// (`batch_size`, its former name, is still read.)
    #[serde(alias = "batch_size")]
    pub max_batch: usize,
    /// Server only: start trains automatically when work is available.
    pub auto_train: bool,
    /// Build a new train on top of the previous accepted candidate until it lands in `base`.
    pub chain: bool,
    /// How to find the culprit when a batch fails: bisect (fewest runs) | linear (one task at a time) |
    /// parallel (each task alone) | none (reject the batch).
    pub isolation: String,
    /// Checks used while isolating culprits. Default: only the train check that failed.
    pub isolation_checks: Option<Vec<String>>,
    /// isolation = "parallel": worktrees testing tasks at the same time.
    pub isolation_workers: usize,
    /// Requeue a task rejected for a merge conflict this many times, from scratch on top of the current code.
    pub conflict_retries: u32,
    /// Before redoing a task that conflicts, let an agent resolve just the conflict markers.
    pub conflict_repair: bool,
    /// When a train check fails only because a task is combined with other work, let an agent repair the
    /// combination (on top of the integration tip, validated with that check); chosen by the review.
    pub combined_repair: bool,
    /// Model of conflict repairs. Empty = the cheapest model of the agent provider.
    pub repair_model: String,
    /// Spending limit of one conflict repair (USD, 0 = none).
    pub repair_budget_usd: f64,
    /// Mid-tier model of a second conflict repair and of porting work that could not be repaired.
    /// Empty = sonnet for claude, otherwise the task's model.
    pub mid_model: String,
    /// Spending limit of the second conflict repair, tried when the first fails (USD, 0 = none).
    pub second_repair_budget_usd: f64,
    /// When a task fails or a train rejects it, first let a cheap read-only agent decide: fix it, repair the
    /// conflict, redo it, run the checks again or give up.
    pub review: bool,
    /// Model of these reviews. Empty = the cheapest model of the agent provider.
    pub review_model: String,
    /// Spending limit of one review (USD, 0 = none).
    pub review_budget_usd: f64,
    /// Glob patterns (gitattributes syntax) of append-only files: trains merge them with `merge=union`,
    /// keeping the lines of both sides.
    pub union_files: Vec<String>,
    /// Suggest (in the doctor command and Project settings) adding to union_files the files that
    /// conflicted in trains 2 or more times with both sides only adding lines.
    pub suggest_union_files: bool,
    /// Start no new agent runs while more than this many tasks are validated but not landed, as they
    /// stack up and cause conflicts (0 = no limit). Ignored when landing is automatic and working.
    pub max_unlanded: usize,
    /// Re-validate without an agent (rebase onto the integration tip) a task a train rejected only for
    /// a merge conflict, or for a failure that disappears when the task is tested alone; once per
    /// agent run. Only if that is not possible is the failure reviewed.
    pub auto_reintegrate: bool,
    /// How accepted trains reach the target branch: manual (you merge them) | push (fast-forward the
    /// base, rebuilding and re-checking the train if the base moved; never forced) | pr (open a pull
    /// request and wait until it is merged or closed).
    pub land: String,
    /// land = "pr": ask GitHub to merge each pull request once its checks pass (gh pr merge --auto).
    pub auto_merge: bool,
    /// land = "pr": what an agent fixes on an open pull request without you asking: ask (nothing: you
    /// press "Fix this") | checks (failed checks) | all (also comments of people who can write to the
    /// repository). At most 3 times per pull request, each within `second_repair_budget_usd`.
    pub pr_fixes: String,
    /// Push successful candidate branches (forgetrain/train-*) to `remote`. This never updates the
    /// target branch; use `land` for that. (`push`, its former name, is still read.)
    #[serde(alias = "push")]
    pub push_candidates: bool,
    pub remote: String,
    /// Open a pull request with the GitHub CLI (`gh`) for successful candidates. Implies push.
    /// Shorthand for `delivery` with the built-in github connector. ForgeTrain does not wait for the
    /// pull request to be merged unless `land = "pr"`.
    pub create_pr: bool,
    /// Connector (by name) that opens a pull/merge request for passing candidates. Implies push.
    pub delivery: String,
    /// Delete task and train branches (locally and on `remote`) once they landed in the base.
    /// Default: true when `land` is push or pr, false when it is manual.
    pub delete_merged_branches: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SchedulerConfig {
    /// Server: hold a ready task expected to touch the same files as a running task or a finished one
    /// that has not landed, and start others meanwhile.
    pub avoid_overlap: bool,
    /// Longest an overlapping task is held before it starts anyway (minutes, 0 = no limit).
    pub overlap_max_wait_minutes: u64,
    /// A retry that would keep a branch started without the work of the task's dependencies starts from
    /// scratch instead (the old work stays in branch forgetrain/prev-<id>).
    pub fresh_on_stale_start: bool,
    /// Move a ready task back to the backlog, instead of leaving it queued, when it cannot start because
    /// a dependency failed, was cancelled or is blocked.
    pub skip_blocked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Address for the dashboard and HTTP API.
    pub bind: String,
    /// API token. Required when binding to a non-loopback address. Env FORGETRAIN_TOKEN overrides;
    /// without either, the token generated in the dashboard is used.
    pub token: String,
    /// Scheduler tick interval in seconds: how often the server looks for work to start.
    pub poll_seconds: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatConfig {
    /// Spending limit of each chat conversation (USD, where the agent reports its cost; Claude Code
    /// also stops an answer there), 0 = none. Chat spending counts in the daily budget too.
    pub max_budget_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountsConfig {
    /// Server: how often the usage of agent accounts is checked in the background, without spending
    /// tokens. With several projects the shortest interval applies; 0 turns it off.
    pub usage_refresh_minutes: u64,
}

impl Default for AccountsConfig {
    fn default() -> Self {
        Self { usage_refresh_minutes: 5 }
    }
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            target_branch: "main".into(),
            base: String::new(),
            fetch: true,
            work_dir: ".forgetrain/worktrees".into(),
            max_parallel: 2,
            keep_worktrees: "failed".into(),
            env: Default::default(),
        }
    }
}
impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            provider: "claude".into(),
            executable: String::new(),
            permissions: "edit".into(),
            args: vec![],
            extra_args: vec![],
            timeout_minutes: 60,
            auto_commit: true,
            retriage: false,
            questions: true,
            learn_rules: true,
            sandbox: "off".into(),
            sandbox_write: vec![],
            sandbox_read: vec![],
            sandbox_hide: vec![],
            sandbox_env: vec![],
            instructions: String::new(),
            prompt_file: String::new(),
            model: String::new(),
            tiers: Default::default(),
            auto_low_quota_pct: 25,
            auto_surplus_pct: 30,
            auto_floor_pct: 5,
            max_budget_usd: 0.0,
            daily_budget_usd: 0.0,
            budget_banner: true,
            fix_rounds: 2,
            default_execution: "local".into(),
            cloud_provider: String::new(),
            cloud_environment: String::new(),
            cloud_poll_seconds: 30,
            route: vec![],
            process: vec![],
        }
    }
}
impl Default for ValidationConfig {
    fn default() -> Self {
        Self {
            commands: vec![],
            task: None,
            train: None,
            shell: vec![],
            timeout_minutes: 30,
            flaky_retries: 0,
            judge: "report".into(),
            judge_model: String::new(),
            judge_budget_usd: 0.3,
            test_guard: true,
            risk: "report".into(),
            risk_paths: vec![],
            risk_ignore: vec![],
            helper_commands: vec![],
            helper_env: vec![],
        }
    }
}
impl Default for IntegrationConfig {
    fn default() -> Self {
        Self {
            max_batch: 10,
            auto_train: true,
            chain: true,
            isolation: "bisect".into(),
            isolation_checks: None,
            isolation_workers: 2,
            conflict_retries: 1,
            conflict_repair: true,
            combined_repair: true,
            repair_model: String::new(),
            repair_budget_usd: 0.5,
            mid_model: String::new(),
            second_repair_budget_usd: 2.0,
            review: true,
            review_model: String::new(),
            review_budget_usd: 0.3,
            union_files: vec![],
            suggest_union_files: true,
            max_unlanded: 10,
            auto_reintegrate: true,
            land: "manual".into(),
            auto_merge: false,
            pr_fixes: "checks".into(),
            push_candidates: false,
            remote: "origin".into(),
            create_pr: false,
            delivery: String::new(),
            delete_merged_branches: None,
        }
    }
}
impl Default for SchedulerConfig {
    fn default() -> Self {
        Self { avoid_overlap: true, overlap_max_wait_minutes: 120, fresh_on_stale_start: true, skip_blocked: true }
    }
}
impl Default for ServerConfig {
    fn default() -> Self {
        Self { bind: "127.0.0.1:7878".into(), token: String::new(), poll_seconds: 5 }
    }
}

impl ProjectConfig {
    /// The ref tasks and trains start from.
    pub fn base_ref(&self) -> &str {
        if self.base.trim().is_empty() { &self.target_branch } else { self.base.trim() }
    }
}

impl IntegrationConfig {
    /// ForgeTrain lands accepted trains by itself.
    pub fn lands(&self) -> bool {
        self.land != "manual"
    }

    /// The effective value of `delete_merged_branches`.
    pub fn deletes_merged_branches(&self) -> bool {
        self.delete_merged_branches.unwrap_or_else(|| self.lands())
    }
}

impl ValidationConfig {
    pub fn task_checks(&self) -> &[String] {
        self.task.as_deref().unwrap_or(&self.commands)
    }
    pub fn train_checks(&self) -> &[String] {
        self.train.as_deref().unwrap_or(&self.commands)
    }
}

impl Config {
    pub fn path(root: &Path) -> PathBuf {
        root.join(CONFIG_FILE)
    }

    pub fn load(root: &Path) -> Result<Self> {
        let p = Self::path(root);
        if !p.exists() {
            bail!("{} not found in {}; run 'forgetrain init' first", CONFIG_FILE, root.display());
        }
        let text = std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
        let cfg: Config = toml::from_str(&text).with_context(|| format!("parsing {}", p.display()))?;
        cfg.check()?;
        Ok(cfg)
    }

    pub fn check(&self) -> Result<()> {
        match self.agent.provider.as_str() {
            p if crate::agent::PROVIDERS.contains(&p) => {}
            "custom" => {
                if self.agent.executable.trim().is_empty() {
                    bail!("agent.provider = \"custom\" requires agent.executable");
                }
            }
            other => {
                bail!(
                    "unknown agent.provider '{other}' (expected claude, codex, gemini, antigravity, grok, opencode, copilot or custom)"
                )
            }
        }
        if !PERMISSIONS.contains(&self.agent.permissions.as_str()) {
            bail!("unknown agent.permissions '{}' (expected edit, auto or full)", self.agent.permissions);
        }
        if !crate::sandbox::MODES.contains(&self.agent.sandbox.as_str()) {
            bail!("unknown agent.sandbox '{}' (expected off, imported or all)", self.agent.sandbox);
        }
        let a = &self.agent;
        for (name, pct) in [
            ("auto_low_quota_pct", a.auto_low_quota_pct),
            ("auto_surplus_pct", a.auto_surplus_pct),
            ("auto_floor_pct", a.auto_floor_pct),
        ] {
            if pct > 100 {
                bail!("agent.{name} is a percentage from 0 to 100, not {pct}");
            }
        }
        if !["local", "cloud"].contains(&self.agent.default_execution.as_str()) {
            bail!("unknown agent.default_execution '{}' (expected local or cloud)", self.agent.default_execution);
        }
        if !crate::cloud::PROVIDERS.contains(&self.agent.cloud_provider.as_str()) {
            bail!("unknown agent.cloud_provider '{}' (expected claude, codex or empty)", self.agent.cloud_provider);
        }
        if !ISOLATION.contains(&self.integration.isolation.as_str()) {
            bail!(
                "unknown integration.isolation '{}' (expected bisect, linear, parallel or none)",
                self.integration.isolation
            );
        }
        if !LAND.contains(&self.integration.land.as_str()) {
            bail!("unknown integration.land '{}' (expected manual, push or pr)", self.integration.land);
        }
        if !crate::pull::MODES.contains(&self.integration.pr_fixes.as_str()) {
            bail!("unknown integration.pr_fixes '{}' (expected ask, checks or all)", self.integration.pr_fixes);
        }
        if !crate::judge::MODES.contains(&self.validation.judge.as_str()) {
            bail!("unknown validation.judge '{}' (expected off, report or enforce)", self.validation.judge);
        }
        if !crate::risk::MODES.contains(&self.validation.risk.as_str()) {
            bail!("unknown validation.risk '{}' (expected off, report or approve)", self.validation.risk);
        }
        for (name, list) in [("risk_paths", &self.validation.risk_paths), ("risk_ignore", &self.validation.risk_ignore)]
        {
            if let Some(p) = list.iter().find(|p| p.trim().is_empty() || p.starts_with('!')) {
                bail!("validation.{name}: invalid pattern {p:?} (no empty or negated patterns)");
            }
        }
        if self.integration.isolation_workers == 0 {
            bail!("integration.isolation_workers must be at least 1");
        }
        let bad = |p: &&String| {
            p.trim().is_empty() || p.starts_with('!') || p.starts_with("[attr]") || p.contains(['\n', '\r'])
        };
        if let Some(p) = self.integration.union_files.iter().find(bad) {
            bail!("integration.union_files: invalid pattern {p:?} (no empty, negated or multi-line patterns)");
        }
        let target = self.project.target_branch.as_str();
        if target.is_empty() || target.contains(char::is_whitespace) || target.starts_with('-') {
            bail!("project.target_branch must be a branch name");
        }
        let base = self.project.base.trim();
        if base.contains(char::is_whitespace) || base.starts_with('-') {
            bail!("project.base must be a git ref, or empty for the target branch");
        }
        if !KEEP_WORKTREES.contains(&self.project.keep_worktrees.as_str()) {
            bail!("project.keep_worktrees must be \"failed\", \"all\" or \"none\"");
        }
        let budgets = [self.agent.max_budget_usd, self.agent.daily_budget_usd, self.chat.max_budget_usd]
            .into_iter()
            .chain([
                self.integration.repair_budget_usd,
                self.integration.second_repair_budget_usd,
                self.integration.review_budget_usd,
                self.validation.judge_budget_usd,
            ])
            .chain(self.agent.route.iter().map(|r| r.max_budget_usd));
        if budgets.into_iter().any(|b| !b.is_finite() || b < 0.0) {
            bail!("budgets must be zero (no limit) or positive amounts in USD");
        }
        crate::flow::check(&self.agent.process).context("[[agent.process]]")?;
        for r in &self.agent.route {
            let model = &r.model;
            if r.labels.is_empty() && r.attempts.is_empty() {
                bail!("every [[agent.route]] needs labels or attempts (model = \"{model}\")");
            }
            if let Some(a) = r.attempts.iter().find(|a| AttemptType::ALL.iter().all(|t| t.name() != a.as_str())) {
                let names: Vec<&str> = AttemptType::ALL.iter().map(|t| t.name()).collect();
                bail!("unknown attempt type '{a}' in [[agent.route]] (expected {})", names.join(", "));
            }
            if !r.attempts.is_empty() && r.max_budget_usd > 0.0 {
                bail!(
                    "an [[agent.route]] with attempts only chooses the model; max_budget_usd is the budget of a \
                     whole task (model = \"{model}\")"
                );
            }
        }
        if self.project.max_parallel == 0 {
            bail!("project.max_parallel must be at least 1");
        }
        if self.integration.max_batch == 0 {
            bail!("integration.max_batch must be at least 1");
        }
        let mut names = std::collections::HashSet::new();
        for c in &self.connectors {
            let n = c.name.trim();
            if n.is_empty() || !n.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_') {
                bail!("every [[connectors]] entry needs a name made of letters, digits, '-' or '_' (got '{n}')");
            }
            if !names.insert(n) {
                bail!("duplicate connector name '{n}'");
            }
            match (c.builtin.trim().is_empty(), c.command.is_empty()) {
                (true, true) => bail!("connector '{n}' needs either builtin = \"github\"|\"files\" or command = [...]"),
                (false, false) => bail!("connector '{n}' sets both builtin and command; use one"),
                (false, true) if !BUILTIN_CONNECTORS.contains(&c.builtin.trim()) => {
                    bail!("connector '{n}': unknown builtin '{}' (expected github or files)", c.builtin)
                }
                _ => {}
            }
            if !matches!(c.import_as.as_str(), "backlog" | "ready") {
                bail!("connector '{n}': import_as must be \"backlog\" or \"ready\"");
            }
            if let Some(e) = c.report.iter().find(|e| !EVENTS.contains(&e.as_str())) {
                bail!("connector '{n}': unknown report event '{e}' (expected {})", EVENTS.join(", "));
            }
        }
        let d = self.integration.delivery.trim();
        if !d.is_empty() && !names.contains(d) {
            bail!("integration.delivery = \"{d}\" does not match any [[connectors]] name");
        }
        Ok(())
    }

    /// Current values of [`SETTINGS`], keyed "table.key".
    pub fn settings(&self) -> serde_json::Map<String, Json> {
        let mut all = serde_json::to_value(self).unwrap_or_default();
        // The checks that run: unset lists fall back to `validation.commands`.
        all["validation"]["task"] = self.validation.task_checks().into();
        all["validation"]["train"] = self.validation.train_checks().into();
        SETTINGS
            .iter()
            .map(|(key, _)| (key.to_string(), all.pointer(&format!("/{}", key.replace('.', "/"))).cloned().into()))
            .collect()
    }

    /// Allowed values of the settings that are enumerations.
    pub fn setting_options() -> Json {
        let providers: Vec<&str> = crate::agent::PROVIDERS.iter().copied().chain(["custom"]).collect();
        serde_json::json!({
            "project.keep_worktrees": KEEP_WORKTREES,
            "agent.provider": providers,
            "agent.permissions": PERMISSIONS,
            "agent.sandbox": crate::sandbox::MODES,
            "agent.default_execution": ["local", "cloud"],
            "agent.cloud_provider": crate::cloud::PROVIDERS,
            "integration.isolation": ISOLATION,
            "integration.land": LAND,
            "integration.pr_fixes": crate::pull::MODES,
            "validation.judge": crate::judge::MODES,
            "validation.risk": crate::risk::MODES,
            "agent.route": AttemptType::ALL.iter().map(|t| t.name()).collect::<Vec<_>>(),
            // The default models of each provider.
            "agent.tiers": crate::agent::PROVIDERS
                .iter()
                .copied()
                .chain(["custom"])
                .map(|p| {
                    let [simple, standard, hard] = Tier::ALL.map(|t| crate::automodel::default_model(p, t));
                    let models = serde_json::json!({ "simple": simple, "standard": standard, "hard": hard });
                    (p.to_string(), models)
                })
                .collect::<serde_json::Map<_, _>>(),
        })
    }

    /// Description of each of the [`SETTINGS`], taken from the doc comment of its field.
    pub fn setting_help() -> Json {
        SETTINGS
            .iter()
            .map(|(key, _)| (key.to_string(), field_doc(key).into()))
            .collect::<serde_json::Map<_, _>>()
            .into()
    }

    /// Apply `changes` (a subset of [`SETTINGS`]) to the text of a config file, keeping its comments
    /// and formatting. Fails unless the result passes [`Config::check`].
    pub fn edit_settings(text: &str, changes: &serde_json::Map<String, Json>) -> Result<(String, Self)> {
        let mut doc: DocumentMut = text.parse().with_context(|| format!("parsing {CONFIG_FILE}"))?;
        for (key, new) in changes {
            let Some((_, kind)) = SETTINGS.iter().find(|(k, _)| k == key) else {
                bail!("unknown setting '{key}'");
            };
            let (table, name) = key.split_once('.').context("setting without a table")?;
            let table = doc
                .entry(table)
                .or_insert_with(toml_edit::table)
                .as_table_like_mut()
                .with_context(|| format!("[{table}] in {CONFIG_FILE} is not a table"))?;
            let value: toml_edit::Value = match kind {
                SettingKind::Routes => {
                    let routes: Vec<RouteConfig> = serde_json::from_value(new.clone())
                        .with_context(|| format!("{key} must be a list of routing rules"))?;
                    let old: Config = toml::from_str(text).with_context(|| format!("parsing {CONFIG_FILE}"))?;
                    write_routes(table, &old.agent.route, &routes);
                    continue;
                }
                SettingKind::Processes => {
                    let new: Vec<ProcessConfig> = serde_json::from_value(new.clone())
                        .with_context(|| format!("{key} must be a list of processes"))?;
                    let old: Config = toml::from_str(text).with_context(|| format!("parsing {CONFIG_FILE}"))?;
                    write_processes(table, &old.agent.process, &new)?;
                    continue;
                }
                SettingKind::Tiers => {
                    let tiers: BTreeMap<String, TierConfig> = serde_json::from_value(new.clone())
                        .with_context(|| format!("{key} must map providers to simple, standard and hard models"))?;
                    write_tiers(table, &tiers);
                    continue;
                }
                SettingKind::Text => new.as_str().with_context(|| format!("{key} must be a text value"))?.into(),
                SettingKind::Flag => new.as_bool().with_context(|| format!("{key} must be true or false"))?.into(),
                SettingKind::List => new
                    .as_array()
                    .and_then(|list| list.iter().map(Json::as_str).collect::<Option<Vec<&str>>>())
                    .with_context(|| format!("{key} must be a list of text values"))?
                    .into_iter()
                    .collect::<toml_edit::Array>()
                    .into(),
                SettingKind::Count => i64::from(
                    new.as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .with_context(|| format!("{key} must be a whole number from 0 to {}", u32::MAX))?,
                )
                .into(),
                // Whole amounts stay integers, as in the file written by `init`.
                SettingKind::Amount => match new.as_i64() {
                    Some(n) => n.into(),
                    None => new.as_f64().with_context(|| format!("{key} must be a number"))?.into(),
                },
            };
            // The former name of the setting: both at once would not parse.
            if key == "integration.max_batch" {
                table.remove("batch_size");
            }
            set_value(table, name, value);
        }
        Self::edited(text, &doc)
    }

    /// The edited config file, keeping the line endings of `text`, and the configuration it holds.
    fn edited(text: &str, doc: &DocumentMut) -> Result<(String, Self)> {
        let mut out = doc.to_string();
        if text.contains("\r\n") {
            out = out.replace("\r\n", "\n").replace('\n', "\r\n");
        }
        let cfg: Config = toml::from_str(&out).with_context(|| format!("invalid {CONFIG_FILE}"))?;
        cfg.check()?;
        Ok((out, cfg))
    }

    /// The connector that imports GitHub issues: the first `builtin = "github"` one.
    pub fn github_connector(&self) -> Option<&ConnectorConfig> {
        self.connectors.iter().find(|c| c.builtin.trim() == "github")
    }

    /// Change the GitHub issues connector in the text of a config file, adding one if there is none and
    /// keeping everything else (comments, other connectors and options).
    pub fn edit_github_import(text: &str, new: &GithubImport) -> Result<(String, Self)> {
        let old: Config = toml::from_str(text).with_context(|| format!("parsing {CONFIG_FILE}"))?;
        let mut doc: DocumentMut = text.parse().with_context(|| format!("parsing {CONFIG_FILE}"))?;
        if old.connectors.is_empty() {
            doc.remove("connectors");
        }
        let tables = doc
            .entry("connectors")
            .or_insert_with(|| Item::ArrayOfTables(Default::default()))
            .as_array_of_tables_mut()
            .with_context(|| format!("write connectors as [[connectors]] tables in {CONFIG_FILE} to edit them here"))?;
        let index = match old.connectors.iter().position(|c| c.builtin.trim() == "github") {
            Some(i) => i,
            None => {
                let taken = |name: &str| old.connectors.iter().any(|c| c.name.trim() == name);
                let name = ["github", "github-issues"]
                    .into_iter()
                    .map(String::from)
                    .chain((2..).map(|n| format!("github-{n}")))
                    .find(|n| !taken(n))
                    .context("no free connector name")?;
                let mut table = toml_edit::Table::new();
                table.insert("name", toml_edit::value(name));
                table.insert("builtin", toml_edit::value("github"));
                tables.push(table);
                tables.len() - 1
            }
        };
        let table = tables.get_mut(index).context("connector not found")?;
        set_value(table, "import", new.import.into());
        set_value(table, "import_as", new.import_as.as_str().into());
        set_value(table, "report", string_array(&new.report));
        let labels: Vec<String> = new.labels.iter().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
        match table.get_mut("options").and_then(Item::as_table_like_mut) {
            Some(options) if labels.is_empty() => {
                options.remove("labels");
            }
            Some(options) => set_value(options, "labels", string_array(&labels)),
            None if labels.is_empty() => {}
            None => {
                let mut options = toml_edit::InlineTable::new();
                options.insert("labels", string_array(&labels));
                table.insert("options", toml_edit::value(options));
            }
        }
        Self::edited(text, &doc)
    }

    /// Whether `other` has the same values, all of them.
    pub fn same_as(&self, other: &Config) -> bool {
        // As text: a value that cannot be compared (NaN) must not look like a change.
        serde_json::to_string(self).ok() == serde_json::to_string(other).ok()
    }

    /// Whether a running project has to be reloaded (stopping its agents) to use `new`; every other
    /// setting applies to it as it is.
    pub fn needs_reload(&self, new: &Config) -> bool {
        self.agent.provider != new.agent.provider
            || self.agent.permissions != new.agent.permissions
            || self.project.base_ref() != new.project.base_ref()
            || self.project.target_branch != new.project.target_branch
            || self.project.work_dir != new.project.work_dir
    }

    pub fn work_root(&self, root: &Path) -> PathBuf {
        let p = PathBuf::from(&self.project.work_dir);
        if p.is_absolute() { p } else { root.join(p) }
    }

    /// The API token: FORGETRAIN_TOKEN, else server.token, else the one stored from the dashboard.
    pub fn token(&self) -> Option<String> {
        crate::remote::token(&self.server.token).map(|(t, _)| t)
    }

    /// Human-friendly config file written by `forgetrain init`.
    pub fn render_template(target_branch: &str, base: &str, validation: &[String]) -> String {
        let commands = validation.iter().map(|c| format!("{c:?}")).collect::<Vec<_>>().join(", ");
        format!(
            r#"# ForgeTrain configuration. Reference: https://github.com/Edoldin/ForgeTrain#configuration
# The dashboard's Project settings edit most settings. See also the commands `forgetrain account` (several
# logins per provider), `provider` (agent CLIs), `github` (link your account) and `update`.

[project]
target_branch = "{target_branch}"
base = "{base}"
#   ref tasks and trains start from; empty = target_branch, e.g. "origin/main"
fetch = true
#   fetch the remote of `base` before creating worktrees and trains
work_dir = ".forgetrain/worktrees"
max_parallel = 2
keep_worktrees = "failed"
#   task worktrees kept once done: failed (for inspection) | all | none
#   (branches are kept, see integration.delete_merged_branches)
# env = {{ CARGO_TARGET_DIR = "/home/me/.cache/forgetrain-target" }}
#   extra environment for agents and checks, e.g. a build cache shared by all worktrees

[agent]
provider = "claude"
#   claude | codex | gemini | antigravity | grok | opencode | copilot | custom
#   (opencode has free models, no account needed; copilot needs a GitHub Copilot plan)
executable = ""
#   empty = the provider's CLI from PATH
permissions = "edit"
#   edit: change files (claude also runs the task checks) | auto: may run commands (tests, tools) | full: no approvals at all
args = []
#   empty = provider defaults for `permissions`; the prompt is always sent on stdin
extra_args = []
#   appended to args, e.g. ["--model", "sonnet"]
timeout_minutes = 60
auto_commit = true
retriage = false
#   subtasks: first verify the point is still open on the current base
questions = true
#   agents may ask you what only you can decide; the task waits for the answer and goes on
learn_rules = true
#   reviews of failures and the judge may propose rules for future agents; they only apply once you accept them
sandbox = "off"
#   run agents and checks in a sandbox that hides your credentials and only lets them write to their worktree
#   (Linux with bubblewrap, macOS): off | imported (tasks from tickets) | all. The network stays open.
sandbox_write = []
#   more paths sandboxed runs may write to: absolute, "~/..." or relative to the repository
sandbox_read = []
#   hidden paths they may read, e.g. ["~/.npmrc"]
sandbox_hide = []
#   more paths to hide from them
sandbox_env = []
#   variables they get although their name looks like a secret, e.g. ["NPM_TOKEN"]
instructions = ""
#   text appended to every task prompt, e.g. "Do not run the GPU tests."
prompt_file = ""
#   file with more prompt text, relative to the repository root
model = ""
#   default model, e.g. "opus"; empty = the agent's default
#   "auto": chosen per task from its complexity (simple | standard | hard) and the usage left; a task's
#   own --model and [[agent.route]] still win. Retries after failed checks go a tier up.
#   copilot: its model ids, e.g. "claude-sonnet-5.5", "gpt-5.3-codex" or "auto" (see `copilot help config`)
max_budget_usd = 0
#   spending limit per task over all its attempts (Claude Code only), 0 = none
daily_budget_usd = 0
#   stop starting attempts once this was spent in the last 24 hours, 0 = none
budget_banner = true
#   dashboard banner while that cap is reached, with buttons to raise or remove it
fix_rounds = 2
#   resume the agent session up to this many times per attempt to fix failing checks, or to go on after
#   a timeout or budget stop, while the prompt cache is warm (0 = never; not copilot, gemini or custom)
default_execution = "local"
#   local | cloud: where tasks that do not need this machine run (cloud needs a GitHub remote)
cloud_provider = ""
#   claude | codex: whose cloud runs cloud tasks, empty = provider; a task label "cloud:codex" or "cloud:claude" wins
cloud_environment = ""
#   Codex cloud environment id (see `codex cloud`); Codex only
cloud_poll_seconds = 30
auto_low_quota_pct = 25
#   auto model: usage or daily budget below this percent (and behind the time left): one tier down
auto_surplus_pct = 30
#   auto model: percent left exceeding the percent of the week to go by this: standard tasks one tier up
auto_floor_pct = 5
#   auto model: hard tasks wait while a usage window has less than this percent left
# [agent.tiers.claude]
# simple = "haiku"
# standard = "sonnet"
# hard = "opus"
#   models "auto" chooses from, per provider; these are the defaults for claude
# [[agent.route]]
# labels = ["mechanical", "docs"]
# model = "haiku"
# max_budget_usd = 1.0
#   first rule whose labels match the task wins; task-level --model / --budget override it
# [[agent.route]]
# attempts = ["repair", "port"]
# model = "sonnet"
#   model by kind of run: first | warm_fix | repair | port | redo (labels optional; no budget here)
# [[agent.process]]
# name = "careful"
# labels = ["risky"]
# [[agent.process.step]]
# id = "work"
# kind = "work"
# [[agent.process.step]]
# id = "security"
# kind = "review"
# focus = "security"
# after = ["work"]
#   how such tasks get done, as a graph of steps with its own settings; easier to draw in the dashboard

[validation]
commands = [{commands}]
#   checks for both stages unless `task` / `train` are set
# task = ["cargo check", "cargo fmt --check"]
#   fast checks for every task worktree
# train = ["cargo test --workspace"]
#   full suite, run once per integration candidate
shell = []
#   empty = "sh -c" (Linux/macOS) or "cmd /C" (Windows); commands get FORGETRAIN_STAGE=task|train
timeout_minutes = 30
flaky_retries = 0
#   re-run a failing command this many times before blaming a task
judge = "report"
#   ask a read-only agent whether finished work does what the task asked, before a train takes it:
#   off | report (only say it) | enforce (work that falls short is fixed; it fails if that does not help)
judge_model = ""
#   empty = the mid-tier model (integration.mid_model), e.g. sonnet for claude
judge_budget_usd = 0.3
#   spending limit of one judgement, 0 = none
test_guard = true
#   point out work with fewer or skipped tests, fewer assertions or changed checks (no agent, no cost);
#   the judge, when on, decides whether the task justifies it
risk = "report"
#   delicate changes (migrations, credentials, authentication, CI and deploy, dependencies, install scripts,
#   the project's own checks, large deletions; no agent, no cost): off | report (only point them out) |
#   approve (they never land before you approve them, whatever is automatic)
risk_paths = []
#   more delicate paths, as in .gitignore: ["src/billing/", "*.proto"]
risk_ignore = []
#   paths that are never delicate
helper_commands = []
#   checks that may run on other computers of yours (forgetrain join), "*" for anything: ["cargo test*"]; leave out
#   those that need something only this one has
helper_env = []
#   names of the project.env variables sent with them; the others stay here

[integration]
max_batch = 10
#   a train takes every checked task up to this, as soon as no other train is running
auto_train = true
chain = true
#   stack new trains (and new tasks) on the previous accepted candidate until it lands in `base`
isolation = "bisect"
#   when a train fails: bisect (fewest runs) | linear (one task at a time)
#   | parallel (each task alone, several at once) | none (reject the batch)
# isolation_checks = ["cargo test --lib"]
#   checks used while looking for the culprit (default: only the train check that failed)
isolation_workers = 2
#   worktrees used at the same time by isolation = "parallel"
conflict_retries = 1
#   requeue a task rejected for a merge conflict, from scratch on top of the current code
conflict_repair = true
#   first let an agent resolve only the conflict markers; redo the task if that fails
combined_repair = true
#   a train check failing only on the combination of tasks: an agent repairs it on top of the
#   integration tip, validated with that check (the review picks this)
repair_model = ""
#   empty = the cheapest model of the agent provider, e.g. "haiku" for claude
repair_budget_usd = 0.5
#   spending limit of one conflict repair, 0 = none
mid_model = ""
#   model of a second repair and of porting unrepaired work; empty = "sonnet" for claude, else the task's
second_repair_budget_usd = 2.0
#   spending limit of the second repair, tried before redoing a task, 0 = none
review = true
#   when a task fails or a train rejects it, a cheap read-only agent first decides what to do:
#   a targeted fix, a conflict repair, a redo, running the checks again or giving up
review_model = ""
#   empty = the cheapest model of the agent provider
review_budget_usd = 0.3
#   spending limit of one review, 0 = none
union_files = []
#   append-only files whose conflicts trains solve by keeping both sides (merge=union),
#   e.g. ["CHANGELOG.md", "docs/*backlog*.md"]
suggest_union_files = true
#   suggest adding files that conflicted 2+ times with both sides only adding lines
max_unlanded = 10
#   no new agent runs while more tasks than this are validated but not landed (0 = no limit);
#   ignored while automatic landing works
auto_reintegrate = true
#   a task rejected only for a merge conflict, or for a failure it does not have alone, is rebased
#   for the next train without an agent; reviewed only if that is not possible
land = "manual"
#   how accepted trains reach the target branch: manual (you merge them)
#   | push (fast-forward it; a train is rebuilt and re-checked if it moved; never forced)
#   | pr (open a pull request and wait until it is merged or closed)
auto_merge = false
#   land = "pr": ask GitHub to merge each pull request once its checks pass
pr_fixes = "checks"
#   land = "pr": what an agent fixes on an open pull request without you asking: ask (nothing: you press
#   "Fix this") | checks (failed checks) | all (also comments of people who can write to the repository)
#   at most 3 times per pull request, each within second_repair_budget_usd
push_candidates = false
#   only pushes the candidate branches (forgetrain/train-*); it never updates the target branch
remote = "origin"
create_pr = false
#   open a PR with the GitHub CLI (implies push); same as delivery = a github connector.
#   ForgeTrain only waits for it to be merged with land = "pr"
delivery = ""
#   name of a [[connectors]] entry that opens pull/merge requests (implies push)
# delete_merged_branches = true
#   delete task and train branches once they landed in `base`, also on `remote`
#   (default: true when land = "push" or "pr", false when "manual")

[scheduler]
avoid_overlap = true
#   hold a task expected to touch the same files as a running or unlanded task; start others meanwhile
overlap_max_wait_minutes = 120
#   start a held task anyway after this long, 0 = no limit
fresh_on_stale_start = true
#   retry from scratch a branch started without the work of the task's dependencies
skip_blocked = true
#   move a ready task back to the backlog when a dependency failed or was cancelled

[server]
bind = "127.0.0.1:7878"
token = ""
#   required for non-loopback binds; leave empty and generate one in the dashboard (ForgeTrain settings > Remote
#   access), which also chooses the listen address, or set FORGETRAIN_TOKEN
poll_seconds = 5

[chat]
max_budget_usd = 0
#   USD each chat conversation may spend (also counted in agent.daily_budget_usd), 0 = none

[accounts]
usage_refresh_minutes = 5
#   server: how often agent usage is checked in the background, without spending tokens (0 = off)

# Ticket connectors: import tickets as tasks and report progress back.
# Built-in: "github" (Issues + PRs through the gh CLI) and "files" (Markdown files in a folder).
# Your own: any program speaking the protocol in docs/connectors.md, e.g. command = ["python", "tools/jira.py"].
#
# [[connectors]]
# name = "issues"
# builtin = "github"
# import = true
# import_as = "ready"
#   backlog: review imported tasks first | ready: run them right away
# poll_minutes = 5
# timeout_seconds = 120
# priority_labels = ["prio:P0", "prio:P1"]
#   labels that set the priority of imported tasks, most urgent first
# report = ["started", "integrable", "merged", "failed"]
# options = {{ labels = ["forgetrain"], state = "open", create_subissues = false }}
#   github: create_subissues makes issues for subtasks added to an imported epic
"#
        )
    }
}

/// Guess validation commands from files present in the repository root.
pub fn detect_validation(root: &Path) -> Vec<String> {
    let has = |f: &str| root.join(f).exists();
    if has("Cargo.toml") {
        vec!["cargo test".into()]
    } else if has("package.json") {
        vec!["npm test".into()]
    } else if has("go.mod") {
        vec!["go test ./...".into()]
    } else if has("pyproject.toml") || has("pytest.ini") || has("setup.py") {
        vec!["python -m pytest".into()]
    } else if has("pom.xml") {
        vec!["mvn -q test".into()]
    } else if has("gradlew") {
        vec![if cfg!(windows) { "gradlew.bat test".into() } else { "./gradlew test".into() }]
    } else {
        vec![]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_models_are_edited_in_place() {
        let text = "[agent]\nmodel = \"auto\"\n\n[agent.tiers.claude]\nsimple = \"a\" # cheap\nhard = \"b\"\n";
        let change = |json: &str| serde_json::from_str::<serde_json::Map<String, Json>>(json).unwrap();
        let new = r#"{"agent.tiers": {"claude": {"simple": "c"}, "codex": {"hard": "d"}}, "agent.auto_floor_pct": 10}"#;
        let (out, cfg) = Config::edit_settings(text, &change(new)).unwrap();
        assert!(out.contains("simple = \"c\" # cheap") && !out.contains("hard = \"b\""), "{out}");
        assert_eq!(cfg.agent.tiers["codex"].hard, "d");
        assert_eq!(cfg.agent.auto_floor_pct, 10);
        let (out, cfg) = Config::edit_settings(&out, &change(r#"{"agent.tiers": {}}"#)).unwrap();
        assert!(cfg.agent.tiers.is_empty(), "{out}");
        for bad in [r#"{"agent.tiers": {"claude": {"easy": "x"}}}"#, r#"{"agent.auto_low_quota_pct": 101}"#] {
            assert!(Config::edit_settings(&out, &change(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn template_round_trips() {
        let text = Config::render_template("develop", "origin/develop", &["cargo test".into(), "echo \"ok\"".into()]);
        let cfg: Config = toml::from_str(&text).unwrap();
        cfg.check().unwrap();
        assert_eq!(cfg.project.target_branch, "develop");
        assert_eq!(cfg.project.base_ref(), "origin/develop");
        assert_eq!(cfg.validation.commands, vec!["cargo test", "echo \"ok\""]);
        assert_eq!(cfg.validation.task_checks(), cfg.validation.train_checks());
        assert_eq!(cfg.agent.provider, "claude");
        assert_eq!(cfg.integration.isolation, "bisect");
        assert!(cfg.integration.auto_train && cfg.integration.chain);
        assert_eq!(cfg.integration.land, "manual");
        assert!(!cfg.integration.deletes_merged_branches());
    }

    #[test]
    fn example_file_matches_template() {
        let example = include_str!("../ForgeTrain.toml.example").replace("\r\n", "\n");
        assert_eq!(example, Config::render_template("main", "", &["cargo test".into()]));
    }

    #[test]
    fn v01_config_keeps_working() {
        let v01 = "[project]\ntarget_branch = \"main\"\nwork_dir = \".forgetrain/worktrees\"\nmax_parallel = 2\n\
                   [agent]\nprovider = \"claude\"\nexecutable = \"\"\nargs = []\nextra_args = []\ntimeout_minutes = 60\nauto_commit = true\n\
                   [validation]\ncommands = [\"cargo test\"]\nshell = []\ntimeout_minutes = 30\n\
                   [integration]\nbatch_size = 3\nauto_train = true\npush = false\nremote = \"origin\"\ncreate_pr = false\n";
        let cfg: Config = toml::from_str(v01).unwrap();
        cfg.check().unwrap();
        assert_eq!(cfg.integration.max_batch, 3, "batch_size is the former name of max_batch");
        let changes = serde_json::json!({ "integration.max_batch": 7 });
        let (text, changed) = Config::edit_settings(v01, changes.as_object().unwrap()).unwrap();
        assert!(changed.integration.max_batch == 7 && !text.contains("batch_size"), "{text}");
        assert_eq!(IntegrationConfig::default().max_batch, 10);
        assert_eq!(cfg.project.base_ref(), "main");
        assert_eq!(cfg.agent.permissions, "edit");
        assert_eq!(cfg.validation.task_checks(), ["cargo test"]);
        assert_eq!(cfg.validation.train_checks(), ["cargo test"]);
    }

    #[test]
    fn stage_specific_checks() {
        let cfg: Config =
            toml::from_str("[validation]\ncommands = [\"all\"]\ntask = [\"fast\"]\ntrain = [\"slow\", \"gpu\"]\n")
                .unwrap();
        assert_eq!(cfg.validation.task_checks(), ["fast"]);
        assert_eq!(cfg.validation.train_checks(), ["slow", "gpu"]);
        let only_train: Config = toml::from_str("[validation]\ncommands = [\"all\"]\ntrain = [\"slow\"]\n").unwrap();
        assert_eq!(only_train.validation.task_checks(), ["all"]);
        let no_task_checks: Config = toml::from_str("[validation]\ncommands = [\"all\"]\ntask = []\n").unwrap();
        assert!(no_task_checks.validation.task_checks().is_empty());
    }

    #[test]
    fn partial_config_uses_defaults() {
        let cfg: Config = toml::from_str("[agent]\nprovider = \"codex\"\n").unwrap();
        assert_eq!(cfg.agent.provider, "codex");
        assert_eq!(cfg.project.max_parallel, 2);
        assert_eq!(cfg.server.bind, "127.0.0.1:7878");
    }

    #[test]
    fn connectors_parse_and_validate() {
        let text = "[integration]\ndelivery = \"gh\"\n\n[[connectors]]\nname = \"gh\"\nbuiltin = \"github\"\n\
                    options = { labels = [\"forgetrain\"], limit = 20 }\n\n\
                    [[connectors]]\nname = \"jira\"\ncommand = [\"python\", \"tools/jira.py\"]\nimport_as = \"ready\"\n";
        let cfg: Config = toml::from_str(text).unwrap();
        cfg.check().unwrap();
        assert_eq!(cfg.connectors.len(), 2);
        assert_eq!(cfg.connectors[0].options["labels"].as_array().unwrap().len(), 1);
        assert_eq!(cfg.connectors[1].report.len(), EVENTS.len());
        for bad in [
            "[[connectors]]\nname = \"x\"\n",
            "[[connectors]]\nname = \"x\"\nbuiltin = \"jira\"\n",
            "[[connectors]]\nname = \"x\"\nbuiltin = \"files\"\ncommand = [\"y\"]\n",
            "[[connectors]]\nname = \"x\"\nbuiltin = \"files\"\n[[connectors]]\nname = \"x\"\nbuiltin = \"files\"\n",
            "[[connectors]]\nname = \"x\"\nbuiltin = \"files\"\nreport = [\"exploded\"]\n",
            "[integration]\ndelivery = \"nope\"\n",
        ] {
            let cfg: Config = toml::from_str(bad).unwrap();
            assert!(cfg.check().is_err(), "{bad}");
        }
    }

    #[test]
    fn models_budgets_and_routes() {
        let cfg: Config = toml::from_str(
            "[project]\nkeep_worktrees = \"none\"\nenv = { CARGO_TARGET_DIR = \"/tmp/t\" }\n\
             [agent]\nmodel = \"opus\"\nmax_budget_usd = 5\ndaily_budget_usd = 40.5\n\
             [[agent.route]]\nlabels = [\"mechanical\"]\nmodel = \"haiku\"\nmax_budget_usd = 0.5\n",
        )
        .unwrap();
        cfg.check().unwrap();
        assert_eq!(cfg.agent.max_budget_usd, 5.0, "integers are accepted as amounts");
        assert_eq!(cfg.agent.route[0].model, "haiku");
        assert_eq!(cfg.project.env["CARGO_TARGET_DIR"], "/tmp/t");
        let typed: Config = toml::from_str("[[agent.route]]\nattempts = [\"warm_fix\", \"port\"]\n").unwrap();
        typed.check().unwrap();
        for bad in [
            "[agent]\nmax_budget_usd = -1\n",
            "[[agent.route]]\nmodel = \"x\"\n",
            "[[agent.route]]\nattempts = [\"second\"]\n",
            "[[agent.route]]\nattempts = [\"repair\"]\nmax_budget_usd = 1\n",
            "[project]\nkeep_worktrees = \"some\"\n",
            "[integration]\nisolation_workers = 0\n",
        ] {
            let cfg: Config = toml::from_str(bad).unwrap();
            assert!(cfg.check().is_err(), "{bad}");
        }
    }

    #[test]
    fn every_setting_is_described_by_its_doc_comment() {
        let help = Config::setting_help();
        for (key, _) in SETTINGS {
            assert!(help[key].as_str().is_some_and(|h| !h.is_empty()), "{key} has no doc comment");
        }
        assert_eq!(
            help["scheduler.avoid_overlap"],
            "Server: hold a ready task expected to touch the same files as a running task or a finished one \
             that has not landed, and start others meanwhile."
        );
    }

    #[test]
    fn delicate_changes_are_only_pointed_out_by_default() {
        let text = Config::render_template("main", "", &[]);
        assert_eq!(toml::from_str::<Config>("").unwrap().validation.risk, "report");
        for (key, bad) in [("risk", r#""aprove""#), ("risk_paths", r#"[" "]"#), ("risk_ignore", r#"["!a"]"#)] {
            let change = serde_json::from_str(&format!(r#"{{"validation.{key}": {bad}}}"#)).unwrap();
            assert!(Config::edit_settings(&text, &change).is_err(), "{key} = {bad}");
        }
    }

    #[test]
    fn settings_edits_keep_comments_and_are_validated() {
        let text = Config::render_template("main", "", &["cargo test".into()])
            .replace("max_parallel = 2", "max_parallel = 2 # agents");
        let current = toml::from_str::<Config>(&text).unwrap().settings();
        assert_eq!(current.len(), SETTINGS.len());
        assert!(current.values().all(|v| !v.is_null()), "{current:?}");

        let change = |json: &str| serde_json::from_str::<serde_json::Map<String, Json>>(json).unwrap();
        let (out, cfg) =
            Config::edit_settings(&text, &change(r#"{"project.max_parallel": 5, "agent.max_budget_usd": 2.5}"#))
                .unwrap();
        assert_eq!(
            out,
            text.replace("max_parallel = 2 # agents", "max_parallel = 5 # agents")
                .replace("max_budget_usd = 0\n#   spending", "max_budget_usd = 2.5\n#   spending")
        );
        assert_eq!((cfg.project.max_parallel, cfg.agent.max_budget_usd), (5, 2.5));

        let (same, _) = Config::edit_settings(&text, &change(r#"{"project.max_parallel": 2}"#)).unwrap();
        assert_eq!(same, text);

        // Missing tables and keys are added.
        let (out, cfg) = Config::edit_settings("# mine\r\n", &change(r#"{"integration.chain": false}"#)).unwrap();
        assert!(!cfg.integration.chain);
        let globs = r#"{"integration.union_files": ["CHANGELOG.md", "docs/*backlog*.md"]}"#;
        let (_, cfg) = Config::edit_settings("", &change(globs)).unwrap();
        assert_eq!(cfg.integration.union_files, ["CHANGELOG.md", "docs/*backlog*.md"]);
        for bad in [r#""CHANGELOG.md""#, "[1]", r#"[""]"#, r#"["!a.md"]"#] {
            let bad = format!(r#"{{"integration.union_files": {bad}}}"#);
            assert!(Config::edit_settings("", &change(&bad)).is_err(), "{bad}");
        }
        assert!(out.contains("# mine\r\n") && out.contains("chain = false\r\n"), "{out:?}");

        for bad in [
            r#"{"integration.isolation": "nope"}"#,
            r#"{"project.max_parallel": 0}"#,
            r#"{"project.max_parallel": -1}"#,
            r#"{"project.max_parallel": "3"}"#,
            r#"{"agent.daily_budget_usd": -2}"#,
            r#"{"integration.auto_train": 1}"#,
            r#"{"agent.provider": "custom"}"#,
            r#"{"agent.executable": "sh"}"#,
        ] {
            assert!(Config::edit_settings(&text, &change(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn dashboard_edits_routes_checks_and_instructions() {
        let text = Config::render_template("main", "", &["cargo test".into()]).replace(
            "[validation]",
            "# mechanical work\n[[agent.route]]\nlabels = [\"docs\"]\nmodel = \"haiku\" # cheap\n\n[validation]",
        );
        let change = |json: &str| serde_json::from_str::<serde_json::Map<String, Json>>(json).unwrap();
        assert_eq!(toml::from_str::<Config>(&text).unwrap().settings()["validation.task"][0], "cargo test");
        let (out, cfg) = Config::edit_settings(
            &text,
            &change(
                r#"{"agent.route": [{"attempts": ["repair"], "model": "sonnet"},
                    {"labels": ["docs"], "model": "haiku"}],
                    "validation.task": ["cargo check"], "validation.train": [],
                    "agent.instructions": "Line one.\nLine two.", "integration.conflict_retries": 3,
                    "project.base": "origin/main"}"#,
            ),
        )
        .unwrap();
        assert!(out.contains("# mechanical work") && out.contains("model = \"haiku\" # cheap"), "{out}");
        assert_eq!(cfg.agent.route.len(), 2);
        assert_eq!(cfg.agent.route[0].model, "sonnet");
        assert_eq!(cfg.agent.route[1].labels, ["docs"]);
        assert_eq!(cfg.validation.task_checks(), ["cargo check"]);
        assert!(cfg.validation.train_checks().is_empty());
        assert_eq!(cfg.validation.commands, ["cargo test"]);
        assert_eq!(cfg.agent.instructions, "Line one.\nLine two.");
        assert_eq!(cfg.integration.conflict_retries, 3);
        assert_eq!(cfg.project.base_ref(), "origin/main");

        let (out, cfg) = Config::edit_settings(&out, &change(r#"{"agent.route": []}"#)).unwrap();
        assert!(cfg.agent.route.is_empty(), "{out}");
        for bad in [r#"{"agent.route": [{"model": "opus"}]}"#, r#"{"project.target_branch": ""}"#] {
            assert!(Config::edit_settings(&out, &change(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn dashboard_edits_processes_and_keeps_the_others_as_they_are() {
        let text = Config::render_template("main", "", &[]).replace(
            "\n[validation]",
            "\n[[agent.process]]\nname = \"mine\" # hand made\n[[agent.process.step]]\nid = \"work\"\nkind = \"work\"\n\n[validation]",
        );
        let mut all = toml::from_str::<Config>(&text).unwrap().settings()["agent.process"].clone();
        let save = |text: &str, all: &Json| {
            Config::edit_settings(text, serde_json::json!({ "agent.process": all }).as_object().unwrap())
        };
        assert_eq!(save(&text, &all).unwrap().0, text, "unchanged");
        let templates = crate::flow::templates();
        all.as_array_mut().unwrap().extend(templates.as_array().unwrap().iter().cloned());
        let (out, cfg) = save(&text, &all).unwrap();
        assert!(out.contains("name = \"mine\" # hand made"), "{out}");
        assert_eq!(cfg.agent.process.len(), 5);
        assert_eq!(cfg.agent.process[2].name, "careful");
        assert_eq!(cfg.agent.process[2].steps.len(), 7);
        assert_eq!(cfg.validation.judge, "report", "the tables after them are not touched");
        assert!(out.find("[[agent.process]]").unwrap() > out.find("[agent]").unwrap());
        // Again, over its own output.
        all[2]["max_fixes"] = 5.into();
        let (out, cfg) = save(&out, &all).unwrap();
        assert_eq!((cfg.agent.process[2].max_fixes, cfg.agent.process.len()), (5, 5), "{out}");
        let (out, cfg) = save(&out, &serde_json::json!([])).unwrap();
        assert!(cfg.agent.process.is_empty() && !out.contains("name = \"careful\"\nmax"), "{out}");
        assert!(save(&out, &serde_json::json!([{ "name": "x" }])).is_err(), "has no work step");
    }

    #[test]
    fn github_import_is_added_and_edited_in_place() {
        let text = Config::render_template("main", "", &[]);
        let mut new = GithubImport {
            import: true,
            labels: vec!["agent".into()],
            import_as: "ready".into(),
            report: vec!["merged".into()],
        };
        let (out, cfg) = Config::edit_github_import(&text, &new).unwrap();
        let github = cfg.github_connector().unwrap();
        assert_eq!((github.name.as_str(), github.import, github.import_as.as_str()), ("github", true, "ready"));
        assert_eq!(github.options["labels"].as_array().unwrap().len(), 1);
        assert_eq!(github.report, ["merged"]);

        let with_options = out.replace("options = { labels = [\"agent\"] }", "options = { repo = \"a/b\" } # mine");
        new.import = false;
        new.labels = vec![];
        let (out, cfg) = Config::edit_github_import(&with_options, &new).unwrap();
        assert_eq!(cfg.connectors.len(), 1);
        assert!(!cfg.connectors[0].import && out.contains("repo = \"a/b\"") && out.contains("# mine"), "{out}");
        new.import_as = "later".into();
        assert!(Config::edit_github_import(&out, &new).is_err());
    }

    #[test]
    fn push_is_still_read_as_push_candidates() {
        for key in ["push", "push_candidates"] {
            let cfg: Config = toml::from_str(&format!("[integration]\n{key} = true\n")).unwrap();
            assert!(cfg.integration.push_candidates, "{key}");
        }
    }

    #[test]
    fn rejects_bad_values() {
        for text in [
            "[agent]\nprovider = \"nope\"\n",
            "[agent]\npermissions = \"root\"\n",
            "[integration]\nisolation = \"magic\"\n",
        ] {
            let cfg: Config = toml::from_str(text).unwrap();
            assert!(cfg.check().is_err(), "{text}");
        }
    }
}
