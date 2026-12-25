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
        // The stream ends with the result text and the cost of the run (total_cost_usd); the usage of
        // each message before that gives the cost of a run that is killed. -p needs --verbose for it.
        ("claude", p) => {
            let mode = match p {
                "auto" => "auto",
                "full" => "bypassPermissions",
                _ => "acceptEdits",
            };
            vec!["-p", "--permission-mode", mode, "--output-format", "stream-json", "--verbose"]
        }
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
    /// Session of an earlier run to continue (see [`resumable`]).
    pub resume: Option<String>,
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
    if let Some(id) = &limits.resume {
        add_resume(&cfg.provider, &mut out, id);
    }
    out
}

/// What lets the agent run `checks` where the preset lets it edit files only. ForgeTrain runs the same
/// commands on its work right after, so this gives it no new power, and spares it working blind.
pub fn check_args(cfg: &AgentConfig, checks: &[String]) -> Vec<String> {
    if cfg.provider != "claude" || cfg.permissions != "edit" || !cfg.args.is_empty() {
        return vec![];
    }
    // Characters that mean something in a permission rule could allow more than the command.
    let exact =
        |c: &&String| !c.trim().is_empty() && !c.contains(['*', '(', ')', ',', '\\', '\n']) && !c.contains(":*");
    let mut args = vec![];
    for check in checks.iter().filter(exact) {
        args.extend(["--allowedTools".to_string(), format!("Bash({})", check.trim())]);
    }
    args
}

/// What makes Claude take messages while it works, and repeat each in its output once it read it.
const LIVE_ARGS: [&str; 3] = ["--input-format", "stream-json", "--replay-user-messages"];

/// Whether a run of `cfg` as `program` can get messages on its stdin while it works. Only Claude itself
/// with the arguments of a preset: a script around it, or a mode the user chose, may wait for the end of
/// its input.
fn listens(cfg: &AgentConfig, program: &Path) -> bool {
    let own =
        |a: &String| a.starts_with("--input-format") || a.starts_with("--output-format") || a.contains(PROMPT_ARG);
    cfg.provider == "claude"
        && cfg.args.is_empty()
        && !cfg.extra_args.iter().any(own)
        && program.file_stem().is_some_and(|n| n.eq_ignore_ascii_case("claude"))
}

/// What becomes of a message to an agent of `cfg` that is working, for the user.
pub fn message_note(cfg: &AgentConfig) -> &'static str {
    if listens(cfg, Path::new(&default_executable(cfg))) {
        "The agent reads it while it works, after what it is doing now."
    } else if matches!(cfg.provider.as_str(), "claude" | "codex" | "opencode") && cfg.fix_rounds > 0 {
        "The agent is stopped and goes on with it from where it was."
    } else {
        "This agent cannot be interrupted: it gets it as soon as its current run ends, before the task is done."
    }
}

