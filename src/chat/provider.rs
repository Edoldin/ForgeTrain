//! How each provider's CLI is run for a conversation, and how its output becomes chat events.
//!
//! Claude Code runs with `-p --input-format stream-json --output-format stream-json`, one process
//! per message, continuing the session with `--resume`. Codex runs `exec --json`, continuing with
//! `exec resume`. Other CLIs are run headless: their answer arrives when they are done (OpenCode
//! streams its parts), and they have no access to the ForgeTrain tools.

use super::ChatEvent;
use super::store::ToolEvent;
use crate::agent::{self, RunLimits};
use crate::config::AgentConfig;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::Path;

/// Longest tool input or result kept and streamed, in characters.
const TOOL_TEXT_MAX: usize = 4000;

/// Name of the ForgeTrain MCP server as the CLIs know it.
pub const MCP_NAME: &str = "forgetrain";

/// The CLI can be held to reading in the project root itself.
pub fn enforces_read_only(provider: &str) -> bool {
    matches!(provider, "claude" | "codex")
}

/// The CLI gets the ForgeTrain MCP server.
pub fn has_tools(provider: &str) -> bool {
    matches!(provider, "claude" | "codex")
}

/// What holds Claude Code to reading: the only built-in tools there are read, and no MCP server but
/// ForgeTrain's is loaded. Plan mode would also refuse the ForgeTrain tools that change tasks.
const CLAUDE_READ_ONLY: [&str; 3] = ["--tools", "Read,Glob,Grep", "--strict-mcp-config"];

/// `extra` without the arguments that would let a read-only Claude Code run do more.
fn claude_extra(extra: &[String]) -> Vec<String> {
    const SWITCHES: [&str; 2] = ["--dangerously-skip-permissions", "--allow-dangerously-skip-permissions"];
    // These take the values that follow them.
    const WITH_VALUES: [&str; 5] =
        ["--permission-mode", "--tools", "--allowedTools", "--allowed-tools", "--mcp-config"];
    let mut out = vec![];
    let mut skipping = false;
    for a in extra {
        let flag = a.split('=').next().unwrap_or_default();
        if a.starts_with('-') {
            skipping = WITH_VALUES.contains(&flag) && flag == a;
            if skipping || WITH_VALUES.contains(&flag) || SWITCHES.contains(&flag) {
                continue;
            }
        } else if skipping {
            continue;
        }
        out.push(a.clone());
    }
    out
}

/// The configuration of the run that names a conversation: no tools, and an output that can be read.
pub fn title_config(cfg: &AgentConfig) -> AgentConfig {
    let mut c = cfg.clone();
    match cfg.provider.as_str() {
        "custom" => return c,
        // Not plan mode, which runs a cheap model's work on a bigger one.
        "claude" => {
            c.args = ["-p", "--output-format", "stream-json", "--verbose", "--permission-mode", "dontAsk"]
                .into_iter()
                .chain(["--tools", "", "--strict-mcp-config"])
                .map(String::from)
                .collect();
            c.extra_args = claude_extra(&cfg.extra_args);
            return c;
        }
        _ => {}
    }
    c.permissions = "edit".into();
    c.args = agent::default_args(&cfg.provider, &c.permissions);
    if cfg.provider == "codex" {
        // The directory it runs in is no repository.
        c.args.splice(1..1, ["--json".to_string(), "--skip-git-repo-check".to_string()]);
    }
    agent::read_only(&c)
}

/// Which session a run uses.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Session<'a> {
    /// Start one; Claude Code takes the id to give it.
    New(&'a str),
    Resume(&'a str),
}

pub struct Invocation<'a> {
    pub allow_edits: bool,
    pub session: Session<'a>,
    /// File with the project context, for the CLI that takes it as part of its system prompt.
    pub context_file: &'a Path,
    /// The MCP configuration file written for Claude Code.
    pub mcp_file: &'a Path,
    /// This program and the repository, for the MCP server.
    pub exe: &'a str,
    pub root: &'a str,
    /// The conversation answered: its tools write artifacts and propose actions there.
    pub conversation: &'a str,
}

