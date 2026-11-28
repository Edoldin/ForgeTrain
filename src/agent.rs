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
        // JSON output carries the result text and the cost of the run (total_cost_usd).
        ("claude", "auto") => vec!["-p", "--permission-mode", "auto", "--output-format", "json"],
        ("claude", "full") => vec!["-p", "--permission-mode", "bypassPermissions", "--output-format", "json"],
        ("claude", _) => vec!["-p", "--permission-mode", "acceptEdits", "--output-format", "json"],
        // Codex has no edit-only mode: edit/auto run commands inside its workspace sandbox.
        ("codex", "full") => vec!["exec", "--dangerously-bypass-approvals-and-sandbox", "-"],
        ("codex", _) => vec!["exec", "--full-auto", "-"],
        _ => vec![],
    };
    v.into_iter().map(String::from).collect()
}

/// Per-attempt settings resolved by the engine.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunLimits {
    pub model: Option<String>,
    /// Remaining budget for this attempt (USD).
    pub budget_usd: Option<f64>,
}

fn model_flags(provider: &str) -> &'static [&'static str] {
    match provider {
        "codex" => &["-m", "--model"],
        "claude" => &["--model"],
        _ => &[],
    }
}

/// Arguments for one run: configured/default args, minus any model flag when a model is chosen
/// for this task, plus the provider's model and budget flags.
pub fn effective_args(cfg: &AgentConfig, limits: &RunLimits) -> Vec<String> {
    let base = if cfg.args.is_empty() { default_args(&cfg.provider, &cfg.permissions) } else { cfg.args.clone() };
    let all: Vec<String> = base.into_iter().chain(cfg.extra_args.iter().cloned()).collect();
    let flags = model_flags(&cfg.provider);
    let mut out = Vec::with_capacity(all.len() + 4);
    let mut skip_next = false;
    for a in all {
        if skip_next {
            skip_next = false;
            continue;
        }
        if limits.model.is_some() {
            if flags.contains(&a.as_str()) {
                skip_next = true;
                continue;
            }
            if flags.iter().any(|f| a.starts_with(&format!("{f}="))) {
                continue;
            }
        }
        out.push(a);
    }
    if let (Some(m), Some(flag)) = (&limits.model, flags.first()) {
        out.extend([flag.to_string(), m.clone()]);
    }
    if let (Some(b), "claude") = (limits.budget_usd, cfg.provider.as_str()) {
        out.extend(["--max-budget-usd".to_string(), format!("{b:.4}")]);
    }
    out
}

/// Whether the provider enforces `--max-budget-usd` itself.
pub fn enforces_budget(provider: &str) -> bool {
    provider == "claude"
}

/// Result summary an agent printed as a JSON line (Claude Code `--output-format json`, or any agent
/// printing `{"total_cost_usd": ..., "result": "...", "is_error": false}`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentResult {
    pub cost_usd: Option<f64>,
    pub text: Option<String>,
    pub is_error: bool,
    pub subtype: Option<String>,
}

/// Line an agent prints when the task needs no change.
pub const NO_CHANGE_MARKER: &str = "FORGETRAIN: NO_CHANGE";

/// Reason given with the no-change marker, if `output` contains it (the last occurrence wins).
/// Markdown decoration around the marker (`code`, **bold**, list bullets) is tolerated.
pub fn no_change_reason(output: &str) -> Option<String> {
    output.lines().rev().find_map(|line| {
        let l = line.trim().trim_start_matches(['-', '>', ' ']);
        // Markdown wrapped around the marker itself: `FORGETRAIN: NO_CHANGE` or **...**
        let deco = &l[..l.len() - l.trim_start_matches(['*', '`']).len()];
        let l = &l[deco.len()..];
        let head = l.get(..NO_CHANGE_MARKER.len()).filter(|h| h.eq_ignore_ascii_case(NO_CHANGE_MARKER))?;
        let mut rest = &l[head.len()..];
        let closed = !deco.is_empty() && rest.starts_with(deco);
        if closed {
            rest = &rest[deco.len()..];
        }
        let mut reason = rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '-')).trim_end();
        if !closed && !deco.is_empty() {
            reason = reason.strip_suffix(deco).unwrap_or(reason).trim_end();
        }
        if reason.starts_with("<reason>") {
            return None; // the rule from the prompt, echoed by the agent CLI
        }
        Some(if reason.is_empty() { "the agent found nothing to change".to_string() } else { reason.to_string() })
    })
}

pub fn parse_result(output: &str) -> Option<AgentResult> {
    output.lines().rev().map(str::trim).filter(|l| l.starts_with('{') && l.contains("total_cost_usd")).find_map(|l| {
        let v: serde_json::Value = serde_json::from_str(l).ok()?;
        Some(AgentResult {
            cost_usd: v.get("total_cost_usd").and_then(serde_json::Value::as_f64),
            text: v.get("result").and_then(serde_json::Value::as_str).map(str::to_string),
            is_error: v.get("is_error").and_then(serde_json::Value::as_bool).unwrap_or(false),
            subtype: v.get("subtype").and_then(serde_json::Value::as_str).map(str::to_string),
        })
    })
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

#[allow(clippy::too_many_arguments)]
pub fn spec(
    cfg: &AgentConfig,
    repo_root: &Path,
    workspace: &Path,
    task: &Task,
    prompt: &str,
    prompt_file: &Path,
    log: &Path,
    limits: &RunLimits,
) -> Result<Spec> {
    let exe = resolve(cfg, repo_root)?;
    let mut s = Spec::new(exe, workspace, log);
    s.args = effective_args(cfg, limits).into_iter().map(Into::into).collect();
    s.stdin = Some(prompt.to_string());
    s.env = vec![
        ("FORGETRAIN_TASK_ID".into(), task.id.clone()),
        ("FORGETRAIN_TASK_TITLE".into(), task.title.clone()),
        ("FORGETRAIN_PROMPT_FILE".into(), prompt_file.to_string_lossy().into_owned()),
        ("FORGETRAIN_WORKSPACE".into(), workspace.to_string_lossy().into_owned()),
        ("FORGETRAIN_MODEL".into(), limits.model.clone().unwrap_or_default()),
        ("FORGETRAIN_BUDGET_USD".into(), limits.budget_usd.map(|b| format!("{b:.4}")).unwrap_or_default()),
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
         - If you are blocked, stop and explain why instead of producing a partial solution.\n\
         - If the task is already done or needs no change, change nothing and end your final message with \
         one line `{marker} <reason>`, where the reason says why (e.g. the commit that already solved it).\n",
        marker = NO_CHANGE_MARKER,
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
            "\nThis is attempt {}. The previous attempt ended with:\n{}\n{state}\n",
            task.attempts, err
        ));
    }
    p.push_str(&format!("\nTarget branch: {}\n", ctx.target));
    p
}