/// What an agent (or a check) is doing, from the end of its log.
pub fn doing(log: &str) -> Option<String> {
    let clip = |s: &str| {
        let s = s.trim().lines().next().unwrap_or_default().trim();
        (!s.is_empty()).then(|| s.chars().take(200).collect::<String>())
    };
    for line in log.lines().rev().map(str::trim) {
        if let Some(ours) = line.strip_prefix("--- ") {
            // A check is under way, or nothing came from the agent yet.
            return ours.contains("check: ").then(|| clip(ours)).flatten();
        }
        if !line.starts_with('{') {
            match clip(line) {
                Some(text) => return Some(text),
                None => continue,
            }
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        // Codex says it in `item`, Claude in the parts of a message.
        let item = &v["item"];
        let said = item["command"].as_str().or(item["text"].as_str()).and_then(clip);
        let parts = v["message"]["content"].as_array().filter(|_| v["type"] == "assistant");
        let part = |c: &serde_json::Value| match c["type"].as_str()? {
            "text" => clip(c["text"].as_str()?),
            "tool_use" => {
                let what = ["command", "file_path", "pattern", "description", "url"];
                let what = what.iter().find_map(|k| c["input"][*k].as_str()).unwrap_or_default();
                clip(&format!("{} {what}", c["name"].as_str()?))
            }
            _ => None,
        };
        if let Some(text) = said.or_else(|| parts?.iter().rev().find_map(part)) {
            return Some(text);
        }
    }
    None
}

/// Let the run `s` of `cfg` with `prompt` get messages on its stdin while it works, if it can.
pub fn take_messages(s: &mut Spec, cfg: &AgentConfig, prompt: &str) {
    if listens(cfg, Path::new(&s.program)) {
        s.args.extend(LIVE_ARGS.map(Into::into));
        s.stdin = Some(live_message(None, prompt));
        s.live = true;
    }
}

/// A message to a Claude run as its input takes it: one line.
pub fn live_message(id: Option<&str>, text: &str) -> String {
    let mut m = serde_json::json!({ "type": "user", "message": { "role": "user", "content": text } });
    if let Some(id) = id {
        m["uuid"] = id.into();
    }
    format!("{m}\n")
}

/// What a line of Claude's output says about its input.
#[derive(Debug, PartialEq)]
pub enum Heard {
    /// It read the message with this id.
    Read(String),
    /// It is done with all it read so far; `failed`: it takes no more.
    Done { failed: bool },
}

pub fn heard(line: &str) -> Option<Heard> {
    let line = line.trim();
    // Most lines are not worth parsing.
    if !line.starts_with('{') || !(line.contains("\"isReplay\"") || line.contains("\"result\"")) {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    match v["type"].as_str()? {
        "user" if v["isReplay"] == true => Some(Heard::Read(v["uuid"].as_str()?.to_string())),
        "result" => Some(Heard::Done { failed: v["is_error"] == true }),
        _ => None,
    }
}

/// Whether a run can be stopped now and its session go on: the session has the prompt by then, and
/// `output` names it.
pub fn under_way(provider: &str, output: &str, ran_for: Duration) -> bool {
    let started = match provider {
        "claude" => output.contains("\"type\":\"assistant\""),
        _ => ran_for >= Duration::from_secs(10),
    };
    resumable(provider) && started && session_id(provider, output).is_some()
}

/// Providers whose CLI continues a given session headless: `claude --resume <id>`,
/// `codex exec resume <id>`, `grok --resume <id>`, `agy --conversation <id>` and
/// `opencode run --session <id>`.
pub fn resumable(provider: &str) -> bool {
    matches!(provider, "claude" | "codex" | "grok" | "antigravity" | "opencode")
}

fn add_resume(provider: &str, args: &mut Vec<String>, id: &str) {
    let flag = match provider {
        "claude" | "grok" => "--resume",
        "antigravity" => "--conversation",
        "opencode" => "--session",
        // A subcommand of `exec`, followed by `-` to read the prompt from stdin.
        "codex" => {
            let at = args.iter().position(|a| a == "-").unwrap_or(args.len());
            args.splice(at..at, ["resume".to_string(), id.to_string()]);
            return;
        }
        _ => return,
    };
    args.extend([flag.to_string(), id.to_string()]);
}

/// The id of the session a run of `provider` used, as its output reports it.
pub fn session_id(provider: &str, output: &str) -> Option<String> {
    use serde_json::Value;
    // Ids end up on a command line: nothing that could be taken for an option.
    let valid = |id: &str| {
        !id.starts_with('-')
            && (1..=128).contains(&id.len())
            && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    };
    // The value of the last `"key": "value"` of the output.
    let last = |key: &str| {
        let key = format!("\"{key}\"");
        output.rmatch_indices(&key).find_map(|(at, _)| {
            let rest = output[at + key.len()..].trim_start().strip_prefix(':')?;
            let id = rest.trim_start().strip_prefix('"')?.split('"').next()?;
            valid(id).then(|| id.to_string())
        })
    };
    match provider {
        // Only the stream's own events: tool results may carry such a field too.
        "claude" => output.lines().rev().map(str::trim).filter(|l| l.starts_with('{')).find_map(|l| {
            let v: Value = serde_json::from_str(l).ok()?;
            v["session_id"].as_str().filter(|id| valid(id)).map(str::to_string)
        }),
        // Printed in the header, before anything the agent says.
        "codex" => output
            .lines()
            .find_map(|l| l.trim().strip_prefix("session id:").map(str::trim).filter(|id| valid(id)))
            .map(str::to_string),
        "grok" => last("sessionId"),
        "antigravity" => last("conversation_id"),
        "opencode" => last("sessionID"),
        _ => None,
    }
}

/// Kinds of agent runs, which `[[agent.route]]` rules can choose a model for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptType {
    /// The first full attempt at a task.
    First,
    /// A resumed session: fixing failing checks, or going on after a timeout or budget stop.
    WarmFix,
    /// A conflict repair, an integration repair or a targeted fix.
    Repair,
    /// Re-applying finished work on the current code.
    Port,
    /// Another full attempt.
    Redo,
}

impl AttemptType {
    pub const ALL: [AttemptType; 5] = [Self::First, Self::WarmFix, Self::Repair, Self::Port, Self::Redo];

    pub fn name(self) -> &'static str {
        match self {
            Self::First => "first",
            Self::WarmFix => "warm_fix",
            Self::Repair => "repair",
            Self::Port => "port",
            Self::Redo => "redo",
        }
    }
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

/// `cfg` for an agent that has to run the program: where agents may only edit files, it may also run the
/// commands its CLI considers safe.
pub fn may_run(cfg: AgentConfig) -> AgentConfig {
    let permissions = if cfg.permissions == "edit" { "auto".to_string() } else { cfg.permissions };
    AgentConfig { permissions, ..cfg }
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

/// A mid-tier model of the provider, for work too hard for the cheap one, if one is known.
pub fn mid_model(provider: &str) -> Option<&'static str> {
    (provider == "claude").then_some("sonnet")
}

/// What an agent of `provider` has to read of the repository's guidance. Only what its CLI does not
/// load by itself is asked for: long files read by hand are paid for again on every turn.
pub fn guidance_rule(provider: &str) -> &'static str {
    match provider {
        "claude" => {
            "Follow the repository guidance: CLAUDE.md is loaded already; read AGENTS.md if there is one. \
             Consult README or CONTRIBUTING only if needed."
        }
        "codex" | "opencode" | "copilot" => {
            "Follow the repository guidance: AGENTS.md is loaded already; if there is none, read CLAUDE.md. \
             Consult README or CONTRIBUTING only if needed."
        }
        _ => {
            "Read AGENTS.md and CLAUDE.md first, if there are any. Consult README or CONTRIBUTING only if \
             needed."
        }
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
pub fn no_change_reason(output: &str) -> Option<String> {
    let (_, reason) = marked(output, NO_CHANGE_MARKER, "<reason>")?;
    Some(if reason.is_empty() { "the agent found nothing to change".to_string() } else { reason })
}

/// Start of what an agent asks the user when only they can decide something.
pub const QUESTION_MARKER: &str = "FORGETRAIN: QUESTION";
/// Longest question kept, in characters.
const QUESTION_MAX: usize = 4000;

/// What the agent asks the user, if `output` ends with a question (the last marker wins). With
/// `message`, `output` is the agent's final message, so the question goes on to its end, options
/// included; otherwise it is a log, where only the marker's line is known to belong to it.
pub fn question(output: &str, message: bool) -> Option<String> {
    let (after, mut text) = marked(output, QUESTION_MARKER, "<question>")?;
    if message {
        text = format!("{text}\n{}", output.lines().skip(after).collect::<Vec<_>>().join("\n"));
    }
    let text = text.trim();
    (!text.is_empty()).then(|| text.chars().take(QUESTION_MAX).collect())
}

/// The last line of `output` starting with `marker`: the number of the line after it and what follows
/// the marker. Markdown decoration around the marker (`code`, **bold**, list bullets) is tolerated;
/// `placeholder` is what the prompt shows there, echoed by some agent CLIs.
fn marked(output: &str, marker: &str, placeholder: &str) -> Option<(usize, String)> {
    let lines: Vec<&str> = output.lines().collect();
    lines.iter().enumerate().rev().find_map(|(i, line)| {
        let l = line.trim().trim_start_matches(['-', '>', ' ']);
        // Markdown wrapped around the marker itself: `FORGETRAIN: NO_CHANGE` or **...**
        let deco = &l[..l.len() - l.trim_start_matches(['*', '`']).len()];
        let l = &l[deco.len()..];
        let head = l.get(..marker.len()).filter(|h| h.eq_ignore_ascii_case(marker))?;
        let mut rest = &l[head.len()..];
        let closed = !deco.is_empty() && rest.starts_with(deco);
        if closed {
            rest = &rest[deco.len()..];
        }
        let mut text = rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '-')).trim_end();
        if !closed && !deco.is_empty() {
            text = text.strip_suffix(deco).unwrap_or(text).trim_end();
        }
        (!text.starts_with(placeholder)).then(|| (i + 1, text.to_string()))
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
    whole
        .or_else(|| {
            output
                .lines()
                .rev()
                .map(str::trim)
                .filter(|l| l.starts_with('{'))
                .find_map(|l| serde_json::from_str::<Value>(l).ok().and_then(|v| usage(&v)))
        })
        .or_else(|| {
            // A Claude stream that was cut short: add up its messages.
            let n: u64 = claude_messages(output)
                .iter()
                .map(|(m, chars)| {
                    num(&m["usage"], &["input_tokens", "cache_creation_input_tokens"])
                        + streamed_output_tokens(m, *chars)
                })
                .sum();
            (n > 0).then_some(n)
        })
}

/// Whether an error message of `provider`'s CLI says the account ran out of usage (rate or
/// subscription limit). Only the specific wording of the providers counts: words such as "quota" or
/// "429" alone also appear in the errors of the code being worked on.
pub fn is_usage_limit(provider: &str, message: &str) -> bool {
    let t = message.to_ascii_lowercase().replace('\u{2019}', "'");
    if t.contains("usage limit reached") || (t.contains("you've hit your") && t.contains("limit")) {
        return true;
    }
    let phrases: &[&str] = match provider {
        "claude" => &[
            "api error: 429",
            "rate_limit_error",
            "5-hour limit reached",
            "weekly limit reached",
            "session limit reached",
        ],
        "codex" => &[
            "usage_limit_reached",
            "usage_limit_exceeded",
            "rate_limit_exceeded",
            "insufficient_quota",
            "exceeded your current quota",
            "429 too many requests",
        ],
        "gemini" | "antigravity" => &[
            "resource_exhausted",
            "quota exceeded for",
            "exhausted your daily quota",
            "exhausted your capacity",
            "quota reached",
            "reached the quota limit",
            "429 too many requests",
        ],
        "grok" => &[
            "429 too many requests",
            "rate_limit_exceeded",
            "rate limit exceeded",
            "resource_exhausted",
            "run out of credits",
        ],
        "opencode" => &["429 too many requests", "rate_limit_exceeded", "rate_limit_error", "insufficient_quota"],
        "copilot" => &["exceeded your premium request allowance", "you have no quota", "402 quota exceeded"],
        _ => &[],
    };
    phrases.iter().any(|p| t.contains(p))
}

/// The usage-limit error of a failed run, taken only from what the agent CLI itself reports: its
/// rate-limit and error events, its error result and, if the process `exited` by itself, the error
/// it ended its output with. The rest of the output (such as that of tests) is never searched.
pub fn usage_limit_error(provider: &str, output: &str, result: Option<&AgentResult>, exited: bool) -> Option<String> {
    use serde_json::Value;
    let events = output
        .lines()
        .rev()
        .map(str::trim)
        .filter(|l| l.starts_with('{'))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok());
    for e in events {
        match provider {
            "claude" if e["type"] == "rate_limit_event" && e["rate_limit_info"]["status"] == "rejected" => {
                return Some("Claude usage limit reached (rate limit rejected)".into());
            }
            "codex" => {
                // `exec --json` events, also in the older {"msg":{..}} and session {"payload":{..}} shapes.
                let m = [&e["msg"], &e["payload"]].into_iter().find(|m| m.is_object()).unwrap_or(&e);
                if let Some(kind) = m["rate_limits"]["rate_limit_reached_type"].as_str() {
                    return Some(format!("Codex usage limit reached ({kind})"));
                }
                let message = match m["type"].as_str() {
                    Some("error" | "stream_error") => m["message"].as_str(),
                    Some("turn.failed") => m["error"]["message"].as_str(),
                    _ => None,
                };
                if let Some(message) = message.filter(|s| is_usage_limit(provider, s)) {
                    return Some(message.to_string());
                }
            }
            "opencode" if e["type"] == "error" => {
                let error = &e["error"];
                if [&error["data"]["statusCode"], &error["statusCode"]].iter().any(|c| c.as_i64() == Some(429)) {
                    let message = error["data"]["message"].as_str().unwrap_or("status 429");
                    return Some(format!("OpenCode usage limit reached: {message}"));
                }
            }
            _ => {}
        }
    }
    if let Some(r) = result.filter(|r| r.is_error) {
        return [&r.text, &r.subtype].into_iter().flatten().find(|s| is_usage_limit(provider, s)).cloned();
    }
    if !exited {
        return None;
    }
    // Gemini-style `{"error":{"code":429,"message":..}}` ending the output, possibly on several lines.
    let starts = std::iter::once(0).chain(output.match_indices('\n').map(|(i, _)| i + 1));
    let last = starts
        .filter(|&i| output[i..].starts_with('{'))
        .find_map(|i| serde_json::from_str::<Value>(output[i..].trim()).ok());
    if let Some(error) = last.as_ref().map(|v| &v["error"]).filter(|e| e.is_object()) {
        let message = error["message"].as_str().unwrap_or_default();
        if error["code"].as_i64() == Some(429) || is_usage_limit(provider, message) {
            return Some(format!("usage limit reached: {message}"));
        }
    }
    // Plain text: a fatal error is among the last lines and says that it is one.
    const ERRORS: &[&str] = &["error", "stream error", "[api error", "api error", "claude ai usage", "claude usage"];
    output
        .lines()
        .rev()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("---") && !l.starts_with("==="))
        .take(5)
        .find(|l| {
            // Some versions put a timestamp first: "[2026-01-01T00:00:00] ERROR: ..".
            let said = l.strip_prefix("[2").and_then(|r| r.split_once("] ")).map_or(*l, |(_, r)| r);
            let low = said.to_ascii_lowercase().replace('\u{2019}', "'");
            (ERRORS.iter().any(|p| low.starts_with(p)) || low.starts_with("you've hit your"))
                && is_usage_limit(provider, said)
        })
        .map(|l| l.chars().take(300).collect())
}

