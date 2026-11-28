use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const CONFIG_FILE: &str = "ForgeTrain.toml";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub project: ProjectConfig,
    pub agent: AgentConfig,
    pub validation: ValidationConfig,
    pub integration: IntegrationConfig,
    pub server: ServerConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectConfig {
    /// Branch tasks start from and trains integrate onto.
    pub target_branch: String,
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
    /// Full argument list. Empty = provider defaults. The prompt is always sent on stdin.
    pub args: Vec<String>,
    /// Extra arguments appended after `args` (or the provider defaults).
    pub extra_args: Vec<String>,
    /// Hard limit per agent run. The whole process tree is killed when exceeded.
    pub timeout_minutes: u64,
    /// Commit leftover changes after the agent exits successfully.
    pub auto_commit: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ValidationConfig {
    /// Commands that must all succeed. Run in the task worktree and in every train candidate.
    pub commands: Vec<String>,
    /// Shell used to run commands. Empty = `sh -c` on Linux/macOS, `cmd /C` on Windows.
    pub shell: Vec<String>,
    pub timeout_minutes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IntegrationConfig {
    /// Maximum completed tasks per integration train.
    pub batch_size: usize,
    /// Server only: start trains automatically when work is available.
    pub auto_train: bool,
    /// Push successful candidate branches to `remote`.
    pub push: bool,
    pub remote: String,
    /// Open a pull request with the GitHub CLI (`gh`) for successful candidates. Implies push.
    pub create_pr: bool,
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
        Self { target_branch: "main".into(), work_dir: ".forgetrain/worktrees".into(), max_parallel: 2 }
    }
}
impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            provider: "claude".into(),
            executable: String::new(),
            args: vec![],
            extra_args: vec![],
            timeout_minutes: 60,
            auto_commit: true,
        }
    }
}
impl Default for ValidationConfig {
    fn default() -> Self {
        Self { commands: vec![], shell: vec![], timeout_minutes: 30 }
    }
}
impl Default for IntegrationConfig {
    fn default() -> Self {
        Self { batch_size: 3, auto_train: true, push: false, remote: "origin".into(), create_pr: false }
    }
}
impl Default for ServerConfig {
    fn default() -> Self {
        Self { bind: "127.0.0.1:7878".into(), token: String::new(), poll_seconds: 5 }
    }
}

impl Config {
    pub fn path(root: &Path) -> PathBuf {
        root.join(CONFIG_FILE)
    }

    pub fn load(root: &Path) -> Result<Self> {
        let p = Self::path(root);
        if !p.exists() {
            anyhow::bail!("{} not found in {}; run 'forgetrain init' first", CONFIG_FILE, root.display());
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
                    anyhow::bail!("agent.provider = \"custom\" requires agent.executable");
                }
            }
            other => anyhow::bail!("unknown agent.provider '{other}' (expected claude, codex or custom)"),
        }
        if self.project.max_parallel == 0 {
            anyhow::bail!("project.max_parallel must be at least 1");
        }
        if self.integration.batch_size == 0 {
            anyhow::bail!("integration.batch_size must be at least 1");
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
    pub fn render_template(target_branch: &str, validation: &[String]) -> String {
        let commands = validation.iter().map(|c| format!("{c:?}")).collect::<Vec<_>>().join(", ");
        format!(
            r#"# ForgeTrain configuration. Reference: https://github.com/Edoldin/ForgeTrain#configuration

[project]
target_branch = "{target_branch}"     # tasks start here; trains integrate onto it
work_dir = ".forgetrain/worktrees"    # one git worktree per task (relative or absolute path)
max_parallel = 2                      # agents running at the same time

[agent]
provider = "claude"                   # claude | codex | custom
executable = ""                       # empty = "claude" / "codex" from PATH
args = []                             # empty = provider defaults; the prompt is sent on stdin
extra_args = []                       # appended to args, e.g. ["--model", "sonnet"]
timeout_minutes = 60                  # hard limit; the agent process tree is killed
auto_commit = true                    # commit changes the agent left uncommitted

[validation]
# Every command must pass in the task worktree and in each integration candidate.
commands = [{commands}]
shell = []                            # empty = "sh -c" (Linux/macOS) or "cmd /C" (Windows)
timeout_minutes = 30

[integration]
batch_size = 3                        # completed tasks per integration train
auto_train = true                     # server starts trains automatically
push = false                          # push passing candidate branches to `remote`
remote = "origin"
create_pr = false                     # open a PR with the GitHub CLI (implies push)

[server]
bind = "127.0.0.1:7878"               # dashboard + API
token = ""                            # required for non-loopback binds (or set FORGETRAIN_TOKEN)
poll_seconds = 5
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
        let text = Config::render_template("develop", &["cargo test".into(), "echo \"ok\"".into()]);
        let cfg: Config = toml::from_str(&text).unwrap();
        cfg.check().unwrap();
        assert_eq!(cfg.project.target_branch, "develop");
        assert_eq!(cfg.validation.commands, vec!["cargo test", "echo \"ok\""]);
        assert_eq!(cfg.agent.provider, "claude");
        assert!(cfg.integration.auto_train);
    }

    #[test]
    fn partial_config_uses_defaults() {
        let cfg: Config = toml::from_str("[agent]\nprovider = \"codex\"\n").unwrap();
        assert_eq!(cfg.agent.provider, "codex");
        assert_eq!(cfg.project.max_parallel, 2);
        assert_eq!(cfg.server.bind, "127.0.0.1:7878");
    }

    #[test]
    fn rejects_bad_provider() {
        let cfg: Config = toml::from_str("[agent]\nprovider = \"nope\"\n").unwrap();
        assert!(cfg.check().is_err());
    }
}
