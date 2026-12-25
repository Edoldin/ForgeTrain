//! Notifications on a phone through ntfy (https://ntfy.sh, or a server of one's own), about what needs
//! a person: failures, work waiting to be landed and paused queues. Whoever knows the topic can read
//! them, so like the API token these settings belong to the user, never to `ForgeTrain.toml`: they
//! are kept in the per-user ForgeTrain directory.

use crate::config::Config;
use crate::failure;
use crate::remote;
use crate::server::hub_dir;
use crate::store::{Event, Store, Task, now};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const DEFAULT_SERVER: &str = "https://ntfy.sh";
const TIMEOUT: Duration = Duration::from_secs(10);
/// What can be notified: (id, what the dashboard calls it, on by default).
pub const KINDS: &[(&str, &str, bool)] = &[
    ("question", "An agent asks you something, or a pull request waits for you", true),
    ("failed", "A task fails or a train cannot land", true),
    ("judged", "The judge finds that finished work falls short of the task", true),
    ("ready", "Work is ready for you to land or merge", true),
    ("paused", "New runs are paused (budget, usage limits, too much waiting to land)", true),
    ("landed", "Work lands", false),
    ("improved", "The improved text or the proposed scenarios of a task wait for you", false),
];
/// A pause is recorded again every half hour while it lasts, but notified once.
const SAME_PAUSE: Duration = Duration::from_secs(45 * 60);
/// Tasks named in one notification.
const NAMED: usize = 5;
/// A notification that cannot be delivered is tried this many times, and at most this many wait.
const ATTEMPTS: u32 = 5;
const QUEUE: usize = 50;
/// Events looked at in one go.
const EVENTS: usize = 500;

// ---------------------------------------------------------------- settings

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enabled: bool,
    pub server: String,
    pub topic: String,
    /// Access token of a server that asks for one.
    pub token: String,
    pub events: Vec<String>,
    /// The kinds there were when `events` was chosen: newer ones follow their default.
    #[serde(default = "first_kinds")]
    known: Vec<String>,
    /// Name projects and tasks and say why they failed; otherwise only how many.
    pub details: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            server: DEFAULT_SERVER.into(),
            topic: String::new(),
            token: String::new(),
            events: KINDS.iter().filter(|k| k.2).map(|k| k.0.to_string()).collect(),
            known: all_kinds(),
            details: true,
        }
    }
}

fn all_kinds() -> Vec<String> {
    KINDS.iter().map(|k| k.0.to_string()).collect()
}

/// The kinds of the versions that did not store them.
fn first_kinds() -> Vec<String> {
    ["failed", "judged", "ready", "paused", "landed"].map(String::from).to_vec()
}

/// What the dashboard sends to change the settings.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub enabled: bool,
    /// Empty: ntfy.sh.
    #[serde(default)]
    pub server: String,
    /// Absent or empty: keep the stored one.
    #[serde(default)]
    pub token: String,
    pub events: Vec<String>,
    pub details: bool,
    /// Move to a new topic; phones must subscribe again.
    #[serde(default)]
    pub new_topic: bool,
}

fn file() -> PathBuf {
    hub_dir().join("notify.json")
}

