//! Chat: conversations with an agent about the project. Each message runs the provider's CLI once,
//! continuing its session (see [`provider`]), read-only in the project root unless the conversation
//! allows edits, which then happen in its own worktree. The answer is saved as it arrives and
//! published as [`ChatEvent`]s that the server streams to the browser.

pub mod actions;
pub mod artifacts;
mod context;
mod mermaid;
mod provider;
pub mod store;

use crate::accounts::{self, Account, Accounts, Pick, Usage};
use crate::agent::{self, RunLimits};
use crate::automodel::{self, Tier};
use crate::config::AgentConfig;
use crate::engine::{Engine, state_dir, usd};
use crate::procs::{self, Outcome, Spec};
use crate::{gitops, split};
use anyhow::{Context, Result, anyhow, bail};
use provider::{Invocation, Parser, Session};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use store::{Conversation, DONE, FAILED, Message, RUNNING, STOPPED, SessionRef};
use tokio::sync::watch;

const AUTO: &str = "auto";
/// Longest part of a message quoted to ask for its plan, in characters.
const PLAN_QUOTE_MAX: usize = 20_000;
const NEW_TITLE: &str = "New conversation";
const TITLE_MAX: usize = 60;
/// Longest message accepted, in bytes.
const MESSAGE_MAX: usize = 200_000;
/// Runs of one message: another account after a usage limit, or a new session for a lost one.
const ATTEMPTS: usize = 3;
/// Spending limit of naming a conversation (USD).
const TITLE_BUDGET_USD: f64 = 0.1;
/// Most files suggested for an attachment.
const FILES_MAX: usize = 50;

/// Why a chat request cannot be carried out.
#[derive(Debug)]
pub enum ChatError {
    NotFound(String),
    /// The conversation is answering, or being changed.
    Busy(String),
}

impl std::fmt::Display for ChatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(why) | Self::Busy(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for ChatError {}

/// What a conversation publishes while it answers.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChatEvent {
    Start {
        conversation_id: String,
        message_id: i64,
    },
    Delta {
        text: String,
    },
    ToolCall {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        id: String,
        content: String,
        is_error: bool,
    },
    /// The answer is complete, or was stopped (see its status).
    Done {
        message: Message,
    },
    Error {
        error: String,
        message: Message,
    },
}

impl ChatEvent {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Start { .. } => "start",
            Self::Delta { .. } => "delta",
            Self::ToolCall { .. } => "tool_call",
            Self::ToolResult { .. } => "tool_result",
            Self::Done { .. } => "done",
            Self::Error { .. } => "error",
        }
    }

    /// The last event of the answer `message`.
    pub fn end_of(message: Message) -> Self {
        match message.status.as_str() {
            FAILED => Self::Error { error: message.error.clone().unwrap_or_default(), message },
            _ => Self::Done { message },
        }
    }
}

/// An event of a [`Turn`], if there is one at that position.
pub enum Next {
    Event(Box<ChatEvent>),
    /// Not there yet.
    Pending,
    /// The turn ended before it.
    Closed,
}

/// A conversation being answered (or changed): its events so far and the request to stop.
#[derive(Default)]
pub struct Turn {
    /// The answer being written; 0 while the conversation is only being changed.
    message: AtomicI64,
    events: Mutex<(Vec<ChatEvent>, bool)>,
    changed: watch::Sender<usize>,
    stop: AtomicBool,
}

impl Turn {
    fn events(&self) -> MutexGuard<'_, (Vec<ChatEvent>, bool)> {
        self.events.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn publish(&self, event: ChatEvent) {
        let n = {
            let mut e = self.events();
            e.0.push(event);
            e.0.len()
        };
        self.changed.send_replace(n);
    }

    fn close(&self) {
        let n = {
            let mut e = self.events();
            e.1 = true;
            e.0.len()
        };
        self.changed.send_replace(n);
    }

    pub fn next(&self, at: usize) -> Next {
        let e = self.events();
        match e.0.get(at) {
            Some(event) => Next::Event(Box::new(event.clone())),
            None if e.1 => Next::Closed,
            None => Next::Pending,
        }
    }

    /// Notified whenever there is something new to read with [`Turn::next`].
    pub fn watch(&self) -> watch::Receiver<usize> {
        self.changed.subscribe()
    }
}

/// The conversations of a project that are busy right now.
#[derive(Default)]
pub struct Live {
    turns: Mutex<HashMap<String, Arc<Turn>>>,
    /// Conversations being named in the background.
    naming: AtomicUsize,
}

impl Live {
    fn turns(&self) -> MutexGuard<'_, HashMap<String, Arc<Turn>>> {
        self.turns.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The turn answering conversation `id`, if one is.
    pub fn answering(&self, id: &str) -> Option<Arc<Turn>> {
        self.turns().get(id).filter(|t| t.message.load(Ordering::SeqCst) != 0).cloned()
    }

    /// Answers being written.
    pub fn running(&self) -> usize {
        self.turns().values().filter(|t| t.message.load(Ordering::SeqCst) != 0).count()
    }

    /// Anything of a conversation is still going on.
    pub fn busy(&self) -> bool {
        !self.turns().is_empty() || self.naming.load(Ordering::SeqCst) > 0
    }
}

/// Exclusive use of a conversation, released when dropped.
struct Claim {
    engine: Arc<Engine>,
    id: String,
    turn: Arc<Turn>,
}

impl Claim {
    fn release(&self) {
        let mut turns = self.engine.chats.turns();
        if turns.get(&self.id).is_some_and(|t| Arc::ptr_eq(t, &self.turn)) {
            turns.remove(&self.id);
        }
    }

