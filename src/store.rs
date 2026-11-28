use anyhow::{Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const STATUSES: &[&str] =
    &["backlog", "ready", "running", "completed", "integrable", "merged", "no_change", "failed", "cancelled"];

pub fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_string()
}

#[derive(Debug, Clone, Serialize)]
pub struct Task {
    pub id: String,
    pub title: String,
    pub description: String,
    pub status: String,
    pub branch: Option<String>,
    pub workspace: Option<String>,
    pub head_commit: Option<String>,
    pub train_id: Option<String>,
    pub attempts: i64,
    pub last_error: Option<String>,
    pub cancel_requested: bool,
    pub created_at: String,
    pub updated_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    /// Commit the task branch was created from (the base or an unlanded candidate).
    pub start_commit: Option<String>,
    /// Connector the task was imported from, with the ticket id and URL there.
    pub source: Option<String>,
    pub ext_id: Option<String>,
    pub ext_url: Option<String>,
    /// Model for this task (overrides routes and agent.model).
    pub model: Option<String>,
    /// Spending limit over all attempts (USD; overrides routes and agent.max_budget_usd).
    pub max_budget_usd: Option<f64>,
    pub labels: Vec<String>,
    /// Agent cost reported so far, summed over attempts (USD).
    pub cost_usd: f64,
    /// Agent account used by the latest attempt (see `forgetrain account`).
    pub account: Option<String>,
    /// Scheduling priority: lower runs first; tasks without one run after prioritized ones.
    pub priority: Option<i64>,
}

/// A pending progress report for a ticket connector.
#[derive(Debug, Clone, Serialize)]
pub struct OutboxItem {
    pub id: i64,
    pub task_id: String,
    pub event: String,
    pub train_id: Option<String>,
    pub attempts: i64,
    pub last_error: Option<String>,
    pub created_at: String,
}

