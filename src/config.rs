use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const CONFIG_FILE: &str = "ForgeTrain.toml";

pub const PERMISSIONS: &[&str] = &["edit", "auto", "full"];
pub const ISOLATION: &[&str] = &["bisect", "linear", "none"];
pub const BUILTIN_CONNECTORS: &[&str] = &["github", "files"];
/// Task events reported to ticket connectors.
pub const EVENTS: &[&str] = &["started", "completed", "integrable", "merged", "failed", "cancelled"];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub project: ProjectConfig,
    pub agent: AgentConfig,
    pub validation: ValidationConfig,
    pub integration: IntegrationConfig,
    pub server: ServerConfig,
    /// Ticket sources and delivery targets (`[[connectors]]` tables).
    pub connectors: Vec<ConnectorConfig>,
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    /// claude | codex | custom
    pub provider: String,
    /// Executable to run. Empty = provider default ("claude" / "codex").
    pub executable: String,
    /// What the agent may do without approval: edit | auto | full. Ignored when `args` is set.
    pub permissions: String,
    /// Full argument list. Empty = provider defaults. The prompt is always sent on stdin.
    pub args: Vec<String>,
    /// Extra arguments appended after `args` (or the provider defaults).
    pub extra_args: Vec<String>,
    /// Hard limit per agent run. The whole process tree is killed when exceeded.
    pub timeout_minutes: u64,
    /// Commit leftover changes after the agent exits successfully.
    pub auto_commit: bool,
    /// Project-specific text appended to every task prompt.
    pub instructions: String,
    /// File (relative to the repository root) whose contents are appended to every task prompt.
    pub prompt_file: String,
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IntegrationConfig {
    /// Maximum completed tasks per integration train.
    pub batch_size: usize,
    /// Server only: start trains automatically when work is available.
    pub auto_train: bool,
    /// Build a new train on top of the previous accepted candidate until it lands in `base`.
    pub chain: bool,
    /// How to find the culprit when a batch fails: bisect | linear | none.
    pub isolation: String,
    /// Checks used while isolating culprits. Default: the train checks.
    pub isolation_checks: Option<Vec<String>>,
    /// Requeue a task rejected for a merge conflict this many times, from scratch on top of the current code.
    pub conflict_retries: u32,
    /// Push successful candidate branches to `remote`.
    pub push: bool,
    pub remote: String,
    /// Open a pull request with the GitHub CLI (`gh`) for successful candidates. Implies push.
    /// Shorthand for `delivery` with the built-in github connector.
    pub create_pr: bool,
    /// Connector (by name) that opens a pull/merge request for passing candidates. Implies push.
    pub delivery: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Address for the dashboard and HTTP API.
    pub bind: String,
    /// API token. Required when binding to a non-loopback address. Env FORGETRAIN_TOKEN overrides.
    pub token: String,
    /// Scheduler tick interval.
    pub poll_seconds: u64,
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            target_branch: "main".into(),
            base: String::new(),
            fetch: true,
            work_dir: ".forgetrain/worktrees".into(),
            max_parallel: 2,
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
            instructions: String::new(),
            prompt_file: String::new(),
        }
    }
}
impl Default for ValidationConfig {
    fn default() -> Self {
        Self { commands: vec![], task: None, train: None, shell: vec![], timeout_minutes: 30, flaky_retries: 0 }
    }
}
impl Default for IntegrationConfig {
    fn default() -> Self {
        Self {
            batch_size: 3,
            auto_train: true,
            chain: true,
            isolation: "bisect".into(),
            isolation_checks: None,
            conflict_retries: 1,
            push: false,
            remote: "origin".into(),
            create_pr: false,
            delivery: String::new(),
        }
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
            "claude" | "codex" => {}
            "custom" => {
                if self.agent.executable.trim().is_empty() {
                    bail!("agent.provider = \"custom\" requires agent.executable");
                }
            }
            other => bail!("unknown agent.provider '{other}' (expected claude, codex or custom)"),
        }
        if !PERMISSIONS.contains(&self.agent.permissions.as_str()) {
            bail!("unknown agent.permissions '{}' (expected edit, auto or full)", self.agent.permissions);
        }
        if !ISOLATION.contains(&self.integration.isolation.as_str()) {
            bail!("unknown integration.isolation '{}' (expected bisect, linear or none)", self.integration.isolation);
        }
        if self.project.max_parallel == 0 {
            bail!("project.max_parallel must be at least 1");
        }
        if self.integration.batch_size == 0 {
            bail!("integration.batch_size must be at least 1");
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

    pub fn work_root(&self, root: &Path) -> PathBuf {
        let p = PathBuf::from(&self.project.work_dir);
        if p.is_absolute() { p } else { root.join(p) }
    }

    pub fn token(&self) -> Option<String> {
        std::env::var("FORGETRAIN_TOKEN")
            .ok()
            .filter(|t| !t.is_empty())
            .or_else(|| Some(self.server.token.clone()).filter(|t| !t.is_empty()))
    }

    /// Human-friendly config file written by `forgetrain init`.
    pub fn render_template(target_branch: &str, base: &str, validation: &[String]) -> String {
        let commands = validation.iter().map(|c| format!("{c:?}")).collect::<Vec<_>>().join(", ");
        format!(
            r#"# ForgeTrain configuration. Reference: https://github.com/Edoldin/ForgeTrain#configuration

[project]
target_branch = "{target_branch}"
base = "{base}"
#   ref tasks and trains start from; empty = target_branch, e.g. "origin/main"
fetch = true
#   fetch the remote of `base` before creating worktrees and trains
work_dir = ".forgetrain/worktrees"
max_parallel = 2

[agent]
provider = "claude"
#   claude | codex | custom
executable = ""
#   empty = "claude" / "codex" from PATH
permissions = "edit"
#   edit: change files only | auto: may run commands (tests, tools) | full: no approvals at all
args = []
#   empty = provider defaults for `permissions`; the prompt is always sent on stdin
extra_args = []
#   appended to args, e.g. ["--model", "sonnet"]
timeout_minutes = 60
auto_commit = true
instructions = ""
#   text appended to every task prompt, e.g. "Do not run the GPU tests."
prompt_file = ""
#   file with more prompt text, relative to the repository root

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

[integration]
batch_size = 3
auto_train = true
chain = true
#   stack new trains (and new tasks) on the previous accepted candidate until it lands in `base`
isolation = "bisect"
#   when a train fails: bisect (fewest runs) | linear (one task at a time) | none (reject the batch)
# isolation_checks = ["cargo test --lib"]
#   cheaper checks used while looking for the culprit (default: train checks)
conflict_retries = 1
#   requeue a task rejected for a merge conflict, from scratch on top of the current code
push = false
remote = "origin"
create_pr = false
#   open a PR with the GitHub CLI (implies push); same as delivery = a github connector
delivery = ""
#   name of a [[connectors]] entry that opens pull/merge requests (implies push)

[server]
bind = "127.0.0.1:7878"
token = ""
#   required for non-loopback binds (or set FORGETRAIN_TOKEN)
poll_seconds = 5

# Ticket connectors: import tickets as tasks and report progress back.
# Built-in: "github" (Issues + PRs through the gh CLI) and "files" (Markdown files in a folder).
# Your own: any program speaking the protocol in docs/connectors.md, e.g. command = ["python", "tools/jira.py"].
#
# [[connectors]]
# name = "issues"
# builtin = "github"
# import_as = "ready"
#   backlog: review imported tasks first | ready: run them right away
# report = ["started", "integrable", "merged", "failed"]
# options = {{ labels = ["forgetrain"], state = "open" }}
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
    }

    #[test]
    fn v01_config_keeps_working() {
        let v01 = "[project]\ntarget_branch = \"main\"\nwork_dir = \".forgetrain/worktrees\"\nmax_parallel = 2\n\
                   [agent]\nprovider = \"claude\"\nexecutable = \"\"\nargs = []\nextra_args = []\ntimeout_minutes = 60\nauto_commit = true\n\
                   [validation]\ncommands = [\"cargo test\"]\nshell = []\ntimeout_minutes = 30\n\
                   [integration]\nbatch_size = 3\nauto_train = true\npush = false\nremote = \"origin\"\ncreate_pr = false\n";
        let cfg: Config = toml::from_str(v01).unwrap();
        cfg.check().unwrap();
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