pub fn parse_result(output: &str) -> Option<AgentResult> {
    // Antigravity and Copilot first: their answers may quote the field the Claude-style lines are
    // recognized by.
    parse_antigravity(output)
        .or_else(|| parse_copilot(output))
        .or_else(|| parse_claude_style(output))
        .or_else(|| parse_unfinished_stream(output))
        .or_else(|| parse_events(output))
}

/// Subtype of the result made up for a Claude stream that ended without one.
pub const INCOMPLETE: &str = "incomplete";

/// The `message` of each assistant event of Claude Code `--output-format stream-json`, once per
/// message id (one message spans several events), with the characters of content it carried.
fn claude_messages(output: &str) -> Vec<(serde_json::Value, usize)> {
    let mut messages: Vec<(serde_json::Value, usize)> = vec![];
    let events = output
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with('{') && l.contains("\"assistant\""))
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|v| v["type"] == "assistant" && v["message"]["usage"].is_object());
    for mut e in events {
        let message = e["message"].take();
        let chars = message["content"].as_array().map_or(0, |c| c.iter().map(|b| b.to_string().len()).sum());
        match messages.iter_mut().find(|(m, _)| m["id"].is_string() && m["id"] == message["id"]) {
            Some((m, n)) => (*m, *n) = (message, *n + chars),
            None => messages.push((message, chars)),
        }
    }
    messages
}