/// The MCP configuration Claude Code reads with `--mcp-config`.
pub fn mcp_config(exe: &str, root: &str, conversation: &str) -> Value {
    let args = ["--repo", root, "mcp", "--chat", conversation];
    json!({ "mcpServers": { MCP_NAME: { "command": exe, "args": args } } })
}

/// Arguments of one run answering a message, with the model and budget of `limits`.
pub fn args(cfg: &AgentConfig, run: &Invocation, limits: &RunLimits) -> Vec<String> {
    let provider = cfg.provider.as_str();
    let text = |p: &Path| p.to_string_lossy().into_owned();
    let resume = match run.session {
        Session::Resume(id) => Some(id.to_string()),
        Session::New(_) => None,
    };
    let mut limits = RunLimits { resume: None, ..limits.clone() };
    let mut c = cfg.clone();
    match provider {
        "claude" => {
            let mode = match cfg.permissions.as_str() {
                _ if !run.allow_edits => "dontAsk",
                "auto" => "auto",
                "full" => "bypassPermissions",
                _ => "acceptEdits",
            };
            c.args = [
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
                "--permission-mode",
                mode,
                "--mcp-config",
                &text(run.mcp_file),
                "--allowedTools",
                &format!("mcp__{MCP_NAME}"),
                "--append-system-prompt-file",
                &text(run.context_file),
                // Nobody can answer these in a chat run.
                "--disallowedTools",
                "AskUserQuestion,ExitPlanMode",
            ]
            .map(String::from)
            .to_vec();
            if let Session::New(id) = run.session {
                c.args.extend(["--session-id".to_string(), id.to_string()]);
            }
            if !run.allow_edits {
                c.args.extend(CLAUDE_READ_ONLY.map(String::from));
                c.extra_args = claude_extra(&cfg.extra_args);
            }
            limits.resume = resume;
            agent::effective_args(&c, &limits)
        }
        "codex" => {
            c.args = vec!["exec".into()];
            if resume.is_some() {
                c.args.push("resume".into());
            }
            c.args.push("--json".into());
            // TOML values: JSON strings and arrays of strings are valid TOML.
            let set = |key: &str, value: Value| ["-c".to_string(), format!("{key}={value}")];
            if run.allow_edits && cfg.permissions == "full" {
                c.args.push("--dangerously-bypass-approvals-and-sandbox".into());
            } else {
                let sandbox = if run.allow_edits { "workspace-write" } else { "read-only" };
                c.args.extend(set("sandbox_mode", json!(sandbox)));
            }
            let server = format!("mcp_servers.{MCP_NAME}");
            for (key, value) in [
                ("command", json!(run.exe)),
                ("args", json!(["--repo", run.root, "mcp", "--chat", run.conversation])),
                ("env_vars", json!(["FORGETRAIN_HOME"])),
                // Nobody can approve calls in a chat run.
                ("default_tools_approval_mode", json!("approve")),
                // Splitting a task runs an agent.
                ("tool_timeout_sec", json!(900)),
            ] {
                c.args.extend(set(&format!("{server}.{key}"), value));
            }
            if !run.allow_edits {
                // Only the extra arguments: `read_only` would add its own switch to ours too.
                let extra = AgentConfig { args: vec!["exec".into()], ..c.clone() };
                c.extra_args = agent::read_only(&extra).args.split_off(3);
            }
            let mut out = agent::effective_args(&c, &limits);
            out.extend(resume);
            out.push("-".into());
            out
        }
        _ => {
            if provider != "custom" {
                // Without a read-only switch, ask for the least a headless run can do.
                let permissions = if run.allow_edits { cfg.permissions.as_str() } else { "edit" };
                c.args = agent::default_args(provider, permissions);
            }
            limits.resume = resume.filter(|_| agent::resumable(provider));
            agent::effective_args(&c, &limits)
        }
    }
}

