//! Where a task runs: on this machine or in the provider's cloud agent. Holds the classification of
//! tasks that need this machine, the routing rules and the two cloud CLIs ForgeTrain can use:
//!
//! - Claude Code on the web: `claude --cloud '<task>'` creates a session and prints its URL. It has no
//!   status, cancel or cost command, so the session is told to push the task branch with a marker line
//!   in its last commit message, and that is what ForgeTrain waits for.
//! - Codex cloud: `codex cloud exec --env <id> --branch <b>`, `status <task>` and `diff <task>`. It
//!   pushes no branch (the diff is applied to the task branch) and has no cancel or cost command.

use crate::automodel::Tier;
use crate::config::Config;
use crate::gitops;
use crate::store::Task;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const LOCAL: &str = "local";
pub const CLOUD: &str = "cloud";

/// Values of `agent.cloud_provider`; empty is the agent's own provider.
pub const PROVIDERS: [&str; 3] = ["", "claude", "codex"];

/// Line the last commit of a Claude cloud session ends with, followed by the run's token.
pub const DONE_MARKER: &str = "ForgeTrain-Cloud-Done:";

/// What makes a task need this machine, for the classification and triage prompts.
pub const NEEDS_LOCAL_RULE: &str = "A task needs this machine (needs_local = true) when it requires something a \
    fresh cloud checkout of the repository does not have: running or inspecting local binaries or game files, \
    Windows, a GPU or other hardware, local MCP tools (e.g. reverse-engineering tools), files outside the \
    repository, local services or local credentials. Ordinary code, test and documentation changes do not.";

/// How hard a task is, for the classification and triage prompts.
pub const COMPLEXITY_RULE: &str = "Complexity is \"simple\" for mechanical, documentation or small isolated \
    changes, \"hard\" for design work across many parts, subtle bugs (concurrency, data loss) or large \
    refactors, and \"standard\" otherwise.";

/// The complexity in the last JSON object of the agent's answer that has one, and its reason.
pub fn parse_complexity(text: &str) -> Option<(Tier, Option<String>)> {
    text.match_indices('{')
        .filter_map(|(i, _)| serde_json::Deserializer::from_str(&text[i..]).into_iter::<Value>().next()?.ok())
        .filter_map(|v| Some((Tier::parse(v["complexity"].as_str()?)?, v["reason"].as_str().map(str::to_string))))
        .next_back()
}

/// A user's choice of execution: `None` is automatic.
pub fn choice(value: &str) -> Result<Option<&'static str>> {
    match value.trim() {
        "local" => Ok(Some(LOCAL)),
        "cloud" => Ok(Some(CLOUD)),
        "auto" | "" => Ok(None),
        other => bail!("unknown execution '{other}' (expected local, cloud or auto)"),
    }
}

/// What to store on a task after classifying it: its `execution` and the reason.
pub fn classified(source: &str, needs_local: bool, why: Option<&str>) -> (Option<&'static str>, String) {
    let why = why.map(str::trim).filter(|w| !w.is_empty());
    let verdict = if needs_local { "needs this machine" } else { "does not need this machine" };
    let reason = match why {
        Some(w) => format!("{source}: {verdict}: {w}"),
        None => format!("{source}: {verdict}"),
    };
    (needs_local.then_some(LOCAL), reason)
}

/// Where a task should run and why: its own `execution`, else the project default.
pub fn route(execution: Option<&str>, reason: Option<&str>, default: &str) -> (&'static str, String) {
    let pick = |s: &str| if s == CLOUD { CLOUD } else { LOCAL };
    match execution {
        Some(e) => (pick(e), reason.unwrap_or("set on the task").to_string()),
        None => {
            let default = pick(default);
            let why = format!("agent.default_execution = {default}");
            (default, reason.map(|r| format!("{why} ({r})")).unwrap_or(why))
        }
    }
}

pub fn classify_prompt(task: &Task) -> String {
    let desc = if task.description.trim().is_empty() { "(no further description)" } else { task.description.trim() };
    format!(
        "You are a classification step of ForgeTrain. Decide whether the task below can be done by a coding agent \
         in the cloud. Do not implement it and do not modify any file; a quick look at the repository is enough.\n\n\
         Also estimate how complex it is.\n\n\
         Task {id}: {title}\n\n{desc}\n\n{NEEDS_LOCAL_RULE}\n\n{COMPLEXITY_RULE}\n\n\
         Your final message must be ONLY this JSON object:\n\
         {{\"needs_local\": <true or false>, \"complexity\": <\"simple\", \"standard\" or \"hard\">, \
         \"reason\": <one short sentence>}}\n",
        id = task.id,
        title = task.title,
    )
}

