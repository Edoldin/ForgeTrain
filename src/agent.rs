use crate::config::AgentConfig;
use crate::procs::Spec;
use crate::store::{FixStep, Task};
use anyhow::{Result, anyhow};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub fn default_executable(cfg: &AgentConfig) -> String {
    if !cfg.executable.trim().is_empty() {
        return cfg.executable.trim().to_string();
    }
    match cfg.provider.as_str() {
        "codex" => "codex".into(),
        "gemini" => "gemini".into(),
        "grok" => "grok".into(),
        "antigravity" => "agy".into(),
        "opencode" => "opencode".into(),
        "copilot" => "copilot".into(),
        _ => "claude".into(),
    }
}

/// Providers with built-in defaults. "custom" runs any program.
pub const PROVIDERS: &[&str] = &["claude", "codex", "gemini", "antigravity", "grok", "opencode", "copilot"];

/// Placeholder in agent arguments replaced by the prompt text (for CLIs that do not read stdin).
pub const PROMPT_ARG: &str = "{prompt}";

/// Default non-interactive arguments for a provider and permission preset.
/// The prompt arrives on stdin, and also replaces a `{prompt}` argument.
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
        // Gemini CLI: -p runs headless and is appended to the prompt read from stdin. It has no
        // "safe commands only" mode, so auto runs every tool like full.
        ("gemini", "edit") => {
            vec!["-p", "Carry out the task above.", "--output-format", "json", "--approval-mode", "auto_edit"]
        }
        ("gemini", _) => vec!["-p", "Carry out the task above.", "--output-format", "json", "--approval-mode", "yolo"],
        // Grok Build (xAI): headless with -p PROMPT (no stdin). edit has no exact equivalent: tools
        // that need approval are refused.
        ("grok", "edit") => vec!["-p", PROMPT_ARG, "--output-format", "json", "--no-auto-update"],
        ("grok", _) => vec!["-p", PROMPT_ARG, "--output-format", "json", "--no-auto-update", "--always-approve"],
        // Antigravity CLI: headless with -p PROMPT (no stdin). Tools that need approval are denied
        // there: edit lets it change files only, and with no "safe commands only" mode auto runs every
        // tool like full.
        ("antigravity", "edit") => vec!["-p", PROMPT_ARG, "--output-format", "json", "--mode", "accept-edits"],
        ("antigravity", _) => {
            vec!["-p", PROMPT_ARG, "--output-format", "json", "--dangerously-skip-permissions"]
        }
        // OpenCode: `run` reads the prompt from stdin and runs tools without asking.
        ("opencode", _) => vec!["run", "--format", "json"],
        // GitHub Copilot CLI: a prompt piped on stdin runs headless (no command-line length limit), and
        // requests nothing allows are denied there. edit: file changes only; auto: every tool, inside
        // the worktree and the temporary directory; full: also any path and URL.
        ("copilot", p) => {
            let allow = match p {
                "full" => "--allow-all",
                "auto" => "--allow-all-tools",
                _ => "--allow-tool=write",
            };
            vec!["--output-format", "json", "--no-auto-update", "--no-ask-user", allow]
        }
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
        "codex" | "gemini" | "grok" | "opencode" => &["-m", "--model"],
        "claude" | "antigravity" | "copilot" => &["--model"],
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