    /// End the turn with its answer. The conversation is free before anyone hears about it, so
    /// that the next message is accepted at once.
    fn finish(self, status: &str, error: Option<&str>) -> Result<()> {
        let id = self.turn.message.load(Ordering::SeqCst);
        let message = self.engine.store.finish_message(id, status, error).and_then(|()| self.engine.store.message(id));
        self.release();
        self.turn.publish(ChatEvent::end_of(message?));
        Ok(())
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let message = self.turn.message.load(Ordering::SeqCst);
        // The thread answering panicked.
        if message != 0 && self.engine.store.message(message).is_ok_and(|m| m.status == RUNNING) {
            let _ = self.engine.store.finish_message(message, FAILED, Some("internal error"));
        }
        self.release();
        self.turn.close();
    }
}

/// What the user may change of a conversation; None leaves a field as it is.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Change {
    pub title: Option<String>,
    /// Some(None) (JSON null or "") goes back to the agent's model.
    #[serde(deserialize_with = "present")]
    pub model: Option<Option<String>>,
    pub archived: Option<bool>,
    pub pinned: Option<bool>,
    pub allow_edits: Option<bool>,
}

fn present<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Option<Option<String>>, D::Error> {
    serde::Deserialize::deserialize(d).map(Some)
}

/// A model name as it can be put on a command line; None for none.
fn model_name(model: Option<&str>) -> Result<Option<String>> {
    let Some(m) = model.map(str::trim).filter(|m| !m.is_empty()) else { return Ok(None) };
    if m.starts_with('-') || m.len() > 100 || m.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("invalid model name");
    }
    Ok(Some(m.to_string()))
}

fn title_of(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let wrapping = |c: char| matches!(c, '"' | '\'' | '`' | '*' | '#' | ' ');
    let line = line.trim_matches(wrapping).trim_end_matches('.').trim_matches(wrapping);
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let title = match line.char_indices().nth(TITLE_MAX) {
        Some((at, _)) => format!("{}...", line[..at].trim_end()),
        None => line,
    };
    (!title.is_empty()).then_some(title)
}

/// A message of the user as it is stored.
fn message_content(content: &str) -> Result<&str> {
    let content = content.trim();
    if content.is_empty() {
        bail!("the message is empty");
    }
    if content.len() > MESSAGE_MAX {
        bail!("the message is too long (at most {MESSAGE_MAX} bytes)");
    }
    Ok(content)
}

/// The paths that match `query` (ignoring case), best first: those whose file name starts with it,
/// then those whose name or whose path contains it, then those with its characters in order.
fn matching_files<'a>(files: impl Iterator<Item = &'a str>, query: &str) -> Vec<&'a str> {
    let query = query.trim().to_lowercase();
    let mut found: Vec<(u8, usize, &str)> = files
        .filter_map(|path| {
            let lower = path.to_lowercase();
            let name = lower.rsplit('/').next().unwrap_or(&lower);
            let mut rest = lower.chars();
            let rank = if name.starts_with(&query) {
                0
            } else if name.contains(&query) {
                1
            } else if lower.contains(&query) {
                2
            } else if query.chars().all(|q| rest.any(|c| c == q)) {
                3
            } else {
                return None;
            };
            Some((rank, path.len(), path))
        })
        .collect();
    found.sort_unstable();
    found.dedup();
    found.into_iter().map(|f| f.2).collect()
}

fn branch_of(id: &str) -> String {
    format!("forgetrain/chat-{id}")
}

/// The directory a conversation's run happens in.
struct Workspace {
    path: PathBuf,
    /// Removed after the run, with whatever was changed there.
    scratch: bool,
}

/// A run of the provider's CLI that ended.
struct Ran {
    outcome: Outcome,
    output: String,
}

enum Attempt {
    /// Run the message again (on another account, or in a new session).
    Retry(String),
    Ended(&'static str, Option<String>),
}

impl Engine {
    /// Files of the project to attach to a message: those git tracks or would add, matching
    /// `query` (see [`matching_files`]). The flag says that there are more.
    pub fn chat_files(&self, query: &str) -> Result<(Vec<String>, bool)> {
        let listed = gitops::git(&self.root, &["ls-files", "-z", "--cached", "--others", "--exclude-standard"])?;
        let files = listed.split('\0').filter(|f| !f.is_empty() && !f.starts_with(".forgetrain/"));
        // Deleted files may still be tracked.
        let mut found = matching_files(files, query).into_iter().filter(|f| self.root.join(f).is_file());
        let shown = found.by_ref().take(FILES_MAX).map(str::to_string).collect();
        Ok((shown, found.next().is_some()))
    }

    pub fn chat_create(&self, title: Option<&str>, model: Option<&str>, allow_edits: bool) -> Result<Conversation> {
        let title = title.and_then(title_of);
        let auto = title.is_none();
        let title = title.unwrap_or_else(|| NEW_TITLE.into());
        let id = self.store.create_conversation(&title, auto, model_name(model)?.as_deref(), allow_edits)?;
        self.store.conversation(&id)
    }

    /// A conversation as the API shows it.
    pub fn chat_json(&self, c: &Conversation) -> Value {
        let mut v = json!(c);
        v["running"] = json!(self.chats.answering(&c.id).is_some());
        v["max_budget_usd"] = json!(Some(self.cfg.chat.max_budget_usd).filter(|b| *b > 0.0));
        v
    }

    fn chat_claim(self: &Arc<Self>, id: &str) -> Result<Claim> {
        let mut turns = self.chats.turns();
        if turns.contains_key(id) {
            return Err(ChatError::Busy(format!("conversation {id} is busy; stop it or wait for its answer")).into());
        }
        let turn = Arc::new(Turn::default());
        turns.insert(id.to_string(), Arc::clone(&turn));
        Ok(Claim { engine: Arc::clone(self), id: id.to_string(), turn })
    }