/// Output tokens of a streamed message: its usage is taken as it starts, so the content it carried
/// (about 4 characters per token) usually says more.
fn streamed_output_tokens(message: &serde_json::Value, chars: usize) -> u64 {
    message["usage"]["output_tokens"].as_u64().unwrap_or(0).max(chars as u64 / 4)
}

/// USD per million input and output tokens of a Claude model (an estimate by family).
pub fn claude_price(model: &str) -> (f64, f64) {
    if model.contains("haiku") {
        (1.0, 5.0)
    } else if model.contains("opus") {
        (5.0, 25.0)
    } else if model.contains("fable") {
        (10.0, 50.0)
    } else {
        (3.0, 15.0)
    }
}

/// A Claude run that was killed (timeout, cancel, shutdown) prints no result: its cost is estimated
/// from the usage of the messages it streamed, so that budgets still count it.
fn parse_unfinished_stream(output: &str) -> Option<AgentResult> {
    let messages = claude_messages(output);
    if messages.is_empty() {
        return None;
    }
    let cost: f64 = messages
        .iter()
        .map(|(m, chars)| {
            let (input, out) = claude_price(m["model"].as_str().unwrap_or_default());
            let n = |k: &str| m["usage"][k].as_u64().unwrap_or(0) as f64;
            // Cache writes cost 1.25 times the input price, cache reads a tenth of it.
            let read = n("input_tokens") + 1.25 * n("cache_creation_input_tokens") + 0.1 * n("cache_read_input_tokens");
            (read * input + streamed_output_tokens(m, *chars) as f64 * out) / 1e6
        })
        .sum();
    Some(AgentResult { cost_usd: Some(cost), text: None, is_error: false, subtype: Some(INCOMPLETE.into()) })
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
        v.get("total_cost_usd")?;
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
    s.tidy = true;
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
    pub provider: &'a str,
    pub target: &'a str,
    pub task_checks: &'a [String],
    pub train_checks: &'a [String],
    pub auto_commit: bool,
    /// The agent may ask the user (`agent.questions`).
    pub questions: bool,
    /// Project-specific instructions (`agent.instructions` + `agent.prompt_file`).
    pub extra: &'a str,
    /// The worktree was created from scratch (no previous attempt's work in it).
    pub fresh: bool,
    /// A subtask with `agent.retriage`: verify the point is still open before working on it.
    pub retriage: bool,
    /// Finished work of this task to re-apply instead of doing it again, see [`crate::review::port_notes`].
    pub port: Option<&'a str>,
    /// The plan made by earlier steps of the task's process (may be empty).
    pub plan: &'a str,
}

fn bullet_list(cmds: &[String]) -> String {
    cmds.iter().map(|c| format!("  {c}")).collect::<Vec<_>>().join("\n")
}

pub fn prompt(task: &Task, ctx: &PromptContext) -> String {
    let mut p = format!(
        "You are an autonomous coding agent working inside an isolated git worktree managed by ForgeTrain.\n\n\
         Task {id}: {title}\n\n{desc}\n\n\
         Rules:\n\
         - {guidance}\n\
         - Implement only this task. Avoid unrelated edits and refactors.\n\
         - Never weaken, skip or delete tests or validation to make them pass.\n\
         - Do not push, merge, rebase onto other branches or change git configuration.\n\
         - If you are blocked, stop and explain why instead of producing a partial solution.\n\
         - If the task is already done or needs no change, change nothing and end your final message with \
         one line `{marker} <reason>`, where the reason says why (e.g. the commit that already solved it).\n",
        marker = NO_CHANGE_MARKER,
        guidance = guidance_rule(ctx.provider),
        id = task.id,
        title = task.title,
        desc = if task.description.trim().is_empty() { "(no further description)" } else { task.description.trim() },
    );
    if ctx.questions {
        p.push_str(&format!(
            "- Decide by yourself what the task, the code or its conventions settle, and whatever is easy to change \
             later. Only if something essential is the user's to decide and a wrong guess would waste the work, stop \
             and end your final message with `{QUESTION_MARKER} <question>`: all you need to know at once, \
             understandable without reading the code, with the options you see and the one you recommend. Your work \
             so far is kept, and you go on when they answer.\n"
        ));
    }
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
            "- When you finish, ForgeTrain runs these checks on your work; make sure they pass. {QUIET_CHECKS}\n{}\n",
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
    if !ctx.plan.is_empty() {
        p.push_str(&format!(
            "\nThe plan for this task, made beforehand. Follow it unless the code proves it wrong, and then say so in \
             your final message:\n{}\n",
            ctx.plan
        ));
    }
    p.push_str(&answers(task));
    if let Some(err) = task.previous_failure().filter(|_| task.attempts > 1) {
        let state = match (ctx.fresh, ctx.port) {
            (true, Some(_)) => "Its work is kept: port it to the current code as described below.",
            (true, None) => {
                "The previous attempt was discarded: start again from the current code, which may now include \
                 changes from other tasks. Keep your change compatible with them."
            }
            (false, _) => "The worktree contains the previous attempt's work.",
        };
        p.push_str(&format!(
            "\nThis is attempt {}. The previous attempt ended with:\n{}{}\n{state}\n",
            task.attempts,
            err,
            check_output(task)
        ));
    }
    if let Some(port) = ctx.port {
        p.push_str(&format!("\n{port}\n"));
    }
    p.push_str(&format!("\nTarget branch: {}\n", ctx.target));
    p
}