/// `cfg` restricted to reading: Claude runs in plan mode and Codex in its read-only sandbox. Other
/// providers have no such switch, so they only get told not to modify files (their changes are
/// discarded either way).
pub fn read_only(cfg: &AgentConfig) -> AgentConfig {
    if !matches!(cfg.provider.as_str(), "claude" | "codex") {
        return cfg.clone();
    }
    let base = if cfg.args.is_empty() { default_args(&cfg.provider, &cfg.permissions) } else { cfg.args.clone() };
    let claude = cfg.provider == "claude";
    let (switches, with_value): (&[&str], &[&str]) = if claude {
        (&["--dangerously-skip-permissions", "--allow-dangerously-skip-permissions"], &["--permission-mode"])
    } else {
        (&["--full-auto", "--dangerously-bypass-approvals-and-sandbox", "--yolo"], &["--sandbox", "-s"])
    };
    let mut args = Vec::new();
    let mut all = base.into_iter().chain(cfg.extra_args.iter().cloned());
    while let Some(a) = all.next() {
        if with_value.contains(&a.as_str()) {
            all.next();
        } else if !switches.contains(&a.as_str()) && !with_value.iter().any(|f| a.starts_with(&format!("{f}="))) {
            args.push(a);
        }
    }
    if claude {
        args.extend(["--permission-mode".to_string(), "plan".to_string()]);
    } else {
        let at = args.iter().position(|a| a == "exec").map_or(0, |i| i + 1);
        args.splice(at..at, ["--sandbox".to_string(), "read-only".to_string()]);
    }
    AgentConfig { args, extra_args: vec![], ..cfg.clone() }
}

/// Whether the provider enforces `--max-budget-usd` itself.
pub fn enforces_budget(provider: &str) -> bool {
    provider == "claude"
}

/// A cheap model of the provider for small jobs such as conflict repairs, if one is known.
pub fn cheap_model(provider: &str) -> Option<&'static str> {
    match provider {
        "claude" => Some("haiku"),
        "codex" => Some("gpt-5.1-codex-mini"),
        "gemini" => Some("gemini-2.5-flash"),
        "antigravity" => Some("gemini-4-hydrogen-low"),
        // Copilot picks the model; the Free plan accepts no other.
        "copilot" => Some("auto"),
        _ => None,
    }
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

/// Tokens an agent run consumed, read from its JSON output: Claude Code (`usage`), Codex
/// (`token_count` events), Gemini CLI (`stats.models.*.tokens`), Copilot CLI's usage report
/// (`modelMetrics`) or any `usage`-like object.
pub fn parse_tokens(output: &str) -> Option<u64> {
    use serde_json::Value;
    fn num(v: &Value, keys: &[&str]) -> u64 {
        keys.iter().filter_map(|k| v.get(*k).and_then(Value::as_u64)).sum()
    }
    fn usage(v: &Value) -> Option<u64> {
        // Claude Code result / generic OpenAI-style usage.
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            let n = num(
                u,
                &["input_tokens", "output_tokens", "cache_creation_input_tokens", "prompt_tokens", "completion_tokens"],
            );
            if n > 0 {
                return Some(n);
            }
        }
        // Codex --json: {"type":"token_count","info":{"total_token_usage":{...}}} (also nested in "msg").
        for t in [v.get("info"), v.get("msg").and_then(|m| m.get("info"))].into_iter().flatten() {
            if let Some(u) = t.get("total_token_usage") {
                let n = num(u, &["input_tokens", "output_tokens"]);
                if n > 0 {
                    return Some(n);
                }
            }
        }
        // Gemini CLI: {"stats":{"models":{"<model>":{"tokens":{"prompt":..,"candidates":..,"total":..}}}}}
        if let Some(models) = v.get("stats").and_then(|s| s.get("models")).and_then(Value::as_object) {
            let n: u64 = models
                .values()
                .map(|m| {
                    let t = &m["tokens"];
                    t.get("total").and_then(Value::as_u64).unwrap_or_else(|| num(t, &["prompt", "candidates"]))
                })
                .sum();
            if n > 0 {
                return Some(n);
            }
        }
        // Copilot CLI --usage-output-file: {"modelMetrics":{"<model>":{"usage":{"inputTokens":..,
        // "outputTokens":..,"cacheReadTokens":..}}}}; input includes what the cache served.
        if let Some(models) = v.get("modelMetrics").and_then(Value::as_object) {
            let n: u64 = models
                .values()
                .map(|m| {
                    let u = &m["usage"];
                    num(u, &["inputTokens", "outputTokens"]).saturating_sub(num(u, &["cacheReadTokens"]))
                })
                .sum();
            if n > 0 {
                return Some(n);
            }
        }
        None
    }
    // OpenCode --format json: one step_finish event per model step, each with its own tokens.
    let steps: Vec<Value> = output
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with('{') && l.contains("step_finish"))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["type"] == "step_finish")
        .collect();
    if !steps.is_empty() {
        let n: u64 = steps.iter().map(|v| num(&v["part"]["tokens"], &["input", "output", "reasoning"])).sum();
        return Some(n);
    }
    // The last line (or whole output) that parses as JSON and carries usage wins.
    let whole = serde_json::from_str::<Value>(output.trim()).ok().and_then(|v| usage(&v));
    whole.or_else(|| {
        output
            .lines()
            .rev()
            .map(str::trim)
            .filter(|l| l.starts_with('{'))
            .find_map(|l| serde_json::from_str::<Value>(l).ok().and_then(|v| usage(&v)))
    })
}