    pub fn chat_update(self: &Arc<Self>, id: &str, mut change: Change) -> Result<Conversation> {
        self.store.conversation(id)?;
        if let Some(title) = &change.title {
            change.title = Some(title_of(title).context("the title cannot be empty")?);
        }
        if let Some(model) = &change.model {
            change.model = Some(model_name(model.as_deref())?);
        }
        // A running answer keeps the directory it started in.
        let _claim = change.allow_edits.map(|_| self.chat_claim(id)).transpose()?;
        self.store.update_conversation(id, &change)?;
        self.store.conversation(id)
    }

    /// Check that the conversation and the day have budget left.
    fn chat_budget(&self, c: &Conversation) -> Result<()> {
        let cap = self.cfg.chat.max_budget_usd;
        if cap > 0.0 && c.cost_usd >= cap {
            bail!(
                "chat budget exhausted: {} of {} spent by this conversation; raise chat.max_budget_usd or start \
                 another one",
                usd(c.cost_usd),
                usd(cap)
            );
        }
        if let Some(why) = self.daily_budget_reached()? {
            bail!("{why}");
        }
        Ok(())
    }

    /// Add a message of the user and start answering it in the background; `finished` runs after.
    pub fn chat_send(
        self: &Arc<Self>,
        id: &str,
        content: &str,
        finished: impl FnOnce() + Send + 'static,
    ) -> Result<(Message, Message)> {
        let content = message_content(content)?;
        let claim = self.chat_claim(id)?;
        let c = self.store.conversation(id)?;
        self.chat_budget(&c)?;
        let first = c.messages == 0;
        let user = self.store.add_message(id, "user", content, DONE)?;
        if first && c.title_auto {
            if let Some(title) = title_of(content) {
                self.store.set_provisional_title(id, &title)?;
            }
            self.chat_name(id, content);
        }
        let answer = self.chat_start(claim, user, finished)?;
        Ok((self.store.message(user)?, answer))
    }

    /// Ask for a plan artifact about a task (in `conversation`, or a new one) or about the message
    /// `message` of a conversation. Returns the conversation, the request and the answer.
    pub fn chat_plan(
        self: &Arc<Self>,
        task: Option<&str>,
        conversation: Option<&str>,
        message: Option<i64>,
        finished: impl FnOnce() + Send + 'static,
    ) -> Result<(Conversation, Message, Message)> {
        self.chat_needs_tools()?;
        let (title, about) = match (task, message) {
            (Some(task), None) => {
                let t = self.store.task(task)?;
                let about = format!("task {}: {}\n\n{}", t.id, t.title, t.description);
                (format!("Plan: {}", t.title), about)
            }
            (None, Some(message)) => {
                let m = self.store.message(message)?;
                if conversation != Some(m.conversation_id.as_str()) {
                    return Err(ChatError::NotFound(format!("the conversation has no message {message}")).into());
                }
                let said: String = m.content.chars().take(PLAN_QUOTE_MAX).collect();
                (String::new(), format!("this message of the conversation:\n\n<message>\n{said}\n</message>"))
            }
            _ => bail!("pass either task_id, or conversation_id and message_id"),
        };
        let content = format!(
            "Plan this. Look at the code as needed, then write the plan with the artifact_write tool (kind \"plan\"): \
             the goal, the approach, and numbered steps that can each become a task, with what each depends on and \
             how to tell it is done. Do not create tasks yet.\n\nPlan {about}"
        );
        let (id, created) = match conversation {
            Some(id) => (id.to_string(), false),
            None => (self.chat_create(Some(&title), None, false)?.id, true),
        };
        match self.chat_send(&id, &content, finished) {
            Ok((user, answer)) => Ok((self.store.conversation(&id)?, user, answer)),
            Err(e) => {
                if created {
                    let _ = self.chat_delete(&id);
                }
                Err(e)
            }
        }
    }

    /// Ask for the tasks of a plan artifact: the agent proposes them, the user confirms.
    pub fn chat_plan_tasks(
        self: &Arc<Self>,
        id: &str,
        artifact: &str,
        finished: impl FnOnce() + Send + 'static,
    ) -> Result<(Message, Message)> {
        self.chat_needs_tools()?;
        self.store.conversation(id)?;
        let a = self.store.artifact(id, artifact)?;
        let content = format!(
            "Turn this plan into tasks: read the artifact \"{}\" (id {}) with artifact_read, then call \
             forgetrain_create_tasks once, with artifact \"{}\", an epic, one subtask per step with a \
             self-contained description and acceptance criteria, and depends_on between them.",
            a.title, a.id, a.id
        );
        self.chat_send(id, &content, finished)
    }

    fn chat_needs_tools(&self) -> Result<()> {
        let agent = &self.cfg.agent.provider;
        if !provider::has_tools(agent) {
            bail!("planning needs the ForgeTrain tools, which the {agent} chat does not have (claude and codex do)");
        }
        Ok(())
    }

    /// Replace the last answer with a new one, in a new session. With `content`, the message it
    /// answers is changed to that first.
    pub fn chat_regenerate(
        self: &Arc<Self>,
        id: &str,
        content: Option<&str>,
        finished: impl FnOnce() + Send + 'static,
    ) -> Result<Message> {
        let content = content.map(message_content).transpose()?;
        let claim = self.chat_claim(id)?;
        let c = self.store.conversation(id)?;
        let user = self
            .store
            .messages(id)?
            .iter()
            .rfind(|m| m.role == "user")
            .map(|m| m.id)
            .context("there is no message to answer again")?;
        self.chat_budget(&c)?;
        // The session remembers the answer being replaced.
        self.store.set_chat_session(id, None)?;
        self.store.truncate_conversation(id, user)?;
        if let Some(content) = content {
            self.store.set_message_content(user, content)?;
        }
        self.chat_start(claim, user, finished)
    }

