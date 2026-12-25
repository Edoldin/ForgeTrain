//! Agent accounts: several logins per provider, their usage, and picking the one with the most
//! usage left for each run.
//!
//! Accounts belong to the user, not to a repository: they live in the per-user ForgeTrain directory
//! (`server::hub_dir()`), so every project served by the same server shares them.
//!
//! Each account is a separate configuration directory for its CLI (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`,
//! `GEMINI_CLI_HOME`, `GROK_HOME`, `COPILOT_HOME`, Antigravity's `--gemini_dir`) or an API key
//! (`XAI_API_KEY`...; a GitHub token for Copilot).
//! The login a CLI already has on this computer is an account too (`current-<provider>`), without
//! registering it.
//!
//! Usage comes from the provider when it exposes it (see `usage`) and otherwise from ForgeTrain's own
//! ledger of tokens per run, compared with a weekly limit set by the user.

use crate::usage;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// Providers that support several accounts.
pub const ACCOUNT_PROVIDERS: &[&str] = &["claude", "codex", "gemini", "antigravity", "grok", "copilot"];

/// Providers whose API keys are kept in their own owner-only files instead of the account database.
const FILE_KEY_PROVIDERS: &[&str] = &["antigravity", "grok", "copilot"];

/// How often live usage is fetched again for an account.
const LIVE_TTL_SECS: i64 = 120;

/// How long a CLI may take to print its version.
const VERSION_TIMEOUT: Duration = Duration::from_secs(15);

/// Live data kept when a later check fails, for at most this long.
const KEEP_LIVE_SECS: i64 = 6 * 3600;

/// Id and name prefix of the accounts standing for a CLI's current login on this computer.
const CURRENT: &str = "current-";

#[derive(Debug, Clone, Serialize)]
pub struct Account {
    pub id: String,
    pub name: String,
    pub provider: String,
    /// Configuration directory of the CLI for this account. None = the CLI's default login.
    pub home: Option<String>,
    /// API key, when the account is a key rather than a subscription login (never serialized).
    #[serde(skip)]
    pub api_key: Option<String>,
    pub has_api_key: bool,
    /// Weekly token allowance used when the provider does not report usage itself.
    pub weekly_limit: Option<i64>,
    pub enabled: bool,
    pub blocked_until: Option<String>,
    pub blocked_reason: Option<String>,
    pub created_at: String,
    /// The CLI's current login on this computer, usable without registering it.
    pub implicit: bool,
}

/// One usage window reported by the provider.
#[derive(Debug, Clone, Serialize, Default)]
pub struct Window {
    pub used_pct: f64,
    pub resets_at: Option<String>,
    /// Length of the window, when the provider says.
    pub minutes: Option<i64>,
}

/// A usage window the provider reports for one model.
#[derive(Debug, Clone, Serialize)]
pub struct ModelWindow {
    pub model: String,
    #[serde(flatten)]
    pub window: Window,
}

/// What ForgeTrain's runs of one model took from an account in the last 7 days.
#[derive(Debug, Clone, Serialize)]
pub struct ModelTokens {
    /// Empty: the CLI's default model.
    pub model: String,
    pub tokens: i64,
    pub cost: f64,
    pub runs: i64,
    /// Percent of the weekly allowance, or of all tokens without one.
    pub used_pct: Option<f64>,
    pub of_allowance: bool,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct Usage {
    /// "live" (reported by the provider), "session" (recorded by the CLI's last session), "local"
    /// (ForgeTrain's ledger vs weekly_limit) or "none".
    pub source: String,
    pub five_hour: Option<Window>,
    pub weekly: Option<Window>,
    /// Windows of single models, as reported by the provider.
    pub models: Vec<ModelWindow>,
    /// ForgeTrain's own ledger by model.
    pub model_tokens: Vec<ModelTokens>,
    /// When the provider's figures were produced.
    pub data_at: Option<String>,
    /// Tokens ForgeTrain recorded for this account in the last 7 days.
    pub tokens_7d: i64,
    pub cost_7d: f64,
    pub runs_7d: i64,
    /// Percent of the tightest window still available (None = unknown).
    pub remaining_pct: Option<f64>,
    /// Logged in / key present.
    pub ready: bool,
    pub status: String,
    pub note: Option<String>,
    pub plan: Option<String>,
    /// When usage was last checked.
    pub checked_at: Option<String>,
}

/// How fresh live usage must be.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Fetch {
    /// Check again when the cached data is older than a couple of minutes.
    Stale,
    /// Check again now.
    Now,
    /// Answer from the cache at once; check again in the background when it is old.
    Background,
}

#[derive(Debug, Clone, Serialize)]
pub struct AccountView {
    #[serde(flatten)]
    pub account: Account,
    pub usage: Usage,
    pub login_command: Option<String>,
    /// The account can be logged in from the dashboard.
    pub web_login: bool,
    pub running: usize,
}

/// The account chosen for a run.
pub enum Pick {
    /// No account of this provider: use the CLI's default login.
    Default,
    Chosen(Box<(Account, Usage)>),
    /// Accounts exist but none has usage left.
    Exhausted(String),
}

/// Runs in progress per account (this process), to spread parallel tasks.
static RUNNING: Mutex<Option<HashMap<String, usize>>> = Mutex::new(None);

pub fn running(id: &str) -> usize {
    RUNNING.lock().unwrap().as_ref().and_then(|m| m.get(id).copied()).unwrap_or(0)
}

/// Marks a run on an account until dropped.
pub struct RunGuard(String);

impl RunGuard {
    pub fn new(id: &str) -> Self {
        *RUNNING.lock().unwrap().get_or_insert_with(HashMap::new).entry(id.to_string()).or_default() += 1;
        RunGuard(id.to_string())
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if let Some(m) = RUNNING.lock().unwrap().as_mut()
            && let Some(n) = m.get_mut(&self.0)
        {
            *n = n.saturating_sub(1);
        }
    }
}

/// Checks the usage of an account once dropped: after a run that leaves no ledger entry.
pub struct CheckAfter(pub Account);

impl Drop for CheckAfter {
    fn drop(&mut self) {
        if let Ok(store) = Accounts::open_default() {
            store.check_in_background(&self.0);
        }
    }
}

pub struct Accounts {
    path: PathBuf,
    /// Providers whose current login counts as an account.
    current: Vec<String>,
}

/// Accounts being checked in the background.
static CHECKING: Mutex<Option<HashSet<(PathBuf, String)>>> = Mutex::new(None);

fn now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn parse_time(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s).ok().map(|d| d.with_timezone(&Utc))
}

const COLS: &str = "id,name,provider,home,api_key,weekly_limit,enabled,blocked_until,blocked_reason,created_at";

fn row(r: &rusqlite::Row) -> rusqlite::Result<Account> {
    let api_key: Option<String> = r.get(4)?;
    Ok(Account {
        id: r.get(0)?,
        name: r.get(1)?,
        provider: r.get(2)?,
        home: r.get(3)?,
        has_api_key: api_key.as_deref().is_some_and(|k| !k.is_empty()),
        api_key,
        weekly_limit: r.get(5)?,
        enabled: r.get::<_, i64>(6)? == 1,
        blocked_until: r.get(7)?,
        blocked_reason: r.get(8)?,
        created_at: r.get(9)?,
        implicit: false,
    })
}

/// Input for a new account.
#[derive(Debug, Default, Clone, serde::Deserialize)]
pub struct NewAccount {
    pub name: String,
    pub provider: String,
    /// "login" (new separate login, default), "default" (the CLI's current login) or "api_key".
    #[serde(default)]
    pub mode: String,
    pub api_key: Option<String>,
    pub weekly_limit: Option<i64>,
    /// Existing configuration directory to use instead of a new one.
    pub home: Option<String>,
}