#[cfg(test)]
mod tests {
    #[test]
    fn no_change_marker() {
        use super::no_change_reason as r;
        assert_eq!(r("Checked.\nFORGETRAIN: NO_CHANGE fixed by abc123").as_deref(), Some("fixed by abc123"));
        assert_eq!(r("`FORGETRAIN: NO_CHANGE: already on main`").as_deref(), Some("already on main"));
        assert_eq!(r("- **forgetrain: no_change** - done in #12").as_deref(), Some("done in #12"));
        assert_eq!(r("FORGETRAIN: NO_CHANGE").as_deref(), Some("the agent found nothing to change"));
        assert_eq!(r("one line `FORGETRAIN: NO_CHANGE <reason>`, where"), None);
        assert_eq!(r("FORGETRAIN: NO_CHANGE <reason>"), None);
        assert_eq!(r("I changed nothing."), None);
        assert_eq!(r("ñandú FORGETRAIN"), None);
        assert_eq!(
            r("`FORGETRAIN: NO_CHANGE` `greet()` already returns it").as_deref(),
            Some("`greet()` already returns it")
        );
        assert_eq!(r("**FORGETRAIN: NO_CHANGE** see `a.rs`").as_deref(), Some("see `a.rs`"));
        assert_eq!(r("**FORGETRAIN: NO_CHANGE: done**").as_deref(), Some("done"));
        assert_eq!(r("FORGETRAIN: NO_CHANGE `greet()` is fine").as_deref(), Some("`greet()` is fine"));
    }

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
            model: None,
            max_budget_usd: None,
            labels: vec![],
            cost_usd: 0.0,
        }
    }

    #[test]
    fn model_and_budget_flags() {
        let cfg =
            AgentConfig { extra_args: vec!["--model".into(), "opus".into(), "--verbose".into()], ..Default::default() };
        let none = RunLimits::default();
        assert!(
            effective_args(&cfg, &none).join(" ").contains("--model opus --verbose"),
            "no override keeps extra_args"
        );
        let haiku = RunLimits { model: Some("haiku".into()), budget_usd: Some(0.5) };
        let a = effective_args(&cfg, &haiku).join(" ");
        assert!(!a.contains("opus") && a.contains("--verbose"), "{a}");
        assert!(a.ends_with("--model haiku --max-budget-usd 0.5000"), "{a}");
        let eq = AgentConfig { extra_args: vec!["--model=opus".into()], ..Default::default() };
        assert!(!effective_args(&eq, &haiku).join(" ").contains("opus"));
        let codex =
            AgentConfig { provider: "codex".into(), extra_args: vec!["-m".into(), "o3".into()], ..Default::default() };
        let c = effective_args(&codex, &haiku).join(" ");
        assert!(c.ends_with("-m haiku") && !c.contains("o3") && !c.contains("budget"), "{c}");
    }

    #[test]
    fn agent_result_is_parsed() {
        let out = "progress...\n{\"type\":\"result\",\"subtype\":\"error_max_budget_usd\",\"is_error\":true,\"total_cost_usd\":0.0054}\n";
        let r = parse_result(out).unwrap();
        assert_eq!(r.cost_usd, Some(0.0054));
        assert!(r.is_error);
        assert_eq!(r.subtype.as_deref(), Some("error_max_budget_usd"));
        assert!(parse_result("plain text output").is_none());
        let ok = parse_result("{\"total_cost_usd\": 1.5, \"result\": \"done\"}").unwrap();
        assert_eq!(ok.text.as_deref(), Some("done"));
    }

    #[test]
    fn permission_presets() {
        let a = |prov: &str, perm: &str| default_args(prov, perm).join(" ");
        assert!(a("claude", "edit").contains("--permission-mode acceptEdits"));
        assert!(a("claude", "auto").contains("--permission-mode auto"));
        assert!(a("claude", "full").contains("bypassPermissions"));
        assert_eq!(a("codex", "auto"), "exec --full-auto -");
        assert!(a("claude", "edit").contains("--output-format json"));
        assert!(a("codex", "full").contains("--dangerously-bypass-approvals-and-sandbox"));
        let mut cfg = AgentConfig {
            permissions: "auto".into(),
            extra_args: vec!["--model".into(), "x".into()],
            ..Default::default()
        };
        let none = RunLimits::default();
        assert!(
            effective_args(&cfg, &none).join(" ").ends_with("--permission-mode auto --output-format json --model x")
        );
        cfg.args = vec!["-p".into()];
        assert_eq!(effective_args(&cfg, &none), ["-p", "--model", "x"], "explicit args override the preset");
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