    fn chat_start(
        self: &Arc<Self>,
        claim: Claim,
        user: i64,
        finished: impl FnOnce() + Send + 'static,
    ) -> Result<Message> {
        let id = claim.id.clone();
        let answer = self.store.add_message(&id, "assistant", "", RUNNING)?;
        claim.turn.message.store(answer, Ordering::SeqCst);
        claim.turn.publish(ChatEvent::Start { conversation_id: id.clone(), message_id: answer });
        let message = self.store.message(answer)?;
        let me = Arc::clone(self);
        std::thread::spawn(move || {
            let (status, error) =
                me.chat_answer(&id, user, answer, &claim.turn).unwrap_or_else(|e| (FAILED, Some(format!("{e:#}"))));
            if let Err(e) = claim.finish(status, error.as_deref()) {
                eprintln!("[forgetrain] chat {id}: {e:#}");
            }
            finished();
        });
        Ok(message)
    }

    /// Ask the answer being written to stop; false if there is none.
    pub fn chat_stop(&self, id: &str) -> Result<bool> {
        self.store.conversation(id)?;
        let turn = self.chats.answering(id);
        if let Some(t) = &turn {
            t.stop.store(true, Ordering::SeqCst);
        }
        Ok(turn.is_some())
    }

    /// A new conversation continuing from `message` of conversation `id`. It starts read-only, and
    /// its first answer replays the messages in a new session.
    pub fn chat_fork(&self, id: &str, message: i64) -> Result<Conversation> {
        let from = self.store.conversation(id)?;
        let m = self.store.message(message)?;
        if m.conversation_id != from.id {
            return Err(ChatError::NotFound(format!("conversation {id} has no message {message}")).into());
        }
        if m.status == RUNNING {
            return Err(ChatError::Busy("that message is still being written".into()).into());
        }
        let title = format!("{} (fork)", from.title);
        let new = self.store.fork_conversation(&from, message, &title)?;
        self.store.conversation(&new)
    }

    /// Delete a conversation and its worktree. A branch with commits stays.
    pub fn chat_delete(self: &Arc<Self>, id: &str) -> Result<()> {
        let _claim = self.chat_claim(id)?;
        let c = self.store.conversation(id)?;
        if let (Some(ws), Some(branch)) = (&c.workspace, &c.branch) {
            let ws = Path::new(ws);
            let _g = self.git_lock.lock().unwrap();
            if gitops::is_worktree(ws) {
                self.chat_commit(&c, ws)?;
                if gitops::is_dirty(ws)? {
                    bail!(
                        "the conversation's worktree {} has uncommitted changes; commit or discard them first",
                        ws.display()
                    );
                }
            }
            gitops::remove_worktree(&self.root, ws)?;
            let unused = c.start_commit.as_deref().is_some_and(|start| {
                gitops::branch_exists(&self.root, branch) && gitops::is_ancestor(&self.root, branch, start)
            });
            if unused {
                gitops::delete_branch(&self.root, branch)?;
            }
        }
        self.store.delete_conversation(id)?;
        self.delete_artifacts(id);
        for kind in ["log", "context.md", "mcp.json", "title.log"] {
            let _ = std::fs::remove_file(self.chat_file(id, kind));
        }
        Ok(())
    }

    fn chat_file(&self, id: &str, kind: &str) -> PathBuf {
        state_dir(&self.root).join("logs").join(format!("chat-{id}.{kind}"))
    }

    /// Commit what is left in a conversation's worktree, if that is allowed.
    fn chat_commit(&self, c: &Conversation, ws: &Path) -> Result<()> {
        let Some(branch) = &c.branch else { return Ok(()) };
        if !self.cfg.agent.auto_commit || !gitops::is_dirty(ws)? {
            return Ok(());
        }
        if gitops::current_branch(ws).as_deref() != Some(branch.as_str()) {
            bail!("the worktree {} is no longer on branch {branch}: nothing was committed", ws.display());
        }
        gitops::commit_all(ws, &format!("Chat {}: {}", c.id, c.title))
    }

    fn chat_workspace(&self, c: &Conversation) -> Result<Workspace> {
        let work = self.cfg.work_root(&self.root);
        if c.allow_edits {
            let path = work.join(format!("chat-{}", c.id));
            let branch = branch_of(&c.id);
            let _g = self.git_lock.lock().unwrap();
            if !gitops::is_worktree(&path) {
                let (start, _) = self.integration_tip()?;
                gitops::add_worktree(&self.root, &path, &branch, &start).context("creating the chat worktree")?;
                self.store.set_chat_workspace(&c.id, &branch, &path.to_string_lossy(), &start)?;
            }
            if gitops::current_branch(&path).as_deref() != Some(branch.as_str()) {
                gitops::git(&path, &["checkout", "-q", &branch])
                    .with_context(|| format!("the chat worktree {} left its branch", path.display()))?;
            }
            return Ok(Workspace { path, scratch: false });
        }
        if provider::enforces_read_only(&self.cfg.agent.provider) {
            return Ok(Workspace { path: self.root.clone(), scratch: false });
        }
        // Without a read-only switch the CLI gets a copy, whose changes are discarded.
        let path = work.join(format!("chat-{}-ro", c.id));
        let _g = self.git_lock.lock().unwrap();
        let head = gitops::rev(&self.root, "HEAD")?;
        gitops::add_detached_worktree(&self.root, &path, &head).context("creating the read-only chat worktree")?;
        Ok(Workspace { path, scratch: true })
    }

