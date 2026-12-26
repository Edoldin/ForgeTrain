//! Changes to the project asked for in a conversation. The agent's tools only propose them; the
//! user confirms each one in the UI before it is applied, and the conversation keeps the list.

use super::ChatError;
use crate::config::Config;
use crate::engine::Engine;
use crate::store::{NewTreeTask, Store, Task, now, short_id};
use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;

pub const PENDING: &str = "pending";
const APPLYING: &str = "applying";
pub const APPLIED: &str = "applied";
pub const REJECTED: &str = "rejected";
pub const FAILED: &str = "error";

/// Most tasks one action creates.
const TASKS_MAX: usize = 50;
const TASK_ACTIONS: [&str; 19] = [
    "ready",
    "backlog",
    "retry",
    "retry-keep-branch",
    "retry-fresh",
    "retry-dependency",
    "budget",
    "answer",
    "message",
    "refine",
    "refine-accept",
    "refine-discard",
    "reintegrate",
    "cancel",
    "resolve",
    "edit",
    "execution-local",
    "execution-cloud",
    "execution-auto",
];
const EDITABLE: [&str; 10] = [
    "title",
    "description",
    "complexity",
    "priority",
    "model",
    "max_budget_usd",
    "labels",
    "parent_id",
    "depends_on",
    "process",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Link {
    pub label: String,
    /// A place in the dashboard.
    pub href: String,
}

pub fn task_link(t: &Task) -> Link {
    Link { label: format!("Task {}: {}", t.id, t.title), href: format!("#work/task/{}", t.id) }
}

/// What applying an action did.
#[derive(Debug, Default)]
pub struct Applied {
    pub text: String,
    pub links: Vec<Link>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Action {
    pub id: String,
    pub conversation_id: String,
    /// The answer that proposed it.
    pub message_id: Option<i64>,
    /// create_tasks | task_action | split_task | import_tickets | change_settings | start_train |
    /// save_artifact
    pub kind: String,
    pub summary: String,
    pub args: Value,
    /// What the confirmation shows.
    pub preview: Value,
    /// pending | applying | applied | rejected | error
    pub status: String,
    pub result: Option<String>,
    pub links: Vec<Link>,
    pub error: Option<String>,
    pub created_at: String,
    pub decided_at: Option<String>,
}

/// A task of a [`NewTasks`] proposal. `depends_on` names the `key` of another one, or a task id.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct NewTask {
    key: Option<String>,
    title: String,
    description: String,
    depends_on: Vec<String>,
    labels: Vec<String>,
    model: Option<String>,
    max_budget_usd: Option<f64>,
    priority: Option<i64>,
    execution: Option<String>,
}

/// Tasks to create in one step, on their own or as the subtasks of an epic.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct NewTasks {
    epic: Option<NewTask>,
    tasks: Vec<NewTask>,
    parent_id: Option<String>,
    /// Queue them (the epic itself never runs).
    ready: bool,
    /// The plan artifact they come from.
    artifact: Option<String>,
}

const COLUMNS: &str =
    "id,conversation_id,message_id,kind,summary,args,preview,status,result,links,error,created_at,decided_at";

fn map_action(r: &Row<'_>) -> rusqlite::Result<Action> {
    let json = |text: Option<String>| text.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    let links: Option<String> = r.get(9)?;
    Ok(Action {
        id: r.get(0)?,
        conversation_id: r.get(1)?,
        message_id: r.get(2)?,
        kind: r.get(3)?,
        summary: r.get(4)?,
        args: json(r.get(5)?),
        preview: json(r.get(6)?),
        status: r.get(7)?,
        result: r.get(8)?,
        links: links.and_then(|l| serde_json::from_str(&l).ok()).unwrap_or_default(),
        error: r.get(10)?,
        created_at: r.get(11)?,
        decided_at: r.get(12)?,
    })
}

