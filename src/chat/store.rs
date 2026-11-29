//! Conversations and their messages, kept in the project database (the tables are created with the
//! rest of the schema, in [`crate::store`]).

use super::ChatError;
use crate::store::{Store, now, short_id};
use anyhow::Result;
use rusqlite::{OptionalExtension, Row, TransactionBehavior, params};
use serde::Serialize;
use serde_json::Value;

/// A message being answered.
pub const RUNNING: &str = "running";
pub const DONE: &str = "done";
/// Stopped by the user or by the server going away; what had arrived is kept.
pub const STOPPED: &str = "stopped";
pub const FAILED: &str = "error";

#[derive(Debug, Clone, Default, Serialize)]
pub struct Conversation {
    pub id: String,
    pub title: String,
    /// The title is still the provisional one: the generated one may replace it.
    #[serde(skip)]
    pub title_auto: bool,
    pub created_at: String,
    pub updated_at: String,
    /// Provider, model and account of the latest answer.
    pub provider: Option<String>,
    pub run_model: Option<String>,
    pub account: Option<String>,
    /// Model chosen for this conversation; None follows `agent.model`.
    pub model: Option<String>,
    /// Session of the provider's CLI that the next message continues.
    pub session_id: Option<String>,
    /// Provider, account id and directory the session belongs to: it only resumes there.
    #[serde(skip)]
    pub session_provider: Option<String>,
    #[serde(skip)]
    pub session_account: Option<String>,
    #[serde(skip)]
    pub session_cwd: Option<String>,
    /// Cost the session reported so far (a resumed Claude session reports all of it).
    #[serde(skip)]
    pub session_reported_usd: f64,
    pub cost_usd: f64,
    pub tokens: i64,
    pub archived: bool,
    pub pinned: bool,
    /// The agent may change files, in the conversation's own worktree.
    pub allow_edits: bool,
    pub branch: Option<String>,
    pub workspace: Option<String>,
    /// Commit the branch was created from.
    #[serde(skip)]
    pub start_commit: Option<String>,
    /// Conversation and message this one was forked from.
    pub forked_from: Option<String>,
    pub forked_message: Option<i64>,
    pub messages: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Message {
    pub id: i64,
    pub conversation_id: String,
    /// user | assistant
    pub role: String,
    pub content: String,
    /// Tools the agent called while answering: `{id, name, input, result, is_error}`.
    pub tool_events: Vec<ToolEvent>,
    /// running | done | stopped | error
    pub status: String,
    pub error: Option<String>,
    pub model: Option<String>,
    pub account: Option<String>,
    pub cost_usd: Option<f64>,
    pub tokens: Option<i64>,
    pub created_at: String,
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, serde::Deserialize)]
#[serde(default)]
pub struct ToolEvent {
    pub id: String,
    pub name: String,
    pub input: Value,
    /// None until the tool answered.
    pub result: Option<String>,
    pub is_error: bool,
}

/// The session of a conversation, as its CLI reported it.
pub struct SessionRef<'a> {
    pub id: &'a str,
    pub provider: &'a str,
    pub account: Option<&'a str>,
    pub cwd: &'a str,
}

const COLUMNS: &str = "id,title,title_auto,created_at,updated_at,provider,run_model,account,model,session_id,\
    session_provider,session_account,session_cwd,session_reported_usd,cost_usd,tokens,archived,pinned,allow_edits,\
    branch,workspace,start_commit,forked_from,forked_message,\
    (SELECT COUNT(*) FROM messages m WHERE m.conversation_id=conversations.id)";

const MESSAGE_COLUMNS: &str =
    "id,conversation_id,role,content,tool_events,status,error,model,account,cost_usd,tokens,created_at,finished_at";