    fn chat_model(&self, chosen: Option<&str>) -> Option<String> {
        let a = &self.cfg.agent;
        let model = chosen.map(str::to_string).or_else(|| Some(a.model.clone()).filter(|m| !m.trim().is_empty()));
        let model = match model.as_deref() {
            Some(AUTO) => automodel::choose(a, Some(Tier::Standard), 0, None, &self.quota(false)).model,
            _ => model,
        };
        // OpenCode without a configured model: one of its free models.
        model.or_else(|| (a.provider == "opencode").then(accounts::opencode_free_model).flatten())
    }

    /// Run the CLI until the message `user` of conversation `id` is answered in `answer`.
    fn chat_answer(&self, id: &str, user: i64, answer: i64, turn: &Turn) -> Result<(&'static str, Option<String>)> {
        let log = self.chat_file(id, "log");
        for attempt in 1.. {
            if turn.stop.load(Ordering::SeqCst) || self.stopping() {
                break;
            }
            let c = self.store.conversation(id)?;
            let ws = self.chat_workspace(&c)?;
            // Read again: creating the worktree records its branch.
            let c = self.store.conversation(id)?;
            let result = self.chat_attempt(&c, &ws.path, user, answer, turn, &log);
            let committed = {
                let _g = self.git_lock.lock().unwrap();
                match (ws.scratch, c.allow_edits) {
                    (true, _) => gitops::remove_worktree(&self.root, &ws.path),
                    (false, true) => self.chat_commit(&c, &ws.path),
                    _ => Ok(()),
                }
            };
            if let Err(e) = &committed {
                procs::log_line(&log, &format!("--- forgetrain: {e:#}"));
            }
            match result? {
                Attempt::Retry(why) if attempt < ATTEMPTS => {
                    procs::log_line(&log, &format!("--- forgetrain: trying again: {why}"));
                }
                Attempt::Retry(why) => return Ok((FAILED, Some(why))),
                Attempt::Ended(DONE, _) if committed.is_err() => {
                    return Ok((FAILED, committed.err().map(|e| format!("{e:#}"))));
                }
                Attempt::Ended(status, error) => return Ok((status, error)),
            }
        }
        Ok((STOPPED, self.stopping().then(|| "interrupted: the server is stopping".to_string())))
    }