impl Store {
    pub fn chat_actions(&self, conversation: &str) -> Result<Vec<Action>> {
        let c = self.conn()?;
        let mut q =
            c.prepare(&format!("SELECT {COLUMNS} FROM chat_actions WHERE conversation_id=?1 ORDER BY rowid"))?;
        let rows = q.query_map([conversation], map_action)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn chat_action(&self, conversation: &str, id: &str) -> Result<Action> {
        let sql = format!("SELECT {COLUMNS} FROM chat_actions WHERE conversation_id=?1 AND id=?2");
        self.conn()?
            .query_row(&sql, [conversation, id], map_action)
            .optional()?
            .ok_or_else(|| ChatError::NotFound(format!("conversation {conversation} has no action '{id}'")).into())
    }

    fn add_chat_action(
        &self,
        conversation: &str,
        kind: &str,
        summary: &str,
        args: &Value,
        p: &Value,
    ) -> Result<String> {
        let id = short_id();
        self.conn()?.execute(
            "INSERT INTO chat_actions(id,conversation_id,message_id,kind,summary,args,preview,status,created_at)
             VALUES(?1,?2,(SELECT id FROM messages WHERE conversation_id=?2 AND status='running'
                           ORDER BY id DESC LIMIT 1),?3,?4,?5,?6,?7,?8)",
            params![id, conversation, kind, summary, args.to_string(), p.to_string(), PENDING, now()],
        )?;
        Ok(id)
    }

    /// Move an action from `from` to `to`; false if it is not in `from`.
    fn move_chat_action(&self, id: &str, from: &str, to: &str) -> Result<bool> {
        let decided = (to != PENDING).then(now);
        Ok(self.conn()?.execute(
            "UPDATE chat_actions SET status=?3, decided_at=?4 WHERE id=?1 AND status=?2",
            params![id, from, to, decided],
        )? == 1)
    }

    /// Record how an action ended.
    pub fn finish_chat_action(&self, id: &str, outcome: std::result::Result<&Applied, &str>) -> Result<()> {
        let (status, result, links, error) = match outcome {
            Ok(a) => (APPLIED, Some(a.text.as_str()), serde_json::to_string(&a.links)?, None),
            Err(why) => (FAILED, None, "[]".to_string(), Some(why)),
        };
        self.conn()?.execute(
            "UPDATE chat_actions SET status=?2, result=?3, links=?4, error=?5, decided_at=?6 WHERE id=?1",
            params![id, status, result, links, error, now()],
        )?;
        Ok(())
    }
}

fn text_of(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(Value::as_str).map(str::to_string)
}

fn hash(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// The changed lines of `old` and `new` with a line of context, as in a unified diff. Context lines
/// that hold a secret are not repeated.
fn diff(old: &str, new: &str) -> String {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    // Longest common subsequence of what lies between the common start and end.
    let start = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let end = a[start..].iter().rev().zip(b[start..].iter().rev()).take_while(|(x, y)| x == y).count();
    let (x, y) = (&a[start..a.len() - end], &b[start..b.len() - end]);
    let mut common = vec![vec![0u32; y.len() + 1]; x.len() + 1];
    for i in (0..x.len()).rev() {
        for j in (0..y.len()).rev() {
            common[i][j] = if x[i] == y[j] { common[i + 1][j + 1] + 1 } else { common[i + 1][j].max(common[i][j + 1]) };
        }
    }
    let mut lines: Vec<(char, &str)> = a[..start].iter().map(|l| (' ', *l)).collect();
    let (mut i, mut j) = (0, 0);
    while i < x.len() || j < y.len() {
        if i < x.len() && j < y.len() && x[i] == y[j] {
            lines.push((' ', x[i]));
            (i, j) = (i + 1, j + 1);
        } else if i < x.len() && (j == y.len() || common[i + 1][j] >= common[i][j + 1]) {
            lines.push(('-', x[i]));
            i += 1;
        } else {
            lines.push(('+', y[j]));
            j += 1;
        }
    }
    lines.extend(a[a.len() - end..].iter().map(|l| (' ', *l)));
    let changed = |at: usize| lines.get(at).is_some_and(|l| l.0 != ' ');
    let secret = |l: &str| {
        let key = l.split('=').next().unwrap_or_default().to_ascii_lowercase();
        l.contains('=') && ["token", "secret", "password", "key"].iter().any(|s| key.contains(s))
    };
    let mut out = String::new();
    let mut skipped = false;
    for (at, (mark, line)) in lines.iter().enumerate() {
        if *mark == ' ' && !(changed(at + 1) || at > 0 && changed(at - 1)) {
            skipped = true;
            continue;
        }
        if skipped {
            out.push_str("@@\n");
            skipped = false;
        }
        let line = if *mark == ' ' && secret(line) { "(hidden)" } else { line };
        out.push_str(&format!("{mark}{line}\n"));
    }
    out
}

impl Engine {
    /// The settings change `changes` of ForgeTrain.toml as it would be made now.
    fn settings_preview(&self, changes: &Map<String, Value>) -> Result<Value> {
        // Among other changes it could be confirmed without noticing.
        if let Some(key) = changes.keys().find(|k| k.starts_with("validation.risk")) {
            bail!("{key} decides what needs the user's approval: only they change it, in Project settings");
        }
        if let Some(key) = changes.keys().find(|k| k.starts_with("validation.helper")) {
            bail!("{key} decides what leaves this computer: only the user changes it, in Project settings");
        }
        let path = Config::path(&self.root);
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let (new, cfg) = Config::edit_settings(&text, changes)?;
        if new == text {
            bail!("nothing to change: ForgeTrain.toml already says that");
        }
        Ok(json!({ "diff": diff(&text, &new), "base": hash(&text), "reloads": self.cfg.needs_reload(&cfg) }))
    }

    fn new_tasks_preview(&self, new: &mut NewTasks) -> Result<(String, Value)> {
        if new.tasks.is_empty() || new.tasks.len() > TASKS_MAX {
            bail!("pass 1 to {TASKS_MAX} tasks");
        }
        if new.epic.is_some() && new.parent_id.is_some() {
            bail!("pass either epic (a new one) or parent_id (an existing task), not both");
        }
        if new.epic.as_ref().is_some_and(|e| !e.depends_on.is_empty() || e.key.is_some()) {
            bail!("the epic takes no key and no depends_on");
        }
        let parent = new.parent_id.as_deref().map(|p| self.store.task(p)).transpose()?;
        new.parent_id = parent.as_ref().map(|p| p.id.clone());
        let mut keys: HashMap<String, usize> = HashMap::new();
        for (i, t) in new.tasks.iter().enumerate() {
            if let Some(k) = &t.key
                && keys.insert(k.clone(), i).is_some()
            {
                bail!("two tasks have the key '{k}'");
            }
        }
        for t in new.epic.iter_mut().chain(new.tasks.iter_mut()) {
            if t.title.trim().is_empty() {
                bail!("task title cannot be empty");
            }
            if t.priority.is_some_and(|p| p < 0) || t.max_budget_usd.is_some_and(|b| b < 0.0) {
                bail!("priority and max_budget_usd cannot be negative");
            }
            t.execution.as_deref().map(crate::cloud::choice).transpose()?;
            super::model_name(t.model.as_deref())?;
            for d in &mut t.depends_on {
                if !keys.contains_key(d.as_str()) {
                    *d = self.store.task(d)?.id;
                }
            }
        }
        // No task may wait for itself: take away those whose dependencies are all taken.
        let mut done = vec![false; new.tasks.len()];
        while let Some(i) = (0..done.len())
            .find(|&i| !done[i] && new.tasks[i].depends_on.iter().all(|d| keys.get(d).is_none_or(|&at| done[at])))
        {
            done[i] = true;
        }
        if done.contains(&false) {
            bail!("depends_on has a cycle");
        }
        let named = |d: &String| match keys.get(d) {
            Some(&at) => new.tasks[at].title.clone(),
            None => format!("task {d}"),
        };
        let tasks: Vec<Value> = new
            .tasks
            .iter()
            .map(|t| {
                let mut v = json!(t);
                v["depends_on"] = json!(t.depends_on.iter().map(named).collect::<Vec<_>>());
                v
            })
            .collect();
        let state = if new.ready { "queued" } else { "in the backlog" };
        let summary = match (&new.epic, &parent, new.tasks.len()) {
            (Some(e), _, n) => format!("Create epic “{}” with {n} subtask(s), {state}", e.title),
            (None, Some(p), n) => format!("Create {n} subtask(s) of task {}, {state}", p.id),
            (None, None, 1) => format!("Create task “{}”, {state}", new.tasks[0].title),
            (None, None, n) => format!("Create {n} tasks, {state}"),
        };
        let preview = json!({
            "epic": new.epic, "parent": parent.map(|p| json!({ "id": p.id, "title": p.title })),
            "tasks": tasks, "ready": new.ready, "artifact": new.artifact,
        });
        Ok((summary, preview))
    }

    /// Record what the tool `tool` asks for as an action of the conversation, to be confirmed by
    /// the user. Nothing of the project changes. Mistakes are reported at once, to the agent.
    pub fn chat_propose(&self, conversation: &str, tool: &str, args: &Value) -> Result<Action> {
        self.store.conversation(conversation)?;
        let (kind, summary, args, preview) = match tool {
            "forgetrain_add_task" | "forgetrain_create_tasks" => {
                let mut new: NewTasks = if tool == "forgetrain_add_task" {
                    let mut task = args.as_object().context("expected an object")?.clone();
                    task.retain(|_, v| !v.is_null());
                    let ready = task.remove("ready").and_then(|v| v.as_bool()).unwrap_or(true);
                    let parent_id = task.remove("parent_id").and_then(|v| v.as_str().map(str::to_string));
                    let task = serde_json::from_value(Value::Object(task)).context("invalid task")?;
                    NewTasks { tasks: vec![task], parent_id, ready, ..Default::default() }
                } else {
                    serde_json::from_value(args.clone()).context("invalid arguments")?
                };
                if let Some(a) = &new.artifact {
                    new.artifact = Some(self.store.artifact(conversation, a)?.title);
                }
                let (summary, preview) = self.new_tasks_preview(&mut new)?;
                ("create_tasks", summary, json!(new), preview)
            }
            "forgetrain_task_action" => {
                let id = text_of(args, "id").context("id is required")?;
                let action = text_of(args, "action").context("action is required")?;
                if !TASK_ACTIONS.contains(&action.as_str()) {
                    bail!("unknown action '{action}' ({})", TASK_ACTIONS.join(", "));
                }
                let t = self.store.task(&id)?;
                let current = json!(t);
                let changes: Vec<Value> = EDITABLE
                    .iter()
                    .filter(|_| action == "edit")
                    .filter_map(|f| args.get(*f).map(|to| json!({ "field": f, "from": current[*f], "to": to })))
                    .collect();
                if action == "edit" && changes.is_empty() {
                    bail!("nothing to change; pass {}", EDITABLE.join(", "));
                }
                if action == "budget" && args.get("max_budget_usd").and_then(Value::as_f64).is_none() {
                    bail!("pass max_budget_usd");
                }
                let open = t.recovery.open_question();
                if action == "answer" && open.is_some_and(|q| !q.step.is_empty()) {
                    bail!("the task waits for the user's approval, which only they give on the task itself");
                }
                if action == "answer" && (open.is_none() || text_of(args, "answer").is_none_or(|a| a.trim().is_empty()))
                {
                    bail!("pass answer, for a task that is waiting for one");
                }
                if action == "message"
                    && (t.status != "running" || text_of(args, "message").is_none_or(|m| m.trim().is_empty()))
                {
                    bail!("pass message, for a task that is running");
                }
                let proposal = t.recovery.proposal.as_ref().filter(|_| action == "refine-accept");
                if action.starts_with("refine-") && t.recovery.proposal.is_none() {
                    bail!("task {} has no proposed text", t.id);
                }
                let changes = match proposal {
                    Some(p) => ["title", "description"]
                        .map(|f| {
                            let proposed = if f == "title" { &p.title } else { &p.description };
                            json!({ "field": f, "from": current[f], "to": args.get(f).unwrap_or(&json!(proposed)) })
                        })
                        .to_vec(),
                    None => changes,
                };
                let mut args = args.clone();
                args["id"] = json!(t.id);
                // What the user confirms is what they see, whatever is proposed by then.
                for c in changes.iter().filter(|_| proposal.is_some()) {
                    args[c["field"].as_str().unwrap_or_default()] = c["to"].clone();
                }
                let summary = format!("{} task {}: {}", action_words(&action), t.id, t.title);
                let preview = json!({
                    "task": { "id": t.id, "title": t.title, "status": t.status }, "action": action,
                    "changes": changes, "reason": args.get("reason"), "max_budget_usd": args.get("max_budget_usd"),
                    "question": open.filter(|_| action == "answer").map(|q| &q.question), "answer": args.get("answer"),
                    "message": args.get("message").filter(|_| action == "message"),
                });
                ("task_action", summary, args, preview)
            }
            "forgetrain_split_task" => {
                let t = self.store.task(&text_of(args, "id").context("id is required")?)?;
                let ready = args.get("ready").and_then(Value::as_bool).unwrap_or(false);
                let summary = format!("Split task {} into subtasks (runs an agent): {}", t.id, t.title);
                let preview = json!({ "task": { "id": t.id, "title": t.title, "status": t.status }, "ready": ready });
                ("split_task", summary, json!({ "id": t.id, "ready": ready }), preview)
            }
            "forgetrain_import_tickets" => {
                let connector = text_of(args, "connector");
                if let Some(name) = &connector
                    && self.connector(name).is_none()
                {
                    bail!("unknown connector '{name}'");
                }
                let from = connector.clone().unwrap_or_else(|| "all connectors".into());
                let args = json!({ "connector": connector });
                ("import_tickets", format!("Import tickets from {from}"), args.clone(), args)
            }
            "forgetrain_change_settings" => {
                let changes = args.get("changes").and_then(Value::as_object).filter(|c| !c.is_empty());
                let changes =
                    changes.context("changes must be an object of settings, such as {\"table.key\": value}")?;
                let preview = self.settings_preview(changes)?;
                let keys: Vec<&str> = changes.keys().map(String::as_str).collect();
                let summary = format!("Change settings: {}", keys.join(", "));
                ("change_settings", summary, json!({ "changes": changes }), preview)
            }
            "forgetrain_start_train" => {
                let batch = args.get("batch").and_then(Value::as_u64).filter(|b| *b > 0);
                let mut tasks = self.store.tasks(Some("completed"))?;
                tasks.retain(|t| t.recovery.open_question().is_none());
                if tasks.is_empty() {
                    bail!("no checked tasks to integrate");
                }
                let list: Vec<Value> = tasks.iter().map(|t| json!({ "id": t.id, "title": t.title })).collect();
                let preview = json!({ "tasks": list, "batch": batch });
                let summary = format!("Start an integration train ({} checked task(s))", list.len());
                ("start_train", summary, json!({ "batch": batch }), preview)
            }
            other => bail!("unknown tool '{other}'"),
        };
        let id = self.store.add_chat_action(conversation, kind, &summary, &args, &preview)?;
        self.store.chat_action(conversation, &id)
    }

    /// Take a pending action to apply it; only one caller gets it.
    pub fn chat_action_claim(&self, conversation: &str, id: &str) -> Result<Action> {
        self.store.conversation(conversation)?;
        let action = self.store.chat_action(conversation, id)?;
        if !self.store.move_chat_action(id, PENDING, APPLYING)? {
            let status = self.store.chat_action(conversation, id)?.status;
            return Err(ChatError::Busy(format!("the action is not waiting for confirmation (it is {status})")).into());
        }
        Ok(action)
    }

    /// Give back a claimed action that cannot be applied right now.
    pub fn chat_action_release(&self, id: &str) -> Result<()> {
        self.store.move_chat_action(id, APPLYING, PENDING)?;
        Ok(())
    }

    pub fn chat_action_reject(&self, conversation: &str, id: &str) -> Result<Action> {
        self.chat_action_claim(conversation, id)?;
        self.store.move_chat_action(id, APPLYING, REJECTED)?;
        self.store.chat_action(conversation, id)
    }

    /// Check that ForgeTrain.toml is still what the shown diff was made from; if not, the diff is
    /// made again and the user has to confirm that one.
    pub fn chat_settings_current(&self, action: &Action) -> Result<()> {
        let changes = action.args["changes"].as_object().context("the action has no changes")?;
        let preview = self.settings_preview(changes)?;
        if preview["base"] != action.preview["base"] {
            self.store
                .conn()?
                .execute("UPDATE chat_actions SET preview=?2 WHERE id=?1", params![action.id, preview.to_string()])?;
            let why = "ForgeTrain.toml changed meanwhile: check the new diff and confirm it again";
            return Err(ChatError::Busy(why.into()).into());
        }
        Ok(())
    }

    /// Apply a confirmed action. Settings are applied by the server, which owns the projects.
    pub fn chat_action_apply(self: &Arc<Self>, action: &Action) -> Result<Applied> {
        let args = &action.args;
        let id = || text_of(args, "id").context("the action has no task");
        Ok(match action.kind.as_str() {
            "create_tasks" => self.create_proposed(serde_json::from_value(args.clone())?)?,
            "task_action" => {
                let verb = text_of(args, "action").context("the action has no verb")?;
                if verb == "refine" {
                    let job = self.refine_begin(&id()?)?;
                    let task = job.task.clone();
                    self.spawn_refine(job, || {});
                    let text = format!("Improving the text of task {} started", task.id);
                    return Ok(Applied { text, links: vec![task_link(&task)] });
                }
                let (t, chosen) = crate::server::task_action(self, &id()?, &verb, args)?;
                let chosen = chosen.map(|c| format!(" (chosen: {c})")).unwrap_or_default();
                Applied { text: format!("Task {} is now {}{chosen}", t.id, t.status), links: vec![task_link(&t)] }
            }
            "split_task" => {
                let job = self.split_begin(&id()?)?;
                let task = job.task.clone();
                self.spawn_split(job, args["ready"].as_bool().unwrap_or(false), || {});
                Applied { text: format!("Splitting task {} started", task.id), links: vec![task_link(&task)] }
            }
            "import_tickets" => {
                let mut lines = vec![];
                for (name, r) in self.import_tickets(args["connector"].as_str())? {
                    lines.push(match r {
                        Ok(n) => format!("{name}: {n} new task(s)"),
                        Err(e) => format!("{name}: error: {e:#}"),
                    });
                }
                if lines.is_empty() {
                    bail!("no importing connectors configured ([[connectors]] in ForgeTrain.toml)");
                }
                Applied { text: lines.join("; "), links: vec![Link { label: "Tasks".into(), href: "#work".into() }] }
            }
            "start_train" => {
                self.spawn_train(args["batch"].as_u64().and_then(|b| usize::try_from(b).ok()))?;
                Applied {
                    text: "Integration train started".into(),
                    links: vec![Link { label: "Trains".into(), href: "#work".into() }],
                }
            }
            other => return Err(anyhow!("an action of kind '{other}' cannot be applied")),
        })
    }

    fn create_proposed(&self, new: NewTasks) -> Result<Applied> {
        let epic = usize::from(new.epic.is_some());
        let all: Vec<&NewTask> = new.epic.iter().chain(&new.tasks).collect();
        let keys: HashMap<&str, usize> =
            all.iter().enumerate().filter_map(|(i, t)| Some((t.key.as_deref()?, i))).collect();
        let tree: Vec<NewTreeTask> = all
            .iter()
            .enumerate()
            .map(|(i, t)| NewTreeTask {
                title: &t.title,
                description: &t.description,
                parent_index: (i >= epic && epic == 1).then_some(0),
                parent_id: (i >= epic).then_some(new.parent_id.as_deref()).flatten(),
                depends_on_index: t.depends_on.iter().filter_map(|d| keys.get(d.as_str()).copied()).collect(),
                depends_on_id: t.depends_on.iter().filter(|d| !keys.contains_key(d.as_str())).cloned().collect(),
            })
            .collect();
        // All or none, and in the backlog until their options are set.
        let created = self.store.create_tree(&tree)?;
        let mut links = vec![];
        for (i, (spec, t)) in all.iter().zip(created).enumerate() {
            if let Some(x) = spec.execution.as_deref().map(crate::cloud::choice).transpose()?.flatten() {
                crate::cli::set_execution(&self.store, &t.id, x)?;
            }
            if let Some(p) = spec.priority {
                self.store.set_priority(&t.id, Some(p))?;
            }
            if spec.model.is_some() || spec.max_budget_usd.is_some() || !spec.labels.is_empty() {
                let labels = (!spec.labels.is_empty()).then_some(spec.labels.as_slice());
                self.store.set_options(&t.id, spec.model.as_deref(), spec.max_budget_usd, labels)?;
            }
            if new.ready && i >= epic {
                self.store.transition(&t.id, "ready", None)?;
            }
            links.push(task_link(&self.store.task(&t.id)?));
        }
        let ids: Vec<&str> = links.iter().filter_map(|l| l.href.rsplit('/').next()).collect();
        Ok(Applied { text: format!("Created task(s) {}", ids.join(", ")), links })
    }

    /// Start an integration train in the background.
    pub fn spawn_train(self: &Arc<Self>, batch: Option<usize>) -> Result<()> {
        if self.train_running() {
            return Err(ChatError::Busy("an integration train is already running".into()).into());
        }
        if self.store.count("completed")? == 0 {
            return Err(ChatError::Busy("no checked tasks to integrate".into()).into());
        }
        if self.store.tasks(Some("completed"))?.iter().all(|t| t.recovery.open_question().is_some()) {
            return Err(ChatError::Busy("the checked tasks wait for your approval".into()).into());
        }
        let me = Arc::clone(self);
        std::thread::spawn(move || {
            if let Err(err) = me.train(batch, false) {
                eprintln!("[forgetrain] train: {err:#}");
            }
        });
        Ok(())
    }

    /// List a "save to repository" among the actions of the conversation: the user's click on it
    /// was its confirmation.
    pub(super) fn chat_action_saved(&self, conversation: &str, title: &str, path: &str, task: &Task) -> Result<()> {
        let summary = format!("Save “{title}” to {path}");
        let args = json!({ "path": path });
        let id = self.store.add_chat_action(conversation, "save_artifact", &summary, &args, &args)?;
        let text = format!("Task {} writes {path} on its own branch", task.id);
        self.store.finish_chat_action(&id, Ok(&Applied { text, links: vec![task_link(task)] }))
    }
}

fn action_words(action: &str) -> &'static str {
    match action {
        "ready" => "Queue",
        "backlog" => "Move to the backlog",
        "retry" => "Retry",
        "retry-keep-branch" => "Retry, keeping the branch of,",
        "retry-fresh" => "Retry from scratch",
        "retry-dependency" => "Retry the dependencies of",
        "budget" => "Set the budget of",
        "answer" => "Answer the question of",
        "message" => "Send a message to the agent of",
        "refine" => "Improve the text of",
        "refine-accept" => "Use the improved text of",
        "refine-discard" => "Discard the improved text of",
        "reintegrate" => "Re-validate",
        "cancel" => "Cancel",
        "resolve" => "Close as not needed",
        "edit" => "Edit",
        _ => "Change where to run",
    }
}

#[cfg(test)]
mod tests {
    use super::diff;

    #[test]
    fn diffs_show_changes_with_context_and_hide_secrets() {
        let old = "[server]\ntoken = \"s3cret\"\npoll_seconds = 5\n\n[chat]\nx = 1\ny = 2\n";
        let new = old.replace("poll_seconds = 5", "poll_seconds = 9").replace("y = 2", "y = 3");
        let d = diff(old, &new);
        assert_eq!(d, "@@\n (hidden)\n-poll_seconds = 5\n+poll_seconds = 9\n \n@@\n x = 1\n-y = 2\n+y = 3\n");
        assert_eq!(diff("a\n", "a\nb\n"), " a\n+b\n");
    }
}