fn map_conversation(r: &Row<'_>) -> rusqlite::Result<Conversation> {
    Ok(Conversation {
        id: r.get(0)?,
        title: r.get(1)?,
        title_auto: r.get(2)?,
        created_at: r.get(3)?,
        updated_at: r.get(4)?,
        provider: r.get(5)?,
        run_model: r.get(6)?,
        account: r.get(7)?,
        model: r.get(8)?,
        session_id: r.get(9)?,
        session_provider: r.get(10)?,
        session_account: r.get(11)?,
        session_cwd: r.get(12)?,
        session_reported_usd: r.get(13)?,
        cost_usd: r.get(14)?,
        tokens: r.get(15)?,
        archived: r.get(16)?,
        pinned: r.get(17)?,
        allow_edits: r.get(18)?,
        branch: r.get(19)?,
        workspace: r.get(20)?,
        start_commit: r.get(21)?,
        forked_from: r.get(22)?,
        forked_message: r.get(23)?,
        messages: r.get(24)?,
    })
}

fn map_message(r: &Row<'_>) -> rusqlite::Result<Message> {
    let tools: Option<String> = r.get(4)?;
    Ok(Message {
        id: r.get(0)?,
        conversation_id: r.get(1)?,
        role: r.get(2)?,
        content: r.get(3)?,
        tool_events: tools.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default(),
        status: r.get(5)?,
        error: r.get(6)?,
        model: r.get(7)?,
        account: r.get(8)?,
        cost_usd: r.get(9)?,
        tokens: r.get(10)?,
        created_at: r.get(11)?,
        finished_at: r.get(12)?,
    })
}

impl Store {
    pub fn create_conversation(&self, title: &str, auto: bool, model: Option<&str>, edits: bool) -> Result<String> {
        let id = short_id();
        self.conn()?.execute(
            "INSERT INTO conversations(id,title,title_auto,model,allow_edits,created_at,updated_at)
             VALUES(?1,?2,?3,?4,?5,?6,?6)",
            params![id, title, auto, model, edits, now()],
        )?;
        Ok(id)
    }