    fn chat_attempt(
        &self,
        c: &Conversation,
        ws: &Path,
        user: i64,
        answer: i64,
        turn: &Turn,
        log: &Path,
    ) -> Result<Attempt> {
        let cfg = self.cfg.agent.clone();
        let provider = cfg.provider.as_str();
        let cwd = ws.to_string_lossy().into_owned();
        let mut resume = c.session_id.clone().filter(|_| {
            agent::resumable(provider)
                && c.session_provider.as_deref() == Some(provider)
                && c.session_cwd.as_deref() == Some(cwd.as_str())
        });
        // A session only exists for the account it was started with.
        let mut account: Option<(Account, Usage)> = None;
        if resume.is_some()
            && let Some(id) = &c.session_account
        {
            account = Accounts::open_default()?.available(provider, id)?;
            if account.is_none() {
                resume = None;
            }
        }
        if resume.is_none() {
            self.store.set_chat_session(&c.id, None)?;
            if accounts::ACCOUNT_PROVIDERS.contains(&provider) {
                match Accounts::open_default()?.pick(provider)? {
                    Pick::Default => {}
                    Pick::Chosen(chosen) => account = Some(*chosen),
                    Pick::Exhausted(why) => return Ok(Attempt::Ended(FAILED, Some(why))),
                }
            }
        }

        let messages = self.store.messages(&c.id)?;
        let at = messages.iter().position(|m| m.id == user).context("the message to answer is gone")?;
        let context = self.chat_context(c)?;
        let context_file = self.chat_file(&c.id, "context.md");
        std::fs::create_dir_all(context_file.parent().context("no log directory")?)?;
        let mut prompt = match resume {
            // Claude Code gets the context again with every run; others hear what was decided here.
            Some(_) if provider != "claude" => {
                format!("{}{}", self.chat_decisions(&c.id)?, messages[at].content)
            }
            Some(_) => messages[at].content.clone(),
            None => context::replay(&messages[..at], &messages[at].content),
        };
        let exe = std::env::current_exe().context("finding this program")?.to_string_lossy().into_owned();
        let root = self.root.to_string_lossy().into_owned();
        let mcp_file = self.chat_file(&c.id, "mcp.json");
        if provider == "claude" {
            std::fs::write(&context_file, &context)?;
            std::fs::write(&mcp_file, provider::mcp_config(&exe, &root, &c.id).to_string())?;
        } else if resume.is_none() {
            prompt = format!("{context}\n---\n\n{prompt}");
        }

        let new_session = uuid::Uuid::new_v4().to_string();
        let model = self.chat_model(c.model.as_deref());
        let cap = self.cfg.chat.max_budget_usd;
        let budget_usd = (cap > 0.0).then(|| (cap - c.cost_usd).max(0.0));
        if budget_usd.is_some_and(|left| left <= 0.0) {
            return Ok(Attempt::Ended(FAILED, Some("chat budget exhausted".into())));
        }
        let limits = RunLimits { model: model.clone(), budget_usd, resume: None };
        let session = resume.as_deref().map_or(Session::New(&new_session), Session::Resume);
        let run = Invocation {
            allow_edits: c.allow_edits,
            session,
            context_file: &context_file,
            mcp_file: &mcp_file,
            exe: &exe,
            root: &root,
            conversation: &c.id,
        };
        let args = provider::args(&cfg, &run, &limits);
        let spec = self.chat_spec(&cfg, ws, log, args, &prompt, &limits, account.as_ref().map(|(a, _)| a), &c.id)?;

        let account_name = account.as_ref().map(|(a, _)| a.name.as_str());
        let account_id = account.as_ref().map(|(a, _)| a.id.as_str());
        let _running = account.as_ref().map(|(a, _)| accounts::RunGuard::new(&a.id));
        self.store.set_chat_run(&c.id, answer, provider, model.as_deref(), account_name)?;
        procs::log_line(log, &format!("\n=== forgetrain: chat message {answer} {} ===", crate::store::now()));
        procs::log_line(log, &format!("--- agent: {} {:?}", Path::new(&spec.program).display(), spec.args));
        let offset = std::fs::metadata(log).map(|m| m.len()).unwrap_or(0);
        let mut parser = Parser::new(provider);
        let session = |id: &str| {
            let s = SessionRef { id, provider, account: account_id, cwd: &cwd };
            self.store.set_chat_session(&c.id, Some(&s))
        };
        let ran = self.chat_run(spec, offset, answer, turn, &mut parser, &session)?;

        let mut result = agent::parse_result(&ran.output);
        let estimated = result.as_ref().is_some_and(|r| r.subtype.as_deref() == Some(agent::INCOMPLETE));
        // A resumed Claude session reports the cost of all of it: only what this run added counts.
        if provider == "claude" {
            let before = if resume.is_some() { c.session_reported_usd } else { 0.0 };
            let mut reported = before;
            if let Some(r) = result.as_mut().filter(|_| !estimated)
                && let Some(total) = r.cost_usd
            {
                if total >= before {
                    r.cost_usd = Some(total - before);
                }
                reported = total;
            }
            self.store.set_chat_session_cost(&c.id, reported)?;
        }
        let report = agent::take_usage_report(provider, log);
        let tokens = report.as_deref().and_then(agent::parse_tokens).or_else(|| agent::parse_tokens(&ran.output));
        let cost = result.as_ref().and_then(|r| r.cost_usd);
        self.store.add_chat_usage(&c.id, Some(answer), model.as_deref(), cost, tokens)?;
        if let Some((a, _)) = &account {
            self.chat_account_used(a, &c.id, model.as_deref(), tokens, cost, log);
        }

        if ran.outcome == Outcome::Cancelled {
            let why = self.stopping().then(|| "interrupted: the server is stopping".to_string());
            return Ok(Attempt::Ended(STOPPED, why));
        }
        let reported_error = result.as_ref().filter(|r| r.is_error);
        let succeeded = ran.outcome == Outcome::Exited(Some(0)) && reported_error.is_none() && parser.error.is_none();
        // CLIs that do not stream give their answer at the end.
        if parser.content.is_empty() {
            let mut out = vec![];
            let text = result.as_ref().filter(|r| !r.is_error).and_then(|r| r.text.clone());
            let text = text
                .or_else(|| split::unwrap_message(&ran.output))
                .or_else(|| (succeeded && !provider::enforces_read_only(provider)).then(|| plain_output(&ran.output)));
            if let Some(text) = text.filter(|t| succeeded && !t.trim().is_empty()) {
                parser.text(text.trim(), true, &mut out);
                out.into_iter().for_each(|e| turn.publish(e));
            }
        }
        self.store.save_answer(answer, &parser.content, &parser.tools)?;
        if succeeded {
            return Ok(match parser.is_empty() {
                true => Attempt::Ended(FAILED, Some("the agent gave no answer".into())),
                false => Attempt::Ended(DONE, None),
            });
        }
        if resume.is_some() && parser.is_empty() && provider::session_missing(&ran.output) {
            self.store.set_chat_session(&c.id, None)?;
            return Ok(Attempt::Retry("the session of the conversation no longer exists".into()));
        }
        let exited = matches!(ran.outcome, Outcome::Exited(_));
        if let Some(said) = agent::usage_limit_error(provider, &ran.output, result.as_ref(), exited) {
            let said: String = said.chars().take(160).collect();
            let Some((a, u)) = &account else {
                return Ok(Attempt::Ended(FAILED, Some(format!("usage limit reached: {said}"))));
            };
            Accounts::open_default()?.block(&a.id, blocked_until(u), &said)?;
            let why = format!("account '{}' hit its usage limit ({said})", a.name);
            // Nothing of an answer yet: another account can give it.
            return Ok(match parser.is_empty() {
                true => Attempt::Retry(why),
                false => Attempt::Ended(FAILED, Some(why)),
            });
        }
        let error = match &ran.outcome {
            Outcome::TimedOut => format!("the agent timed out after {} minutes", cfg.timeout_minutes),
            _ if reported_error.is_some_and(|r| r.subtype.as_deref() == Some("error_max_budget_usd")) => {
                "chat budget exhausted".to_string()
            }
            outcome => parser
                .error
                .clone()
                .or_else(|| reported_error.and_then(|r| r.text.clone().or_else(|| r.subtype.clone())))
                .unwrap_or_else(|| {
                    let code = match outcome {
                        Outcome::Exited(Some(code)) => code.to_string(),
                        _ => "unknown".into(),
                    };
                    let last = ran.output.lines().rev().map(str::trim).find(|l| !l.is_empty() && !l.starts_with('{'));
                    format!("the agent failed (exit code {code}){}", last.map(|l| format!(": {l}")).unwrap_or_default())
                }),
        };
        Ok(Attempt::Ended(FAILED, Some(error.chars().take(1000).collect())))
    }