impl Accounts {
    /// The user's accounts, including the logins the installed CLIs already have.
    pub fn open_default() -> Result<Self> {
        let mut a = Self::open(&crate::server::hub_dir().join("accounts.sqlite3"))?;
        a.current = ACCOUNT_PROVIDERS.iter().filter(|p| has_current_login(p)).map(|p| p.to_string()).collect();
        Ok(a)
    }

    pub fn open(path: &Path) -> Result<Self> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let a = Accounts { path: path.to_path_buf(), current: vec![] };
        let c = a.conn()?;
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS accounts (
                id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, provider TEXT NOT NULL, home TEXT,
                api_key TEXT, weekly_limit INTEGER, enabled INTEGER NOT NULL DEFAULT 1,
                blocked_until TEXT, blocked_reason TEXT, live TEXT, live_at TEXT, created_at TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS usage (
                id INTEGER PRIMARY KEY AUTOINCREMENT, account TEXT NOT NULL, at TEXT NOT NULL,
                project TEXT, task TEXT, tokens INTEGER NOT NULL DEFAULT 0, cost REAL NOT NULL DEFAULT 0);
             CREATE INDEX IF NOT EXISTS usage_account_at ON usage(account, at);",
        )?;
        if c.prepare("SELECT model FROM usage LIMIT 0").is_err() {
            // Another process may add the column at the same time.
            let added = c.execute("ALTER TABLE usage ADD COLUMN model TEXT", []);
            if c.prepare("SELECT model FROM usage LIMIT 0").is_err() {
                added.context("adding the model column to the usage ledger")?;
            }
        }
        restrict_permissions(path);
        Ok(a)
    }

    fn conn(&self) -> Result<Connection> {
        let c = Connection::open(&self.path).with_context(|| format!("opening {}", self.path.display()))?;
        c.busy_timeout(Duration::from_secs(10))?;
        Ok(c)
    }

    /// Registered accounts, then the current logins of this computer that none of them covers.
    pub fn list(&self) -> Result<Vec<Account>> {
        let c = self.conn()?;
        let mut st = c.prepare(&format!("SELECT {COLS} FROM accounts ORDER BY provider, created_at"))?;
        let rows: Vec<Account> = st.query_map([], row)?.collect::<rusqlite::Result<_>>()?;
        // Rows of current logins only keep their state.
        let (state, registered): (Vec<_>, Vec<_>) = rows.into_iter().partition(|a| a.id.starts_with(CURRENT));
        let mut list: Vec<Account> = registered.into_iter().map(|a| self.with_key_file(a)).collect();
        for provider in &self.current {
            let login = current_login(provider);
            let covered = list.iter().any(|a| {
                a.provider == *provider && !a.has_api_key && (a.home.is_none() || config_dir(a) == config_dir(&login))
            });
            if !covered {
                let saved = state.iter().find(|s| s.id == login.id).cloned();
                list.push(saved.map_or(login, |s| Account { implicit: true, ..s }));
            }
        }
        list.sort_by(|a, b| a.provider.cmp(&b.provider));
        Ok(list)
    }

    pub fn get(&self, key: &str) -> Result<Account> {
        self.list()?.into_iter().find(|a| a.id == key || a.name == key).with_context(|| format!("no account '{key}'"))
    }

    /// Give a current login a row to keep its state in.
    fn keep_state(&self, id: &str) -> Result<()> {
        if let Some(provider) = id.strip_prefix(CURRENT) {
            self.conn()?.execute(
                "INSERT OR IGNORE INTO accounts (id,name,provider,enabled,created_at) VALUES (?1,?1,?2,1,?3)",
                params![id, provider, now()],
            )?;
        }
        Ok(())
    }

    fn key_file(&self, id: &str) -> PathBuf {
        self.dir().join("keys").join(id)
    }

    /// Directory of the account database: the per-user ForgeTrain directory.
    fn dir(&self) -> &Path {
        self.path.parent().unwrap_or(Path::new("."))
    }

    fn with_key_file(&self, mut a: Account) -> Account {
        if a.api_key.is_none()
            && FILE_KEY_PROVIDERS.contains(&a.provider.as_str())
            && let Ok(k) = std::fs::read_to_string(self.key_file(&a.id))
        {
            a.api_key = Some(k.trim().to_string()).filter(|k| !k.is_empty());
            a.has_api_key = a.api_key.is_some();
        }
        a
    }

    pub fn for_provider(&self, provider: &str) -> Result<Vec<Account>> {
        Ok(self.list()?.into_iter().filter(|a| a.provider == provider).collect())
    }

    pub fn add(&self, new: &NewAccount) -> Result<Account> {
        let name = new.name.trim();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
            bail!("account name must use letters, digits, '-', '_' or '.'");
        }
        if name.starts_with(CURRENT) {
            bail!("account names starting with '{CURRENT}' stand for the current logins of this computer");
        }
        if !ACCOUNT_PROVIDERS.contains(&new.provider.as_str()) {
            bail!("provider '{}' does not support accounts (expected {})", new.provider, ACCOUNT_PROVIDERS.join(", "));
        }
        let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
        let mode = if new.mode.is_empty() { "login" } else { new.mode.as_str() };
        let key = match mode {
            "default" | "login" => None,
            "api_key" => {
                let k = new.api_key.as_deref().map(str::trim).filter(|k| !k.is_empty());
                let k = k.context("an API key is required")?;
                if new.provider == "copilot" && is_classic_token(k) {
                    bail!(
                        "Copilot does not accept classic tokens (ghp_): use a fine-grained token with the \
                         \"Copilot Requests\" permission"
                    );
                }
                Some(k.to_string())
            }
            other => bail!("unknown account mode '{other}' (login, default or api_key)"),
        };
        let c = self.conn()?;
        if c.query_row("SELECT 1 FROM accounts WHERE name=?1", [name], |_| Ok(())).optional()?.is_some() {
            bail!("an account named '{name}' already exists");
        }
        // Grok prefers a stored login over the key, Antigravity reads the key only when its settings say
        // so, and Copilot would mix the token's sessions with the current login: their key accounts need
        // a configuration directory of their own too.
        let own_dir = mode == "login" || (key.is_some() && FILE_KEY_PROVIDERS.contains(&new.provider.as_str()));
        let home = if own_dir {
            let dir = match new.home.as_deref().map(str::trim).filter(|h| !h.is_empty()) {
                Some(h) => PathBuf::from(h),
                None => self.dir().join("accounts").join(format!("{}-{name}", new.provider)),
            };
            std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
            if key.is_some() && new.provider == "antigravity" {
                use_gemini_api_key(&dir)?;
            }
            Some(dir.to_string_lossy().into_owned())
        } else {
            None
        };
        let stored_key = match &key {
            Some(k) if FILE_KEY_PROVIDERS.contains(&new.provider.as_str()) => {
                let file = self.key_file(&id);
                crate::github::write_secret(&file, k)
                    .with_context(|| format!("storing the API key in {}", file.display()))?;
                None
            }
            k => k.clone(),
        };
        c.execute(
            "INSERT INTO accounts (id,name,provider,home,api_key,weekly_limit,enabled,created_at) VALUES (?1,?2,?3,?4,?5,?6,1,?7)",
            params![id, name, new.provider, home, stored_key, new.weekly_limit.filter(|l| *l > 0), now()],
        )?;
        self.get(&id)
    }

    pub fn update(&self, key: &str, enabled: Option<bool>, weekly_limit: Option<Option<i64>>) -> Result<Account> {
        let a = self.get(key)?;
        self.keep_state(&a.id)?;
        let c = self.conn()?;
        if let Some(e) = enabled {
            c.execute("UPDATE accounts SET enabled=?2 WHERE id=?1", params![a.id, e as i64])?;
        }
        if let Some(l) = weekly_limit {
            c.execute("UPDATE accounts SET weekly_limit=?2 WHERE id=?1", params![a.id, l.filter(|l| *l > 0)])?;
        }
        self.get(&a.id)
    }

    pub fn remove(&self, key: &str) -> Result<Account> {
        let a = self.get(key)?;
        if a.implicit {
            bail!("'{}' is the current login of this computer, not a registered account; disable it instead", a.name);
        }
        self.conn()?.execute("DELETE FROM accounts WHERE id=?1", [&a.id])?;
        let _ = std::fs::remove_file(self.key_file(&a.id));
        Ok(a)
    }

    /// Do not use this account until `until` (it hit a usage limit).
    pub fn block(&self, id: &str, until: DateTime<Utc>, reason: &str) -> Result<()> {
        self.keep_state(id)?;
        self.conn()?.execute(
            "UPDATE accounts SET blocked_until=?2, blocked_reason=?3, live_at=NULL WHERE id=?1",
            params![id, until.to_rfc3339_opts(chrono::SecondsFormat::Secs, true), reason],
        )?;
        Ok(())
    }

    pub fn record(&self, id: &str, project: &str, task: &str, model: &str, tokens: u64, cost: f64) -> Result<()> {
        self.keep_state(id)?;
        self.conn()?.execute(
            "INSERT INTO usage (account,at,project,task,model,tokens,cost) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![id, now(), project, task, model, tokens as i64, cost],
        )?;
        // Live data is stale after a run.
        self.conn()?.execute("UPDATE accounts SET live_at=NULL WHERE id=?1", [id])?;
        Ok(())
    }

    fn ledger(&self, id: &str, weekly_limit: Option<i64>) -> Result<Vec<ModelTokens>> {
        let since = (Utc::now() - ChronoDuration::days(7)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let c = self.conn()?;
        let mut st = c.prepare(
            "SELECT COALESCE(model,''), SUM(tokens), SUM(cost), COUNT(*) FROM usage
             WHERE account=?1 AND at>=?2 GROUP BY 1 ORDER BY 2 DESC, 1",
        )?;
        let mut list: Vec<ModelTokens> = st
            .query_map(params![id, since], |r| {
                Ok(ModelTokens {
                    model: r.get(0)?,
                    tokens: r.get(1)?,
                    cost: r.get(2)?,
                    runs: r.get(3)?,
                    used_pct: None,
                    of_allowance: false,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let limit = weekly_limit.filter(|l| *l > 0);
        let whole = limit.unwrap_or_else(|| list.iter().map(|m| m.tokens).sum());
        for m in &mut list {
            m.of_allowance = limit.is_some();
            m.used_pct = (whole > 0).then(|| (m.tokens as f64 * 100.0 / whole as f64).min(100.0));
        }
        Ok(list)
    }

    /// Usage of an account. Live data is cached for a couple of minutes unless `force`.
    pub fn usage(&self, a: &Account, force: bool) -> Result<Usage> {
        self.usage_with(a, if force { Fetch::Now } else { Fetch::Stale })
    }

    fn cached_live(&self, id: &str) -> Result<(Value, Option<String>)> {
        let row: Option<(Option<String>, Option<String>)> = self
            .conn()?
            .query_row("SELECT live, live_at FROM accounts WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let (live, at) = row.unwrap_or_default();
        Ok((live.and_then(|l| serde_json::from_str(&l).ok()).unwrap_or(Value::Null), at))
    }

    /// Ask the provider for the account's usage and cache the answer.
    fn check_live(&self, a: &Account) -> Result<(Value, Option<String>)> {
        let new = usage::fetch(a).unwrap_or_else(|e| json!({ "error": format!("{e:#}") }));
        let (old, _) = self.cached_live(&a.id)?;
        let live = keep_recent(old, new);
        self.keep_state(&a.id)?;
        let at = now();
        self.conn()?
            .execute("UPDATE accounts SET live=?2, live_at=?3 WHERE id=?1", params![a.id, live.to_string(), at])?;
        Ok((live, Some(at)))
    }

    /// Check the account's usage on another thread, unless that is already happening.
    pub fn check_in_background(&self, a: &Account) {
        let key = (self.path.clone(), a.id.clone());
        if !CHECKING.lock().unwrap().get_or_insert_with(HashSet::new).insert(key.clone()) {
            return;
        }
        let (store, a) = (Accounts { path: self.path.clone(), current: self.current.clone() }, a.clone());
        std::thread::spawn(move || {
            if usage::supports_live(&a.provider)
                && login_ready(&a)
                && let Err(e) = store.check_live(&a)
            {
                eprintln!("[forgetrain] could not check the usage of account '{}': {e:#}", a.name);
            }
            if let Some(s) = CHECKING.lock().unwrap().as_mut() {
                s.remove(&key);
            }
        });
    }

    /// Check the usage of every account now.
    pub fn refresh_all(&self) -> Result<()> {
        for a in self.list()? {
            self.usage(&a, true)?;
        }
        Ok(())
    }

    fn usage_with(&self, a: &Account, fetch: Fetch) -> Result<Usage> {
        let model_tokens = self.ledger(&a.id, a.weekly_limit)?;
        let tokens_7d = model_tokens.iter().map(|m| m.tokens).sum();
        // An empty float sum is -0.0.
        let cost_7d = model_tokens.iter().fold(0.0, |sum, m| sum + m.cost);
        let runs_7d = model_tokens.iter().map(|m| m.runs).sum();
        let ready = login_ready(a);
        let mut u =
            Usage { tokens_7d, cost_7d, runs_7d, model_tokens, ready, source: "none".into(), ..Default::default() };
        if usage::supports_live(&a.provider) && ready {
            let (mut live, mut at) = self.cached_live(&a.id)?;
            let fresh =
                at.as_deref().and_then(parse_time).is_some_and(|t| (Utc::now() - t).num_seconds() < LIVE_TTL_SECS);
            match fetch {
                Fetch::Now => (live, at) = self.check_live(a)?,
                Fetch::Stale if !fresh => (live, at) = self.check_live(a)?,
                Fetch::Background if !fresh => self.check_in_background(a),
                _ => {}
            }
            u.checked_at = at;
            u.note = live["error"].as_str().map(str::to_string);
            u.five_hour = window(&live["five_hour"]);
            u.weekly = window(&live["weekly"]);
            u.models = live["models"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|m| Some(ModelWindow { model: m["model"].as_str()?.into(), window: window(m)? }))
                .collect();
            if u.five_hour.is_some() || u.weekly.is_some() || !u.models.is_empty() {
                u.source = live["source"].as_str().unwrap_or("live").into();
                u.data_at = live["data_at"].as_str().map(str::to_string).or_else(|| u.checked_at.clone());
                u.plan = live["plan"].as_str().map(str::to_string);
            }
        } else {
            u.checked_at = Some(now());
        }
        if u.source == "none"
            && let Some(limit) = a.weekly_limit.filter(|l| *l > 0)
        {
            u.source = "local".into();
            let used_pct = (tokens_7d as f64 * 100.0 / limit as f64).min(100.0);
            u.weekly = Some(Window { used_pct, ..Default::default() });
        }
        let used = [u.five_hour.as_ref(), u.weekly.as_ref()]
            .into_iter()
            .flatten()
            .filter(|w| w.resets_at.as_deref().and_then(parse_time).is_none_or(|t| t > Utc::now()))
            .map(|w| w.used_pct)
            .fold(None, |m: Option<f64>, x| Some(m.map_or(x, |m| m.max(x))));
        u.remaining_pct = used.map(|x| (100.0 - x).max(0.0));
        let blocked = a.blocked_until.as_deref().and_then(parse_time).filter(|t| *t > Utc::now());
        u.status = if !a.enabled {
            "disabled".into()
        } else if !ready {
            "needs login".into()
        } else if let Some(t) = blocked {
            format!("limit reached until {}", t.format("%Y-%m-%d %H:%M UTC"))
        } else if u.remaining_pct.is_some_and(|r| r < 1.0) {
            "exhausted".into()
        } else {
            "available".into()
        };
        Ok(u)
    }

    /// The enabled account of `provider` with the most usage left.
    pub fn pick(&self, provider: &str) -> Result<Pick> {
        self.pick_with(provider, Fetch::Stale)
    }

    /// `pick` from cached usage, for status displays: it never waits for a provider.
    pub fn pick_cached(&self, provider: &str) -> Result<Pick> {
        self.pick_with(provider, Fetch::Background)
    }

    /// When the first account of `provider` without usage left has some again, if known.
    pub fn resumes_at(&self, provider: &str) -> Result<Option<DateTime<Utc>>> {
        let mut first: Option<DateTime<Utc>> = None;
        for a in self.for_provider(provider)?.into_iter().filter(|a| a.enabled) {
            let u = self.usage_with(&a, Fetch::Background)?;
            let later = |t: &DateTime<Utc>| *t > Utc::now();
            let blocked = a.blocked_until.as_deref().and_then(parse_time).filter(later);
            let spent = [u.five_hour.as_ref(), u.weekly.as_ref()]
                .into_iter()
                .flatten()
                .filter(|w| w.used_pct > 99.0)
                .filter_map(|w| w.resets_at.as_deref().and_then(parse_time).filter(later))
                .max();
            // Both have to pass before the account is usable.
            if let Some(at) = blocked.max(spent) {
                first = Some(first.map_or(at, |f| f.min(at)));
            }
        }
        Ok(first)
    }

    /// The account `id` of `provider`, if it is enabled and has usage left.
    pub fn available(&self, provider: &str, id: &str) -> Result<Option<(Account, Usage)>> {
        let Some(a) = self.for_provider(provider)?.into_iter().find(|a| a.id == id && a.enabled) else {
            return Ok(None);
        };
        let u = self.usage_with(&a, Fetch::Stale)?;
        Ok((u.status == "available").then_some((a, u)))
    }

    fn pick_with(&self, provider: &str, fetch: Fetch) -> Result<Pick> {
        let accounts: Vec<Account> = self.for_provider(provider)?.into_iter().filter(|a| a.enabled).collect();
        if accounts.is_empty() {
            return Ok(Pick::Default);
        }
        let mut best: Option<(f64, Account, Usage)> = None;
        let mut why = vec![];
        for a in accounts {
            let u = self.usage_with(&a, fetch)?;
            if u.status != "available" {
                why.push(format!("{}: {}", a.name, u.status));
                continue;
            }
            // Unknown usage ranks in the middle; parallel runs on one account spread to others.
            let score = u.remaining_pct.unwrap_or(50.0) - 10.0 * running(&a.id) as f64;
            if best.as_ref().is_none_or(|(s, _, _)| score > *s) {
                best = Some((score, a, u));
            }
        }
        Ok(match best {
            Some((_, a, u)) => Pick::Chosen(Box::new((a, u))),
            None => Pick::Exhausted(format!("no {provider} account has usage left ({})", why.join("; "))),
        })
    }

    pub fn views(&self, force: bool) -> Result<Vec<AccountView>> {
        self.list()?.into_iter().map(|a| self.view(a, if force { Fetch::Now } else { Fetch::Stale })).collect()
    }

    /// The views from cached usage, never waiting for a provider.
    pub fn cached_views(&self) -> Result<Vec<AccountView>> {
        self.list()?.into_iter().map(|a| self.view(a, Fetch::Background)).collect()
    }

    /// One account with its usage checked now.
    pub fn refreshed_view(&self, key: &str) -> Result<AccountView> {
        self.view(self.get(key)?, Fetch::Now)
    }

    fn view(&self, a: Account, fetch: Fetch) -> Result<AccountView> {
        let usage = self.usage_with(&a, fetch)?;
        Ok(AccountView {
            login_command: login_command(&a).filter(|_| !a.implicit),
            web_login: !a.implicit && crate::login::supported(&a),
            running: running(&a.id),
            account: a,
            usage,
        })
    }
}

/// The cached answer after a check: a failed one keeps the recent live figures, with its error.
fn keep_recent(old: Value, new: Value) -> Value {
    let recent =
        old["data_at"].as_str().and_then(parse_time).is_some_and(|t| (Utc::now() - t).num_seconds() < KEEP_LIVE_SECS);
    // A session record no newer than the live data we have is no improvement on it.
    let older = new["source"] != "live"
        && new["data_at"].as_str().and_then(parse_time) <= old["data_at"].as_str().and_then(parse_time);
    match new["error"].clone() {
        Value::String(e) if recent && old["source"] == "live" && older => {
            let mut kept = old;
            kept["error"] = e.into();
            kept
        }
        _ => new,
    }
}

fn window(v: &Value) -> Option<Window> {
    let used = v.get("used_pct").and_then(Value::as_f64)?;
    Some(Window {
        used_pct: used,
        resets_at: v.get("resets_at").and_then(Value::as_str).map(str::to_string),
        minutes: v.get("minutes").and_then(Value::as_i64),
    })
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {}

fn user_home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Configuration directory the CLI uses for this account.
pub fn config_dir(a: &Account) -> PathBuf {
    if let Some(h) = &a.home {
        return PathBuf::from(h);
    }
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    match a.provider.as_str() {
        "claude" => env("CLAUDE_CONFIG_DIR").unwrap_or_else(|| user_home().join(".claude")),
        "codex" => env("CODEX_HOME").unwrap_or_else(|| user_home().join(".codex")),
        "gemini" => env("GEMINI_CLI_HOME").unwrap_or_else(|| user_home().join(".gemini")),
        // The Antigravity CLI shares ~/.gemini and keeps its own files in antigravity-cli/ inside it.
        "antigravity" => user_home().join(".gemini"),
        "copilot" => env("COPILOT_HOME").unwrap_or_else(|| user_home().join(".copilot")),
        _ => env("GROK_HOME").unwrap_or_else(|| user_home().join(".grok")),
    }
}

/// The account standing for the login `provider`'s CLI has on this computer.
pub(crate) fn current_login(provider: &str) -> Account {
    let id = format!("{CURRENT}{provider}");
    Account {
        name: id.clone(),
        id,
        provider: provider.to_string(),
        home: None,
        api_key: None,
        has_api_key: false,
        weekly_limit: None,
        enabled: true,
        blocked_until: None,
        blocked_reason: None,
        created_at: String::new(),
        implicit: true,
    }
}

/// Whether `provider`'s CLI is installed and logged in on this computer.
fn has_current_login(provider: &str) -> bool {
    let a = current_login(provider);
    // With an API key in the environment, Claude Code does not use its login.
    let overridden = provider == "claude" && std::env::var_os("ANTHROPIC_API_KEY").is_some_and(|v| !v.is_empty());
    // The macOS keychain login of Claude cannot be checked: require that the CLI has been set up.
    let set_up = provider != "claude" || config_dir(&a).exists();
    !overridden && set_up && login_ready(&a) && usage::cli_path(provider).is_some()
}

/// Where the Antigravity CLI keeps its login when it does not use the system keyring.
fn antigravity_token(dir: &Path) -> PathBuf {
    dir.join("antigravity-cli").join("antigravity-oauth-token")
}

/// Whether the Antigravity CLI's default login is probably in the system keyring (it stores it in a
/// file under WSL, over SSH and without a keyring service).
fn antigravity_keyring() -> bool {
    let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
    !cfg!(target_os = "linux")
        || (set("DBUS_SESSION_BUS_ADDRESS") && !["SSH_CONNECTION", "SSH_TTY", "WSL_DISTRO_NAME"].into_iter().any(set))
}

/// Make the Antigravity CLI configured in `dir` use `GEMINI_API_KEY`, keeping its other settings.
fn use_gemini_api_key(dir: &Path) -> Result<()> {
    let file = dir.join("antigravity-cli").join("settings.json");
    let mut settings: Value = match std::fs::read_to_string(&file) {
        Ok(text) => serde_json::from_str(&text).with_context(|| format!("reading {}", file.display()))?,
        Err(_) => json!({}),
    };
    settings
        .as_object_mut()
        .with_context(|| format!("{} is not a JSON object", file.display()))?
        .insert("modelProvider".into(), "gemini".into());
    std::fs::create_dir_all(dir.join("antigravity-cli"))?;
    std::fs::write(&file, serde_json::to_string_pretty(&settings)?)
        .with_context(|| format!("writing {}", file.display()))
}

/// Environment that makes the Antigravity CLI keep its login in a file (as over SSH) instead of the
/// system keyring, which all configuration directories would share.
pub fn antigravity_file_login() -> Option<(String, String)> {
    std::env::var_os("SSH_CONNECTION")
        .is_none_or(|v| v.is_empty())
        .then(|| ("SSH_CONNECTION".to_string(), "127.0.0.1 0 127.0.0.1 22".to_string()))
}

/// Arguments that make the provider's CLI use this account, to put before all others.
pub fn args_for(a: &Account) -> Vec<String> {
    match (&a.home, a.provider.as_str()) {
        // Antigravity has no environment variable for its configuration directory, only this flag.
        (Some(h), "antigravity") => vec![format!("--gemini_dir={h}")],
        _ => vec![],
    }
}

/// Environment that makes the provider's CLI use this account (see also `args_for`).
pub fn env_for(a: &Account) -> Vec<(String, String)> {
    let mut env = vec![];
    if let Some(h) = &a.home {
        let var = match a.provider.as_str() {
            "claude" => "CLAUDE_CONFIG_DIR",
            "codex" => "CODEX_HOME",
            "gemini" => "GEMINI_CLI_HOME",
            "grok" => "GROK_HOME",
            "copilot" => "COPILOT_HOME",
            _ => "",
        };
        if !var.is_empty() {
            env.push((var.to_string(), h.clone()));
        }
    }
    // Runs on the current login keep the environment as it is.
    if a.provider == "antigravity" && !a.implicit && (a.home.is_some() || antigravity_token(&config_dir(a)).exists()) {
        env.extend(antigravity_file_login());
    }
    if let Some(k) = a.api_key.as_deref().filter(|k| !k.is_empty()) {
        let vars: &[&str] = match a.provider.as_str() {
            "claude" => &["ANTHROPIC_API_KEY"],
            "codex" => &["OPENAI_API_KEY", "CODEX_API_KEY"],
            "gemini" | "antigravity" => &["GEMINI_API_KEY"],
            // The variable Copilot CLI prefers over every other login.
            "copilot" => &["COPILOT_GITHUB_TOKEN"],
            _ => &["XAI_API_KEY", "GROK_CODE_XAI_API_KEY"],
        };
        env.extend(vars.iter().map(|v| (v.to_string(), k.to_string())));
    }
    env.push(("FORGETRAIN_ACCOUNT".into(), a.name.clone()));
    env
}

/// The environment variables Copilot CLI takes a GitHub token from, in its order of precedence.
/// Any of them wins over a login stored in its configuration directory.
const COPILOT_TOKEN_VARS: [&str; 3] = ["COPILOT_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"];

/// Variables to remove from the environment of a run on this account, which would make the CLI use
/// another login.
pub fn env_remove_for(a: &Account) -> Vec<String> {
    if a.provider != "copilot" || a.has_api_key {
        return vec![];
    }
    let linked = crate::github::stored_token();
    let vars: &[&str] = if a.home.is_some() {
        &COPILOT_TOKEN_VARS
    } else if linked.is_some_and(|t| is_classic_token(&t) || copilot_login(&config_dir(a)).is_some()) {
        // Every child gets the GitHub token linked in ForgeTrain as GH_TOKEN: it must not replace the
        // CLI's own login, and Copilot rejects a classic one.
        &["GH_TOKEN"]
    } else {
        &[]
    };
    vars.iter().map(|v| v.to_string()).collect()
}

/// `env_remove_for` a run on no account: the CLI's own login.
pub fn env_remove_default(provider: &str) -> Vec<String> {
    env_remove_for(&current_login(provider))
}

/// Classic personal access tokens, which Copilot CLI does not support.
fn is_classic_token(token: &str) -> bool {
    token.starts_with("ghp_")
}

fn read_jsonc(file: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(file).ok()?;
    let json: Vec<&str> = text.lines().filter(|l| !l.trim_start().starts_with("//")).collect();
    serde_json::from_str(&json.join("\n")).ok()
}

/// The `(host, user)` Copilot CLI is logged in as, from `config.json` of its directory (the token
/// itself is in the system keychain, or in that file without one).
pub fn copilot_login(dir: &Path) -> Option<(String, String)> {
    let config = read_jsonc(&dir.join("config.json"))?;
    let field = |names: [&str; 2]| names.into_iter().find_map(|n| config.get(n));
    let user = field(["lastLoggedInUser", "last_logged_in_user"])
        .filter(|u| u.is_object())
        .or_else(|| field(["loggedInUsers", "logged_in_users"])?.get(0))?;
    Some((user["host"].as_str()?.to_string(), user["login"].as_str()?.to_string()))
}

/// The token Copilot CLI keeps in its configuration file when there is no system keychain.
pub fn copilot_file_token(dir: &Path, host: &str, user: &str) -> Option<String> {
    let config = read_jsonc(&dir.join("config.json"))?;
    ["copilotTokens", "copilot_tokens"]
        .into_iter()
        .find_map(|n| config[n][format!("{host}:{user}")].as_str().map(str::to_string))
}

/// The GitHub token Copilot CLI falls back to without a login of its own: the one linked in
/// ForgeTrain, else one from the environment.
pub fn copilot_fallback_token() -> Option<String> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty() && !is_classic_token(v));
    match crate::github::stored_token() {
        // It replaces GH_TOKEN in children, unless it is a classic one (see `env_remove_for`).
        Some(t) if !is_classic_token(&t) => Some(t),
        Some(_) => env("COPILOT_GITHUB_TOKEN").or_else(|| env("GITHUB_TOKEN")),
        None => COPILOT_TOKEN_VARS.into_iter().find_map(env),
    }
}

/// Whether the GitHub CLI is logged in to github.com, which Copilot CLI can use too.
fn gh_logged_in() -> bool {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let dir = env("GH_CONFIG_DIR")
        .or_else(|| env("XDG_CONFIG_HOME").map(|d| d.join("gh")))
        .or_else(|| env("APPDATA").filter(|_| cfg!(windows)).map(|d| d.join("GitHub CLI")))
        .unwrap_or_else(|| user_home().join(".config").join("gh"));
    std::fs::read_to_string(dir.join("hosts.yml")).is_ok_and(|t| t.lines().any(|l| l.starts_with("github.com:")))
}

/// The file holding the account's login, where the provider uses one.
pub fn credential_file(a: &Account) -> Option<PathBuf> {
    let dir = config_dir(a);
    match a.provider.as_str() {
        "claude" => Some(dir.join(".credentials.json")),
        "codex" | "grok" => Some(dir.join("auth.json")),
        "gemini" => Some(dir.join("oauth_creds.json")),
        "antigravity" => Some(antigravity_token(&dir)),
        _ => None,
    }
}

/// Whether the account can run: a key, or a login stored in its configuration directory.
pub fn login_ready(a: &Account) -> bool {
    if a.has_api_key {
        return true;
    }
    if credential_file(a).is_some_and(|f| f.exists()) {
        return true;
    }
    let default = a.home.is_none();
    let set = |k: &str| std::env::var_os(k).is_some();
    match a.provider.as_str() {
        // macOS keeps Claude's login in the keychain; trust the default login there.
        "claude" => cfg!(target_os = "macos") && default,
        "gemini" => default && set("GEMINI_API_KEY"),
        // A login in the keyring cannot be checked; trust the default one once the CLI has been set up.
        "antigravity" => {
            default && antigravity_keyring() && config_dir(a).join("antigravity-cli").join("installation_id").exists()
        }
        "grok" => default && set("XAI_API_KEY"),
        "copilot" => {
            copilot_login(&config_dir(a)).is_some()
                || (default && (copilot_fallback_token().is_some() || gh_logged_in()))
        }
        _ => false,
    }
}

/// Command that logs this account in (run in a terminal on the server's machine).
pub fn login_command(a: &Account) -> Option<String> {
    if a.has_api_key {
        return None;
    }
    let cli = match a.provider.as_str() {
        "claude" => "claude /login",
        "codex" => "codex login",
        "gemini" => "gemini",
        "antigravity" => "agy",
        "copilot" => "copilot login",
        _ => "grok login",
    };
    Some(match &a.home {
        Some(_) => format!("forgetrain account login {}", a.name),
        None => cli.to_string(),
    })
}

/// Program and arguments that log an account in, with its environment.
pub fn login_program(a: &Account) -> (String, Vec<String>) {
    match a.provider.as_str() {
        "claude" => ("claude".into(), vec!["/login".into()]),
        "codex" => ("codex".into(), vec!["login".into()]),
        "gemini" => ("gemini".into(), vec![]),
        "antigravity" => ("agy".into(), args_for(a)),
        "copilot" => ("copilot".into(), vec!["login".into()]),
        _ => ("grok".into(), vec!["login".into()]),
    }
}

// ---------------------------------------------------------------- provider catalog

#[derive(Debug, Clone, Serialize)]
pub struct ProviderInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub executable: &'static str,
    pub installed: Option<String>,
    /// Version of the installed CLI, where ForgeTrain asks for it (Copilot).
    pub version: Option<String>,
    /// "free" (no account needed), "free_account" (free tier with a free account) or "paid".
    pub access: &'static str,
    pub access_note: &'static str,
    pub install_command: Option<String>,
    pub accounts: bool,
    pub live_usage: bool,
}

/// Copilot CLI through the system's package manager, else npm, else GitHub's install script.
fn copilot_install_command() -> &'static str {
    let has = |program: &str| which::which(program).is_ok();
    if cfg!(windows) && has("winget") {
        "winget install --id GitHub.Copilot --exact --accept-source-agreements --accept-package-agreements"
    } else if cfg!(target_os = "macos") && has("brew") {
        "brew install copilot-cli"
    } else if cfg!(windows) || has("npm") {
        "npm install -g @github/copilot"
    } else {
        "curl -fsSL https://gh.io/copilot-install | bash"
    }
}

/// The version `copilot --version` reports ("GitHub Copilot CLI 1.0.117."), cached for a while. None
/// when the program found is not a working Copilot CLI.
pub fn copilot_version(exe: &Path) -> Option<String> {
    type Cache = Option<(std::time::Instant, PathBuf, Option<String>)>;
    static CACHE: Mutex<Cache> = Mutex::new(None);
    let mut c = CACHE.lock().unwrap();
    if let Some((t, path, version)) = c.as_ref()
        && path == exe
        && t.elapsed() < Duration::from_secs(300)
    {
        return version.clone();
    }
    let env = [("COPILOT_AUTO_UPDATE".to_string(), "false".to_string())];
    let out = crate::procs::capture(exe, &["--version".into()], &std::env::temp_dir(), &env, "", VERSION_TIMEOUT);
    let version = out.ok().filter(|o| o.code == Some(0)).and_then(|o| parse_copilot_version(&o.stdout));
    *c = Some((std::time::Instant::now(), exe.to_path_buf(), version.clone()));
    version
}

fn parse_copilot_version(output: &str) -> Option<String> {
    let after = output.split_once("Copilot CLI ")?.1.split_whitespace().next()?.trim_end_matches('.');
    after.starts_with(|c: char| c.is_ascii_digit()).then(|| after.to_string())
}

fn install_command(id: &str) -> Option<&'static str> {
    if id == "copilot" {
        return Some(copilot_install_command());
    }
    if cfg!(windows) {
        match id {
            "claude" => Some("npm install -g @anthropic-ai/claude-code"),
            "codex" => Some("npm install -g @openai/codex"),
            "gemini" => Some("npm install -g @google/gemini-cli"),
            "antigravity" => Some(
                "powershell -NoProfile -ExecutionPolicy Bypass -Command \"irm https://antigravity.google/cli/install.ps1 | iex\"",
            ),
            "opencode" => Some("npm install -g opencode-ai"),
            "grok" => Some(
                "powershell -NoProfile -ExecutionPolicy Bypass -Command \"irm https://x.ai/cli/install.ps1 | iex\"",
            ),
            _ => None,
        }
    } else {
        match id {
            "claude" => Some("npm install -g @anthropic-ai/claude-code"),
            "codex" => Some("npm install -g @openai/codex"),
            "gemini" => Some("npm install -g @google/gemini-cli"),
            "opencode" => Some("npm install -g opencode-ai"),
            "grok" => Some("curl -fsSL https://x.ai/cli/install.sh | bash"),
            "antigravity" => Some("curl -fsSL https://antigravity.google/cli/install.sh | bash"),
            _ => None,
        }
    }
}

pub fn providers() -> Vec<ProviderInfo> {
    let entries: [(&str, &str, &str, &str, &str); 7] = [
        ("claude", "Claude Code", "claude", "paid", "Claude Pro/Max subscription or an Anthropic API key"),
        ("codex", "Codex", "codex", "paid", "ChatGPT plan or an OpenAI API key"),
        (
            "gemini",
            "Gemini CLI",
            "gemini",
            "paid",
            "Gemini API key; free personal Google accounts no longer work here: use the antigravity provider",
        ),
        (
            "antigravity",
            "Antigravity CLI",
            "agy",
            "free_account",
            "Free Individual plan with a Google account (weekly limits); a Gemini API key also works",
        ),
        (
            "grok",
            "Grok Build",
            "grok",
            "free_account",
            "Free tier with an xAI account (limits not published); API key for headless use",
        ),
        ("opencode", "OpenCode", "opencode", "free", "Free models (opencode/*-free) work without any account"),
        (
            "copilot",
            "GitHub Copilot CLI",
            "copilot",
            "paid",
            "GitHub Copilot subscription; the Free plan has only a small monthly allowance of AI credits and \
             automatic model selection",
        ),
    ];
    entries
        .into_iter()
        .map(|(id, name, exe, access, note)| (id, name, exe, access, note, which::which(exe).ok()))
        .map(|(id, name, exe, access, note, path)| ProviderInfo {
            id,
            name,
            executable: exe,
            version: path.as_deref().filter(|_| id == "copilot").and_then(copilot_version),
            installed: path.map(|p| p.to_string_lossy().into_owned()),
            access,
            access_note: note,
            install_command: install_command(id).map(str::to_string),
            accounts: ACCOUNT_PROVIDERS.contains(&id),
            live_usage: usage::supports_live(id),
        })
        .collect()
}

/// Start installing a provider's CLI in the background; output goes to `log`.
pub fn install(id: &str, log: &Path) -> Result<std::process::Child> {
    let cmd = install_command(id).with_context(|| format!("no installer known for '{id}'"))?;
    if cmd.starts_with("npm ") && which::which("npm").is_err() {
        bail!("npm is not installed; install Node.js first (https://nodejs.org), then try again");
    }
    spawn_shell(cmd, log, &[])
}

/// Run an installer command through the platform shell in the background; output goes to `log`.
pub fn spawn_shell(cmd: &str, log: &Path, env: &[(String, String)]) -> Result<std::process::Child> {
    let out = crate::procs::open_log(log)?;
    let mut c = if cfg!(windows) {
        let mut c = std::process::Command::new("cmd");
        c.args(["/D", "/C", cmd]);
        c
    } else {
        let mut c = std::process::Command::new("sh");
        c.args(["-c", cmd]);
        c
    };
    c.envs(env.iter().map(|(k, v)| (k, v)));
    c.stdin(std::process::Stdio::null()).stdout(out.try_clone()?).stderr(out);
    c.spawn().with_context(|| format!("running '{cmd}'"))
}

/// First free OpenCode model, preferring stronger families (the list changes over time).
pub fn opencode_free_model() -> Option<String> {
    static CACHE: Mutex<Option<(std::time::Instant, Option<String>)>> = Mutex::new(None);
    let mut c = CACHE.lock().unwrap();
    if let Some((t, m)) = c.as_ref()
        && t.elapsed() < Duration::from_secs(3600)
    {
        return m.clone();
    }
    let exe = which::which("opencode").ok()?;
    let args: Vec<std::ffi::OsString> = vec!["models".into(), "opencode".into()];
    let out = crate::procs::capture(&exe, &args, Path::new("."), &[], "", Duration::from_secs(60)).ok()?;
    let free: Vec<String> = out
        .stdout
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("opencode/") && l.ends_with("-free"))
        .map(String::from)
        .collect();
    let pick = ["deepseek", "glm", "minimax", "nemotron", "mimo"]
        .iter()
        .find_map(|f| free.iter().find(|m| m.contains(f)).cloned())
        .or_else(|| free.first().cloned());
    *c = Some((std::time::Instant::now(), pick.clone()));
    pick
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Accounts) {
        let d = tempfile::tempdir().unwrap();
        let a = Accounts::open(&d.path().join("a.sqlite3")).unwrap();
        (d, a)
    }

    #[test]
    fn local_limits_rank_accounts() {
        let (d, s) = store();
        let mk = |name: &str, limit: i64| {
            s.add(&NewAccount {
                name: name.into(),
                provider: "gemini".into(),
                mode: "login".into(),
                weekly_limit: Some(limit),
                home: Some(d.path().join(name).to_string_lossy().into_owned()),
                ..Default::default()
            })
            .unwrap()
        };
        let a = mk("a", 1000);
        let b = mk("b", 1000);
        for x in [&a, &b] {
            std::fs::write(Path::new(x.home.as_ref().unwrap()).join("oauth_creds.json"), "{}").unwrap();
        }
        s.record(&a.id, "p", "t", "m", 900, 0.0).unwrap();
        s.record(&b.id, "p", "t", "m", 100, 0.0).unwrap();
        match s.pick("gemini").unwrap() {
            Pick::Chosen(c) => {
                let (acc, u) = *c;
                assert_eq!(acc.name, "b");
                assert_eq!(u.remaining_pct.map(|r| r.round()), Some(90.0));
            }
            _ => panic!("expected b"),
        }
        s.record(&b.id, "p", "t", "m", 950, 0.0).unwrap();
        match s.pick("gemini").unwrap() {
            Pick::Chosen(c) => assert_eq!(c.0.name, "a"),
            _ => panic!("expected a"),
        }
        s.record(&a.id, "p", "t", "m", 200, 0.0).unwrap();
        assert!(matches!(s.pick("gemini").unwrap(), Pick::Exhausted(_)));
        assert!(matches!(s.pick("claude").unwrap(), Pick::Default));
        s.block(&a.id, Utc::now() + ChronoDuration::hours(1), "limit").unwrap();
        assert!(s.usage(&s.get("a").unwrap(), false).unwrap().status.starts_with("limit reached"));
    }

    #[test]
    fn current_logins_are_accounts_without_being_added() {
        let (d, mut s) = store();
        s.current = vec!["gemini".into()];
        let list = s.list().unwrap();
        assert_eq!(list.len(), 1);
        assert!(list[0].implicit && list[0].home.is_none() && list[0].name == "current-gemini");
        assert_eq!(env_for(&list[0]), [("FORGETRAIN_ACCOUNT".to_string(), "current-gemini".to_string())]);
        // Its ledger, allowance and pause are kept.
        s.update("current-gemini", None, Some(Some(1000))).unwrap();
        s.record("current-gemini", "p", "t", "flash", 100, 0.0).unwrap();
        s.record("current-gemini", "p", "t", "pro", 300, 0.0).unwrap();
        let a = s.get("current-gemini").unwrap();
        assert!(a.implicit);
        let u = s.usage(&a, false).unwrap();
        assert_eq!(u.tokens_7d, 400);
        let models: Vec<_> = u.model_tokens.iter().map(|m| (m.model.as_str(), m.used_pct, m.of_allowance)).collect();
        assert_eq!(models, [("pro", Some(30.0), true), ("flash", Some(10.0), true)]);
        assert!(s.remove("current-gemini").is_err());
        s.update("current-gemini", Some(false), None).unwrap();
        assert!(matches!(s.pick("gemini").unwrap(), Pick::Default), "disabled: the CLI decides, as without accounts");
        // A separate login is an additional account; registering the current one replaces its row.
        let add = |name: &str, mode: &str| {
            let home = (mode == "login").then(|| d.path().join(name).to_string_lossy().into_owned());
            let new = NewAccount {
                name: name.into(),
                provider: "gemini".into(),
                mode: mode.into(),
                home,
                ..Default::default()
            };
            s.add(&new).unwrap()
        };
        add("work", "login");
        assert_eq!(s.list().unwrap().len(), 2);
        add("main", "default");
        let names: Vec<String> = s.list().unwrap().into_iter().map(|a| a.name).collect();
        assert_eq!(names, ["work", "main"]);
        let reserved = NewAccount { name: "current-codex".into(), provider: "codex".into(), ..Default::default() };
        assert!(s.add(&reserved).is_err());
    }

    #[test]
    fn failed_checks_keep_recent_live_figures() {
        let old = json!({ "source": "live", "data_at": now(), "weekly": { "used_pct": 5.0 } });
        let kept = keep_recent(old.clone(), json!({ "error": "HTTP 429" }));
        assert_eq!((kept["weekly"]["used_pct"].as_f64(), kept["error"].as_str()), (Some(5.0), Some("HTTP 429")));
        let stale = json!({ "source": "live", "data_at": "2020-01-01T00:00:00Z", "weekly": { "used_pct": 5.0 } });
        assert!(keep_recent(stale, json!({ "error": "x" }))["weekly"].is_null());
        let session = json!({ "source": "session", "data_at": "2020-01-01T00:00:00Z", "error": "x" });
        assert_eq!(keep_recent(old, session)["source"], "live");
    }

    #[test]
    fn antigravity_and_grok_accounts() {
        let (d, s) = store();
        let add = |name: &str, provider: &str, mode: &str, key: Option<&str>| {
            s.add(&NewAccount {
                name: name.into(),
                provider: provider.into(),
                mode: mode.into(),
                api_key: key.map(str::to_string),
                ..Default::default()
            })
            .unwrap()
        };
        let login = add("g", "antigravity", "login", None);
        let home = login.home.clone().unwrap();
        assert_eq!(args_for(&login), [format!("--gemini_dir={home}")]);
        assert!(!login_ready(&login));
        let token = credential_file(&login).unwrap();
        assert!(token.starts_with(&home));
        std::fs::create_dir_all(token.parent().unwrap()).unwrap();
        std::fs::write(&token, "{}").unwrap();
        assert!(login_ready(&login));
        let env = env_for(&login);
        assert!(env.iter().all(|(k, _)| k != "GEMINI_API_KEY"), "{env:?}");

        // API keys live in their own files and reach only their account.
        for (name, provider, var) in [("gk", "antigravity", "GEMINI_API_KEY"), ("xk", "grok", "XAI_API_KEY")] {
            let a = add(name, provider, "api_key", Some("secret-key-1"));
            let a = s.get(&a.id).unwrap();
            assert!(a.has_api_key && login_ready(&a) && login_command(&a).is_none());
            assert!(env_for(&a).iter().any(|(k, v)| k == var && v == "secret-key-1"));
            let file = d.path().join("keys").join(&a.id);
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "secret-key-1");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
            }
            let in_db: Option<String> =
                s.conn().unwrap().query_row("SELECT api_key FROM accounts WHERE id=?1", [&a.id], |r| r.get(0)).unwrap();
            assert_eq!(in_db, None);
            assert!(s.list().unwrap().iter().any(|l| l.id == a.id && l.has_api_key));
            if provider == "antigravity" {
                let settings = Path::new(a.home.as_ref().unwrap()).join("antigravity-cli/settings.json");
                assert!(std::fs::read_to_string(settings).unwrap().contains("\"modelProvider\": \"gemini\""));
            }
            s.remove(&a.id).unwrap();
            assert!(!file.exists());
        }
        let g = add("x", "grok", "login", None);
        assert!(env_for(&g).iter().any(|(k, v)| k == "GROK_HOME" && Some(v) == g.home.as_ref()));
    }

    #[test]
    fn copilot_accounts_and_logins() {
        let (_d, s) = store();
        let add = |name: &str, mode: &str, key: Option<&str>| {
            s.add(&NewAccount {
                name: name.into(),
                provider: "copilot".into(),
                mode: mode.into(),
                api_key: key.map(str::to_string),
                ..Default::default()
            })
        };
        let a = add("gh", "login", None).unwrap();
        let home = a.home.clone().unwrap();
        assert!(env_for(&a).iter().any(|(k, v)| k == "COPILOT_HOME" && *v == home));
        assert_eq!(env_remove_for(&a), COPILOT_TOKEN_VARS, "an environment token would replace its login");
        let config = Path::new(&home).join("config.json");
        // The file exists from the first start of the CLI: only a user in it counts.
        std::fs::write(&config, "// managed automatically.\n{\"firstLaunchAt\": \"x\"}").unwrap();
        assert!(!login_ready(&a) && credential_file(&a).is_none());
        std::fs::write(
            &config,
            "// managed automatically.\n{\"lastLoggedInUser\": {\"host\": \"https://github.com\", \"login\": \"me\"},\n\
             \"copilotTokens\": {\"https://github.com:me\": \"gho_x\"}}",
        )
        .unwrap();
        assert!(login_ready(&a));
        let (host, user) = copilot_login(Path::new(&home)).unwrap();
        assert_eq!((host.as_str(), user.as_str()), ("https://github.com", "me"));
        assert_eq!(copilot_file_token(Path::new(&home), &host, &user).as_deref(), Some("gho_x"));

        assert!(add("old", "api_key", Some("ghp_classic")).unwrap_err().to_string().contains("classic"));
        let k = add("pat", "api_key", Some("github_pat_x")).unwrap();
        assert!(env_for(&k).contains(&("COPILOT_GITHUB_TOKEN".into(), "github_pat_x".into())));
        assert!(env_remove_for(&k).is_empty() && k.home.is_some() && login_ready(&k));
    }

    #[test]
    fn copilot_is_in_the_catalog() {
        let list = providers();
        let c = list.iter().find(|p| p.id == "copilot").unwrap();
        let install = c.install_command.as_deref().unwrap();
        assert!(
            ["@github/copilot", "GitHub.Copilot", "copilot-cli", "gh.io/copilot-install"]
                .iter()
                .any(|s| install.contains(s))
        );
        assert!(c.access == "paid" && c.accounts && c.live_usage && c.access_note.contains("Free plan"));
        assert_eq!(
            parse_copilot_version("GitHub Copilot CLI 1.0.117.\nRun 'copilot update'").as_deref(),
            Some("1.0.117")
        );
        assert_eq!(parse_copilot_version("The copilot command runs GitHub Copilot CLI through VS Code"), None);
    }

    #[test]
    fn antigravity_is_in_the_catalog() {
        let list = providers();
        let a = list.iter().find(|p| p.id == "antigravity").unwrap();
        assert_eq!((a.executable, a.access, a.accounts), ("agy", "free_account", true));
        let script =
            if cfg!(windows) { "antigravity.google/cli/install.ps1" } else { "antigravity.google/cli/install.sh" };
        assert!(a.install_command.as_deref().unwrap().contains(script));
        assert!(list.iter().find(|p| p.id == "gemini").unwrap().access_note.contains("antigravity"));
    }

    #[test]
    fn env_selects_the_account() {
        let (d, s) = store();
        let a = s
            .add(&NewAccount {
                name: "work".into(),
                provider: "codex".into(),
                home: Some(d.path().join("cx").to_string_lossy().into_owned()),
                ..Default::default()
            })
            .unwrap();
        let env = env_for(&a);
        assert!(env.iter().any(|(k, v)| k == "CODEX_HOME" && v.ends_with("cx")));
        let k = s
            .add(&NewAccount {
                name: "key".into(),
                provider: "grok".into(),
                mode: "api_key".into(),
                api_key: Some("xai-1".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(env_for(&k).iter().any(|(k, v)| k == "XAI_API_KEY" && v == "xai-1"));
        assert!(serde_json::to_string(&k).unwrap().find("xai-1").is_none(), "keys are never serialized");
        assert!(s.add(&NewAccount { name: "work".into(), provider: "codex".into(), ..Default::default() }).is_err());
    }
}
