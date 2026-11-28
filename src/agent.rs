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

/// Default non-interactive arguments for a provider and permission preset.
/// The prompt always arrives on stdin.
pub fn default_args(provider: &str, permissions: &str) -> Vec<String> {
    let v: Vec<&str> = match (provider, permissions) {
        // Print mode. edit: may change files only; auto: Claude decides which commands are safe to run;
        // full: no permission checks at all.
        ("claude", "auto") => vec!["-p", "--permission-mode", "auto", "--output-format", "text"],
        ("claude", "full") => vec!["-p", "--permission-mode", "bypassPermissions", "--output-format", "text"],
        ("claude", _) => vec!["-p", "--permission-mode", "acceptEdits", "--output-format", "text"],
        // Codex has no edit-only mode: edit/auto run commands inside its workspace sandbox.
        ("codex", "full") => vec!["exec", "--dangerously-bypass-approvals-and-sandbox", "-"],
        ("codex", _) => vec!["exec", "--full-auto", "-"],
        _ => vec![],
    };
    v.into_iter().map(String::from).collect()
}

pub fn effective_args(cfg: &AgentConfig) -> Vec<String> {
    let base = if cfg.args.is_empty() { default_args(&cfg.provider, &cfg.permissions) } else { cfg.args.clone() };
    base.into_iter().chain(cfg.extra_args.iter().cloned()).collect()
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
    s.args = effective_args(cfg).into_iter().map(Into::into).collect();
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

/// Everything besides the task itself that shapes the prompt.
pub struct PromptContext<'a> {
    pub target: &'a str,
    pub task_checks: &'a [String],
    pub train_checks: &'a [String],
    pub auto_commit: bool,
    /// Project-specific instructions (`agent.instructions` + `agent.prompt_file`).
    pub extra: &'a str,
    /// The worktree was created from scratch (no previous attempt's work in it).
    pub fresh: bool,
}

fn bullet_list(cmds: &[String]) -> String {
    cmds.iter().map(|c| format!("  {c}")).collect::<Vec<_>>().join("\n")
}

pub fn prompt(task: &Task, ctx: &PromptContext) -> String {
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
    if ctx.auto_commit {
        p.push_str(
            "- Leave your changes in the working tree or commit them; ForgeTrain commits anything left uncommitted.\n",
        );
    } else {
        p.push_str("- Commit all intended changes on the current branch before finishing.\n");
    }

    p.push_str("\nValidation (this section takes precedence over repository guidance about running tests):\n");
    if ctx.task_checks.is_empty() {
        p.push_str("- ForgeTrain runs no checks on this task by itself.\n");
    } else {
        p.push_str(&format!(
            "- When you finish, ForgeTrain runs these checks on your work; make sure they pass:\n{}\n",
            bullet_list(ctx.task_checks)
        ));
    }
    if ctx.train_checks != ctx.task_checks && !ctx.train_checks.is_empty() {
        p.push_str(&format!(
            "- The full suite below runs later, once per integration batch. Do not run it yourself, even if \
             repository guidance (CLAUDE.md, AGENTS.md...) says to run all tests before finishing; at most run \
             the few tests directly related to your change:\n{}\n",
            bullet_list(ctx.train_checks)
        ));
    }

    if !ctx.extra.trim().is_empty() {
        p.push_str(&format!("\nProject instructions:\n{}\n", ctx.extra.trim()));
    }
    if let Some(err) = task.last_error.as_deref().filter(|_| task.attempts > 1) {
        let state = if ctx.fresh {
            "The previous attempt was discarded: start again from the current code, which may now include \
             changes from other tasks. Keep your change compatible with them."
        } else {
            "The worktree contains the previous attempt's work."
        };
        p.push_str(&format!(
            "\nThis is attempt {}. The previous attempt failed with:\n{}\n{state}\n",
            task.attempts, err
        ));
    }
    p.push_str(&format!("\nTarget branch: {}\n", ctx.target));
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task() -> Task {
        Task {
            id: "abc12345".into(),
            title: "Do it".into(),
            description: "Details".into(),
            status: "running".into(),
            branch: None,
            workspace: None,
            head_commit: None,
            train_id: None,
            attempts: 1,
            last_error: None,
            cancel_requested: false,
            created_at: String::new(),
            updated_at: String::new(),
            started_at: None,
            finished_at: None,
            start_commit: None,
            source: None,
            ext_id: None,
            ext_url: None,
        }
    }

    #[test]
    fn permission_presets() {
        let a = |prov: &str, perm: &str| default_args(prov, perm).join(" ");
        assert!(a("claude", "edit").contains("--permission-mode acceptEdits"));
        assert!(a("claude", "auto").contains("--permission-mode auto"));
        assert!(a("claude", "full").contains("bypassPermissions"));
        assert_eq!(a("codex", "auto"), "exec --full-auto -");
        assert!(a("codex", "full").contains("--dangerously-bypass-approvals-and-sandbox"));
        let mut cfg = AgentConfig {
            permissions: "auto".into(),
            extra_args: vec!["--model".into(), "x".into()],
            ..Default::default()
        };
        assert!(effective_args(&cfg).join(" ").ends_with("--permission-mode auto --output-format text --model x"));
        cfg.args = vec!["-p".into()];
        assert_eq!(effective_args(&cfg), ["-p", "--model", "x"], "explicit args override the preset");
    }

    #[test]
    fn prompt_separates_task_and_train_checks() {
        let task_checks = vec!["cargo check".to_string()];
        let train_checks = vec!["cargo test --workspace".to_string()];
        let p = prompt(
            &task(),
            &PromptContext {
                target: "main",
                task_checks: &task_checks,
                train_checks: &train_checks,
                auto_commit: true,
                extra: "Never touch the GPU code.",
                fresh: true,
            },
        );
        assert!(p.contains("  cargo check"));
        assert!(p.contains("Do not run it yourself"));
        assert!(p.contains("  cargo test --workspace"));
        assert!(p.contains("Project instructions:\nNever touch the GPU code."));
        let same = prompt(
            &task(),
            &PromptContext {
                target: "main",
                task_checks: &task_checks,
                train_checks: &task_checks,
                auto_commit: true,
                extra: "",
                fresh: false,
            },
        );
        assert!(!same.contains("Do not run it yourself") && !same.contains("Project instructions"));
    }
}