/// What the CLI reads on stdin.
pub fn stdin(provider: &str, prompt: &str) -> String {
    if provider != "claude" {
        return prompt.to_string();
    }
    let message =
        json!({ "type": "user", "message": { "role": "user", "content": [{ "type": "text", "text": prompt }] } });
    format!("{message}\n")
}

/// The error of a resumed run whose session the CLI no longer has.
pub fn session_missing(output: &str) -> bool {
    ["No conversation found", "no rollout found", "Session not found", "session not found"]
        .iter()
        .any(|m| output.contains(m))
}

fn clip(text: &str) -> String {
    match text.char_indices().nth(TOOL_TEXT_MAX) {
        Some((at, _)) => format!("{}\n[... truncated]", &text[..at]),
        None => text.to_string(),
    }
}

fn clip_value(v: &Value) -> Value {
    let text = v.to_string();
    if text.len() <= TOOL_TEXT_MAX { v.clone() } else { Value::String(clip(&text)) }
}

/// The text of a tool result: a string, or a list of content blocks.
fn result_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Reads a CLI's output line by line, gathering the answer.
#[derive(Debug, Default)]
pub struct Parser {
    provider: String,
    pub content: String,
    pub tools: Vec<ToolEvent>,
    pub session_id: Option<String>,
    pub error: Option<String>,
    /// Ids of the Claude messages whose text arrived as deltas.
    streamed: HashSet<String>,
    message: String,
    /// The next text starts another block.
    new_block: bool,
}

impl Parser {
    pub fn new(provider: &str) -> Self {
        Parser { provider: provider.into(), ..Default::default() }
    }

    /// Nothing of an answer arrived yet.
    pub fn is_empty(&self) -> bool {
        self.content.is_empty() && self.tools.is_empty()
    }

    /// Add text to the answer; `block`: it is separate from the text before it.
    pub fn text(&mut self, text: &str, block: bool, out: &mut Vec<ChatEvent>) {
        if text.is_empty() {
            return;
        }
        let separate = (block || self.new_block) && !self.content.is_empty() && !self.content.ends_with("\n\n");
        let text = if separate { format!("\n\n{text}") } else { text.to_string() };
        self.new_block = false;
        self.content.push_str(&text);
        out.push(ChatEvent::Delta { text });
    }

    fn call(&mut self, id: &str, name: &str, input: &Value, out: &mut Vec<ChatEvent>) {
        if self.tools.iter().any(|t| t.id == id) {
            return;
        }
        let input = clip_value(input);
        self.tools.push(ToolEvent { id: id.into(), name: name.into(), input: input.clone(), ..Default::default() });
        self.new_block = true;
        out.push(ChatEvent::ToolCall { id: id.into(), name: name.into(), input });
    }

    fn result(&mut self, id: &str, content: &str, is_error: bool, out: &mut Vec<ChatEvent>) {
        let Some(tool) = self.tools.iter_mut().rev().find(|t| t.id == id) else { return };
        let content = clip(content);
        (tool.result, tool.is_error) = (Some(content.clone()), is_error);
        out.push(ChatEvent::ToolResult { id: id.into(), content, is_error });
    }

    /// Ids end up on a command line: nothing that could be taken for an option.
    fn session(&mut self, id: Option<&str>) {
        if let Some(id) = id.filter(|id| {
            !id.starts_with('-')
                && (1..=128).contains(&id.len())
                && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        }) {
            self.session_id = Some(id.to_string());
        }
    }