impl Settings {
    pub fn load() -> Result<Self> {
        let path = file();
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text).with_context(|| format!("reading {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    fn parse(text: &str) -> Result<Self> {
        let mut s: Self = serde_json::from_str(text)?;
        let new = KINDS.iter().filter(|k| k.2 && !s.known.iter().any(|known| known == k.0));
        s.events.extend(new.map(|k| k.0.to_string()));
        s.known = all_kinds();
        Ok(s)
    }

    pub fn save(&self) -> Result<()> {
        remote::write_private(&file(), &serde_json::to_string_pretty(self)?)
    }

    pub fn changed(&self, change: Change) -> Result<Self> {
        let server = match change.server.trim().trim_end_matches('/') {
            "" => DEFAULT_SERVER.to_string(),
            s => s.to_string(),
        };
        let host = server.strip_prefix("https://").or_else(|| server.strip_prefix("http://"));
        if host.is_none_or(|h| h.is_empty() || h.contains(|c: char| c.is_whitespace() || "/@?#".contains(c))) {
            bail!("'{server}' is not the address of an ntfy server, such as {DEFAULT_SERVER}");
        }
        if let Some(e) = change.events.iter().find(|e| !KINDS.iter().any(|k| k.0 == e.as_str())) {
            bail!("unknown notification '{e}'");
        }
        let token = match change.token.trim() {
            // The token of one server is never sent to another.
            "" if server == self.server => self.token.clone(),
            "" => String::new(),
            t if t.contains(|c: char| !c.is_ascii_graphic()) => bail!("the access token has invalid characters"),
            t => t.to_string(),
        };
        let topic = if change.new_topic || self.topic.is_empty() {
            format!("forgetrain-{}", uuid::Uuid::new_v4().simple())
        } else {
            self.topic.clone()
        };
        let (events, known) = (change.events, all_kinds());
        Ok(Self { enabled: change.enabled, server, topic, token, events, known, details: change.details })
    }

    /// As the dashboard shows them; the access token itself is not given back.
    pub fn json(&self, last: &Last) -> Value {
        let subscribe = self.enabled.then(|| format!("{}/{}", self.server, self.topic));
        json!({
            "enabled": self.enabled,
            "server": self.server,
            "topic": self.enabled.then_some(&self.topic),
            "subscribe": subscribe,
            "qr": subscribe.as_deref().and_then(remote::qr_svg),
            "has_token": !self.token.is_empty(),
            "events": self.events,
            "details": self.details,
            "kinds": KINDS.iter().map(|(id, label, _)| json!({ "id": id, "label": label })).collect::<Vec<_>>(),
            "last_sent": last.sent,
            "last_error": last.error,
        })
    }
}

// ---------------------------------------------------------------- messages

#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub title: String,
    pub body: String,
    /// 1 (lowest) to 5; phones ring from 3.
    pub priority: u8,
    /// Emoji shown next to the title, by its ntfy name.
    pub tag: &'static str,
    /// Where a tap leads in the dashboard: query and fragment.
    pub place: String,
}

pub fn test_message() -> Message {
    Message {
        title: "ForgeTrain can reach this phone".into(),
        body: "You will be told here when something needs you.".into(),
        priority: 3,
        tag: "steam_locomotive",
        place: String::new(),
    }
}

/// The part of the dashboard address other devices can open, if any.
pub fn dashboard(addr: std::net::SocketAddr) -> Option<String> {
    let mut found = remote::addresses(addr, remote::tailscale_ip());
    found.retain(|a| a.remote);
    // A phone away from home still reaches the Tailscale address.
    found.sort_by_key(|a| a.label != "Tailscale");
    found.into_iter().next().map(|a| a.url)
}

pub enum SendError {
    /// Worth trying again.
    Later(anyhow::Error),
    /// The server refused it.
    Refused(anyhow::Error),
}

impl SendError {
    pub fn into_inner(self) -> anyhow::Error {
        match self {
            Self::Later(e) | Self::Refused(e) => e,
        }
    }
}