/// Whether an agent's error says the account ran out of usage (rate or subscription limit).
pub fn is_usage_limit(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    ["usage limit", "rate limit", "quota", "limit reached", "you've hit your", "resource_exhausted", "429"]
        .iter()
        .any(|k| t.contains(k))
}

pub fn parse_result(output: &str) -> Option<AgentResult> {
    // Antigravity and Copilot first: their answers may quote the field the Claude-style lines are
    // recognized by.
    parse_antigravity(output)
        .or_else(|| parse_copilot(output))
        .or_else(|| parse_claude_style(output))
        .or_else(|| parse_events(output))
}

/// USD value of one GitHub AI credit.
const USD_PER_AI_CREDIT: f64 = 0.01;

/// The session events in the output of GitHub Copilot CLI `--output-format json`: one per line,
/// `{"type":"assistant.message","data":{..},"id":..,"timestamp":..}`, ending with
/// `{"type":"result","sessionId":..,"exitCode":..,"usage":{"premiumRequests":..}}`.
fn copilot_events(output: &str) -> Vec<serde_json::Value> {
    output
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("{\"type\":"))
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| match v["type"].as_str() {
            Some("result") => v["exitCode"].is_i64() && v["sessionId"].is_string(),
            Some(t) => {
                (t.starts_with("session.") || t.starts_with("assistant."))
                    && v["data"].is_object()
                    && v["timestamp"].is_string()
            }
            None => false,
        })
        .collect()
}

/// AI credits the session used so far (0 on plans billed by premium requests).
fn copilot_credits(events: &[serde_json::Value]) -> f64 {
    events.iter().rev().find_map(|e| e["data"]["totalNanoAiu"].as_f64()).unwrap_or(0.0) / 1e9
}

fn parse_copilot(output: &str) -> Option<AgentResult> {
    let events = copilot_events(output);
    if events.is_empty() {
        return None;
    }
    let exit = events.iter().rev().find(|e| e["type"] == "result").and_then(|e| e["exitCode"].as_i64());
    let error = events.iter().rev().find(|e| e["type"] == "session.error").map(|e| &e["data"]);
    // A session that recovered from an error ends with exit code 0.
    let is_error = exit.map_or(error.is_some(), |code| code != 0);
    let text = if is_error {
        Some(match error {
            Some(e) => {
                let message = e["message"].as_str().unwrap_or("the session failed");
                let kind = e["errorType"].as_str().unwrap_or("error");
                if matches!(kind, "rate_limit" | "quota") || matches!(e["statusCode"].as_i64(), Some(402 | 429)) {
                    format!("Copilot usage limit reached ({kind}): {message}")
                } else {
                    message.to_string()
                }
            }
            // Failures before the session starts (such as no login) are plain text.
            None => {
                let lines: Vec<&str> = output.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
                match lines.iter().rposition(|l| l.starts_with("Error:")) {
                    Some(at) => lines[at..]
                        .iter()
                        .take_while(|l| !l.starts_with('{'))
                        .take(3)
                        .copied()
                        .collect::<Vec<_>>()
                        .join(" "),
                    None => format!("copilot exited with code {}", exit.unwrap_or_default()),
                }
            }
        })
    } else {
        // The last message of the main agent (subagents carry an agent or parent tool call id).
        events
            .iter()
            .rev()
            .filter(|e| e["type"] == "assistant.message" && e["agentId"].is_null())
            .filter(|e| e["data"]["parentToolCallId"].is_null())
            .find_map(|e| e["data"]["content"].as_str().filter(|c| !c.trim().is_empty()))
            .map(str::to_string)
    };
    let credits = copilot_credits(&events);
    Some(AgentResult {
        cost_usd: (credits > 0.0).then_some(credits * USD_PER_AI_CREDIT),
        text,
        is_error,
        subtype: error.and_then(|e| e["errorType"].as_str()).map(str::to_string),
    })
}