    /// Take one line of output; returns what it adds to the answer.
    pub fn line(&mut self, line: &str) -> Vec<ChatEvent> {
        let mut out = vec![];
        let line = line.trim();
        if !line.starts_with('{') {
            return out;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else { return out };
        match self.provider.as_str() {
            "claude" => self.claude(&v, &mut out),
            "codex" => self.codex(&v, &mut out),
            "opencode" => self.opencode(&v, &mut out),
            _ => {}
        }
        out
    }

    fn claude(&mut self, v: &Value, out: &mut Vec<ChatEvent>) {
        // What subagents say is not part of the answer.
        if !v["parent_tool_use_id"].is_null() {
            return;
        }
        let blocks = || v["message"]["content"].as_array().into_iter().flatten();
        match v["type"].as_str() {
            Some("system") if v["subtype"] == "init" => self.session(v["session_id"].as_str()),
            Some("stream_event") => {
                let e = &v["event"];
                match e["type"].as_str() {
                    Some("message_start") => {
                        self.message = e["message"]["id"].as_str().unwrap_or_default().to_string();
                    }
                    Some("content_block_start") if e["content_block"]["type"] == "text" => self.new_block = true,
                    Some("content_block_delta") if e["delta"]["type"] == "text_delta" => {
                        self.streamed.insert(self.message.clone());
                        self.text(e["delta"]["text"].as_str().unwrap_or_default(), false, out);
                    }
                    _ => {}
                }
            }
            // Messages the CLI makes up to report an error (such as a usage limit) are not an
            // answer; the result carries the error.
            Some("assistant") if v["message"]["model"] == "<synthetic>" => {}
            Some("assistant") => {
                let streamed = v["message"]["id"].as_str().is_some_and(|id| self.streamed.contains(id));
                for b in blocks() {
                    match b["type"].as_str() {
                        Some("text") if !streamed => self.text(b["text"].as_str().unwrap_or_default(), true, out),
                        Some("tool_use") => self.call(
                            b["id"].as_str().unwrap_or_default(),
                            b["name"].as_str().unwrap_or_default(),
                            &b["input"],
                            out,
                        ),
                        _ => {}
                    }
                }
            }
            Some("user") => {
                for b in blocks().filter(|b| b["type"] == "tool_result") {
                    let id = b["tool_use_id"].as_str().unwrap_or_default();
                    let error = b["is_error"].as_bool().unwrap_or(false);
                    self.result(id, &result_text(&b["content"]), error, out);
                }
            }
            Some("result") => {
                if v["is_error"] != true {
                    self.session(v["session_id"].as_str());
                } else {
                    self.error = v["result"].as_str().or_else(|| v["subtype"].as_str()).map(str::to_string);
                }
            }
            _ => {}
        }
    }

    fn codex(&mut self, v: &Value, out: &mut Vec<ChatEvent>) {
        let kind = v["type"].as_str().unwrap_or_default();
        match kind {
            "thread.started" => self.session(v["thread_id"].as_str()),
            "error" => self.error = v["message"].as_str().map(str::to_string),
            "turn.failed" => self.error = v["error"]["message"].as_str().map(str::to_string),
            // A turn that completes recovered from the errors reported during it.
            "turn.completed" => self.error = None,
            "item.started" | "item.completed" => {
                let item = &v["item"];
                let id = item["id"].as_str().unwrap_or_default();
                let done = kind == "item.completed";
                let failed = item["status"] == "failed";
                match item["type"].as_str() {
                    Some("agent_message") if done => self.text(item["text"].as_str().unwrap_or_default(), true, out),
                    Some("command_execution") => {
                        self.call(id, "shell", &json!({ "command": item["command"] }), out);
                        if done {
                            let error = failed || item["exit_code"].as_i64().is_some_and(|c| c != 0);
                            self.result(id, item["aggregated_output"].as_str().unwrap_or_default(), error, out);
                        }
                    }
                    Some("mcp_tool_call") => {
                        let name = format!(
                            "mcp__{}__{}",
                            item["server"].as_str().unwrap_or_default(),
                            item["tool"].as_str().unwrap_or_default()
                        );
                        self.call(id, &name, &item["arguments"], out);
                        if done {
                            let text = match item["error"]["message"].as_str() {
                                Some(e) => e.to_string(),
                                None => result_text(&item["result"]["content"]),
                            };
                            self.result(id, &text, failed || !item["error"].is_null(), out);
                        }
                    }
                    Some(other @ ("file_change" | "web_search")) if done => {
                        let input = if other == "file_change" { &item["changes"] } else { &item["query"] };
                        self.call(id, other, input, out);
                        self.result(id, "", failed, out);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn opencode(&mut self, v: &Value, out: &mut Vec<ChatEvent>) {
        if v["sessionID"].is_string() {
            self.session(v["sessionID"].as_str());
        }
        let part = &v["part"];
        match v["type"].as_str() {
            Some("text") => self.text(part["text"].as_str().unwrap_or_default(), true, out),
            Some("tool_use") => {
                let id = part["callID"].as_str().unwrap_or_default();
                let state = &part["state"];
                self.call(id, part["tool"].as_str().unwrap_or_default(), &state["input"], out);
                let failed = state["status"] == "error";
                if failed || state["status"] == "completed" {
                    let text = result_text(if failed { &state["error"] } else { &state["output"] });
                    self.result(id, &text, failed, out);
                }
            }
            Some("error") => {
                self.error =
                    v["error"]["data"]["message"].as_str().or_else(|| v["error"]["message"].as_str()).map(String::from);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(provider: &str) -> AgentConfig {
        AgentConfig { provider: provider.into(), ..Default::default() }
    }

    fn invocation<'a>(allow_edits: bool, session: Session<'a>) -> Invocation<'a> {
        Invocation {
            allow_edits,
            session,
            context_file: Path::new("ctx.md"),
            mcp_file: Path::new("mcp.json"),
            exe: "/bin/forgetrain",
            root: "/repo",
            conversation: "c1",
        }
    }

    fn has(args: &[String], pair: &[&str]) -> bool {
        args.windows(pair.len()).any(|w| w == pair)
    }

    #[test]
    fn claude_reads_only_unless_edits_are_allowed() {
        let mut c = cfg("claude");
        c.extra_args =
            ["--dangerously-skip-permissions", "--allowed-tools", "Bash", "Edit", "--tools=default", "--effort", "low"]
                .map(String::from)
                .to_vec();
        let limits = RunLimits { model: Some("m".into()), budget_usd: Some(1.5), resume: None };
        let a = args(&c, &invocation(false, Session::New("abc")), &limits);
        assert!(has(&a, &["--permission-mode", "dontAsk"]) && !a.iter().any(|x| x == "acceptEdits"), "{a:?}");
        assert!(has(&a, &["--tools", "Read,Glob,Grep"]) && has(&a, &["--strict-mcp-config"]), "{a:?}");
        assert!(has(&a, &["--effort", "low"]), "{a:?}");
        let widening = ["--dangerously-skip-permissions", "--allowed-tools", "Bash", "Edit", "--tools=default"];
        assert!(!a.iter().any(|x| widening.contains(&x.as_str())), "{a:?}");
        assert!(has(&a, &["--input-format", "stream-json"]) && has(&a, &["--session-id", "abc"]), "{a:?}");
        assert!(has(&a, &["--mcp-config", "mcp.json"]) && has(&a, &["--allowedTools", "mcp__forgetrain"]), "{a:?}");
        assert!(has(&a, &["--model", "m"]) && has(&a, &["--max-budget-usd", "1.5000"]), "{a:?}");

        let a = args(&c, &invocation(true, Session::Resume("abc")), &RunLimits::default());
        assert!(has(&a, &["--permission-mode", "acceptEdits"]) && has(&a, &["--resume", "abc"]), "{a:?}");
        assert!(!a.iter().any(|x| x == "--session-id" || x == "--strict-mcp-config"), "{a:?}");
        assert!(has(&title_config(&c).args, &["--tools", ""]), "{:?}", title_config(&c).args);
    }

    #[test]
    fn codex_resumes_in_its_sandbox_with_the_tools() {
        let mut c = cfg("codex");
        c.extra_args = vec!["--sandbox".into(), "danger-full-access".into(), "--search".into()];
        let limits = RunLimits { model: Some("m".into()), ..Default::default() };
        let a = args(&c, &invocation(false, Session::Resume("t1")), &limits);
        assert_eq!(&a[..3], ["exec", "resume", "--json"], "{a:?}");
        assert_eq!(&a[a.len() - 2..], ["t1", "-"], "{a:?}");
        assert!(has(&a, &["-c", "sandbox_mode=\"read-only\""]) && has(&a, &["-m", "m"]), "{a:?}");
        assert!(a.iter().any(|x| x == "--search") && !a.iter().any(|x| x.contains("danger")), "{a:?}");
        assert!(!a.iter().any(|x| x == "--sandbox"), "{a:?}");
        assert!(
            a.iter().any(|x| x == "mcp_servers.forgetrain.args=[\"--repo\",\"/repo\",\"mcp\",\"--chat\",\"c1\"]"),
            "{a:?}"
        );

        let a = args(&c, &invocation(true, Session::New("x")), &RunLimits::default());
        assert!(!a.iter().any(|x| x == "resume" || x == "x"), "{a:?}");
    }

    #[test]
    fn providers_without_a_read_only_switch_get_the_least_permissions() {
        let mut c = cfg("gemini");
        c.permissions = "full".into();
        let a = args(&c, &invocation(false, Session::New("x")), &RunLimits::default());
        assert!(has(&a, &["--approval-mode", "auto_edit"]), "{a:?}");
    }

    #[test]
    fn parses_a_claude_stream_without_repeating_streamed_text() {
        let mut p = Parser::new("claude");
        let mut events = vec![];
        for line in [
            r#"{"type":"system","subtype":"init","session_id":"s-1"}"#,
            r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"m1"}},"parent_tool_use_id":null}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"text"}}}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hel"}}}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"lo"}}}"#,
            r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"text","text":"Hello"}]}}"#,
            r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"tool_use","id":"t1","name":"Read","input":{"a":1}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"ok"}]}]}}"#,
            r#"{"type":"assistant","parent_tool_use_id":"t9","message":{"id":"x","content":[{"type":"text","text":"sub"}]}}"#,
            r#"{"type":"assistant","message":{"id":"m2","content":[{"type":"text","text":"Done"}]}}"#,
            r#"{"type":"assistant","message":{"id":"s","model":"<synthetic>","content":[{"type":"text","text":"limit"}]}}"#,
            "not json",
        ] {
            events.extend(p.line(line));
        }
        assert_eq!(p.content, "Hello\n\nDone");
        assert_eq!(p.session_id.as_deref(), Some("s-1"));
        assert_eq!(p.tools.len(), 1);
        assert_eq!((p.tools[0].result.as_deref(), p.tools[0].is_error), (Some("ok"), false));
        assert_eq!(events.len(), 5, "{events:?}");
    }

    #[test]
    fn parses_codex_events() {
        let mut p = Parser::new("codex");
        for line in [
            r#"{"type":"thread.started","thread_id":"0199-ab"}"#,
            r#"{"type":"item.started","item":{"id":"i0","type":"mcp_tool_call","server":"forgetrain","tool":"forgetrain_status","arguments":{}}}"#,
            r#"{"type":"item.completed","item":{"id":"i0","type":"mcp_tool_call","server":"forgetrain","tool":"forgetrain_status","arguments":{},"result":{"content":[{"type":"text","text":"idle"}]},"status":"completed"}}"#,
            r#"{"type":"item.completed","item":{"id":"i1","type":"agent_message","text":"All quiet."}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":2}}"#,
        ] {
            p.line(line);
        }
        assert_eq!((p.content.as_str(), p.session_id.as_deref()), ("All quiet.", Some("0199-ab")));
        assert_eq!(p.tools[0].name, "mcp__forgetrain__forgetrain_status");
        assert_eq!((p.tools[0].result.as_deref(), p.error.as_deref()), (Some("idle"), None));
        p.line(r#"{"type":"turn.failed","error":{"message":"boom"}}"#);
        assert_eq!(p.error.as_deref(), Some("boom"));
    }

    #[test]
    fn never_takes_an_option_for_a_session_id() {
        let mut p = Parser::new("codex");
        p.line(r#"{"type":"thread.started","thread_id":"--yolo"}"#);
        assert_eq!(p.session_id, None);
    }
}