/// How agents are asked to run the checks: ForgeTrain runs them again, so their output is not needed.
const QUIET_CHECKS: &str = "Run them once, at the end, keeping the output short (e.g. `<check> 2>&1 | tail -40`):";

/// The last lines of the check the previous run failed on, if it failed on one.
fn check_output(task: &Task) -> String {
    match task.recovery.output.as_str() {
        "" => String::new(),
        out => format!("\nLast lines of the failing check's output:\n{out}"),
    }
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
    p.push_str("- Do not run checks or tests: ForgeTrain runs them right after you finish.\n");
    if ctx.auto_commit {
        p.push_str("- Commit the merge when done; ForgeTrain commits it if you cannot.\n");
    } else {
        p.push_str("- Commit the merge when done (`git commit --no-edit`).\n");
    }
    if let Some(err) = task.previous_failure().filter(|_| task.recovery.second_repair) {
        p.push_str(&format!("\nAn earlier repair of this conflict failed:\n{err}{}\n", check_output(task)));
    }
    if !ctx.extra.trim().is_empty() {
        p.push_str(&format!("\nProject instructions:\n{}\n", ctx.extra.trim()));
    }
    p
}

/// The prompt of a warm retry: the session already knows the task, so only the failure is told.
pub fn resume_prompt(failure: &str, checks: &[String], auto_commit: bool) -> String {
    let mut p = format!(
        "ForgeTrain ran the checks on your work and they failed:\n{failure}\n\n\
         Fix this in the same worktree. The rules given before still apply: never weaken, skip or delete tests or \
         validation to make them pass.\n"
    );
    finish_resume(&mut p, checks, auto_commit);
    p
}

/// The prompt that continues a session stopped by `why` (a timeout or the budget).
pub fn continue_prompt(why: &str, checks: &[String], auto_commit: bool) -> String {
    let mut p = format!(
        "Your previous run was stopped before you finished: {why}.\n\n\
         Continue the task from where you left off; what you changed is still in the worktree (it may have been \
         committed). Do not start over. The rules given before still apply.\n"
    );
    finish_resume(&mut p, checks, auto_commit);
    p
}

/// The prompt that continues a session that ended with a question, now answered.
pub fn answer_prompt(answer: &str, checks: &[String], auto_commit: bool) -> String {
    let mut p = format!(
        "The user answered your question:\n{answer}\n\n\
         Go on with the task from where you left off; what you changed is still in the worktree (it may have been \
         committed). Do not start over. The rules given before still apply.\n"
    );
    finish_resume(&mut p, checks, auto_commit);
    p
}

/// What an agent is told when the user writes to it while it works, or right after.
pub fn message_prompt(messages: &[&str]) -> String {
    let (what, them) = match messages {
        [_] => ("this message", "it"),
        _ => ("these messages, oldest first,", "them"),
    };
    format!(
        "The user sent you {what} about the task you are working on:\n\n{}\n\n\
         Follow {them}: it is part of the task and wins over what you were told before. Go on from where you are; what \
         you changed is still in the worktree (it may have been committed). The other rules still apply. End with a \
         final message about the whole task, as you were asked to.\n",
        messages.join("\n\n")
    )
}

/// The messages the user sent while agents worked on `task`, for those that were not told them then.
pub fn messages(task: &Task) -> String {
    if task.recovery.messages.is_empty() {
        return String::new();
    }
    let mut p =
        "\nWhile the work was under way, the user added this, which is part of the task and wins over the text \
                 above (the last one first, if they disagree):\n"
            .to_string();
    for m in &task.recovery.messages {
        p.push_str(&format!("- {}\n", m.text));
    }
    p
}

/// What agents asked the user about `task` and the answers, and what the user told them, which are part of what is asked for.
/// Empty if there is nothing.
pub fn answers(task: &Task) -> String {
    let (mut answered, mut asked_for) = (Vec::new(), Vec::new());
    for q in task.recovery.questions.iter().filter(|q| !q.answer.is_empty()) {
        if q.step.is_empty() {
            answered.push(format!("Question: {}\nAnswer: {}\n", q.question, q.answer));
        } else if q.answer != crate::store::APPROVED {
            asked_for.push(format!("- {}\n", q.answer));
        }
    }
    let mut p = String::new();
    if !answered.is_empty() {
        p.push_str("\nThe user already answered these questions about the task; follow the answers:\n");
        p.push_str(&answered.join("\n"));
    }
    if !asked_for.is_empty() {
        p.push_str("\nThe user looked at an earlier plan or version of the work and asked for these changes, which are part of the task:\n");
        p.push_str(&asked_for.concat());
    }
    p.push_str(&messages(task));
    p
}

fn finish_resume(p: &mut String, checks: &[String], auto_commit: bool) {
    if !checks.is_empty() {
        p.push_str(&format!("Make sure these checks pass. {QUIET_CHECKS}\n{}\n", bullet_list(checks)));
    }
    if auto_commit {
        p.push_str("Leave your changes in the working tree or commit them; ForgeTrain commits what is left.\n");
    } else {
        p.push_str("Commit all your changes before finishing.\n");
    }
}