/// The last JSON object with a boolean `needs_local` in the agent's answer, and its reason.
pub fn parse_classification(text: &str) -> Result<(bool, Option<String>)> {
    text.match_indices('{')
        .filter_map(|(i, _)| serde_json::Deserializer::from_str(&text[i..]).into_iter::<Value>().next()?.ok())
        .filter_map(|v| Some((v["needs_local"].as_bool()?, v["reason"].as_str().map(str::to_string))))
        .next_back()
        .ok_or_else(|| anyhow!("no JSON object with a boolean \"needs_local\" in the agent's answer"))
}

/// The remote cloud agents clone: the one of `project.base`, else `integration.remote`.
pub fn remote_name(cfg: &Config, root: &Path) -> String {
    gitops::remote_of(root, cfg.project.base_ref()).map(|(r, _)| r).unwrap_or_else(|| cfg.integration.remote.clone())
}

fn is_github(root: &Path, remote: &str) -> bool {
    // The configured URL and the one after `url.*.insteadOf` rewrites.
    let raw = gitops::git(root, &["config", "--get", &format!("remote.{remote}.url")]);
    let resolved = gitops::git(root, &["remote", "get-url", remote]);
    [raw, resolved].into_iter().flatten().any(|u| u.contains("github.com:") || u.contains("github.com/"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Claude,
    Codex,
}

impl Provider {
    /// The name accounts and `agent.provider` use.
    pub fn id(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
        }
    }
}

/// Whose cloud a task uses: its `cloud:<provider>` label, else `agent.cloud_provider`, else the agent's.
fn provider_name<'a>(cfg: &'a Config, labels: &'a [String]) -> &'a str {
    let label = labels.iter().filter_map(|l| l.strip_prefix("cloud:")).find(|p| ["claude", "codex"].contains(p));
    label.unwrap_or(match cfg.agent.cloud_provider.as_str() {
        "" => &cfg.agent.provider,
        chosen => chosen,
    })
}

/// A usable cloud agent CLI for this project.
#[derive(Debug)]
pub struct Cloud {
    pub provider: Provider,
    pub remote: String,
    exe: PathBuf,
    environment: String,
}

/// A task running in the cloud.
#[derive(Debug)]
pub struct Session {
    pub id: String,
    pub url: String,
}

/// What a finished cloud session produced.
pub enum Work {
    /// A commit the session pushed (already fetched) and its message without the marker line.
    Pushed { head: String, message: String },
    /// A diff to apply on top of the commit the session started from.
    Patch(Vec<u8>),
}

pub enum Poll {
    Running,
    Done(Work),
    Failed(String),
}

/// How to call the cloud CLI: where, with which extra environment, and the file name (without
/// extension) used to capture its output.
pub struct Call<'a> {
    pub cwd: &'a Path,
    pub env: &'a [(String, String)],
    pub scratch: &'a Path,
    pub stop: &'a dyn Fn() -> bool,
}

impl Cloud {
    /// The cloud agent for a task with these labels, or why cloud execution is not available.
    pub fn detect(cfg: &Config, root: &Path, labels: &[String]) -> std::result::Result<Self, String> {
        let provider = match provider_name(cfg, labels) {
            "claude" => Provider::Claude,
            "codex" => Provider::Codex,
            other => return Err(format!("provider '{other}' has no cloud agent CLI that ForgeTrain can use")),
        };
        let remote = remote_name(cfg, root);
        if !is_github(root, &remote) {
            return Err(format!("cloud agents need a GitHub remote, and '{remote}' is not one"));
        }
        // `agent.executable` is the CLI of the project's own provider.
        let mut agent = cfg.agent.clone();
        if agent.provider != provider.id() {
            agent.provider = provider.id().into();
            agent.executable = String::new();
        }
        let exe = crate::agent::resolve(&agent, root).map_err(|e| format!("{e:#}"))?;
        let probe: &[&str] = match provider {
            Provider::Claude => &["--help"],
            Provider::Codex => &["cloud", "exec", "--help"],
        };
        let out = Command::new(&exe).args(probe).current_dir(root).stdin(Stdio::null()).output();
        let supported = out.is_ok_and(|o| {
            let help = String::from_utf8_lossy(&o.stdout);
            o.status.success() && help.contains(if provider == Provider::Claude { "--cloud" } else { "--env" })
        });
        if !supported {
            let what = if provider == Provider::Claude { "claude --cloud" } else { "codex cloud exec" };
            return Err(format!("{} has no '{what}' (update the CLI)", exe.display()));
        }
        let environment = cfg.agent.cloud_environment.trim().to_string();
        if provider == Provider::Codex && environment.is_empty() {
            return Err("Codex cloud needs agent.cloud_environment (an environment id, see 'codex cloud')".into());
        }
        Ok(Self { provider, remote, exe, environment })
    }