    /// The process of a run: the CLI of `cfg` with `args`, on `account`.
    #[allow(clippy::too_many_arguments)]
    fn chat_spec(
        &self,
        cfg: &AgentConfig,
        ws: &Path,
        log: &Path,
        args: Vec<String>,
        prompt: &str,
        limits: &RunLimits,
        account: Option<&Account>,
        conversation: &str,
    ) -> Result<Spec> {
        let exe = agent::resolve(cfg, &self.root)?;
        let mut spec = Spec::new(exe, ws, log);
        spec.args = args.into_iter().map(|a| a.replace(agent::PROMPT_ARG, prompt).into()).collect();
        spec.stdin = Some(provider::stdin(&cfg.provider, prompt));
        spec.env = vec![
            ("FORGETRAIN_CHAT_ID".into(), conversation.into()),
            ("FORGETRAIN_WORKSPACE".into(), ws.to_string_lossy().into_owned()),
            ("FORGETRAIN_MODEL".into(), limits.model.clone().unwrap_or_default()),
            ("FORGETRAIN_BUDGET_USD".into(), limits.budget_usd.map(|b| format!("{b:.4}")).unwrap_or_default()),
        ];
        // Avoid nested-session detection when the server was started from inside an agent session.
        spec.env_remove = vec!["CLAUDECODE".into(), "CLAUDE_CODE_ENTRYPOINT".into()];
        if cfg.provider == "copilot" {
            spec.env_remove.push("COPILOT_ALLOW_ALL".into());
        }
        spec.env.extend(self.cfg.project.env.iter().map(|(k, v)| (k.clone(), v.clone())));
        match account {
            Some(a) => {
                spec.env_remove.extend(accounts::env_remove_for(a));
                spec.env.extend(accounts::env_for(a));
                spec.args.splice(0..0, accounts::args_for(a).into_iter().map(Into::into));
            }
            None => spec.env_remove.extend(accounts::env_remove_default(&cfg.provider)),
        }
        if let Some(file) = agent::usage_file(&cfg.provider, log) {
            let _ = std::fs::remove_file(&file);
            spec.args.extend(["--usage-output-file".into(), file.into()]);
        }
        if cfg.timeout_minutes > 0 {
            spec.timeout = Some(Duration::from_secs(cfg.timeout_minutes * 60));
        }
        Ok(spec)
    }