/// The short prompt of an integration repair: the worktree holds the task's work merged into the current
/// code, and a train check fails on the combination.
pub fn integration_prompt(task: &Task, fix: &FixStep, check: &str, files: &[String], ctx: &PromptContext) -> String {
    let mut p = format!(
        "You are repairing an integration failure in an isolated git worktree managed by ForgeTrain.\n\n\
         Task {id}: {title}\n\n\
         The work of this task passes alone, but fails combined with other work. The worktree holds it merged \
         (`git merge --no-ff`) into the current code, which includes that other work.\n\n\
         This check fails on the combination:\n  {check}\n\n\
         What failed:\n{failure}\n\n",
        id = task.id,
        title = task.title,
        failure = fix.failure,
    );
    if !fix.instruction.is_empty() {
        p.push_str(&format!("A reviewer says:\n{}\n\n", fix.instruction));
    }
    if !task.recovery.messages.is_empty() {
        p.push_str(&format!("{}\n", messages(task).trim_start()));
    }
    p.push_str(
        "Rules:\n\
         - Make the smallest change that makes both work together, keeping the intent of this task and of the \
         current code. Do not redo the task or make unrelated edits.\n\
         - Never weaken, skip or delete tests or validation to make them pass.\n\
         - Do not push, rebase, switch branches, abort a merge or change git configuration.\n\
         - If you cannot fix it, stop and explain why.\n",
    );
    if !files.is_empty() {
        p.push_str(&format!(
            "- The merge is unfinished: resolve the conflict markers (zdiff3: current code, common ancestor, task) \
             in these files, keeping the intent of both sides:\n{}\n",
            bullet_list(files)
        ));
    }
    let mut checks = ctx.task_checks.to_vec();
    if !checks.iter().any(|c| c == check) {
        checks.push(check.to_string());
    }
    p.push_str(&format!("- Make sure these checks pass. {QUIET_CHECKS}\n{}\n", bullet_list(&checks)));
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

/// The short prompt of a targeted fix: the worktree holds the task's work merged into the current code,
/// with conflict markers left in `files`.
pub fn fix_prompt(task: &Task, fix: &FixStep, files: &[String], ctx: &PromptContext) -> String {
    let (what, by, failed) = match fix.by_user {
        false => ("fixing a failed ForgeTrain task", "A reviewer found the work mostly right.", "What failed:"),
        true => (
            "correcting the work of a ForgeTrain task",
            "The user read what the work changes. Line numbers are those they saw: find each place by the code \
             quoted with it.",
            "How it failed before, which may still need fixing:",
        ),
    };
    let failure = match fix.failure.trim() {
        "" => String::new(),
        failure => format!("{failed}\n{failure}\n\n"),
    };
    let mut p = format!(
        "You are {what} in an isolated git worktree. The worktree holds the work of the \
         task merged into the current code.\n\n\
         Task {id}: {title}\n\n\
         {by} Do this:\n{instruction}\n\n\
         {failure}{messages}\
         Rules:\n\
         - Make only this targeted fix. Do not redo the task or make unrelated edits.\n\
         - Never weaken, skip or delete tests or validation to make them pass.\n\
         - Do not push, rebase, switch branches, abort a merge or change git configuration.\n\
         - If you cannot fix it, stop and explain why.\n",
        id = task.id,
        title = task.title,
        instruction = fix.instruction,
        messages = messages(task),
    );
    if !files.is_empty() {
        p.push_str(&format!(
            "- The merge is unfinished: resolve the conflict markers (zdiff3: current code, common ancestor, task) \
             in these files, keeping the intent of both sides:\n{}\n",
            bullet_list(files)
        ));
    }
    if !ctx.task_checks.is_empty() {
        p.push_str(&format!("- Make sure these checks pass. {QUIET_CHECKS}\n{}\n", bullet_list(ctx.task_checks)));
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
        assert!(is_usage_limit("claude", "Claude AI usage limit reached|1700000000"));
        assert!(!is_usage_limit("claude", "tests failed"));
    }

    #[test]
    fn messages_to_a_working_claude() {
        // One line, whatever the user wrote.
        let line = live_message(Some("u-1"), "a \"b\"\nc");
        assert_eq!(line.matches('\n').count(), 1);
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!((&v["uuid"], &v["message"]["content"]), (&"u-1".into(), &"a \"b\"\nc".into()));
        assert_eq!(heard(r#"{"type":"user","uuid":"u-1","isReplay":true}"#), Some(Heard::Read("u-1".into())));
        // Tool results are user messages too, and may quote anything.
        assert_eq!(heard(r#"{"type":"user","uuid":"u-1","message":{"content":"\"isReplay\":true"}}"#), None);
        assert_eq!(heard(r#"{"type":"result","is_error":false}"#), Some(Heard::Done { failed: false }));
        assert_eq!(heard(r#"{"type":"assistant","message":{"content":"\"result\""}}"#), None);
    }

    #[test]
    fn only_claude_itself_reads_messages_from_its_input() {
        let cfg = AgentConfig { provider: "claude".into(), ..Default::default() };
        let listens = |cfg: &AgentConfig, program: &str| super::listens(cfg, Path::new(program));
        assert!(listens(&cfg, "/usr/bin/claude") && listens(&cfg, "claude.cmd"));
        assert!(!listens(&cfg, "/home/me/wrapper.sh"));
        assert!(!listens(&AgentConfig { args: vec!["-p".into()], ..cfg.clone() }, "claude"));
        assert!(!listens(&AgentConfig { provider: "codex".into(), ..cfg }, "claude"));
    }

    #[test]
    fn what_an_agent_is_doing() {
        let claude = concat!(
            "--- prompt: 9 characters\n",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Reading\nmore"},{"type":"tool_use","name":"Bash","input":{"command":"make x"}}]}}"#,
            "\n",
            r#"{"type":"user","message":{"content":[{"type":"text","text":"not this"}]}}"#
        );
        assert_eq!(doing(claude).as_deref(), Some("Bash make x"));
        let codex = r#"{"type":"item.started","item":{"type":"command_execution","command":"cargo test"}}"#;
        assert_eq!(doing(codex).as_deref(), Some("cargo test"));
        assert_eq!(doing(&format!("{claude}\n--- task check: npm test\n")).as_deref(), Some("task check: npm test"));
        assert_eq!(doing("old\n--- prompt: 9 characters\n"), None);
    }

    #[test]
    fn gemini_and_grok_defaults() {
        let a = |p: &str, perm: &str| default_args(p, perm).join(" ");
        assert!(a("gemini", "edit").contains("--approval-mode auto_edit"));
        assert!(a("gemini", "auto").contains("--approval-mode yolo"));
        assert!(a("grok", "full").contains("-p {prompt}") && a("grok", "full").contains("--always-approve"));
        assert!(!a("grok", "edit").contains("--always-approve"));
        let cfg = AgentConfig { provider: "gemini".into(), ..Default::default() };
        let args = effective_args(
            &cfg,
            &RunLimits { model: Some("gemini-2.5-pro".into()), budget_usd: Some(1.0), resume: None },
        );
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
        let limits = RunLimits { model: Some("claude-sonnet-5.5".into()), budget_usd: Some(1.0), resume: None };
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
            assert!(r.is_error && r.cost_usd.is_none() && is_usage_limit("copilot", &said), "{said}");
        }
        // An error the session recovered from.
        let recovered = event("session.error", r#"{"errorType":"query","message":"x"}"#) + &end(0);
        assert!(!parse_result(&recovered).unwrap().is_error);
        // No login: plain text, then the result line.
        let r = parse_result(&format!("Error: No authentication information found.\n\n{}", end(1))).unwrap();
        let said = r.text.unwrap();
        assert!(r.is_error && said.starts_with("Error: No authentication"), "{said}");
        assert!(!is_usage_limit("copilot", &said), "{said}");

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
        let limits = RunLimits { model: Some("gemini-3.8-flash-low".into()), budget_usd: Some(1.0), resume: None };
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
        assert!(r.is_error && is_usage_limit("antigravity", r.text.as_deref().unwrap()), "{r:?}");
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
        assert_eq!(claude.args, ["-p", "--output-format", "stream-json", "--verbose", "--permission-mode", "plan"]);
        assert!(claude.extra_args.is_empty());
        for permissions in ["edit", "full"] {
            let codex = read_only(&cfg("codex", permissions, &["-s", "workspace-write"]));
            assert_eq!(codex.args, ["exec", "--sandbox", "read-only", "-"]);
        }
        assert_eq!(read_only(&cfg("gemini", "edit", &[])).args, Vec::<String>::new());
        assert!(!default_args("gemini", "edit").is_empty());
    }

    #[test]
    fn question_marker() {
        use super::question as q;
        let said = "I looked.\n\n**FORGETRAIN: QUESTION** CSV or JSON?\n- CSV\n- JSON (recommended)\n";
        assert_eq!(q(said, true).as_deref(), Some("CSV or JSON?\n- CSV\n- JSON (recommended)"));
        assert_eq!(q(said, false).as_deref(), Some("CSV or JSON?"));
        assert_eq!(q("FORGETRAIN: QUESTION\nWhich one?", true).as_deref(), Some("Which one?"));
        for none in [
            "Which one?",
            "end with `FORGETRAIN: QUESTION <question>`",
            "FORGETRAIN: QUESTION <question>`: all",
            "FORGETRAIN: QUESTION",
        ] {
            assert_eq!(q(none, true), None, "{none}");
        }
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
            process: None,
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
            complexity: None,
            complexity_reason: None,
            waiting: None,
            waiting_since: None,
            derived_status: None,
            progress: None,
        }
    }

    #[test]
    fn resume_arguments_and_session_ids() {
        let resumed = |provider: &str| {
            let cfg = AgentConfig { provider: provider.into(), ..Default::default() };
            let limits = RunLimits { resume: Some("abc-1".into()), ..Default::default() };
            effective_args(&cfg, &limits).join(" ")
        };
        assert!(resumed("claude").starts_with("-p ") && resumed("claude").ends_with("--resume abc-1"));
        assert!(resumed("codex").ends_with("resume abc-1 -"), "{}", resumed("codex"));
        assert!(resumed("grok").ends_with("--resume abc-1"));
        assert!(resumed("antigravity").ends_with("--conversation abc-1"));
        assert!(resumed("opencode").ends_with("--session abc-1"));
        for provider in ["gemini", "copilot", "custom"] {
            assert!(!resumable(provider) && !resumed(provider).contains("abc-1"), "{provider}");
        }

        let claude = "--- agent: claude\n{\"type\":\"system\",\"session_id\":\"s-1\"}\n\
             {\"type\":\"user\",\"tool_use_result\":{\"session_id\":\"other\"}}";
        assert_eq!(session_id("claude", claude).as_deref(), Some("s-1"));
        assert_eq!(session_id("claude", "{\"session_id\":\"--help\"}"), None, "never an option");
        let codex = "OpenAI Codex\nsession id: 0199-ab\nuser\nsession id: echoed";
        assert_eq!(session_id("codex", codex).as_deref(), Some("0199-ab"));
        let grok = "{\n  \"text\": \"a \\\"sessionId\\\": x\",\n  \"sessionId\": \"g1\"\n}";
        assert_eq!(session_id("grok", grok).as_deref(), Some("g1"));
        assert_eq!(session_id("antigravity", "{\"conversation_id\":\"c_1\"}").as_deref(), Some("c_1"));
        assert_eq!(session_id("opencode", "{\"sessionID\":\"ses_1\"}").as_deref(), Some("ses_1"));
        assert_eq!(session_id("custom", claude), None);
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
        let haiku = RunLimits { model: Some("haiku".into()), budget_usd: Some(0.5), resume: None };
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

    fn limit(provider: &str, output: &str, exited: bool) -> Option<String> {
        usage_limit_error(provider, output, parse_result(output).as_ref(), exited)
    }

    #[test]
    fn usage_limits_are_read_from_the_agents_own_errors() {
        for (provider, output) in [
            (
                "claude",
                r#"{"type":"result","total_cost_usd":0,"is_error":true,"result":"Claude AI usage limit reached|1700000000"}"#,
            ),
            (
                "claude",
                r#"{"type":"result","total_cost_usd":0,"is_error":true,"result":"You\u2019ve hit your limit · resets 3pm"}"#,
            ),
            (
                "claude",
                r#"{"type":"result","total_cost_usd":0,"is_error":true,"result":"API Error: 429 {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\"}}"}"#,
            ),
            ("claude", r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1700000000}}"#),
            ("claude", "Claude AI usage limit reached|1700000000"),
            ("codex", "working\nERROR: You've hit your usage limit. Upgrade to Pro or try again later."),
            ("codex", "[2026-01-01T00:00:00] stream error: exceeded retry limit, last status: 429 Too Many Requests"),
            ("codex", r#"{"type":"turn.failed","error":{"message":"You've hit your usage limit."}}"#),
            ("codex", r#"{"payload":{"type":"token_count","rate_limits":{"rate_limit_reached_type":"primary"}}}"#),
            (
                "gemini",
                "{\n  \"error\": {\n    \"type\": \"ApiError\",\n    \"message\": \"slow down\",\n    \"code\": 429\n  }\n}",
            ),
            ("gemini", "[API Error: got status: RESOURCE_EXHAUSTED. Quota exceeded for quota metric]"),
            (
                "opencode",
                r#"{"type":"error","sessionID":"s","error":{"data":{"message":"slow down","statusCode":429}}}"#,
            ),
        ] {
            assert!(limit(provider, output, true).is_some(), "{provider}: {output}");
        }
    }

    #[test]
    fn test_output_is_not_taken_for_a_usage_limit() {
        // What the code being worked on may print, with every word that used to count.
        let tests = "test api::returns_429 ... FAILED\n\
             assertion failed: expected 429 Too Many Requests, got 200\n\
             thread 'main' panicked at 'quota check: rate limit not applied, limit reached'\n\
             error: test failed, 429 quota rate limit";
        let failed = r#"{"type":"result","total_cost_usd":0.1,"is_error":true,"result":"the test returns_429 fails: the rate limit and quota are not applied"}"#;
        for provider in PROVIDERS {
            assert_eq!(limit(provider, tests, true), None, "{provider}");
            assert_eq!(limit(provider, &format!("{tests}\n{failed}"), true), None, "{provider}");
        }
        // The agent's successful answer may talk about limits.
        let ok = r#"{"type":"result","total_cost_usd":0.1,"is_error":false,"result":"Added the usage limit reached message"}"#;
        assert_eq!(limit("claude", ok, true), None);
        // An exact message that scrolled by earlier, and a run that was killed while printing it.
        let quoted = "ERROR: You've hit your usage limit.\na\nb\nc\nd\ne\ntest failed";
        assert_eq!(limit("codex", quoted, true), None);
        assert_eq!(limit("codex", "ERROR: You've hit your usage limit.", false), None);
        let warning = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning"}}"#;
        assert_eq!(limit("claude", warning, true), None);
    }

    #[test]
    fn cost_of_a_killed_claude_run_is_estimated_from_its_stream() {
        let message = |id: &str, text: &str| {
            format!(
                "{{\"type\":\"assistant\",\"message\":{{\"id\":\"{id}\",\"model\":\"claude-sonnet-x\",\
                 \"content\":[{{\"type\":\"text\",\"text\":\"{text}\"}}],\"usage\":{{\"input_tokens\":1000,\
                 \"output_tokens\":2000,\"cache_creation_input_tokens\":4000,\"cache_read_input_tokens\":10000}}}}}}\n"
            )
        };
        // The same message twice counts once; text mentioning the result's field is not a result.
        let stream = message("a", "reading total_cost_usd") + &message("a", "more") + &message("b", "x");
        let r = parse_result(&stream).unwrap();
        assert_eq!(r.subtype.as_deref(), Some(INCOMPLETE));
        assert!(!r.is_error && r.text.is_none());
        // Per message: (1000 + 5000 + 1000) input tokens at $3 and 2000 output tokens at $15.
        assert!((r.cost_usd.unwrap() - 2.0 * 0.051).abs() < 1e-9, "{r:?}");
        assert_eq!(parse_tokens(&stream), Some(14000));
        // A finished run reports its own cost.
        let done = stream + "{\"type\":\"result\",\"total_cost_usd\":0.5,\"result\":\"done\"}\n";
        assert_eq!(parse_result(&done).unwrap().cost_usd, Some(0.5));
    }

    #[test]
    fn agents_that_only_edit_may_run_the_checks() {
        let checks = ["cargo test", "npm run *", "sh -c (x)", "make a, b"].map(String::from);
        let cfg = AgentConfig { provider: "claude".into(), permissions: "edit".into(), ..Default::default() };
        assert_eq!(check_args(&cfg, &checks), ["--allowedTools", "Bash(cargo test)"]);
        assert!(check_args(&read_only(&cfg), &checks).is_empty(), "a read-only agent runs nothing");
        for (provider, permissions) in [("claude", "auto"), ("codex", "edit")] {
            let cfg = AgentConfig { provider: provider.into(), permissions: permissions.into(), ..Default::default() };
            assert!(check_args(&cfg, &checks).is_empty());
        }
    }

    #[test]
    fn permission_presets() {
        let a = |prov: &str, perm: &str| default_args(prov, perm).join(" ");
        assert!(a("claude", "edit").contains("--permission-mode acceptEdits"));
        assert!(a("claude", "auto").contains("--permission-mode auto"));
        assert!(a("claude", "full").contains("bypassPermissions"));
        assert_eq!(a("codex", "auto"), "exec --full-auto -");
        assert!(a("claude", "edit").contains("--output-format stream-json --verbose"));
        assert!(a("codex", "full").contains("--dangerously-bypass-approvals-and-sandbox"));
        let mut cfg = AgentConfig {
            permissions: "auto".into(),
            extra_args: vec!["--model".into(), "x".into()],
            ..Default::default()
        };
        let none = RunLimits::default();
        assert!(
            effective_args(&cfg, &none)
                .join(" ")
                .ends_with("--permission-mode auto --output-format stream-json --verbose --model x")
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
                plan: "",
                provider: "claude",
                port: None,
                target: "main",
                task_checks: &task_checks,
                train_checks: &train_checks,
                auto_commit: true,
                questions: false,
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
                plan: "",
                provider: "claude",
                port: None,
                target: "main",
                task_checks: &task_checks,
                train_checks: &task_checks,
                auto_commit: true,
                questions: false,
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

    #[test]
    fn prompts_ask_only_for_reading_and_checks_that_are_needed() {
        let checks = vec!["cargo check".to_string()];
        let ctx = |provider: &'static str, port| PromptContext {
            plan: "",
            provider,
            port,
            target: "main",
            task_checks: &checks,
            train_checks: &checks,
            auto_commit: true,
            questions: false,
            extra: "",
            fresh: true,
            retriage: false,
        };
        let claude = prompt(&task(), &ctx("claude", None));
        assert!(claude.contains("CLAUDE.md is loaded already; read AGENTS.md"), "{claude}");
        assert!(claude.contains("README or CONTRIBUTING only if needed") && claude.contains("2>&1 | tail -40"));
        assert!(prompt(&task(), &ctx("codex", None)).contains("AGENTS.md is loaded already"));
        assert!(prompt(&task(), &ctx("custom", None)).contains("Read AGENTS.md and CLAUDE.md"));

        let mut again = task();
        again.attempts = 2;
        again.last_error = Some("check failed".into());
        again.recovery.output = "| assertion failed".into();
        let p = prompt(&again, &ctx("claude", None));
        assert!(p.contains("check failed\nLast lines of the failing check's output:\n| assertion failed"), "{p}");
        assert!(p.contains("start again"));
        let p = prompt(&again, &ctx("claude", Some("PORT-DIFF")));
        assert!(p.contains("PORT-DIFF") && !p.contains("start again"), "{p}");

        let files = ["a.rs".to_string()];
        let first = repair_prompt(&again, &files, &ctx("claude", None));
        assert!(first.contains("Do not run checks or tests") && !first.contains("cargo check"), "{first}");
        assert!(!first.contains("assertion failed"), "{first}");
        again.recovery.second_repair = true;
        let second = repair_prompt(&again, &files, &ctx("claude", None));
        assert!(second.contains("An earlier repair of this conflict failed:\ncheck failed"), "{second}");
        assert!(second.contains("| assertion failed"), "{second}");
    }
}