pub fn send(s: &Settings, m: &Message, dashboard: Option<&str>) -> std::result::Result<(), SendError> {
    let mut body = json!({
        "topic": s.topic, "title": m.title, "message": m.body, "priority": m.priority, "tags": [m.tag],
    });
    if let Some(url) = dashboard {
        body["click"] = json!(format!("{url}{}", m.place));
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .into();
    let mut req = agent.post(&s.server).header("User-Agent", "forgetrain");
    if !s.token.is_empty() {
        req = req.header("Authorization", format!("Bearer {}", s.token));
    }
    let status = match req.send_json(&body) {
        Ok(resp) => resp.status().as_u16(),
        Err(e) => return Err(SendError::Later(anyhow::Error::new(e).context(format!("contacting {}", s.server)))),
    };
    let refused = |why: &str| anyhow::anyhow!("{} answered HTTP {status}{why}", s.server);
    match status {
        200..=299 => Ok(()),
        401 | 403 => Err(SendError::Refused(refused(": it needs a valid access token"))),
        429 => Err(SendError::Later(refused(": too many notifications"))),
        500..=599 => Err(SendError::Later(refused(""))),
        _ => Err(SendError::Refused(refused(": is it an ntfy server?"))),
    }
}

// ---------------------------------------------------------------- watching

/// How the last deliveries went.
#[derive(Debug, Clone, Default)]
pub struct Last {
    pub sent: Option<String>,
    pub error: Option<String>,
}

/// Follows the events of the projects served and turns them into notifications.
#[derive(Default)]
pub struct Watcher {
    /// Last event seen of each project, by its directory: a reloaded one goes on where it was.
    seen: HashMap<PathBuf, i64>,
    /// When each pause of each project was last recorded.
    pauses: HashMap<(PathBuf, String), Instant>,
    queue: VecDeque<Message>,
    attempts: u32,
    retry_at: Option<Instant>,
}

impl Watcher {
    /// Queue what happened in a project since the last call. What happened before the first one, or
    /// while notifications are off, is not notified.
    pub fn look(
        &mut self,
        s: &Settings,
        name: &str,
        root: &std::path::Path,
        store: &Store,
        cfg: &Config,
    ) -> Result<()> {
        let Some(&after) = self.seen.get(root) else {
            self.seen.insert(root.to_path_buf(), store.last_event()?);
            return Ok(());
        };
        let events = store.events_after(after, EVENTS)?;
        let Some(last) = events.last() else { return Ok(()) };
        self.seen.insert(root.to_path_buf(), last.id);
        if !s.enabled {
            return Ok(());
        }
        let wants = |kind: &str| s.events.iter().any(|e| e == kind);
        if wants("question") {
            for e in events.iter().filter(|e| e.kind == "asked") {
                let Some(t) = e.task_id.as_deref().and_then(|id| store.task(id).ok()) else { continue };
                // Already answered, or asked again since.
                if t.recovery.open_question().is_none_or(|q| q.question != e.details) {
                    continue;
                }
                if t.recovery.open_question().is_some_and(|q| !q.step.is_empty()) {
                    let title = "Waits for your approval".into();
                    let risk = t.recovery.risk.as_ref().filter(|r| r.unapproved() && cfg.validation.risk != "off");
                    let delicate = risk.map(|r| format!("\nDelicate: {}", r.summary())).unwrap_or_default();
                    let body = format!("{}{delicate}", t.title);
                    self.push(message(s, name, title, body, 4, "question", Some(&t.id)));
                    continue;
                }
                let body = format!("{}\n{}", t.title, e.details);
                self.push(message(s, name, "An agent asks you".into(), body, 4, "question", Some(&t.id)));
            }
        }
        if wants("question") {
            for e in &events {
                let title = match e.kind.as_str() {
                    "pr_needs_you" => "A pull request needs you",
                    "pr_comment_waits" => "New comments on a pull request",
                    _ => continue,
                };
                self.push(message(s, name, title.into(), e.details.clone(), 4, "question", None));
            }
        }
        if wants("improved") {
            for e in events.iter().filter(|e| e.kind == "improve_proposed") {
                let Some(t) = e.task_id.as_deref().and_then(|id| store.task(id).ok()) else { continue };
                if let Some(p) = t.open_proposal() {
                    self.push(message(
                        s,
                        name,
                        "Improved text to review".into(),
                        p.title.clone(),
                        3,
                        "memo",
                        Some(&t.id),
                    ));
                }
            }
        }
        if wants("improved") {
            for e in events.iter().filter(|e| e.kind == "scenarios_proposed") {
                let Some(t) = e.task_id.as_deref().and_then(|id| store.task(id).ok()) else { continue };
                if store.scenarios(&t.id).is_ok_and(|s| !s.proposed.is_empty()) {
                    self.push(message(s, name, "Scenarios to review".into(), t.title.clone(), 3, "memo", Some(&t.id)));
                }
            }
        }
        if wants("paused") {
            for e in &events {
                let Some(title) = pause_title(&e.kind) else { continue };
                let before = self.pauses.insert((root.to_path_buf(), e.kind.clone()), Instant::now());
                if before.is_none_or(|t| t.elapsed() > SAME_PAUSE) {
                    self.push(message(s, name, title.into(), e.details.clone(), 4, "pause_button", None));
                }
            }
        }
        // Tasks that are still in the state they moved to: some move on by themselves.
        let moved = |to: &str| -> Vec<Task> {
            let mut tasks: Vec<Task> = vec![];
            for id in events.iter().filter(|e| moved_to(e) == Some(to)).filter_map(|e| e.task_id.as_deref()) {
                if !tasks.iter().any(|t| t.id == id) {
                    tasks.extend(store.task(id).ok().filter(|t| t.status == to));
                }
            }
            tasks
        };
        if wants("failed") {
            let failed = moved("failed");
            if !failed.is_empty() {
                let body = match &failed[..] {
                    [t] => match failure::explain(t, None) {
                        Some(e) => format!("{}\n{}: {}", t.title, e.label, e.cause),
                        None => t.title.clone(),
                    },
                    many => titles(many),
                };
                self.push(message(s, name, counted(failed.len(), "failed"), body, 4, "x", only(&failed)));
            }
            for e in &events {
                let title = match e.kind.as_str() {
                    "land_failed" => "A train could not land",
                    "pr_closed" => "A pull request was closed without merging",
                    "auto_merge_failed" => "Auto-merge could not be requested",
                    _ => continue,
                };
                self.push(message(s, name, title.into(), e.details.clone(), 4, "x", None));
            }
        }
        // With "enforce" the work is fixed by itself; if that does not help, the failure is notified.
        if wants("judged") {
            let report = cfg.validation.judge == "report";
            for e in events.iter().filter(|e| e.kind == "step_noted" || report && e.kind == "judged_unmet") {
                let Some(t) = e.task_id.as_deref().and_then(|id| store.task(id).ok()) else { continue };
                let body = format!("{}\n{}", t.title, e.details);
                self.push(message(s, name, "Work falls short".into(), body, 3, "mag", Some(&t.id)));
            }
        }
        if wants("ready") {
            match cfg.integration.land.as_str() {
                "manual" => {
                    let ready = moved("integrable");
                    if !ready.is_empty() {
                        let title = format!("{} ready to land", count(ready.len()));
                        self.push(message(s, name, title, titles(&ready), 3, "vertical_traffic_light", None));
                    }
                }
                "pr" if !cfg.integration.auto_merge => {
                    for e in events.iter().filter(|e| e.kind == "pr_requested") {
                        let title = "A pull request is ready to merge".into();
                        self.push(message(s, name, title, e.details.clone(), 3, "vertical_traffic_light", None));
                    }
                }
                _ => {}
            }
        }
        if wants("landed") {
            let landed = moved("merged");
            if !landed.is_empty() {
                let title = counted(landed.len(), "landed");
                self.push(message(s, name, title, titles(&landed), 2, "white_check_mark", only(&landed)));
            }
        }
        Ok(())
    }

    fn push(&mut self, m: Message) {
        if self.queue.len() == QUEUE {
            self.queue.pop_front();
            self.attempts = 0;
        }
        self.queue.push_back(m);
    }

    /// Deliver what is queued. None when there was nothing to do; an error is that of the last try.
    pub fn deliver(&mut self, s: &Settings, dashboard: impl FnOnce() -> Option<String>) -> Option<Result<()>> {
        if !s.enabled {
            self.queue.clear();
            self.attempts = 0;
            self.retry_at = None;
            return None;
        }
        if self.queue.is_empty() || self.retry_at.is_some_and(|t| Instant::now() < t) {
            return None;
        }
        let dashboard = dashboard();
        let mut result = Ok(());
        while let Some(m) = self.queue.front() {
            match send(s, m, dashboard.as_deref()) {
                Ok(()) => result = Ok(()),
                Err(SendError::Later(e)) if self.attempts + 1 < ATTEMPTS => {
                    self.attempts += 1;
                    self.retry_at = Some(Instant::now() + Duration::from_secs(30) * self.attempts);
                    return Some(Err(e));
                }
                Err(e) => result = Err(e.into_inner()),
            }
            self.queue.pop_front();
            self.attempts = 0;
            self.retry_at = None;
        }
        Some(result)
    }
}

fn pause_title(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "budget_paused" => "Paused: daily budget reached",
        "accounts_exhausted" => "Paused: no account has usage left",
        "unlanded_paused" => "Paused: too much work waiting to land",
        _ => return None,
    })
}