/// Event reported to ticket connectors when a task enters `status`.
pub fn report_event(status: &str) -> Option<&'static str> {
    match status {
        "running" => Some("started"),
        "completed" => Some("completed"),
        "integrable" => Some("integrable"),
        "merged" => Some("merged"),
        "no_change" => Some("no_change"),
        "failed" => Some("failed"),
        "cancelled" => Some("cancelled"),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Train {
    pub id: String,
    pub branch: String,
    pub status: String,
    pub base_commit: String,
    /// Train this one was stacked on (chained trains).
    pub parent: Option<String>,
    pub head_commit: Option<String>,
    pub accepted: Vec<String>,
    pub rejected: Vec<String>,
    pub pr_url: Option<String>,
    pub details: String,
    pub created_at: String,
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub id: i64,
    pub task_id: Option<String>,
    pub train_id: Option<String>,
    pub kind: String,
    pub details: String,
    pub created_at: String,
}

/// Valid manual/automatic task state changes.
pub fn transition_allowed(from: &str, to: &str) -> bool {
    matches!(
        (from, to),
        ("backlog", "ready")
            | ("backlog", "cancelled")
            | ("ready", "backlog")
            | ("ready", "running")
            | ("ready", "cancelled")
            | ("running", "completed")
            | ("running", "failed")
            | ("running", "cancelled")
            | ("running", "ready") // recovered after an interruption
            | ("completed", "integrable")
            | ("completed", "merged") // its changes are already in the base
            | ("integrable", "merged") // its candidate landed in the base
            | ("integrable", "completed") // its candidate was dropped; integrate again
            | ("completed", "failed") // rejected by an integration train
            | ("failed", "ready")
            | ("failed", "cancelled") // closed by the user without retrying
            | ("cancelled", "ready")
            // nothing to do: the agent found the task already solved, or the user resolved it
            | ("running", "no_change")
            | ("backlog" | "ready" | "failed" | "cancelled", "no_change")
            | ("no_change", "ready")
    )
}

#[derive(Clone)]
pub struct Store {
    path: PathBuf,
}

const TASK_COLS: &str = "id,title,description,status,branch,workspace,head_commit,train_id,attempts,last_error,cancel_requested,created_at,updated_at,started_at,finished_at,start_commit,source,ext_id,ext_url,model,max_budget_usd,labels,cost_usd,account,priority";

fn map_task(r: &Row<'_>) -> rusqlite::Result<Task> {
    Ok(Task {
        id: r.get(0)?,
        title: r.get(1)?,
        description: r.get(2)?,
        status: r.get(3)?,
        branch: r.get(4)?,
        workspace: r.get(5)?,
        head_commit: r.get(6)?,
        train_id: r.get(7)?,
        attempts: r.get(8)?,
        last_error: r.get(9)?,
        cancel_requested: r.get::<_, i64>(10)? != 0,
        created_at: r.get(11)?,
        updated_at: r.get(12)?,
        started_at: r.get(13)?,
        finished_at: r.get(14)?,
        start_commit: r.get(15)?,
        source: r.get(16)?,
        ext_id: r.get(17)?,
        ext_url: r.get(18)?,
        model: r.get(19)?,
        max_budget_usd: r.get(20)?,
        labels: r.get::<_, Option<String>>(21)?.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default(),
        cost_usd: r.get(22)?,
        account: r.get(23)?,
        priority: r.get(24)?,
    })
}

fn map_train(r: &Row<'_>) -> rusqlite::Result<Train> {
    let list = |s: String| serde_json::from_str::<Vec<String>>(&s).unwrap_or_default();
    Ok(Train {
        id: r.get(0)?,
        branch: r.get(1)?,
        status: r.get(2)?,
        base_commit: r.get(3)?,
        head_commit: r.get(4)?,
        accepted: list(r.get(5)?),
        rejected: list(r.get(6)?),
        pr_url: r.get(7)?,
        details: r.get(8)?,
        created_at: r.get(9)?,
        finished_at: r.get(10)?,
        parent: r.get(11)?,
    })
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let s = Self { path: path.to_path_buf() };
        s.migrate()?;
        Ok(s)
    }

    pub fn conn(&self) -> Result<Connection> {
        let c = Connection::open(&self.path)?;
        c.busy_timeout(Duration::from_secs(10))?;
        c.pragma_update(None, "journal_mode", "WAL")?;
        c.pragma_update(None, "foreign_keys", "ON")?;
        Ok(c)
    }

    fn migrate(&self) -> Result<()> {
        let c = self.conn()?;
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS tasks (
                id TEXT PRIMARY KEY, title TEXT NOT NULL, description TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT 'backlog', branch TEXT, workspace TEXT,
                created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS events (
                id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT, event TEXT NOT NULL,
                details TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS trains (
                id TEXT PRIMARY KEY, branch TEXT NOT NULL, status TEXT NOT NULL,
                base_commit TEXT NOT NULL, head_commit TEXT, accepted TEXT NOT NULL DEFAULT '[]',
                rejected TEXT NOT NULL DEFAULT '[]', pr_url TEXT, details TEXT NOT NULL DEFAULT '',
                created_at TEXT NOT NULL, finished_at TEXT);",
        )?;
        // Columns added after the first MVP schema; added in place so older state files keep working.
        let add = [
            ("tasks", "head_commit", "TEXT"),
            ("tasks", "train_id", "TEXT"),
            ("tasks", "attempts", "INTEGER NOT NULL DEFAULT 0"),
            ("tasks", "last_error", "TEXT"),
            ("tasks", "cancel_requested", "INTEGER NOT NULL DEFAULT 0"),
            ("tasks", "started_at", "TEXT"),
            ("tasks", "finished_at", "TEXT"),
            ("tasks", "start_commit", "TEXT"),
            ("tasks", "source", "TEXT"),
            ("tasks", "ext_id", "TEXT"),
            ("tasks", "ext_url", "TEXT"),
            ("tasks", "model", "TEXT"),
            ("tasks", "max_budget_usd", "REAL"),
            ("tasks", "labels", "TEXT"),
            ("tasks", "cost_usd", "REAL NOT NULL DEFAULT 0"),
            ("tasks", "account", "TEXT"),
            ("tasks", "priority", "INTEGER"),
            ("events", "train_id", "TEXT"),
            ("trains", "parent", "TEXT"),
        ];
        for (table, col, ty) in add {
            let exists: bool =
                c.prepare(&format!("SELECT 1 FROM pragma_table_info('{table}') WHERE name=?1"))?.exists([col])?;
            if !exists {
                c.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {col} {ty}"))?;
            }
        }
        c.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_tasks_status ON tasks(status);
             CREATE INDEX IF NOT EXISTS idx_events_task ON events(task_id);
             CREATE UNIQUE INDEX IF NOT EXISTS idx_tasks_ticket ON tasks(source, ext_id) WHERE source IS NOT NULL;
             CREATE TABLE IF NOT EXISTS outbox (
                id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT NOT NULL, event TEXT NOT NULL,
                train_id TEXT, created_at TEXT NOT NULL, sent_at TEXT, attempts INTEGER NOT NULL DEFAULT 0,
                last_attempt_at TEXT, last_error TEXT);
             CREATE INDEX IF NOT EXISTS idx_outbox_pending ON outbox(sent_at);
             CREATE TABLE IF NOT EXISTS costs (
                id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT NOT NULL, attempt INTEGER NOT NULL,
                model TEXT, cost_usd REAL NOT NULL, created_at TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS idx_costs_time ON costs(created_at);",
        )?;
        Ok(())
    }

    pub fn event(&self, task: Option<&str>, train: Option<&str>, kind: &str, details: &str) -> Result<()> {
        self.conn()?.execute(
            "INSERT INTO events(task_id,train_id,event,details,created_at) VALUES(?1,?2,?3,?4,?5)",
            params![task, train, kind, details, now()],
        )?;
        Ok(())
    }

    pub fn add_task(&self, title: &str, description: &str, ready: bool) -> Result<Task> {
        let title = title.trim();
        if title.is_empty() {
            bail!("task title cannot be empty");
        }
        let id = short_id();
        let stamp = now();
        let status = if ready { "ready" } else { "backlog" };
        self.conn()?.execute(
            "INSERT INTO tasks(id,title,description,status,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,?5)",
            params![id, title, description, status, stamp],
        )?;
        self.event(Some(&id), None, "created", &format!("{title} [{status}]"))?;
        self.task(&id)
    }

    pub fn tasks(&self, status: Option<&str>) -> Result<Vec<Task>> {
        let c = self.conn()?;
        let rows = match status {
            Some(s) => {
                let mut st =
                    // Queue order: priority first (lower = sooner, none = last), then creation order.
                    c.prepare(&format!(
                        "SELECT {TASK_COLS} FROM tasks WHERE status=?1 ORDER BY COALESCE(priority, 1000000), created_at, rowid"
                    ))?;
                st.query_map([s], map_task)?.collect::<rusqlite::Result<Vec<_>>>()?
            }
            None => {
                let mut st = c.prepare(&format!("SELECT {TASK_COLS} FROM tasks ORDER BY created_at, rowid"))?;
                st.query_map([], map_task)?.collect::<rusqlite::Result<Vec<_>>>()?
            }
        };
        Ok(rows)
    }

    /// Find a task by full id or unique prefix.
    pub fn task(&self, id: &str) -> Result<Task> {
        let c = self.conn()?;
        let mut st = c.prepare(&format!("SELECT {TASK_COLS} FROM tasks WHERE id LIKE ?1 || '%' LIMIT 2"))?;
        let mut found = st.query_map([id], map_task)?.collect::<rusqlite::Result<Vec<_>>>()?;
        match found.len() {
            0 => Err(anyhow!("unknown task '{id}'")),
            1 => Ok(found.remove(0)),
            _ => Err(anyhow!("task id prefix '{id}' is ambiguous")),
        }
    }

    pub fn transition(&self, id: &str, to: &str, error: Option<&str>) -> Result<Task> {
        let t = self.task(id)?;
        if !transition_allowed(&t.status, to) {
            bail!("task {} cannot go from '{}' to '{}'", t.id, t.status, to);
        }
        let stamp = now();
        let c = self.conn()?;
        let changed = c.execute(
            "UPDATE tasks SET status=?2, updated_at=?3,
                last_error = CASE WHEN ?2 IN ('failed','cancelled','no_change') THEN ?4 WHEN ?2='ready' THEN COALESCE(?4, last_error) ELSE NULL END,
                cancel_requested = 0,
                finished_at = CASE WHEN ?2 IN ('completed','failed','cancelled','integrable','merged','no_change') THEN ?3 ELSE finished_at END
             WHERE id=?1 AND status=?5",
            params![t.id, to, stamp, error, t.status],
        )?;
        if changed == 0 {
            bail!("task {} changed state concurrently; try again", t.id);
        }
        let detail = match error {
            Some(e) => format!("{} -> {}: {}", t.status, to, e),
            None => format!("{} -> {}", t.status, to),
        };
        self.event(Some(&t.id), None, "state", &detail)?;
        self.enqueue_report(&t.id, to)?;
        self.task(&t.id)
    }

    /// Atomically claim a ready task for execution.
    pub fn claim(&self, id: &str) -> Result<bool> {
        let stamp = now();
        let n = self.conn()?.execute(
            "UPDATE tasks SET status='running', attempts=attempts+1, started_at=?2, updated_at=?2, finished_at=NULL, cancel_requested=0
             WHERE id=?1 AND status='ready'",
            params![id, stamp],
        )?;
        if n == 1 {
            self.event(Some(id), None, "state", "ready -> running")?;
            self.enqueue_report(id, "running")?;
        }
        Ok(n == 1)
    }

    pub fn set_workspace(&self, id: &str, branch: &str, workspace: &str) -> Result<()> {
        self.conn()?.execute(
            "UPDATE tasks SET branch=?2, workspace=?3, updated_at=?4 WHERE id=?1",
            params![id, branch, workspace, now()],
        )?;
        Ok(())
    }

    pub fn clear_workspace(&self, id: &str) -> Result<()> {
        self.conn()?.execute("UPDATE tasks SET workspace=NULL, updated_at=?2 WHERE id=?1", params![id, now()])?;
        Ok(())
    }

    pub fn reset_branch(&self, id: &str) -> Result<()> {
        self.conn()?.execute(
            "UPDATE tasks SET branch=NULL, workspace=NULL, head_commit=NULL, start_commit=NULL, updated_at=?2 WHERE id=?1",
            params![id, now()],
        )?;
        Ok(())
    }

    /// Create a task for an external ticket unless that ticket was already imported.
    #[allow(clippy::too_many_arguments)]
    pub fn import_ticket(
        &self,
        source: &str,
        ext_id: &str,
        ext_url: Option<&str>,
        title: &str,
        description: &str,
        labels: &[String],
        ready: bool,
    ) -> Result<Option<Task>> {
        let c = self.conn()?;
        let exists: bool =
            c.prepare("SELECT 1 FROM tasks WHERE source=?1 AND ext_id=?2")?.exists(params![source, ext_id])?;
        if exists {
            return Ok(None);
        }
        let t = self.add_task(title, description, ready)?;
        c.execute(
            "UPDATE tasks SET source=?2, ext_id=?3, ext_url=?4 WHERE id=?1",
            params![t.id, source, ext_id, ext_url],
        )?;
        if !labels.is_empty() {
            self.set_options(&t.id, None, None, Some(labels))?;
        }
        self.event(Some(&t.id), None, "imported", &format!("{source} #{ext_id}"))?;
        Ok(Some(self.task(&t.id)?))
    }

    /// Set (or, with an empty string / zero, clear) the task's model, budget and labels.
    pub fn set_options(
        &self,
        id: &str,
        model: Option<&str>,
        max_budget_usd: Option<f64>,
        labels: Option<&[String]>,
    ) -> Result<Task> {
        let t = self.task(id)?;
        let c = self.conn()?;
        if let Some(m) = model {
            let m = m.trim();
            c.execute("UPDATE tasks SET model=?2 WHERE id=?1", params![t.id, (!m.is_empty()).then_some(m)])?;
        }
        if let Some(b) = max_budget_usd {
            if !b.is_finite() || b < 0.0 {
                bail!("budget must be a positive amount in USD (0 clears it)");
            }
            c.execute("UPDATE tasks SET max_budget_usd=?2 WHERE id=?1", params![t.id, (b > 0.0).then_some(b)])?;
        }
        if let Some(l) = labels {
            let clean: Vec<String> = l.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
            c.execute("UPDATE tasks SET labels=?2 WHERE id=?1", params![t.id, serde_json::to_string(&clean)?])?;
        }
        c.execute("UPDATE tasks SET updated_at=?2 WHERE id=?1", params![t.id, now()])?;
        self.task(&t.id)
    }

    /// Record what an agent attempt cost.
    pub fn add_cost(&self, id: &str, attempt: i64, model: Option<&str>, cost: f64) -> Result<()> {
        let c = self.conn()?;
        c.execute(
            "INSERT INTO costs(task_id,attempt,model,cost_usd,created_at) VALUES(?1,?2,?3,?4,?5)",
            params![id, attempt, model, cost, now()],
        )?;
        c.execute("UPDATE tasks SET cost_usd=cost_usd+?2 WHERE id=?1", params![id, cost])?;
        Ok(())
    }

    /// Total agent spend (USD) in the last `hours` hours (or ever, with None).
    pub fn spend(&self, hours: Option<i64>) -> Result<f64> {
        let c = self.conn()?;
        let v: Option<f64> = match hours {
            Some(h) => {
                let since = (chrono::Utc::now() - chrono::Duration::hours(h))
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                c.query_row("SELECT SUM(cost_usd) FROM costs WHERE created_at >= ?1", [since], |r| r.get(0))?
            }
            None => c.query_row("SELECT SUM(cost_usd) FROM costs", [], |r| r.get(0))?,
        };
        Ok(v.unwrap_or(0.0))
    }

    fn enqueue_report(&self, task_id: &str, status: &str) -> Result<()> {
        let Some(event) = report_event(status) else { return Ok(()) };
        let c = self.conn()?;
        let row: Option<(Option<String>, Option<String>)> = c
            .query_row("SELECT source, train_id FROM tasks WHERE id=?1", [task_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((Some(_), train)) = row {
            c.execute(
                "INSERT INTO outbox(task_id,event,train_id,created_at) VALUES(?1,?2,?3,?4)",
                params![task_id, event, train, now()],
            )?;
        }
        Ok(())
    }

    /// Reports not delivered yet whose retry delay (1, 2, 4... minutes) has passed.
    pub fn outbox_due(&self, max_attempts: i64) -> Result<Vec<OutboxItem>> {
        let c = self.conn()?;
        let mut st = c.prepare(
            "SELECT id,task_id,event,train_id,attempts,last_error,created_at,last_attempt_at FROM outbox
             WHERE sent_at IS NULL AND attempts < ?1 ORDER BY id",
        )?;
        let now = chrono::Utc::now();
        let rows = st
            .query_map([max_attempts], |r| {
                Ok((
                    OutboxItem {
                        id: r.get(0)?,
                        task_id: r.get(1)?,
                        event: r.get(2)?,
                        train_id: r.get(3)?,
                        attempts: r.get(4)?,
                        last_error: r.get(5)?,
                        created_at: r.get(6)?,
                    },
                    r.get::<_, Option<String>>(7)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter(|(item, last)| {
                let Some(last) = last.as_deref().and_then(|l| chrono::DateTime::parse_from_rfc3339(l).ok()) else {
                    return true;
                };
                let wait = chrono::Duration::minutes(1 << item.attempts.clamp(0, 10));
                now.signed_duration_since(last) >= wait
            })
            .map(|(item, _)| item)
            .collect())
    }

    pub fn outbox_done(&self, id: i64, note: Option<&str>) -> Result<()> {
        self.conn()?.execute("UPDATE outbox SET sent_at=?2, last_error=?3 WHERE id=?1", params![id, now(), note])?;
        Ok(())
    }

    pub fn outbox_failed(&self, id: i64, error: &str) -> Result<()> {
        self.conn()?.execute(
            "UPDATE outbox SET attempts=attempts+1, last_attempt_at=?2, last_error=?3 WHERE id=?1",
            params![id, now(), error],
        )?;
        Ok(())
    }

    /// (pending, failed permanently) report counts.
    pub fn outbox_counts(&self, max_attempts: i64) -> Result<(i64, i64)> {
        let c = self.conn()?;
        let pending =
            c.query_row("SELECT COUNT(*) FROM outbox WHERE sent_at IS NULL AND attempts < ?1", [max_attempts], |r| {
                r.get(0)
            })?;
        let dead =
            c.query_row("SELECT COUNT(*) FROM outbox WHERE sent_at IS NULL AND attempts >= ?1", [max_attempts], |r| {
                r.get(0)
            })?;
        Ok((pending, dead))
    }

    pub fn outbox_failures(&self, limit: usize) -> Result<Vec<OutboxItem>> {
        let c = self.conn()?;
        let mut st = c.prepare(
            "SELECT id,task_id,event,train_id,attempts,last_error,created_at FROM outbox
             WHERE sent_at IS NULL AND attempts > 0 ORDER BY id DESC LIMIT ?1",
        )?;
        Ok(st
            .query_map([limit as i64], |r| {
                Ok(OutboxItem {
                    id: r.get(0)?,
                    task_id: r.get(1)?,
                    event: r.get(2)?,
                    train_id: r.get(3)?,
                    attempts: r.get(4)?,
                    last_error: r.get(5)?,
                    created_at: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Set (Some(Some(n))) or clear (Some(None)) the scheduling priority.
    pub fn set_priority(&self, id: &str, priority: Option<i64>) -> Result<Task> {
        let t = self.task(id)?;
        self.conn()?
            .execute("UPDATE tasks SET priority=?2, updated_at=?3 WHERE id=?1", params![t.id, priority, now()])?;
        self.task(&t.id)
    }

    pub fn set_account(&self, id: &str, account: Option<&str>) -> Result<()> {
        self.conn()?.execute("UPDATE tasks SET account=?2 WHERE id=?1", params![id, account])?;
        Ok(())
    }

    pub fn set_start(&self, id: &str, start: &str) -> Result<()> {
        self.conn()?.execute("UPDATE tasks SET start_commit=?2 WHERE id=?1", params![id, start])?;
        Ok(())
    }

    pub fn set_head(&self, id: &str, head: &str) -> Result<()> {
        self.conn()?.execute("UPDATE tasks SET head_commit=?2 WHERE id=?1", params![id, head])?;
        Ok(())
    }

    pub fn set_train(&self, id: &str, train: &str) -> Result<()> {
        self.conn()?.execute("UPDATE tasks SET train_id=?2 WHERE id=?1", params![id, train])?;
        Ok(())
    }

    /// Ask a running task to stop, or cancel a queued task immediately.
    pub fn request_cancel(&self, id: &str) -> Result<Task> {
        let t = self.task(id)?;
        match t.status.as_str() {
            "running" => {
                self.conn()?
                    .execute("UPDATE tasks SET cancel_requested=1, updated_at=?2 WHERE id=?1", params![t.id, now()])?;
                self.event(Some(&t.id), None, "cancel_requested", "")?;
                self.task(&t.id)
            }
            "backlog" | "ready" => self.transition(&t.id, "cancelled", Some("cancelled by user")),
            "failed" => {
                let why = match t.last_error.as_deref() {
                    Some(e) => format!("closed by user after failure: {e}"),
                    None => "closed by user after failure".into(),
                };
                self.transition(&t.id, "cancelled", Some(&why))
            }
            s => bail!("task {} is '{}' and cannot be cancelled", t.id, s),
        }
    }

    pub fn cancel_requested(&self, id: &str) -> bool {
        self.conn()
            .and_then(|c| {
                Ok(c.query_row("SELECT cancel_requested FROM tasks WHERE id=?1", [id], |r| r.get::<_, i64>(0))
                    .optional()?)
            })
            .map(|v| v == Some(1))
            .unwrap_or(false)
    }

    pub fn counts(&self) -> Result<Vec<(String, i64)>> {
        let c = self.conn()?;
        STATUSES
            .iter()
            .map(|s| {
                let n: i64 = c.query_row("SELECT COUNT(*) FROM tasks WHERE status=?1", [s], |r| r.get(0))?;
                Ok((s.to_string(), n))
            })
            .collect()
    }

    pub fn count(&self, status: &str) -> Result<i64> {
        Ok(self.conn()?.query_row("SELECT COUNT(*) FROM tasks WHERE status=?1", [status], |r| r.get(0))?)
    }

    pub fn events(&self, task: Option<&str>, limit: usize) -> Result<Vec<Event>> {
        let c = self.conn()?;
        let map = |r: &Row<'_>| {
            Ok(Event {
                id: r.get(0)?,
                task_id: r.get(1)?,
                train_id: r.get(2)?,
                kind: r.get(3)?,
                details: r.get(4)?,
                created_at: r.get(5)?,
            })
        };
        let cols = "id,task_id,train_id,event,details,created_at";
        let rows = match task {
            Some(t) => c
                .prepare(&format!("SELECT {cols} FROM events WHERE task_id=?1 ORDER BY id DESC LIMIT ?2"))?
                .query_map(params![t, limit as i64], map)?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            None => c
                .prepare(&format!("SELECT {cols} FROM events ORDER BY id DESC LIMIT ?1"))?
                .query_map(params![limit as i64], map)?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        };
        Ok(rows)
    }

    pub fn create_train(&self, id: &str, branch: &str, base: &str, parent: Option<&str>) -> Result<()> {
        self.conn()?.execute(
            "INSERT INTO trains(id,branch,status,base_commit,parent,created_at) VALUES(?1,?2,'running',?3,?4,?5)",
            params![id, branch, base, parent, now()],
        )?;
        self.event(None, Some(id), "train_started", branch)?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish_train(
        &self,
        id: &str,
        status: &str,
        head: Option<&str>,
        accepted: &[String],
        rejected: &[String],
        pr_url: Option<&str>,
        details: &str,
    ) -> Result<()> {
        self.conn()?.execute(
            "UPDATE trains SET status=?2, head_commit=?3, accepted=?4, rejected=?5, pr_url=?6, details=?7, finished_at=?8 WHERE id=?1",
            params![
                id,
                status,
                head,
                serde_json::to_string(accepted)?,
                serde_json::to_string(rejected)?,
                pr_url,
                details,
                now()
            ],
        )?;
        self.event(None, Some(id), &format!("train_{status}"), details)?;
        Ok(())
    }

    pub fn trains(&self, limit: usize) -> Result<Vec<Train>> {
        let c = self.conn()?;
        let mut st = c.prepare(
            "SELECT id,branch,status,base_commit,head_commit,accepted,rejected,pr_url,details,created_at,finished_at,parent
             FROM trains ORDER BY created_at DESC, rowid DESC LIMIT ?1",
        )?;
        Ok(st.query_map([limit as i64], map_train)?.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn train(&self, id: &str) -> Result<Train> {
        let c = self.conn()?;
        let mut st = c.prepare(
            "SELECT id,branch,status,base_commit,head_commit,accepted,rejected,pr_url,details,created_at,finished_at,parent
             FROM trains WHERE id LIKE ?1 || '%' LIMIT 2",
        )?;
        let mut found = st.query_map([id], map_train)?.collect::<rusqlite::Result<Vec<_>>>()?;
        match found.len() {
            0 => Err(anyhow!("unknown train '{id}'")),
            1 => Ok(found.remove(0)),
            _ => Err(anyhow!("train id prefix '{id}' is ambiguous")),
        }
    }

    pub fn set_train_status(&self, id: &str, status: &str, note: &str) -> Result<()> {
        self.conn()?.execute("UPDATE trains SET status=?2 WHERE id=?1", params![id, status])?;
        self.event(None, Some(id), &format!("train_{status}"), note)?;
        Ok(())
    }

    /// Mark trains left running by a crashed process as interrupted.
    pub fn recover_trains(&self) -> Result<usize> {
        Ok(self
            .conn()?
            .execute("UPDATE trains SET status='interrupted', finished_at=?1 WHERE status='running'", params![now()])?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(&d.path().join("s.sqlite3")).unwrap();
        (d, s)
    }

    #[test]
    fn transitions_are_constrained() {
        assert!(transition_allowed("backlog", "ready"));
        assert!(transition_allowed("ready", "running"));
        assert!(transition_allowed("completed", "failed"));
        assert!(!transition_allowed("backlog", "completed"));
        assert!(!transition_allowed("integrable", "running"));
    }

    #[test]
    fn task_lifecycle_and_prefix_lookup() {
        let (_d, s) = store();
        let t = s.add_task("Fix bug", "details", false).unwrap();
        assert_eq!(s.task(&t.id[..4]).unwrap().id, t.id);
        assert!(s.transition(&t.id, "completed", None).is_err());
        s.transition(&t.id, "ready", None).unwrap();
        assert!(s.claim(&t.id).unwrap());
        assert!(!s.claim(&t.id).unwrap(), "claim must be exclusive");
        let t2 = s.task(&t.id).unwrap();
        assert_eq!(t2.status, "running");
        assert_eq!(t2.attempts, 1);
        s.request_cancel(&t.id).unwrap();
        assert!(s.cancel_requested(&t.id));
        s.transition(&t.id, "cancelled", Some("stop")).unwrap();
        assert!(!s.cancel_requested(&t.id));
        assert_eq!(s.task(&t.id).unwrap().last_error.as_deref(), Some("stop"));
        assert!(s.events(Some(&t.id), 50).unwrap().len() >= 4);
    }

    #[test]
    fn migrates_legacy_schema() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("legacy.sqlite3");
        let c = Connection::open(&p).unwrap();
        c.execute_batch(
            "CREATE TABLE tasks (id TEXT PRIMARY KEY, title TEXT NOT NULL, description TEXT NOT NULL DEFAULT '',
             status TEXT NOT NULL DEFAULT 'backlog', branch TEXT, workspace TEXT, created_at TEXT NOT NULL,
             updated_at TEXT NOT NULL, validation_log TEXT);
             INSERT INTO tasks(id,title,created_at,updated_at) VALUES('abc','old','x','x');",
        )
        .unwrap();
        drop(c);
        let s = Store::open(&p).unwrap();
        assert_eq!(s.task("abc").unwrap().attempts, 0);
    }
}