    /// Pinned conversations first, then the most recently used; archived ones only with `archived`.
    pub fn conversations(&self, archived: bool) -> Result<Vec<Conversation>> {
        let c = self.conn()?;
        let mut q = c.prepare(&format!(
            "SELECT {COLUMNS} FROM conversations WHERE archived=?1 ORDER BY pinned DESC, updated_at DESC, rowid DESC"
        ))?;
        let rows = q.query_map([archived], map_conversation)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn conversation(&self, id: &str) -> Result<Conversation> {
        let sql = format!("SELECT {COLUMNS} FROM conversations WHERE id=?1");
        self.conn()?
            .query_row(&sql, [id], map_conversation)
            .optional()?
            .ok_or_else(|| ChatError::NotFound(format!("unknown conversation '{id}'")).into())
    }

    pub fn messages(&self, conversation: &str) -> Result<Vec<Message>> {
        let c = self.conn()?;
        let mut q =
            c.prepare(&format!("SELECT {MESSAGE_COLUMNS} FROM messages WHERE conversation_id=?1 ORDER BY id"))?;
        let rows = q.query_map([conversation], map_message)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn message(&self, id: i64) -> Result<Message> {
        let sql = format!("SELECT {MESSAGE_COLUMNS} FROM messages WHERE id=?1");
        self.conn()?
            .query_row(&sql, [id], map_message)
            .optional()?
            .ok_or_else(|| ChatError::NotFound(format!("unknown message {id}")).into())
    }

    pub fn add_message(&self, conversation: &str, role: &str, content: &str, status: &str) -> Result<i64> {
        let c = self.conn()?;
        let stamp = now();
        c.execute(
            "INSERT INTO messages(conversation_id,role,content,status,created_at) VALUES(?1,?2,?3,?4,?5)",
            params![conversation, role, content, status, stamp],
        )?;
        let id = c.last_insert_rowid();
        c.execute("UPDATE conversations SET updated_at=?2 WHERE id=?1", params![conversation, stamp])?;
        Ok(id)
    }

    /// Change what a message says.
    pub fn set_message_content(&self, id: i64, content: &str) -> Result<()> {
        self.conn()?.execute("UPDATE messages SET content=?2 WHERE id=?1", params![id, content])?;
        Ok(())
    }

    /// What has arrived of an answer.
    pub fn save_answer(&self, id: i64, content: &str, tools: &[ToolEvent]) -> Result<()> {
        self.conn()?.execute(
            "UPDATE messages SET content=?2, tool_events=?3 WHERE id=?1",
            params![id, content, serde_json::to_string(tools)?],
        )?;
        Ok(())
    }

    pub fn finish_message(&self, id: i64, status: &str, error: Option<&str>) -> Result<()> {
        let c = self.conn()?;
        let stamp = now();
        c.execute(
            "UPDATE messages SET status=?2, error=?3, finished_at=?4 WHERE id=?1",
            params![id, status, error, stamp],
        )?;
        c.execute(
            "UPDATE conversations SET updated_at=?2 WHERE id=(SELECT conversation_id FROM messages WHERE id=?1)",
            params![id, stamp],
        )?;
        Ok(())
    }

    /// Record what an answer runs on.
    pub fn set_chat_run(
        &self,
        conversation: &str,
        message: i64,
        provider: &str,
        model: Option<&str>,
        account: Option<&str>,
    ) -> Result<()> {
        let c = self.conn()?;
        c.execute(
            "UPDATE conversations SET provider=?2, run_model=?3, account=?4 WHERE id=?1",
            params![conversation, provider, model, account],
        )?;
        c.execute("UPDATE messages SET model=?2, account=?3 WHERE id=?1", params![message, model, account])?;
        Ok(())
    }

    /// Count what a run for a conversation used, also against the daily budget (`message`: the
    /// answer it produced; None for other runs, such as naming the conversation).
    pub fn add_chat_usage(
        &self,
        conversation: &str,
        message: Option<i64>,
        model: Option<&str>,
        cost: Option<f64>,
        tokens: Option<u64>,
    ) -> Result<()> {
        let mut c = self.conn()?;
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let tokens = tokens.map(|t| i64::try_from(t).unwrap_or(i64::MAX));
        if let Some(cost) = cost {
            tx.execute(
                "INSERT INTO costs(task_id,attempt,model,cost_usd,created_at) VALUES(?1,?2,?3,?4,?5)",
                params![format!("chat-{conversation}"), message.unwrap_or(0), model, cost, now()],
            )?;
        }
        tx.execute(
            "UPDATE conversations SET cost_usd=cost_usd+?2, tokens=tokens+?3 WHERE id=?1",
            params![conversation, cost.unwrap_or(0.0), tokens.unwrap_or(0)],
        )?;
        if let Some(m) = message {
            // Several runs may answer one message (an account that hit its limit).
            tx.execute(
                "UPDATE messages SET
                    cost_usd=CASE WHEN ?2 IS NULL THEN cost_usd ELSE COALESCE(cost_usd,0)+?2 END,
                    tokens=CASE WHEN ?3 IS NULL THEN tokens ELSE COALESCE(tokens,0)+?3 END
                 WHERE id=?1",
                params![m, cost, tokens],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn set_chat_session(&self, conversation: &str, session: Option<&SessionRef>) -> Result<()> {
        let c = self.conn()?;
        match session {
            // The reported cost belongs to the session: another one starts from zero.
            Some(s) => c.execute(
                "UPDATE conversations SET
                    session_reported_usd=CASE WHEN session_id IS ?2 THEN session_reported_usd ELSE 0 END,
                    session_id=?2, session_provider=?3, session_account=?4, session_cwd=?5
                 WHERE id=?1",
                params![conversation, s.id, s.provider, s.account, s.cwd],
            )?,
            None => c.execute(
                "UPDATE conversations SET session_id=NULL, session_provider=NULL, session_account=NULL,
                    session_cwd=NULL, session_reported_usd=0 WHERE id=?1",
                [conversation],
            )?,
        };
        Ok(())
    }

    pub fn set_chat_session_cost(&self, conversation: &str, reported: f64) -> Result<()> {
        self.conn()?
            .execute("UPDATE conversations SET session_reported_usd=?2 WHERE id=?1", params![conversation, reported])?;
        Ok(())
    }

    /// Change what the user may change; None leaves a field as it is.
    pub fn update_conversation(&self, id: &str, change: &super::Change) -> Result<()> {
        let mut c = self.conn()?;
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(title) = &change.title {
            tx.execute(
                "UPDATE conversations SET title=?2, title_auto=0, updated_at=?3 WHERE id=?1",
                params![id, title, now()],
            )?;
        }
        if let Some(model) = &change.model {
            tx.execute("UPDATE conversations SET model=?2 WHERE id=?1", params![id, model])?;
        }
        for (column, value) in
            [("archived", change.archived), ("pinned", change.pinned), ("allow_edits", change.allow_edits)]
        {
            if let Some(v) = value {
                tx.execute(&format!("UPDATE conversations SET {column}=?2 WHERE id=?1"), params![id, v])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The provisional title of a new conversation, from its first message.
    pub fn set_provisional_title(&self, id: &str, title: &str) -> Result<()> {
        self.conn()?.execute("UPDATE conversations SET title=?2 WHERE id=?1 AND title_auto=1", params![id, title])?;
        Ok(())
    }

    /// The generated title, unless the user named the conversation meanwhile.
    pub fn set_generated_title(&self, id: &str, title: &str) -> Result<()> {
        self.conn()?.execute(
            "UPDATE conversations SET title=?2, title_auto=0 WHERE id=?1 AND title_auto=1",
            params![id, title],
        )?;
        Ok(())
    }

    pub fn set_chat_workspace(&self, id: &str, branch: &str, workspace: &str, start: &str) -> Result<()> {
        self.conn()?.execute(
            "UPDATE conversations SET branch=?2, workspace=?3, start_commit=COALESCE(start_commit,?4) WHERE id=?1",
            params![id, branch, workspace, start],
        )?;
        Ok(())
    }

    /// Remove the messages after `message`; what they proposed can no longer be confirmed.
    pub fn truncate_conversation(&self, conversation: &str, message: i64) -> Result<()> {
        self.conn()?.execute(
            "UPDATE chat_actions SET status='rejected', error='the answer proposing it was replaced', decided_at=?3
             WHERE conversation_id=?1 AND message_id>?2 AND status='pending'",
            params![conversation, message, now()],
        )?;
        self.conn()?
            .execute("DELETE FROM messages WHERE conversation_id=?1 AND id>?2", params![conversation, message])?;
        Ok(())
    }

    /// A new conversation with the messages of `from` up to `message`.
    pub fn fork_conversation(&self, from: &Conversation, message: i64, title: &str) -> Result<String> {
        let id = short_id();
        let stamp = now();
        let mut c = self.conn()?;
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO conversations(id,title,title_auto,model,forked_from,forked_message,created_at,updated_at)
             VALUES(?1,?2,0,?3,?4,?5,?6,?6)",
            params![id, title, from.model, from.id, message, stamp],
        )?;
        // Costs stay with the conversation that spent them.
        tx.execute(
            "INSERT INTO messages(conversation_id,role,content,tool_events,status,error,model,account,created_at,
                finished_at)
             SELECT ?1,role,content,tool_events,status,error,model,account,created_at,finished_at
             FROM messages WHERE conversation_id=?2 AND id<=?3 ORDER BY id",
            params![id, from.id, message],
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub fn delete_conversation(&self, id: &str) -> Result<()> {
        let mut c = self.conn()?;
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM messages WHERE conversation_id=?1", [id])?;
        tx.execute("DELETE FROM chat_actions WHERE conversation_id=?1", [id])?;
        tx.execute(
            "DELETE FROM artifact_versions WHERE artifact_id IN (SELECT id FROM artifacts WHERE conversation_id=?1)",
            [id],
        )?;
        tx.execute("DELETE FROM artifacts WHERE conversation_id=?1", [id])?;
        tx.execute("DELETE FROM conversations WHERE id=?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    /// Close the answers a server that went away left unfinished.
    pub fn recover_chats(&self) -> Result<usize> {
        self.conn()?.execute(
            "UPDATE chat_actions SET status='error', error='interrupted by a server restart', decided_at=?1
             WHERE status='applying'",
            [now()],
        )?;
        Ok(self.conn()?.execute(
            "UPDATE messages SET status=?1, error='interrupted by a server restart', finished_at=?2 WHERE status=?3",
            params![STOPPED, now(), RUNNING],
        )?)
    }
}