/// What a Copilot run took from the plan, as the CLI reports it.
pub fn copilot_usage_note(output: &str) -> Option<String> {
    let events = copilot_events(output);
    let requests = events.iter().rev().find_map(|e| e["usage"]["premiumRequests"].as_f64()).unwrap_or(0.0);
    let credits = copilot_credits(&events);
    let parts: Vec<String> = [(requests, "premium request(s)"), (credits, "AI credit(s)")]
        .into_iter()
        .filter(|(n, _)| *n > 0.0)
        .map(|(n, what)| format!("{} {what}", (n * 100.0).round() / 100.0))
        .collect();
    (!parts.is_empty()).then(|| format!("Copilot used {}", parts.join(", ")))
}

/// Where a run's token report goes, for the CLI that only writes it to a file (Copilot's
/// `--usage-output-file`; its JSON output carries no token counts).
pub fn usage_file(provider: &str, log: &Path) -> Option<PathBuf> {
    (provider == "copilot").then(|| log.with_extension("usage.json"))
}

/// The token report of the run that just ended, removing its file.
pub fn take_usage_report(provider: &str, log: &Path) -> Option<String> {
    let file = usage_file(provider, log)?;
    let report = std::fs::read_to_string(&file).ok();
    let _ = std::fs::remove_file(file);
    report
}

/// Antigravity CLI `--output-format json`:
/// `{"conversation_id":..,"status":"SUCCESS","response":..,"error":..,"usage":{..},"denied_actions":[..]}`.
fn parse_antigravity(output: &str) -> Option<AgentResult> {
    use serde_json::Value;
    let v: Value = output
        .lines()
        .rev()
        .map(str::trim)
        .filter(|l| l.starts_with('{') && l.contains("\"conversation_id\""))
        .find_map(|l| serde_json::from_str::<Value>(l).ok().filter(|v| v["status"].is_string()))?;
    let status = v["status"].as_str().unwrap_or_default();
    let response = v["response"].as_str().filter(|r| !r.trim().is_empty());
    // A denied tool ends the turn without an answer, with status SUCCESS.
    let denied: Vec<&str> =
        v["denied_actions"].as_array().into_iter().flatten().filter_map(|d| d["action"].as_str()).collect();
    let cut_short = response.is_none() && !denied.is_empty();
    let text = if cut_short {
        Some(format!(
            "agy stopped because headless mode denied the permission(s) {}; set agent.permissions to \"auto\" or \
             \"full\", or add allow rules to its settings.json",
            denied.join(", ")
        ))
    } else {
        v["error"].as_str().filter(|e| !e.is_empty()).or(response).map(str::to_string)
    };
    Some(AgentResult {
        cost_usd: None,
        text,
        is_error: status != "SUCCESS" || cut_short,
        subtype: Some(status.to_string()),
    })
}

/// OpenCode `--format json` events: text parts, per-step cost and error events.
fn parse_events(output: &str) -> Option<AgentResult> {
    use serde_json::Value;
    let events: Vec<Value> = output
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with('{') && l.contains("\"sessionID\""))
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    if events.is_empty() {
        return None;
    }
    let text = events.iter().rev().find(|e| e["type"] == "text").and_then(|e| e["part"]["text"].as_str());
    let error = events.iter().find(|e| e["type"] == "error");
    let cost: f64 =
        events.iter().filter(|e| e["type"] == "step_finish").filter_map(|e| e["part"]["cost"].as_f64()).sum();
    Some(AgentResult {
        cost_usd: Some(cost),
        text: match error {
            Some(e) => Some(
                e["error"]["data"]["message"]
                    .as_str()
                    .or_else(|| e["error"]["message"].as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| e["error"].to_string()),
            ),
            None => text.map(str::to_string),
        },
        is_error: error.is_some(),
        subtype: None,
    })
}