/// The state a "state" event ("running -> failed: why") says its task moved to.
fn moved_to(e: &Event) -> Option<&str> {
    let to = (e.kind == "state").then(|| e.details.split_once(" -> "))??.1;
    to.split(':').next()
}

fn count(n: usize) -> String {
    if n == 1 { "1 task".into() } else { format!("{n} tasks") }
}

fn counted(n: usize, what: &str) -> String {
    if n == 1 { format!("Task {what}") } else { format!("{n} tasks {what}") }
}

fn only(tasks: &[Task]) -> Option<&str> {
    if let [t] = tasks { Some(&t.id) } else { None }
}

fn titles(tasks: &[Task]) -> String {
    let mut lines: Vec<String> = tasks.iter().take(NAMED).map(|t| t.title.clone()).collect();
    if tasks.len() > NAMED {
        lines.push(format!("and {} more", tasks.len() - NAMED));
    }
    lines.join("\n")
}

fn message(
    s: &Settings,
    project: &str,
    title: String,
    body: String,
    priority: u8,
    tag: &'static str,
    task: Option<&str>,
) -> Message {
    if !s.details {
        let body = "Open the dashboard for the details.".into();
        return Message { title, body, priority, tag, place: String::new() };
    }
    let mut short: String = body.chars().take(600).collect();
    if short.len() < body.len() {
        short.push('…');
    }
    let place = format!(
        "?project={}{}",
        remote::percent_encode(project),
        task.map(|id| format!("#work/task/{id}")).unwrap_or_default()
    );
    Message { title: format!("{title} · {project}"), body: short, priority, tag, place }
}