    pub fn name(&self) -> &'static str {
        match self.provider {
            Provider::Claude => "Claude Code on the web",
            Provider::Codex => "Codex cloud",
        }
    }

    /// The task prompt plus how a cloud session must hand its work back.
    pub fn prompt(&self, task_prompt: &str, branch: &str, token: &str) -> String {
        let marker = crate::agent::NO_CHANGE_MARKER;
        let how = match self.provider {
            Provider::Claude => format!(
                "You run in a cloud session on a clone of the GitHub repository, not in a local worktree.\n\
                 - Work on branch {branch} (check it out if you are on another one).\n\
                 - Only when everything is finished, commit your work and push it to branch {branch}. This push is \
                 required and is the only one allowed.\n\
                 - The message of the last commit you push must end with this exact line:\n\
                 {DONE_MARKER} {token}\n\
                 - Never push that line before the work is finished: ForgeTrain takes the branch as soon as it \
                 sees it.\n\
                 - If no change is needed, push an empty commit (git commit --allow-empty) whose message has the \
                 line `{marker} <reason>` followed by the line above.\n"
            ),
            Provider::Codex => "You run in Codex cloud on a clone of the GitHub repository, not in a local worktree.\n\
                 - Leave your changes in the working tree or commit them; ForgeTrain collects the task's diff.\n\
                 - Do not push.\n"
                .to_string(),
        };
        format!("{task_prompt}\nCloud execution (this section takes precedence over the rules above):\n{how}")
    }

    /// Start a cloud session on `branch`, which must already be on the remote and checked out in `call.cwd`.
    pub fn submit(&self, call: &Call, branch: &str, prompt: &str) -> Result<Session> {
        let args: Vec<&str> = match self.provider {
            Provider::Claude => vec!["--cloud", prompt],
            Provider::Codex => {
                vec!["cloud", "exec", "--env", &self.environment, "--branch", branch, "--", prompt]
            }
        };
        let out = self.call(call, &args)?;
        if !out.ok {
            bail!("{} could not start a session: {}", self.name(), out.said());
        }
        let text = out.text();
        let url = text
            .split_whitespace()
            .rfind(|w| w.starts_with("https://"))
            .with_context(|| format!("{} did not report a session URL: {}", self.name(), out.said()))?;
        let path = url.split(['?', '#']).next().unwrap_or(url).trim_end_matches('/');
        let id = path.rsplit('/').next().unwrap_or(path).to_string();
        Ok(Session { id, url: url.to_string() })
    }

    /// Check on a session started from commit `from` of `branch`.
    pub fn poll(&self, call: &Call, session: &Session, branch: &str, from: &str, token: &str) -> Result<Poll> {
        match self.provider {
            Provider::Claude => self.poll_branches(call.cwd, branch, from, token),
            Provider::Codex => self.poll_codex(call, session),
        }
    }

    /// Look for the marker on the task branch, or on the `claude/` branches the web sessions create.
    fn poll_branches(&self, cwd: &Path, branch: &str, from: &str, token: &str) -> Result<Poll> {
        let task_ref = format!("refs/heads/{branch}");
        let heads = gitops::git(cwd, &["ls-remote", &self.remote, &task_ref, "refs/heads/claude/*"])?;
        for (sha, name) in heads.lines().filter_map(|l| l.split_once('\t')) {
            if sha == from {
                continue;
            }
            if !gitops::git_ok(cwd, &["cat-file", "-e", &format!("{sha}^{{commit}}")]) {
                gitops::git(cwd, &["fetch", "--no-tags", &self.remote, name])?;
            }
            let message = gitops::git(cwd, &["log", "-1", "--format=%B", sha])?;
            let done = format!("{DONE_MARKER} {token}");
            if message.lines().any(|l| l.trim() == done) {
                let message = message.lines().filter(|l| l.trim() != done).collect::<Vec<_>>().join("\n");
                return Ok(Poll::Done(Work::Pushed { head: sha.to_string(), message }));
            }
        }
        Ok(Poll::Running)
    }

    fn poll_codex(&self, call: &Call, session: &Session) -> Result<Poll> {
        // Exits with an error code for every status but READY, so the output is what counts.
        let out = self.call(call, &["cloud", "status", &session.id])?;
        let text = out.text();
        let text = text.trim();
        if text.starts_with("[PENDING]") {
            Ok(Poll::Running)
        } else if text.starts_with("[ERROR]") {
            Ok(Poll::Failed("the Codex cloud task ended with an error".into()))
        } else if text.starts_with("[READY]") || text.starts_with("[APPLIED]") {
            if text.lines().any(|l| l.trim() == "no diff") {
                return Ok(Poll::Failed("the Codex cloud task finished without producing any change".into()));
            }
            let diff = self.call(call, &["cloud", "diff", &session.id])?;
            if !diff.ok {
                bail!("codex cloud diff failed: {}", diff.said());
            }
            Ok(Poll::Done(Work::Patch(diff.stdout)))
        } else {
            bail!("unexpected 'codex cloud status' output: {}", out.said())
        }
    }

    /// Run the CLI to completion (killed after two minutes or when asked to stop).
    fn call(&self, call: &Call, args: &[&str]) -> Result<Output> {
        let (out, err) = (call.scratch.with_extension("out"), call.scratch.with_extension("err"));
        let mut child = Command::new(&self.exe)
            .args(args)
            .current_dir(call.cwd)
            .envs(call.env.iter().map(|(k, v)| (k, v)))
            .env("NO_COLOR", "1")
            .env_remove("FORCE_COLOR")
            .env_remove("CLAUDECODE")
            .env_remove("CLAUDE_CODE_ENTRYPOINT")
            .stdin(Stdio::null())
            .stdout(std::fs::File::create(&out)?)
            .stderr(std::fs::File::create(&err)?)
            .spawn()
            .with_context(|| format!("running {}", self.exe.display()))?;
        let started = Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if (call.stop)() || started.elapsed() > Duration::from_secs(120) {
                let _ = child.kill();
                let _ = child.wait();
                bail!("{} did not finish and was stopped", self.name());
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        let read = |p: &Path| std::fs::read(p).unwrap_or_default();
        let output = Output { ok: status.success(), stdout: read(&out), stderr: read(&err) };
        let _ = (std::fs::remove_file(out), std::fs::remove_file(err));
        Ok(output)
    }
}