fn parse_claude_style(output: &str) -> Option<AgentResult> {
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
    s.args = effective_args(cfg, limits)
        .into_iter()
        .map(|a| if a.contains(PROMPT_ARG) { a.replace(PROMPT_ARG, prompt) } else { a })
        .map(Into::into)
        .collect();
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
    if cfg.provider == "copilot" {
        // It would approve every tool whatever agent.permissions says.
        s.env_remove.push("COPILOT_ALLOW_ALL".into());
    }
    if let Some(file) = usage_file(&cfg.provider, log)
        && !s.args.iter().any(|a| a.to_string_lossy().starts_with("--usage-output-file"))
    {
        let _ = std::fs::remove_file(&file); // never count a previous run's report
        s.args.extend(["--usage-output-file".into(), file.into()]);
    }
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
    /// A subtask with `agent.retriage`: verify the point is still open before working on it.
    pub retriage: bool,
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
    if ctx.retriage {
        p.push_str(&format!(
            "- This is a subtask split from a larger task. Before changing anything, verify that its point is \
             still open on the current base. If it is not, change nothing and answer with the line \
             `{NO_CHANGE_MARKER} <reason>`, naming in the reason the commit that solved it.\n"
        ));
    }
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

/// The short prompt of a conflict repair: the worktree holds an unfinished merge of the task's work.
pub fn repair_prompt(task: &Task, files: &[String], ctx: &PromptContext) -> String {
    let mut p = format!(
        "You are resolving a merge conflict in an isolated git worktree managed by ForgeTrain.\n\n\
         Task {id}: {title}\n\n\
         The work of this task is finished. It is being merged (`git merge --no-ff`) into the current code, and \
         these files have conflict markers (zdiff3: current code, common ancestor, task):\n{files}\n\n\
         Rules:\n\
         - Resolve only the conflict markers, preserving the intent of both sides. Do not redo the task or \
         explore the repository beyond what that needs.\n\
         - Never weaken, skip or delete tests or validation to make them pass.\n\
         - Do not push, rebase, switch branches, abort the merge or change git configuration.\n\
         - If you cannot resolve them, leave the markers and explain why.\n",
        id = task.id,
        title = task.title,
        files = bullet_list(files),
    );
    if !ctx.task_checks.is_empty() {
        p.push_str(&format!("- Run these checks and make sure they pass:\n{}\n", bullet_list(ctx.task_checks)));
    }
    if ctx.train_checks != ctx.task_checks && !ctx.train_checks.is_empty() {
        p.push_str("- Do not run the full test suite; it runs later.\n");
    }
    if ctx.auto_commit {
        p.push_str("- Commit the merge when done; ForgeTrain commits it if you cannot.\n");
    } else {
        p.push_str("- Commit the merge when done (`git commit --no-edit`).\n");
    }
    if !ctx.extra.trim().is_empty() {
        p.push_str(&format!("\nProject instructions:\n{}\n", ctx.extra.trim()));
    }
    p
}

/// The short prompt of a targeted fix: the worktree holds the task's work merged into the current code,
/// with conflict markers left in `files`.
pub fn fix_prompt(task: &Task, fix: &FixStep, files: &[String], ctx: &PromptContext) -> String {
    let mut p = format!(
        "You are fixing a failed ForgeTrain task in an isolated git worktree. The worktree holds the work of the \
         task merged into the current code.\n\n\
         Task {id}: {title}\n\n\
         A reviewer found the work mostly right. Do this:\n{instruction}\n\n\
         What failed:\n{failure}\n\n\
         Rules:\n\
         - Make only this targeted fix. Do not redo the task or make unrelated edits.\n\
         - Never weaken, skip or delete tests or validation to make them pass.\n\
         - Do not push, rebase, switch branches, abort a merge or change git configuration.\n\
         - If you cannot fix it, stop and explain why.\n",
        id = task.id,
        title = task.title,
        instruction = fix.instruction,
        failure = fix.failure,
    );
    if !files.is_empty() {
        p.push_str(&format!(
            "- The merge is unfinished: resolve the conflict markers (zdiff3: current code, common ancestor, task) \
             in these files, keeping the intent of both sides:\n{}\n",
            bullet_list(files)
        ));
    }
    if !ctx.task_checks.is_empty() {
        p.push_str(&format!("- Run these checks and make sure they pass:\n{}\n", bullet_list(ctx.task_checks)));
    }
    if ctx.train_checks != ctx.task_checks && !ctx.train_checks.is_empty() {
        p.push_str("- Do not run the full test suite; it runs later.\n");
    }
    if ctx.auto_commit {
        p.push_str("- Leave your changes in the working tree or commit them; ForgeTrain commits what is left.\n");
    } else {
        p.push_str("- Commit all your changes (and the merge, if unfinished) before finishing.\n");
    }
    if !ctx.extra.trim().is_empty() {
        p.push_str(&format!("\nProject instructions:\n{}\n", ctx.extra.trim()));
    }
    p
}

#[cfg(test)]
mod tests {
    #[test]
    fn token_usage_from_each_cli() {
        let claude = r#"{"type":"result","total_cost_usd":0.1,"usage":{"input_tokens":10,"output_tokens":5,"cache_creation_input_tokens":100,"cache_read_input_tokens":9999}}"#;
        assert_eq!(parse_tokens(claude), Some(115));
        let codex = "{\"type\":\"other\"}\n{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":300,\"output_tokens\":20}}}";
        assert_eq!(parse_tokens(codex), Some(320));
        let gemini = "{\n \"response\": \"done\",\n \"stats\": {\"models\": {\"gemini-2.5-pro\": {\"tokens\": {\"prompt\": 70, \"candidates\": 7, \"total\": 80}}}}\n}";
        assert_eq!(parse_tokens(gemini), Some(80));
        assert_eq!(parse_tokens("plain text"), None);
        let oc = concat!(
            r#"{"type":"step_start","sessionID":"s","part":{}}"#,
            "\n",
            r#"{"type":"text","sessionID":"s","part":{"type":"text","text":"done FORGETRAIN: NO_CHANGE x"}}"#,
            "\n",
            r#"{"type":"step_finish","sessionID":"s","part":{"tokens":{"total":11000,"input":9000,"output":2,"reasoning":20,"cache":{"read":1800}},"cost":0}}"#,
            "\n",
            r#"{"type":"step_finish","sessionID":"s","part":{"tokens":{"input":100,"output":3,"reasoning":0},"cost":0.01}}"#
        );
        assert_eq!(parse_tokens(oc), Some(9125));
        let r = parse_result(oc).unwrap();
        assert_eq!(r.text.as_deref(), Some("done FORGETRAIN: NO_CHANGE x"));
        assert_eq!(r.cost_usd, Some(0.01));
        assert!(!r.is_error);
        assert!(is_usage_limit("Claude AI usage limit reached|1700000000"));
        assert!(!is_usage_limit("tests failed"));
    }

    #[test]
    fn gemini_and_grok_defaults() {
        let a = |p: &str, perm: &str| default_args(p, perm).join(" ");
        assert!(a("gemini", "edit").contains("--approval-mode auto_edit"));
        assert!(a("gemini", "auto").contains("--approval-mode yolo"));
        assert!(a("grok", "full").contains("-p {prompt}") && a("grok", "full").contains("--always-approve"));
        assert!(!a("grok", "edit").contains("--always-approve"));
        let cfg = AgentConfig { provider: "gemini".into(), ..Default::default() };
        let args = effective_args(&cfg, &RunLimits { model: Some("gemini-2.5-pro".into()), budget_usd: Some(1.0) });
        assert!(args.join(" ").ends_with("-m gemini-2.5-pro"), "{args:?}");
    }

    #[test]
    fn copilot_arguments_and_output() {
        let a = |perm: &str| default_args("copilot", perm).join(" ");
        assert!(a("edit").ends_with("--allow-tool=write") && !a("edit").contains("--allow-all"));
        assert!(a("auto").ends_with("--allow-all-tools"));
        assert!(a("full").ends_with("--allow-all"));
        assert!(a("full").contains("--output-format json") && !a("full").contains(PROMPT_ARG));
        let cfg =
            AgentConfig { provider: "copilot".into(), extra_args: vec!["--model=old".into()], ..Default::default() };
        let limits = RunLimits { model: Some("claude-sonnet-5.5".into()), budget_usd: Some(1.0) };
        let args = effective_args(&cfg, &limits).join(" ");
        assert!(args.ends_with("--model claude-sonnet-5.5") && !args.contains("old"), "{args}");

        // Lines as the CLI prints them, shortened.
        let event = |kind: &str, data: &str| {
            format!("{{\"type\":\"{kind}\",\"data\":{data},\"id\":\"i\",\"timestamp\":\"t\"}}\n")
        };
        let end = |code: i32| {
            format!(
                "{{\"type\":\"result\",\"timestamp\":\"t\",\"sessionId\":\"s\",\"exitCode\":{code},\
                 \"usage\":{{\"premiumRequests\":1.5}}}}\n"
            )
        };
        let ok = event("assistant.message", r#"{"content":"Looking at \"total_cost_usd\""}"#)
            + &event("assistant.message", r#"{"content":"Done.\nFORGETRAIN: NO_CHANGE solved by abc1234"}"#)
            + &event("assistant.message", r#"{"content":"subagent","parentToolCallId":"c"}"#)
            + &event("assistant.message", r#"{"content":""}"#)
            + &event("session.usage_checkpoint", r#"{"totalNanoAiu":2500000000,"totalPremiumRequests":1.5}"#)
            + &end(0);
        let r = parse_result(&ok).unwrap();
        assert!(!r.is_error);
        assert!((r.cost_usd.unwrap() - 0.025).abs() < 1e-9, "2.5 AI credits: {r:?}");
        assert_eq!(no_change_reason(r.text.as_deref().unwrap()).as_deref(), Some("solved by abc1234"));
        assert_eq!(copilot_usage_note(&ok).unwrap(), "Copilot used 1.5 premium request(s), 2.5 AI credit(s)");

        for (kind, status) in [("query", 402), ("rate_limit", 429), ("quota", 0)] {
            let data =
                format!("{{\"errorType\":\"{kind}\",\"message\":\"You have no quota\",\"statusCode\":{status}}}");
            let r = parse_result(&(event("session.error", &data) + &end(1))).unwrap();
            let said = r.text.unwrap();
            assert!(r.is_error && r.cost_usd.is_none() && is_usage_limit(&said), "{said}");
        }
        // An error the session recovered from.
        let recovered = event("session.error", r#"{"errorType":"query","message":"x"}"#) + &end(0);
        assert!(!parse_result(&recovered).unwrap().is_error);
        // No login: plain text, then the result line.
        let r = parse_result(&format!("Error: No authentication information found.\n\n{}", end(1))).unwrap();
        let said = r.text.unwrap();
        assert!(r.is_error && said.starts_with("Error: No authentication") && !is_usage_limit(&said), "{said}");

        let report = r#"{"totalPremiumRequestCost":1,"modelMetrics":{"a":{"usage":{"inputTokens":900,"outputTokens":40,"cacheReadTokens":800}},"b":{"usage":{"inputTokens":5,"outputTokens":5}}}}"#;
        assert_eq!(parse_tokens(report), Some(150));
        assert_eq!(
            parse_tokens(
                &serde_json::to_string_pretty(&serde_json::from_str::<serde_json::Value>(report).unwrap()).unwrap()
            ),
            Some(150)
        );
    }

    #[test]
    fn antigravity_arguments_and_output() {
        let a = |perm: &str| default_args("antigravity", perm).join(" ");
        assert_eq!(a("edit"), "-p {prompt} --output-format json --mode accept-edits");
        for perm in ["auto", "full"] {
            assert_eq!(a(perm), "-p {prompt} --output-format json --dangerously-skip-permissions");
        }
        let cfg = AgentConfig {
            provider: "antigravity".into(),
            extra_args: vec!["--model".into(), "old".into()],
            ..Default::default()
        };
        assert_eq!(default_executable(&cfg), "agy");
        let limits = RunLimits { model: Some("gemini-3.8-flash-low".into()), budget_usd: Some(1.0) };
        let args = effective_args(&cfg, &limits).join(" ");
        assert!(args.ends_with("--model gemini-3.8-flash-low") && !args.contains("old"), "{args}");

        // Output of agy 1.2, after the lines ForgeTrain and the CLI's stderr put in the log.
        let ok = "--- agent: agy [\"-p\", \"x\"]\nwarning\n{\"conversation_id\":\"c\",\"status\":\"SUCCESS\",\
                  \"response\":\"total_cost_usd checked\\nFORGETRAIN: NO_CHANGE done in abc\\n\",\"num_turns\":1,\
                  \"usage\":{\"input_tokens\":9943,\"output_tokens\":139,\"thinking_tokens\":138,\
                  \"cache_read_tokens\":50,\"total_tokens\":10082}}\n";
        let r = parse_result(ok).unwrap();
        assert!(!r.is_error && r.cost_usd.is_none(), "{r:?}");
        assert_eq!(no_change_reason(r.text.as_deref().unwrap()).as_deref(), Some("done in abc"));
        assert_eq!(parse_tokens(ok), Some(10082));

        let denied = r#"{"conversation_id":"c","status":"SUCCESS","response":"","denied_actions":[{"action":"command","display_name":"Bash"}]}"#;
        let r = parse_result(denied).unwrap();
        assert!(r.is_error && r.text.as_deref().unwrap().contains("command"), "{r:?}");

        let limit = r#"{"conversation_id":"c","status":"ERROR","response":"","error":"RESOURCE_EXHAUSTED (code 429): Individual quota reached."}"#;
        let r = parse_result(limit).unwrap();
        assert!(r.is_error && is_usage_limit(r.text.as_deref().unwrap()), "{r:?}");
    }

    #[test]
    fn read_only_arguments() {
        use super::{default_args, read_only};
        use crate::config::AgentConfig;
        let cfg = |provider: &str, permissions: &str, extra: &[&str]| AgentConfig {
            provider: provider.into(),
            permissions: permissions.into(),
            extra_args: extra.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        let claude = read_only(&cfg("claude", "full", &["--dangerously-skip-permissions", "--permission-mode=auto"]));
        assert_eq!(claude.args, ["-p", "--output-format", "json", "--permission-mode", "plan"]);
        assert!(claude.extra_args.is_empty());
        for permissions in ["edit", "full"] {
            let codex = read_only(&cfg("codex", permissions, &["-s", "workspace-write"]));
            assert_eq!(codex.args, ["exec", "--sandbox", "read-only", "-"]);
        }
        assert_eq!(read_only(&cfg("gemini", "edit", &[])).args, Vec::<String>::new());
        assert!(!default_args("gemini", "edit").is_empty());
    }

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
            repair: None,
            repairs: 0,
            recovery: Default::default(),
            files: vec![],
            touched_files: vec![],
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
            account: None,
            priority: None,
            parent_id: None,
            depends_on: vec![],
            execution: None,
            execution_reason: None,
            ran_on: None,
            ran_reason: None,
            derived_status: None,
            progress: None,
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
                retriage: false,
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
                retriage: true,
            },
        );
        assert!(!same.contains("Do not run it yourself") && !same.contains("Project instructions"));
        assert!(same.contains("still open on the current base") && !p.contains("still open on the current base"));
        // An agent CLI echoing the prompt must not look like a no-change answer.
        assert_eq!(no_change_reason(&same), None);
    }
}
