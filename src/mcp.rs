//! Model Context Protocol server over stdio (newline-delimited JSON-RPC 2.0).
//! Lets coding agents (Claude Code, Codex, Cursor, ...) manage the ForgeTrain queue.

use crate::engine::Engine;
use crate::store::RUNNING_EDIT_NOTE;
use crate::{failure, procs, server};
use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::Path;

const PROTOCOL: &str = "2025-06-18";

fn tools() -> Value {
    json!([
        {
            "name": "forgetrain_status",
            "description": "Queue counts, what pauses new runs and until when (paused), validated work not landed yet, configuration summary and whether the ForgeTrain server (which executes tasks) is running.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "forgetrain_list_tasks",
            "description": "List ForgeTrain tasks, optionally filtered by status (backlog, ready, running, completed, integrable, merged, no_change, failed, cancelled; shown to people as: completed = checked, integrable = validated (not landed), merged = landed, no_change = nothing to do). Each says why it is not running (waiting_reason; waiting_kind \"blocked\" with blocked_by when a dependency failed) and, if failed, the kind of failure, its cause and the recommended action (failure, retry).",
            "inputSchema": { "type": "object", "properties": { "status": { "type": "string" } } }
        },
        {
            "name": "forgetrain_add_task",
            "description": "Add a development task, queued unless ready is false. A coding agent will implement it in an isolated git worktree. Write a self-contained description with acceptance criteria. Add epics with ready false: once a task has subtasks it never runs itself.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "description": { "type": "string" },
                    "ready": { "type": "boolean", "description": "Queue for execution immediately (default true)" },
                    "model": { "type": "string", "description": "Model for this task, e.g. a cheaper one for mechanical work" },
                    "max_budget_usd": { "type": "number", "description": "Spending limit over all attempts" },
                    "labels": { "type": "array", "items": { "type": "string" }, "description": "Labels matched by [[agent.route]] rules (with agent.model = \"auto\", mechanical and docs make it simple)" },
                    "priority": { "type": "integer", "description": "Lower runs first (0 = most urgent); omit for normal order" },
                    "parent_id": { "type": "string", "description": "Epic this is a subtask of. An epic (a task with subtasks) is never run itself; its derived_status and progress follow them" },
                    "depends_on": { "type": "array", "items": { "type": "string" }, "description": "Task ids that must be validated, landed or have nothing to do (integrable, merged, no_change) before this one starts" },
                    "execution": { "type": "string", "enum": ["local", "cloud", "auto"], "description": "Where it runs: local (needs this machine: local binaries, hardware, local tools or files), the provider's cloud agent, or auto (default)" }
                },
                "required": ["title"]
            }
        },
        {
            "name": "forgetrain_show_task",
            "description": "Task details (including waiting_reason and, if failed, the cause, the end of the failing check's output and the recommended action), history and the tail of its execution log.",
            "inputSchema": { "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] }
        },
        {
            "name": "forgetrain_task_action",
            "description": "Change a task: ready (queue it), backlog, retry (smart, the default: re-validates without an agent, keeps the branch or starts fresh, whichever fits the failure; the answer says what it chose), retry-keep-branch (the agent continues from its previous work), retry-fresh (discard branch), retry-dependency (retry the failed dependencies that block this task), budget (set max_budget_usd), reintegrate (no agent: rebase a branch that failed for an external reason, such as a merge conflict, and mark it checked), cancel (also: Close a failed task), resolve (Close as not needed, e.g. already solved; optional reason), execution-local / execution-cloud / execution-auto (Runs on), edit (change title, description and/or complexity of a backlog, ready, running, failed or cancelled task; on a running task it applies to the next attempt).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "action": { "type": "string", "enum": ["ready", "backlog", "retry", "retry-keep-branch", "retry-fresh", "retry-dependency", "budget", "reintegrate", "cancel", "resolve", "edit", "execution-local", "execution-cloud", "execution-auto"] },
                    "reason": { "type": "string", "description": "For resolve (Close as not needed): why no change is needed" },
                    "max_budget_usd": { "type": "number", "description": "For budget: the task's spending limit over all attempts (0 clears it)" },
                    "title": { "type": "string", "description": "For edit: the new title" },
                    "description": { "type": "string", "description": "For edit: the new description, replacing the whole old one" },
                    "complexity": { "type": "string", "enum": ["simple", "standard", "hard", "auto"], "description": "For edit: how complex the task is, which agent.model = \"auto\" chooses the model from (auto: estimate it again)" }
                },
                "required": ["id", "action"]
            }
        },
        {
            "name": "forgetrain_split_task",
            "description": "Split a large task into subtasks: a read-only agent checks it against the current code and creates one subtask per open point under it. Runs the agent and returns when it finishes (may take minutes).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "ready": { "type": "boolean", "description": "Queue the subtasks (default false: they stay in the backlog)" }
                },
                "required": ["id"]
            }
        },
        {
            "name": "forgetrain_import_tickets",
            "description": "Import new tickets from the configured ticket connectors (GitHub Issues, Jira, files...) as tasks.",
            "inputSchema": { "type": "object", "properties": { "connector": { "type": "string", "description": "Only this connector" } } }
        },
        {
            "name": "forgetrain_list_trains",
            "description": "Recent integration trains (validated candidate branches combining checked tasks).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "forgetrain_start_server",
            "description": "Start the ForgeTrain server in the background for this repository so ready tasks get executed. No-op if already running.",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

fn call(engine: &Engine, name: &str, args: &Value) -> Result<String> {
    let s = |k: &str| args.get(k).and_then(Value::as_str).map(str::to_string);
    let pretty = |v: Value| serde_json::to_string_pretty(&v).unwrap_or_default();
    match name {
        "forgetrain_status" => {
            let mut v = server::status_json(engine)?;
            v["server"] = server::running_server(&engine.root).unwrap_or(Value::Null);
            if v["server"].is_null() {
                v["hint"] = json!(
                    "No server running: tasks will not execute until forgetrain_start_server is called or 'forgetrain serve' is started."
                );
            }
            Ok(pretty(v))
        }
        "forgetrain_list_tasks" => {
            let tasks = engine.store.tasks(s("status").as_deref())?;
            Ok(pretty(json!(engine.describe_tasks(&tasks)?)))
        }
        "forgetrain_add_task" => {
            let title = s("title").ok_or_else(|| anyhow!("title is required"))?;
            let ready = args.get("ready").and_then(Value::as_bool).unwrap_or(true);
            let depends_on: Vec<String> = match args.get("depends_on") {
                None | Some(Value::Null) => vec![],
                Some(v) => {
                    serde_json::from_value(v.clone()).map_err(|_| anyhow!("depends_on must be an array of task ids"))?
                }
            };
            let execution = s("execution").map(|x| crate::cloud::choice(&x)).transpose()?.flatten();
            let mut t = engine.store.create_task(
                &title,
                &s("description").unwrap_or_default(),
                ready,
                s("parent_id").as_deref(),
                &depends_on,
            )?;
            let labels: Vec<String> = args
                .get("labels")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(|l| l.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            let budget = args.get("max_budget_usd").and_then(Value::as_f64);
            if s("model").is_some() || budget.is_some() || !labels.is_empty() {
                let labels = (!labels.is_empty()).then_some(labels.as_slice());
                t = engine.store.set_options(&t.id, s("model").as_deref(), budget, labels)?;
            }
            if let Some(x) = execution {
                t = crate::cli::set_execution(&engine.store, &t.id, x)?;
            }
            if let Some(p) = args.get("priority").and_then(Value::as_i64) {
                t = engine.store.set_priority(&t.id, Some(p))?;
            }
            let mut out = format!("Created task {} [{}]: {}", t.id, t.status, t.title);
            if ready && server::running_server(&engine.root).is_none() {
                out.push_str("\nNote: no ForgeTrain server is running; call forgetrain_start_server to execute it.");
            }
            Ok(out)
        }
        "forgetrain_show_task" => {
            let id = s("id").ok_or_else(|| anyhow!("id is required"))?;
            let t = engine.store.task(&id)?;
            let events = engine.store.events(Some(&t.id), 30)?;
            let log = procs::tail(&engine.log_path(&t.id), 8 * 1024);
            let task = engine.describe_tasks(std::slice::from_ref(&t))?.remove(0);
            let events = failure::labelled(&events);
            Ok(format!("{}\n\nLog tail:\n{}", pretty(json!({ "task": task, "events": events })), log))
        }
        "forgetrain_task_action" => {
            let id = s("id").ok_or_else(|| anyhow!("id is required"))?;
            let action = s("action").ok_or_else(|| anyhow!("action is required"))?;
            let (t, chosen) = server::task_action(engine, &id, &action, args)?;
            if action != "edit" {
                let chosen = chosen.map(|c| format!("chosen: {c}\n")).unwrap_or_default();
                return Ok(format!("{chosen}Task {} is now {}", t.id, t.status));
            }
            let mut out = format!("Edited task {} [{}]: {}", t.id, t.status, t.title);
            if t.status == "running" {
                out.push_str(&format!("\n{RUNNING_EDIT_NOTE}"));
            }
            Ok(out)
        }
        "forgetrain_split_task" => {
            let id = s("id").ok_or_else(|| anyhow!("id is required"))?;
            let ready = args.get("ready").and_then(Value::as_bool).unwrap_or(false);
            let outcome = engine.split(&id, ready)?;
            let mut out = outcome.summary();
            if ready && server::running_server(&engine.root).is_none() {
                out.push_str("\nNote: no ForgeTrain server is running; call forgetrain_start_server to execute them.");
            }
            Ok(out)
        }
        "forgetrain_list_trains" => Ok(pretty(json!(engine.store.trains(20)?))),
        "forgetrain_import_tickets" => {
            let mut lines = vec![];
            for (name, r) in engine.import_tickets(s("connector").as_deref())? {
                lines.push(match r {
                    Ok(n) => format!("{name}: {n} new task(s)"),
                    Err(e) => format!("{name}: error: {e:#}"),
                });
            }
            if lines.is_empty() {
                lines.push("No importing connectors configured ([[connectors]] in ForgeTrain.toml).".into());
            }
            Ok(lines.join("\n"))
        }
        "forgetrain_start_server" => {
            if let Some(v) = server::running_server(&engine.root) {
                return Ok(format!("Server already running at {}", v["url"].as_str().unwrap_or("?")));
            }
            let url = crate::cli::spawn_detached(&engine.root)?;
            Ok(format!("Server started at {url}"))
        }
        other => Err(anyhow!("unknown tool '{other}'")),
    }
}

fn handle(engine: &Engine, msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let id = id?; // notifications get no response
    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": params.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "forgetrain", "version": env!("CARGO_PKG_VERSION") },
            "instructions": "ForgeTrain runs coding agents on queued tasks in isolated git worktrees, validates them and integrates passing work into candidate branches. Use forgetrain_add_task for well-scoped, independent tasks."
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            Ok(match call(engine, name, &args) {
                Ok(text) => json!({ "content": [{ "type": "text", "text": text }], "isError": false }),
                Err(e) => json!({ "content": [{ "type": "text", "text": format!("Error: {e:#}") }], "isError": true }),
            })
        }
        _ => Err(json!({ "code": -32601, "message": format!("method not found: {method}") })),
    };
    Some(match result {
        Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
        Err(e) => json!({ "jsonrpc": "2.0", "id": id, "error": e }),
    })
}

pub fn serve_stdio(root: &Path) -> Result<()> {
    let engine = Engine::open(root)?;
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(Value::Array(batch)) => {
                let out: Vec<Value> = batch.iter().filter_map(|m| handle(&engine, m)).collect();
                if out.is_empty() { None } else { Some(Value::Array(out)) }
            }
            Ok(msg) => handle(&engine, &msg),
            Err(e) => {
                Some(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": e.to_string() } }))
            }
        };
        if let Some(r) = reply {
            writeln!(stdout, "{r}")?;
            stdout.flush()?;
        }
    }
    Ok(())
}
