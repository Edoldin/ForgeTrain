use crate::config::AgentConfig;
use crate::procs::Spec;
use crate::store::Task;
use anyhow::{Result, anyhow};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub fn default_executable(cfg: &AgentConfig) -> String {
    if !cfg.executable.trim().is_empty() {
        return cfg.executable.trim().to_string();
    }
    match cfg.provider.as_str() {
        "codex" => "codex".into(),
        _ => "claude".into(),
    }
}

/// Default non-interactive arguments. The prompt always arrives on stdin.
pub fn default_args(provider: &str) -> Vec<String> {
    match provider {
        // Print mode, may edit files without interactive approval. ForgeTrain commits leftovers.
        "claude" => vec!["-p", "--permission-mode", "acceptEdits", "--output-format", "text"],
        // Non-interactive exec, sandboxed to the workspace, prompt read from stdin ("-").
        "codex" => vec!["exec", "--full-auto", "-"],
        _ => vec![],
    }
    .into_iter()
    .map(String::from)
    .collect()
}

/// Resolve the agent executable on PATH (handles .exe/.cmd on Windows).
pub fn resolve(cfg: &AgentConfig, cwd: &Path) -> Result<PathBuf> {
    let exe = default_executable(cfg);
    let p = Path::new(&exe);
    if p.components().count() > 1 {
        let full = if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) };
        return which::which(&full).map_err(|_| anyhow!("agent executable '{}' not found", full.display()));
    }
    which::which(&exe).map_err(|_| {
        anyhow!(
            "agent executable '{exe}' not found on PATH. Install it (e.g. 'npm install -g @anthropic-ai/claude-code') \
             or set agent.executable in ForgeTrain.toml"
        )
    })
}

pub fn spec(
    cfg: &AgentConfig,
    repo_root: &Path,
    workspace: &Path,
    task: &Task,
    prompt: &str,
    prompt_file: &Path,
    log: &Path,
) -> Result<Spec> {
    let exe = resolve(cfg, repo_root)?;
    let mut s = Spec::new(exe, workspace, log);
    let args = if cfg.args.is_empty() { default_args(&cfg.provider) } else { cfg.args.clone() };
    s.args = args.into_iter().chain(cfg.extra_args.iter().cloned()).map(Into::into).collect();
    s.stdin = Some(prompt.to_string());
    s.env = vec![
        ("FORGETRAIN_TASK_ID".into(), task.id.clone()),
        ("FORGETRAIN_TASK_TITLE".into(), task.title.clone()),
        ("FORGETRAIN_PROMPT_FILE".into(), prompt_file.to_string_lossy().into_owned()),
        ("FORGETRAIN_WORKSPACE".into(), workspace.to_string_lossy().into_owned()),
    ];
    // Avoid nested-session detection when the server was started from inside an agent session.
    s.env_remove = vec!["CLAUDECODE".into(), "CLAUDE_CODE_ENTRYPOINT".into()];
    if cfg.timeout_minutes > 0 {
        s.timeout = Some(Duration::from_secs(cfg.timeout_minutes * 60));
    }
    Ok(s)
}

pub fn prompt(task: &Task, target: &str, validation: &[String], auto_commit: bool) -> String {
    let mut p = format!(
        "You are an autonomous coding agent working inside an isolated git worktree managed by ForgeTrain.\n\n\
         Task {id}: {title}\n\n{desc}\n\n\
         Rules:\n\
         - Read repository guidance first (CLAUDE.md, AGENTS.md, CONTRIBUTING.md, README).\n\
         - Implement only this task. Avoid unrelated edits and refactors.\n\
         - Never weaken, skip or delete tests or validation to make them pass.\n\
         - Do not push, merge, rebase onto other branches or change git configuration.\n\
         - If you are blocked, stop and explain why instead of producing a partial solution.\n",
        id = task.id,
        title = task.title,
        desc = if task.description.trim().is_empty() { "(no further description)" } else { task.description.trim() },
    );
    if auto_commit {
        p.push_str(
            "- Leave your changes in the working tree or commit them; ForgeTrain commits anything left uncommitted.\n",
        );
    } else {
        p.push_str("- Commit all intended changes on the current branch before finishing.\n");
    }
    if !validation.is_empty() {
        p.push_str(&format!(
            "\nForgeTrain will independently run these validation commands; make sure they pass:\n{}\n",
            validation.iter().map(|c| format!("  {c}")).collect::<Vec<_>>().join("\n")
        ));
    }
    if let Some(err) = task.last_error.as_deref().filter(|_| task.attempts > 1) {
        p.push_str(&format!(
            "\nThis is attempt {}. The previous attempt failed with:\n{}\nThe worktree contains the previous attempt's work.\n",
            task.attempts, err
        ));
    }
    p.push_str(&format!("\nTarget branch: {target}\n"));
    p
}