struct Output {
    ok: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Output {
    fn text(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.stdout)
    }

    /// Short text for error messages.
    fn said(&self) -> String {
        let errors = String::from_utf8_lossy(&self.stderr);
        let text = format!("{} {}", errors.trim(), self.text().trim());
        text.trim().chars().take(300).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_classification() {
        let text =
            "Format: {\"needs_local\": <true or false>}\n```json\n{\"needs_local\": true, \"reason\": \"GPU\"}\n```";
        assert_eq!(parse_classification(text).unwrap(), (true, Some("GPU".into())));
        assert_eq!(parse_classification("{\"needs_local\":false}").unwrap(), (false, None));
        assert!(parse_classification("{\"needs_local\": \"yes\"}").is_err());
        assert!(parse_classification("I cannot tell").is_err());
        assert_eq!(classified("triage", true, Some("GPU")), (Some(LOCAL), "triage: needs this machine: GPU".into()));
        assert_eq!(classified("triage", false, None), (None, "triage: does not need this machine".into()));
    }

    #[test]
    fn routes_by_task_then_project_default() {
        assert_eq!(route(None, None, "local").0, LOCAL);
        assert_eq!(route(None, None, "cloud").0, CLOUD);
        assert_eq!(route(Some("local"), Some("needs a GPU"), "cloud"), (LOCAL, "needs a GPU".into()));
        assert_eq!(route(Some("cloud"), None, "local"), (CLOUD, "set on the task".into()));
        assert_eq!(choice("auto").unwrap(), None);
        assert!(choice("moon").is_err());
    }
}