/// The outcome of a delivery, for the dashboard.
pub fn record(last: &mut Last, result: &Result<()>) {
    match result {
        Ok(()) => *last = Last { sent: Some(now()), error: None },
        Err(e) => last.error = Some(format!("{e:#}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    struct Fixture {
        _dir: tempfile::TempDir,
        store: Store,
        cfg: Config,
        settings: Settings,
        watcher: Watcher,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(&dir.path().join("s.sqlite3")).unwrap();
            let settings = Settings { enabled: true, topic: "t".into(), ..Default::default() };
            let mut f = Self { _dir: dir, store, cfg: Config::default(), settings, watcher: Watcher::default() };
            assert!(f.look().is_empty());
            f
        }

        fn look(&mut self) -> Vec<Message> {
            self.watcher.look(&self.settings, "shop & co", Path::new("/r"), &self.store, &self.cfg).unwrap();
            self.watcher.queue.drain(..).collect()
        }

        /// A task moved through `states`.
        fn task(&self, title: &str, states: &[&str]) -> String {
            let id = self.store.add_task(title, "", true).unwrap().id;
            assert!(self.store.claim(&id).unwrap());
            for s in states {
                self.store.transition(&id, s, (*s == "failed").then_some("check 'make' failed; retry")).unwrap();
            }
            id
        }
    }

    #[test]
    fn a_pull_request_is_notified_when_it_waits_for_the_user() {
        let mut f = Fixture::new();
        for kind in ["pr_checks_failed", "pr_fix_queued", "pr_updated", "pr_comment"] {
            f.store.event(None, Some("t1"), kind, "x").unwrap();
        }
        assert!(f.look().is_empty(), "ForgeTrain deals with it");
        f.store.event(None, Some("t1"), "pr_needs_you", "gave up").unwrap();
        f.store.event(None, Some("t1"), "pr_comment_waits", "ana: rename it").unwrap();
        let titles: Vec<_> = f.look().into_iter().map(|m| m.title).collect();
        assert_eq!(titles, ["A pull request needs you · shop & co", "New comments on a pull request · shop & co"]);
    }

    #[test]
    fn failures_are_notified_together_and_link_to_the_task() {
        let mut f = Fixture::new();
        let id = f.task("Add login", &["failed"]);
        let m = f.look();
        assert_eq!(m.len(), 1, "{m:?}");
        assert_eq!(m[0].title, "Task failed · shop & co");
        assert_eq!(m[0].body, "Add login\nTask check failed: check 'make' failed");
        assert_eq!(m[0].place, format!("?project=shop%20%26%20co#work/task/{id}"));
        assert!(f.look().is_empty(), "notified once");

        for n in 0..7 {
            f.task(&format!("T{n}"), &["failed"]);
        }
        let m = f.look();
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].title, "7 tasks failed · shop & co");
        assert!(m[0].body.ends_with("T4\nand 2 more"), "{}", m[0].body);
    }

    #[test]
    fn a_failure_already_retried_is_not_notified() {
        let mut f = Fixture::new();
        f.task("Flaky", &["failed", "ready"]);
        assert!(f.look().is_empty());
    }

    #[test]
    fn ready_work_is_notified_only_when_a_person_lands_it() {
        let mut f = Fixture::new();
        f.cfg.integration.land = "manual".into();
        f.task("A", &["completed", "integrable"]);
        f.task("B", &["completed", "integrable"]);
        assert_eq!(f.look()[0].title, "2 tasks ready to land · shop & co");

        f.cfg.integration.land = "push".into();
        f.task("C", &["completed", "integrable"]);
        assert!(f.look().is_empty());

        f.cfg.integration.land = "pr".into();
        f.store.event(None, Some("tr"), "pr_requested", "https://example.com/pull/1").unwrap();
        assert_eq!(f.look()[0].body, "https://example.com/pull/1");
        f.cfg.integration.auto_merge = true;
        f.store.event(None, Some("tr"), "pr_requested", "https://example.com/pull/2").unwrap();
        assert!(f.look().is_empty());
    }

    #[test]
    fn a_question_is_notified_until_it_is_answered() {
        let mut f = Fixture::new();
        let id = f.task("Export", &[]);
        f.store.ask(&id, "CSV or JSON?").unwrap();
        let m = f.look();
        assert_eq!((m.len(), m[0].body.as_str()), (1, "Export\nCSV or JSON?"));
        assert!(m[0].place.ends_with(&format!("#work/task/{id}")));

        f.store.answer(&id, "CSV").unwrap();
        assert!(f.store.claim(&id).unwrap());
        f.store.ask(&id, "Which separator?").unwrap();
        f.store.answer(&id, "commas").unwrap();
        assert!(f.look().is_empty(), "answered in the meantime");
    }

    #[test]
    fn improved_text_is_notified_if_chosen_until_it_is_decided() {
        let mut f = Fixture::new();
        for (chosen, decided, expected) in [(false, false, 0), (true, false, 1), (true, true, 0)] {
            f.settings.events = if chosen { vec!["improved".into()] } else { Settings::default().events };
            let t = f.store.add_task("export", "", true).unwrap();
            let p = crate::refine::Proposal { title: "Export CSV".into(), old_title: t.title, ..Default::default() };
            f.store.update_recovery(&t.id, |r| r.proposal = Some(p)).unwrap();
            f.store.event(Some(&t.id), None, "improve_proposed", "Export CSV").unwrap();
            if decided {
                f.store.discard_proposal(&t.id).unwrap();
            }
            assert_eq!(f.look().len(), expected, "{chosen} {decided}");
        }
    }

    #[test]
    fn new_kinds_follow_their_default_in_stored_settings() {
        let s = Settings::parse(r#"{"enabled": true, "topic": "t", "events": ["failed"]}"#).unwrap();
        assert_eq!(s.events, ["failed", "question"]);
        // Once stored, a kind that was not chosen stays off.
        let off = Settings { events: vec!["failed".into()], ..s };
        assert_eq!(Settings::parse(&serde_json::to_string(&off).unwrap()).unwrap().events, ["failed"]);
    }

    #[test]
    fn work_that_falls_short_is_notified_unless_it_is_fixed_by_itself() {
        let mut f = Fixture::new();
        let id = f.task("Add --json", &["completed"]);
        for (mode, expected) in [("report", 1), ("enforce", 0)] {
            f.cfg.validation.judge = mode.into();
            f.store.event(Some(&id), None, "judged_unmet", "does not do what was asked: no flag").unwrap();
            assert_eq!(f.look().len(), expected, "{mode}");
        }
    }

    #[test]
    fn a_lasting_pause_is_notified_once() {
        let mut f = Fixture::new();
        for expected in [1, 0] {
            f.store.event(None, None, "budget_paused", "$5.00 of $5.00").unwrap();
            assert_eq!(f.look().len(), expected);
        }
    }

    #[test]
    fn only_chosen_events_are_notified_and_nothing_from_while_it_was_off() {
        let mut f = Fixture::new();
        f.settings.events = vec!["landed".into()];
        f.task("A", &["failed"]);
        f.task("B", &["completed", "integrable", "merged"]);
        assert_eq!(f.look().into_iter().map(|m| m.title).collect::<Vec<_>>(), ["Task landed · shop & co"]);
        f.settings = Settings { enabled: false, ..Default::default() };
        f.task("C", &["failed"]);
        assert!(f.look().is_empty());
        f.settings.enabled = true;
        assert!(f.look().is_empty());
    }

    #[test]
    fn without_details_nothing_is_named() {
        let mut f = Fixture::new();
        f.settings.details = false;
        f.task("Secret plan", &["failed"]);
        let m = f.look().remove(0);
        assert_eq!((m.title.as_str(), m.place.as_str()), ("Task failed", ""));
        assert!(!m.body.contains("Secret") && !m.body.contains("make"));
    }

    fn change(server: &str, token: &str) -> Change {
        Change {
            enabled: true,
            server: server.into(),
            token: token.into(),
            events: vec!["failed".into()],
            details: true,
            new_topic: false,
        }
    }

    #[test]
    fn settings_are_checked_and_a_token_stays_with_its_server() {
        let own = Settings::default().changed(change("https://ntfy.example.com/", "tk_1")).unwrap();
        assert_eq!((own.server.as_str(), own.token.as_str()), ("https://ntfy.example.com", "tk_1"));
        assert_eq!(own.topic.len(), "forgetrain-".len() + 32);
        let same = own.changed(change("https://ntfy.example.com", "")).unwrap();
        assert_eq!((&same.token, &same.topic), (&own.token, &own.topic));
        let other = own.changed(change("", "")).unwrap();
        assert_eq!((other.server.as_str(), other.token.as_str()), (DEFAULT_SERVER, ""));
        let moved = own.changed(Change { new_topic: true, ..change("", "") }).unwrap();
        assert_ne!(moved.topic, own.topic);
        for bad in ["ntfy.sh", "ftp://x", "https://", "https://ntfy.sh/topic", "https://u:p@ntfy.sh", "https://a b"] {
            assert!(own.changed(change(bad, "")).is_err(), "{bad}");
        }
        assert!(own.changed(change("", "a\r\nb")).is_err());
        assert!(own.changed(Change { events: vec!["nope".into()], ..change("", "") }).is_err());
        assert!(!own.json(&Last::default()).to_string().contains("tk_1"), "the token is not given back");
    }

    #[test]
    fn an_unreachable_server_is_tried_again_later() {
        let mut f = Fixture::new();
        f.settings.server = "http://127.0.0.1:9".into();
        f.watcher.push(test_message());
        assert!(f.watcher.deliver(&f.settings, || None).unwrap().is_err());
        assert_eq!(f.watcher.queue.len(), 1);
        assert!(f.watcher.deliver(&f.settings, || None).is_none(), "not before its time");
        for _ in 1..ATTEMPTS {
            f.watcher.retry_at = None;
            assert!(f.watcher.deliver(&f.settings, || None).unwrap().is_err());
        }
        assert!(f.watcher.queue.is_empty(), "given up");
    }
}