    /// Run `spec`, following its log: what the parser finds is published and saved as it arrives,
    /// and the session is recorded as soon as it is named.
    fn chat_run(
        &self,
        spec: Spec,
        offset: u64,
        answer: i64,
        turn: &Turn,
        parser: &mut Parser,
        session: &dyn Fn(&str) -> Result<()>,
    ) -> Result<Ran> {
        let log = spec.log.clone();
        let stop = || turn.stop.load(Ordering::SeqCst) || self.stopping();
        let outcome = std::thread::scope(|scope| {
            let child = scope.spawn(|| procs::run(spec, &stop));
            let (mut next, mut pending) = (offset, String::new());
            let (mut named, mut saved, mut unsaved) = (None, Instant::now(), false);
            loop {
                // Checked before reading, so that nothing written before the end is missed.
                let ended = child.is_finished();
                let chunk = procs::read_from(&log, next, u64::MAX / 2);
                next = chunk.next;
                pending.push_str(&chunk.text);
                let complete = if ended { pending.len() } else { pending.rfind('\n').map_or(0, |at| at + 1) };
                let mut tool = false;
                for line in pending.drain(..complete).collect::<String>().lines() {
                    for event in parser.line(line) {
                        tool |= !matches!(event, ChatEvent::Delta { .. });
                        unsaved = true;
                        turn.publish(event);
                    }
                }
                // Saving is best effort here: the whole answer is saved again at the end.
                if parser.session_id != named {
                    named = parser.session_id.clone();
                    if let Some(id) = &named {
                        let _ = session(id);
                    }
                }
                if unsaved && (tool || saved.elapsed() >= Duration::from_secs(1)) {
                    let _ = self.store.save_answer(answer, &parser.content, &parser.tools);
                    (saved, unsaved) = (Instant::now(), false);
                }
                if ended {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            child.join().map_err(|_| anyhow!("running the agent failed"))?
        })?;
        let output = procs::read_from(&log, offset, u64::MAX / 2).text;
        Ok(Ran { outcome, output })
    }

    fn chat_account_used(
        &self,
        a: &Account,
        conversation: &str,
        model: Option<&str>,
        tokens: Option<u64>,
        cost: Option<f64>,
        log: &Path,
    ) {
        let project = self.root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let recorded = Accounts::open_default().and_then(|s| {
            let task = format!("chat-{conversation}");
            s.record(&a.id, &project, &task, model.unwrap_or(""), tokens.unwrap_or(0), cost.unwrap_or(0.0))?;
            s.check_in_background(a);
            Ok(())
        });
        if let Err(e) = recorded {
            procs::log_line(log, &format!("--- forgetrain: could not record account usage: {e:#}"));
        }
    }

    /// Name a conversation after its first message with the cheap model, in the background. It
    /// keeps its provisional title if that fails.
    fn chat_name(self: &Arc<Self>, id: &str, message: &str) {
        let me = Arc::clone(self);
        let (id, message) = (id.to_string(), message.to_string());
        self.chats.naming.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(move || {
            if let Err(e) = me.chat_title(&id, &message) {
                procs::log_line(&me.chat_file(&id, "title.log"), &format!("--- forgetrain: no title: {e:#}"));
            }
            me.chats.naming.fetch_sub(1, Ordering::SeqCst);
        });
    }

    fn chat_title(&self, id: &str, message: &str) -> Result<()> {
        let provider = self.cfg.agent.provider.clone();
        let cfg = provider::title_config(&self.cfg.agent);
        // The simple tier of the automatic choice: the cheap model the user can change.
        let model = automodel::tier_model(&self.cfg.agent, Tier::Simple)
            .or_else(|| agent::cheap_model(&provider).map(str::to_string))
            .or_else(|| (provider == "opencode").then(accounts::opencode_free_model).flatten());
        let cap = self.cfg.chat.max_budget_usd;
        let spent = self.store.conversation(id)?.cost_usd;
        let budget = if cap > 0.0 { (cap - spent).min(TITLE_BUDGET_USD) } else { TITLE_BUDGET_USD };
        if budget <= 0.0 {
            return Ok(());
        }
        let limits = RunLimits { model: model.clone(), budget_usd: Some(budget), resume: None };
        let account = match accounts::ACCOUNT_PROVIDERS.contains(&provider.as_str()) {
            true => match Accounts::open_default()?.pick(&provider)? {
                Pick::Default => None,
                Pick::Chosen(c) => Some(c.0),
                Pick::Exhausted(why) => bail!("{why}"),
            },
            false => None,
        };
        let start: String = message.chars().take(2000).collect();
        let prompt = format!(
            "You are naming a chat conversation. Answer with only a title of at most six words for a conversation \
             that starts with the message below, in its language, without quotes. Do not answer the message and \
             do not use any tool.\n\nMessage:\n{start}\n"
        );
        // An empty directory: the model needs nothing of the project.
        let dir = std::env::temp_dir().join(format!("forgetrain-title-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let log = self.chat_file(id, "title.log");
        let run = (|| {
            let args = agent::effective_args(&cfg, &limits);
            let mut spec = self.chat_spec(&cfg, &dir, &log, args, &prompt, &limits, account.as_ref(), id)?;
            spec.stdin = Some(prompt.clone());
            spec.timeout = Some(Duration::from_secs(120));
            procs::log_line(&log, &format!("=== forgetrain: naming {} ===", crate::store::now()));
            let offset = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
            let outcome = procs::run(spec, &|| self.stopping())?;
            let output = procs::read_from(&log, offset, u64::MAX / 2).text;
            Ok::<_, anyhow::Error>(Ran { outcome, output })
        })();
        let _ = std::fs::remove_dir_all(&dir);
        let ran = run?;
        let result = agent::parse_result(&ran.output);
        let report = agent::take_usage_report(&provider, &log);
        let tokens = report.as_deref().and_then(agent::parse_tokens).or_else(|| agent::parse_tokens(&ran.output));
        let cost = result.as_ref().and_then(|r| r.cost_usd);
        self.store.add_chat_usage(id, None, model.as_deref(), cost, tokens)?;
        if let Some(a) = &account {
            self.chat_account_used(a, id, model.as_deref(), tokens, cost, &log);
        }
        if ran.outcome != Outcome::Exited(Some(0)) || result.as_ref().is_some_and(|r| r.is_error) {
            bail!("the agent failed");
        }
        let mut parser = Parser::new(&provider);
        ran.output.lines().for_each(|l| drop(parser.line(l)));
        let said = result
            .and_then(|r| r.text)
            .or_else(|| Some(parser.content).filter(|t| !t.is_empty()))
            .or_else(|| split::unwrap_message(&ran.output))
            .or_else(|| (!provider::enforces_read_only(&provider)).then(|| plain_output(&ran.output)));
        let title = said.as_deref().and_then(title_of).context("the agent gave no title")?;
        self.store.set_generated_title(id, &title)
    }
}

/// The output of a CLI that answers in plain text, without ForgeTrain's own lines.
fn plain_output(output: &str) -> String {
    output.lines().filter(|l| !l.starts_with("--- ") && !l.starts_with("=== ")).collect::<Vec<_>>().join("\n")
}

/// When an account that hit its limit has usage again: when its fullest window resets, else in an
/// hour.
fn blocked_until(u: &Usage) -> chrono::DateTime<chrono::Utc> {
    [u.five_hour.as_ref(), u.weekly.as_ref()]
        .into_iter()
        .flatten()
        .filter(|w| w.used_pct >= 90.0)
        .filter_map(|w| w.resets_at.as_deref().and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()))
        .map(|t| t.with_timezone(&chrono::Utc))
        .min()
        .unwrap_or_else(|| chrono::Utc::now() + chrono::Duration::hours(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_are_one_short_line() {
        assert_eq!(title_of("\n  \"Fix the login.\"\nmore").as_deref(), Some("Fix the login"));
        assert_eq!(title_of("**Queue status**").as_deref(), Some("Queue status"));
        assert_eq!(title_of(&"word ".repeat(40)).unwrap().chars().count(), TITLE_MAX + 2);
        assert_eq!(title_of(" \n \"\" "), None);
    }

    #[test]
    fn files_are_matched_by_name_first() {
        let files = ["docs/server.md", "src/server.rs", "src/server/chat.rs", "src/observer.rs", "README.md"];
        let found = |q| matching_files(files.into_iter(), q);
        assert_eq!(found("serve"), ["src/server.rs", "docs/server.md", "src/observer.rs", "src/server/chat.rs"]);
        assert_eq!(found("SRVCHAT"), ["src/server/chat.rs"]);
        assert_eq!(found("").len(), files.len());
        assert!(found("nothing").is_empty());
    }

    #[test]
    fn model_names_cannot_be_options() {
        assert_eq!(model_name(Some(" opus ")).unwrap().as_deref(), Some("opus"));
        assert_eq!(model_name(Some("")).unwrap(), None);
        assert!(model_name(Some("--yolo")).is_err() && model_name(Some("a b")).is_err());
    }
}
