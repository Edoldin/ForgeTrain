//! Checks on other computers. A helper is a computer of the user that joined this server
//! (`forgetrain join`) to lend it computing power: it gets the commit to check and the command, runs it
//! and sends back what it printed. It gets no agent, no account and no API token, only a token of its
//! own that opens nothing but `/api/helper/`.
//!
//! The helper always calls the server, so that it needs no open port. Whatever goes wrong with one only
//! costs time: the engine runs the check here when a helper is lost, and runs every check again here
//! before it calls work failed.

use crate::activity::{self, Board, Doing};
use crate::gitops;
use crate::machines::{self, Did, Machine};
use crate::procs::{self, Outcome};
use crate::remote::write_private;
use crate::server::hub_dir;
use crate::store::now;
use crate::sysmon;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// What both ends must agree on.
const PROTOCOL: u32 = 1;
/// An invitation is good for this long, once.
const INVITE: Duration = Duration::from_secs(15 * 60);
/// How long the server holds a helper's question for work.
const HOLD: Duration = Duration::from_secs(20);
/// A helper not heard of for this long is away.
const AWAY: Duration = Duration::from_secs(45);
/// A helper that does not take a check it was given within this long is lost.
const TAKE: Duration = Duration::from_secs(15);
/// A helper that stops reporting on its check for this long is lost, for both ends.
const LOST: Duration = Duration::from_secs(60);
/// Time beyond a check's own limit before the server stops waiting for it.
const GRACE: Duration = Duration::from_secs(120);
/// How often a helper says how its computer is doing, and how long that is good for.
const MACHINE_EVERY: Duration = Duration::from_secs(5);
const MACHINE_GOOD: Duration = Duration::from_secs(30);
const REPORT_EVERY: Duration = Duration::from_millis(700);
const CHUNK: usize = 4 * 1024 * 1024;
const LOG_CHUNK: usize = 256 * 1024;
/// Commits a helper keeps of each project, for the next ones to build on.
const KEPT: usize = 30;
const JOBS_MAX: usize = 16;

fn digest(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn is_hex(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn secret() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

/// Whether `command` is one of `patterns`, where `*` stands for anything.
pub fn may_run(patterns: &[String], command: &str) -> bool {
    patterns.iter().any(|p| glob(p.trim(), command.trim()))
}

fn glob(pattern: &str, text: &str) -> bool {
    let Some((head, rest)) = pattern.split_once('*') else { return pattern == text };
    let Some(mut text) = text.strip_prefix(head) else { return false };
    let mut parts: Vec<&str> = rest.split('*').collect();
    let last = parts.pop().unwrap_or_default();
    for part in parts {
        let Some(at) = text.find(part) else { return false };
        text = &text[at + part.len()..];
    }
    text.ends_with(last)
}

// ---------------------------------------------------------------- the server's side

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Member {
    id: String,
    name: String,
    /// SHA-256 of its token.
    token: String,
    os: String,
    joined: String,
}

struct Live {
    seen: Instant,
    /// Checks it runs at a time.
    slots: usize,
    version: String,
    /// How its computer is doing, and when it said so. Older versions do not say.
    machine: Option<(Instant, Machine)>,
}

/// A check to run on a helper.
pub struct Request<'a> {
    /// The repository, which has `commit`.
    pub root: &'a Path,
    pub commit: &'a str,
    pub command: &'a str,
    pub shell: &'a [String],
    pub env: Vec<(String, String)>,
    pub timeout: Option<Duration>,
    pub log: &'a Path,
    /// Where the check is noted while the helper runs it.
    pub board: &'a Board,
    pub doing: Doing,
}

struct Job {
    helper: String,
    root: PathBuf,
    project: String,
    log: PathBuf,
    /// What the helper gets.
    order: Value,
    commit: String,
    since: String,
    command: String,
    taken: bool,
    heard: Instant,
    /// Its objects are being packed: the helper waits for them.
    packing: bool,
    pack: Option<PathBuf>,
    /// The command started.
    begun: Option<Instant>,
    /// Bytes of output received.
    received: u64,
    done: Option<std::result::Result<Outcome, String>>,
}

impl Drop for Job {
    fn drop(&mut self) {
        if let Some(p) = &self.pack {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[derive(Default)]
struct State {
    live: HashMap<String, Live>,
    jobs: HashMap<String, Job>,
    /// Hash of the code and when it was made.
    invites: Vec<(String, Instant)>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
/// Held while the list of helpers changes.
static MEMBERS: Mutex<()> = Mutex::new(());

fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(state.get_or_insert_with(State::default))
}

fn members_file() -> PathBuf {
    hub_dir().join("helpers.json")
}

fn members() -> Result<Vec<Member>> {
    let path = members_file();
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).with_context(|| format!("reading {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn save_members(list: &[Member]) -> Result<()> {
    write_private(&members_file(), &serde_json::to_string_pretty(list)?)
}

/// A code that lets one computer join, once and for a while.
pub fn invite() -> String {
    let code = uuid::Uuid::new_v4().simple().to_string();
    with(|s| {
        s.invites.retain(|(_, at)| at.elapsed() < INVITE);
        s.invites.push((digest(&code), Instant::now()));
    });
    code
}

pub fn invite_minutes() -> u64 {
    INVITE.as_secs() / 60
}

#[derive(Serialize, Deserialize)]
pub struct Join {
    code: String,
    name: String,
    os: String,
    protocol: u32,
}

fn clean_name(name: &str) -> String {
    let name: String = name.trim().chars().filter(|c| !c.is_control()).take(40).collect();
    if name.is_empty() { "helper".into() } else { name }
}

/// Take a computer in: its id and its token.
pub fn join(j: &Join) -> Result<Value> {
    if j.protocol != PROTOCOL {
        bail!("both computers need the same version of ForgeTrain: this server has {}", env!("CARGO_PKG_VERSION"));
    }
    let given = digest(j.code.trim());
    let good = with(|s| {
        s.invites.retain(|(_, at)| at.elapsed() < INVITE);
        let before = s.invites.len();
        s.invites.retain(|(code, _)| *code != given);
        s.invites.len() < before
    });
    if !good {
        bail!("this code is wrong, was used or has expired; get another one with 'forgetrain helpers invite'");
    }
    let _changes = MEMBERS.lock().unwrap_or_else(|e| e.into_inner());
    let mut list = members()?;
    let wanted = clean_name(&j.name);
    let mut name = wanted.clone();
    let mut n = 2;
    while list.iter().any(|m| m.name == name) {
        name = format!("{wanted}-{n}");
        n += 1;
    }
    let (id, token) = (uuid::Uuid::new_v4().simple().to_string(), secret());
    list.push(Member {
        id: id.clone(),
        name: name.clone(),
        token: digest(&token),
        os: j.os.chars().filter(|c| c.is_ascii_alphanumeric()).take(20).collect(),
        joined: now(),
    });
    save_members(&list)?;
    Ok(json!({ "id": id, "token": token, "name": name }))
}

/// The helper with this token.
pub fn authenticate(token: &str) -> Option<String> {
    let given = digest(token);
    members().ok()?.into_iter().find(|m| m.token == given).map(|m| m.id)
}

/// Remove a helper by name or id. What it was running goes on here.
pub fn remove(which: &str) -> Result<String> {
    let _changes = MEMBERS.lock().unwrap_or_else(|e| e.into_inner());
    let mut list = members()?;
    let at = list.iter().position(|m| m.id == which || m.name == which);
    let gone = list.remove(at.with_context(|| format!("no helper is called '{which}'"))?);
    save_members(&list)?;
    machines::forget(&gone.id);
    with(|s| {
        s.live.remove(&gone.id);
        s.jobs.values_mut().filter(|j| j.helper == gone.id).for_each(|j| j.done = Some(Err("it was removed".into())));
    });
    Ok(gone.name)
}

/// The helpers and what they do now.
pub fn list() -> Result<Vec<Value>> {
    let list = members()?;
    let usage = machines::Usage::load();
    Ok(with(|s| {
        list.iter()
            .map(|m| {
                let live = s.live.get(&m.id);
                let running: Vec<Value> = s
                    .jobs
                    .values()
                    .filter(|j| j.helper == m.id)
                    .map(|j| json!({ "project": j.project, "command": j.command, "since": j.since }))
                    .collect();
                json!({
                    "id": m.id, "name": m.name, "os": m.os, "joined": m.joined,
                    "online": live.is_some_and(|l| l.seen.elapsed() < AWAY),
                    "usable": m.os == std::env::consts::OS,
                    "jobs": live.map(|l| l.slots),
                    "version": live.map(|l| l.version.clone()),
                    "running": running,
                    "machine": live
                        .and_then(|l| l.machine.as_ref())
                        .filter(|(at, _)| at.elapsed() < MACHINE_GOOD)
                        .map(|(_, m)| m),
                    "usage": usage.of(&m.id),
                })
            })
            .collect()
    }))
}

/// Whether a helper may be there; costs nothing where there is none.
pub fn any() -> bool {
    with(|s| s.live.values().any(|l| l.seen.elapsed() < AWAY))
}

/// Run a check on a helper with nothing to do, `prefer` before the others: its name and how it went.
/// None: there is none, or it was lost, and the check is to run here. An `Err` in the outcome is why
/// the helper could not run it.
pub fn run(r: &Request, prefer: &mut Option<String>, stop: &dyn Fn() -> bool) -> Result<Option<(String, Outcome)>> {
    let usable: Vec<Member> = members()?.into_iter().filter(|m| m.os == std::env::consts::OS).collect();
    let id = uuid::Uuid::new_v4().simple().to_string();
    let project = r.root.file_name().unwrap_or_default().to_string_lossy().to_string();
    let order = json!({
        "id": id,
        "project": project,
        "key": &digest(&r.root.to_string_lossy())[..16],
        "commit": r.commit,
        "command": r.command,
        "shell": r.shell,
        "env": r.env,
        "timeout_secs": r.timeout.map(|t| t.as_secs()),
    });
    let given = with(|s| {
        let load = |id: &str| s.jobs.values().filter(|j| j.helper == id).count();
        let free = usable
            .iter()
            .filter(|m| s.live.get(&m.id).is_some_and(|l| l.seen.elapsed() < AWAY && load(&m.id) < l.slots))
            .min_by_key(|m| (prefer.as_deref() != Some(&m.id), load(&m.id)))?;
        let job = Job {
            helper: free.id.clone(),
            root: r.root.to_path_buf(),
            project: project.clone(),
            log: r.log.to_path_buf(),
            order,
            commit: r.commit.into(),
            since: now(),
            command: r.command.into(),
            taken: false,
            heard: Instant::now(),
            packing: false,
            pack: None,
            begun: None,
            received: 0,
            done: None,
        };
        s.jobs.insert(id.clone(), job);
        Some(free.clone())
    });
    let Some(helper) = given else { return Ok(None) };
    *prefer = Some(helper.id.clone());
    let _doing = r.board.start(Doing { place: activity::HELPER, helper: Some(helper.name.clone()), ..r.doing.clone() });
    procs::log_line(r.log, &format!("--- on the helper '{}'", helper.name));
    let start = Instant::now();
    let record = |did| machines::record(&helper.id, did, start.elapsed());
    let lost = loop {
        // Taking the job away is what tells the helper to stop.
        if stop() {
            with(|s| s.jobs.remove(&id));
            record(Did::Stopped);
            return Ok(Some((helper.name, Outcome::Cancelled)));
        }
        let ended = with(|s| {
            let Some(j) = s.jobs.get_mut(&id) else { return Some(Err("it was lost".to_string())) };
            if let Some(done) = j.done.take() {
                return Some(done);
            }
            let quiet = if j.packing { Duration::ZERO } else { j.heard.elapsed() };
            let overdue = r.timeout.zip(j.begun).is_some_and(|(t, at)| at.elapsed() > t + GRACE);
            if !j.taken && quiet > TAKE {
                // Its connection may be gone without a word: ask no more of it until it is back.
                s.live.remove(&helper.id);
                return Some(Err("it did not take the check".into()));
            }
            (quiet > LOST || overdue).then(|| Err("it stopped answering".into()))
        });
        match ended {
            Some(Ok(outcome)) => {
                with(|s| s.jobs.remove(&id));
                record(if outcome.success() { Did::Passed } else { Did::Failed });
                return Ok(Some((helper.name, outcome)));
            }
            Some(Err(why)) => break why,
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    with(|s| s.jobs.remove(&id));
    // One that was removed is forgotten.
    if members().is_ok_and(|l| l.iter().any(|m| m.id == helper.id)) {
        record(Did::Lost);
    }
    procs::log_line(r.log, &format!("--- the helper '{}' could not do it: {lost}; running it here", helper.name));
    Ok(None)
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Hello {
    jobs: usize,
    version: String,
    protocol: u32,
}

/// Work for the helper that asks, if there is some now.
pub fn offer(helper: &str, hello: &Hello) -> Result<Option<Value>> {
    if hello.protocol != PROTOCOL {
        bail!("both computers need the same version of ForgeTrain: this server has {}", env!("CARGO_PKG_VERSION"));
    }
    Ok(with(|s| {
        let slots = hello.jobs.clamp(1, JOBS_MAX);
        let machine = s.live.remove(helper).and_then(|l| l.machine);
        s.live.insert(helper.into(), Live { seen: Instant::now(), slots, version: hello.version.clone(), machine });
        let job = s.jobs.values_mut().find(|j| j.helper == helper && !j.taken && j.done.is_none())?;
        job.taken = true;
        job.heard = Instant::now();
        Some(job.order.clone())
    }))
}

/// How the computer of a helper is doing. It says nothing of whether it takes checks.
pub fn machine(helper: &str, machine: Machine) {
    with(|s| {
        if let Some(l) = s.live.get_mut(helper) {
            l.machine = Some((Instant::now(), machine.tidy()));
        }
    });
}

pub fn hold() -> Duration {
    HOLD
}

/// Run `f` on a check this helper is on. None: it is not (any more), and the helper must stop.
fn on_job<T>(helper: &str, id: &str, f: impl FnOnce(&mut Job) -> T) -> Option<T> {
    with(|s| {
        let job = s.jobs.get_mut(id).filter(|j| j.helper == helper && j.taken && j.done.is_none())?;
        job.heard = Instant::now();
        let out = f(job);
        if let Some(l) = s.live.get_mut(helper) {
            l.seen = Instant::now();
        }
        Some(out)
    })
}

/// A piece of the git pack with what the helper lacks to check out the commit of its check, and the size
/// of the whole. `have`: commits it says it has.
pub fn source(helper: &str, id: &str, have: &[String], offset: u64) -> Result<Option<(Vec<u8>, u64)>> {
    let Some((pack, root, commit)) = on_job(helper, id, |j| {
        j.packing = j.pack.is_none();
        (j.pack.clone(), j.root.clone(), j.commit.clone())
    }) else {
        return Ok(None);
    };
    let path = match pack {
        Some(p) => p,
        None => {
            let dir = hub_dir().join("helper-packs");
            let path = dir.join(format!("{}.pack", uuid::Uuid::new_v4().simple()));
            let made = std::fs::create_dir_all(&dir).map_err(Into::into).and_then(|()| {
                gitops::pack(&root, &commit, &have.iter().filter(|h| is_hex(h)).collect::<Vec<_>>(), &path)
            });
            let kept = made.is_ok()
                && on_job(helper, id, |j| {
                    j.packing = false;
                    j.pack.get_or_insert_with(|| path.clone()) == &path
                })
                .unwrap_or(false);
            if !kept {
                let _ = std::fs::remove_file(&path);
            }
            made?;
            match on_job(helper, id, |j| j.pack.clone()).flatten() {
                Some(p) => p,
                None => return Ok(None),
            }
        }
    };
    let mut f = std::fs::File::open(&path)?;
    let size = f.metadata()?.len();
    f.seek(SeekFrom::Start(offset))?;
    let mut out = vec![];
    f.take(CHUNK as u64).read_to_end(&mut out)?;
    Ok(Some((out, size)))
}

/// Output of a check from byte `offset` on: how much of it is here now.
pub fn output(helper: &str, id: &str, offset: u64, begun: bool, bytes: &[u8]) -> Result<Option<u64>> {
    on_job(helper, id, |j| {
        if begun {
            j.begun.get_or_insert_with(Instant::now);
        }
        // What was sent again because its answer got lost is here already.
        if offset == j.received && !bytes.is_empty() {
            procs::open_log(&j.log)?.write_all(bytes)?;
            j.received += bytes.len() as u64;
        }
        Ok(j.received)
    })
    .transpose()
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ended {
    Exited(Option<i32>),
    TimedOut,
    /// The helper could not run it.
    Failed(String),
}

pub fn finish(helper: &str, id: &str, ended: Ended) -> bool {
    on_job(helper, id, |j| {
        j.done = Some(match ended {
            Ended::Exited(code) => Ok(Outcome::Exited(code)),
            Ended::TimedOut => Ok(Outcome::TimedOut),
            Ended::Failed(why) => Err(why.chars().take(500).collect()),
        })
    })
    .is_some()
}

// ---------------------------------------------------------------- the helper's side

/// The server this computer helps, as `forgetrain join` keeps it.
#[derive(Clone, Serialize, Deserialize)]
struct Joined {
    url: String,
    id: String,
    name: String,
    token: String,
    jobs: usize,
}

fn joined_file() -> PathBuf {
    hub_dir().join("joined.json")
}

struct Client {
    agent: ureq::Agent,
    joined: Joined,
}

fn http(url: &str) -> ureq::Agent {
    let config = ureq::Agent::config_builder().http_status_as_error(false).max_redirects(0);
    // Computers of one's own network are not behind the proxy.
    let config = if url.starts_with("http://") { config.proxy(None) } else { config };
    config.timeout_connect(Some(Duration::from_secs(10))).timeout_global(Some(Duration::from_secs(60))).build().into()
}

/// An answer: its status, its body and, for a pack, the size of the whole.
type Answer = (u16, Vec<u8>, Option<u64>);

fn read(resp: std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>, url: &str) -> Result<Answer> {
    let mut resp = resp.with_context(|| format!("contacting {url}"))?;
    let size = resp.headers().get("x-size").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok());
    let body = resp.body_mut().with_config().limit(2 * CHUNK as u64).read_to_vec()?;
    Ok((resp.status().as_u16(), body, size))
}

/// Why a request was refused.
fn refusal(code: u16, body: &[u8]) -> String {
    let said = serde_json::from_slice::<Value>(body).ok().and_then(|v| v["error"].as_str().map(str::to_string));
    said.unwrap_or_else(|| format!("the server answered {code}"))
}

/// The token no longer opens the server.
#[derive(Debug)]
struct Removed;

impl std::fmt::Display for Removed {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "the server no longer knows this helper; join again with a new code")
    }
}

impl std::error::Error for Removed {}

impl Client {
    fn new(joined: Joined) -> Self {
        Client { agent: http(&joined.url), joined }
    }

    fn post(&self, path: &str, body: &[u8], timeout: Duration) -> Result<Answer> {
        let url = format!("{}/api/helper/{path}", self.joined.url);
        let request = self
            .agent
            .post(&url)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .header("Authorization", format!("Bearer {}", self.joined.token))
            .header(
                "Content-Type",
                if path.contains("/log") { "application/octet-stream" } else { "application/json" },
            );
        let answer = read(request.send(body), &self.joined.url)?;
        if answer.0 == 401 {
            bail!(Removed);
        }
        Ok(answer)
    }
}

#[derive(Deserialize)]
struct Order {
    id: String,
    project: String,
    key: String,
    commit: String,
    command: String,
    shell: Vec<String>,
    env: Vec<(String, String)>,
    timeout_secs: Option<u64>,
}

pub fn default_jobs(jobs: Option<usize>) -> usize {
    jobs.unwrap_or(1).clamp(1, JOBS_MAX)
}

/// Join the server at `address` with an invitation, or go on with the one joined before, and run its
/// checks until `stop`.
pub fn work(
    target: Option<(String, String)>,
    name: Option<String>,
    jobs: Option<usize>,
    stop: &AtomicBool,
) -> Result<()> {
    std::fs::create_dir_all(hub_dir())?;
    let lock = std::fs::File::options().create(true).truncate(false).write(true).open(hub_dir().join("joined.lock"))?;
    if lock.try_lock().is_err() {
        bail!("this computer is already helping: 'forgetrain join' runs elsewhere");
    }
    let joined = match target {
        Some((address, code)) => {
            let url = address.trim().trim_end_matches('/').to_string();
            let url = if url.contains("://") { url } else { format!("http://{url}") };
            let name = name.or_else(sysinfo::System::host_name).unwrap_or_default();
            let ask = Join { code, name: clean_name(&name), os: std::env::consts::OS.into(), protocol: PROTOCOL };
            let sent = http(&url)
                .post(format!("{url}/api/helper/join"))
                .header("Content-Type", "application/json")
                .send(&serde_json::to_vec(&ask)?[..]);
            let (code, body, _) = read(sent, &url)?;
            if code != 200 {
                bail!("{}", refusal(code, &body));
            }
            let v: Value = serde_json::from_slice(&body)?;
            let s =
                |k: &str| v[k].as_str().map(str::to_string).with_context(|| format!("{url} is no ForgeTrain server"));
            let (id, name, token) = (s("id")?, s("name")?, s("token")?);
            let joined = Joined { url, id, name, token, jobs: default_jobs(jobs) };
            write_private(&joined_file(), &serde_json::to_string_pretty(&joined)?)?;
            joined
        }
        None => {
            let text = std::fs::read_to_string(joined_file())
                .context("this computer has not joined a server; on that one, run 'forgetrain helpers invite'")?;
            let mut joined: Joined = serde_json::from_str(&text)?;
            if jobs.is_some() {
                joined.jobs = default_jobs(jobs);
                write_private(&joined_file(), &serde_json::to_string_pretty(&joined)?)?;
            }
            joined
        }
    };
    println!("Helping {} as '{}', {} check(s) at a time. Ctrl+C stops.", joined.url, joined.name, joined.jobs);
    let client = Client::new(joined);
    let failed = Mutex::new(None);
    let over = || stop.load(Ordering::SeqCst) || failed.lock().unwrap().is_some();
    std::thread::scope(|s| {
        s.spawn(|| tell_machine(&client, &over));
        for slot in 0..client.joined.jobs {
            let (client, failed, over) = (&client, &failed, &over);
            s.spawn(move || {
                if let Err(e) = serve_slot(client, slot, over) {
                    failed.lock().unwrap().get_or_insert(e);
                }
            });
        }
    });
    match failed.into_inner().unwrap() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Say every few seconds how this computer is doing, whatever it does. An older server does not listen.
fn tell_machine(client: &Client, over: &dyn Fn() -> bool) {
    let (started, mut monitor) = (Instant::now(), sysmon::Monitor::default());
    let dir = hub_dir();
    let dir = dir.canonicalize().unwrap_or(dir);
    monitor.refresh_machine();
    let mut wait = Duration::from_millis(500);
    loop {
        let until = Instant::now() + wait;
        while Instant::now() < until {
            if over() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        wait = MACHINE_EVERY;
        monitor.refresh_machine();
        let mut v = monitor.machine_json();
        v["disk"] = json!(sysmon::disk_of(&sysmon::disks(), &dir));
        v["uptime_seconds"] = json!(started.elapsed().as_secs());
        v["build"] = json!(env!("FORGETRAIN_VERSION"));
        // What is wrong with the server, `serve_slot` finds out.
        let _ = client.post("machine", v.to_string().as_bytes(), Duration::from_secs(10));
    }
}

/// Take one check after another. Fails when there is no use in asking again.
fn serve_slot(client: &Client, slot: usize, over: &(dyn Fn() -> bool + Sync)) -> Result<()> {
    let hello = Hello { jobs: client.joined.jobs, version: env!("CARGO_PKG_VERSION").into(), protocol: PROTOCOL };
    let hello = serde_json::to_vec(&hello)?;
    let mut away = false;
    while !over() {
        let trouble = match client.post("poll", &hello, HOLD + Duration::from_secs(20)) {
            Ok((200, body, _)) => {
                if away && slot == 0 {
                    println!("Back in touch with {}.", client.joined.url);
                }
                away = false;
                let v: Value = serde_json::from_slice(&body)?;
                if !v["job"].is_null() {
                    let order: Order = serde_json::from_value(v["job"].clone())?;
                    println!("{}: {}", order.project, order.command);
                    match run_order(client, slot, &order, over) {
                        Ok(how) => println!("{}: {how}", order.project),
                        Err(e) if e.is::<Removed>() => return Err(e),
                        Err(e) => println!("{}: {e:#}", order.project),
                    }
                }
                continue;
            }
            Ok((400, body, _)) => bail!("{}", refusal(400, &body)),
            Ok((code, body, _)) => refusal(code, &body),
            Err(e) if e.is::<Removed>() => return Err(e),
            Err(e) => format!("{e:#}"),
        };
        if !away && slot == 0 {
            println!("{trouble}; trying again until it answers.");
        }
        away = true;
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until && !over() {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Ok(())
}

/// Run a check and report on it: how it went, in a word.
fn run_order(client: &Client, slot: usize, order: &Order, over: &(dyn Fn() -> bool + Sync)) -> Result<String> {
    if !is_hex(&order.key) || !is_hex(&order.commit) || !is_hex(&order.id) {
        bail!("the server sent something this version does not understand");
    }
    let base = hub_dir().join("helper").join(&client.joined.id).join(&order.key);
    std::fs::create_dir_all(&base)?;
    let log = base.join(format!("check-{slot}.log"));
    let _ = std::fs::remove_file(&log);
    std::fs::File::create(&log)?;
    // The server took the check away, or cannot be reached: stop.
    let gone = AtomicBool::new(false);
    let (begun, finished) = (AtomicBool::new(false), AtomicBool::new(false));
    let halt = || gone.load(Ordering::SeqCst) || over();
    let ended = std::thread::scope(|s| {
        let reporter = s.spawn(|| report(client, order, &log, &begun, &finished, &gone));
        let ended = (|| {
            let ws = checkout(client, slot, order, &base, &halt)?;
            begun.store(true, Ordering::SeqCst);
            let mut spec = procs::shell_spec(&order.shell, &order.command, &ws, &log);
            spec.env = order.env.clone();
            spec.env_remove.push("FORGETRAIN_TOKEN".into());
            spec.timeout = order.timeout_secs.map(Duration::from_secs);
            procs::run(spec, &halt)
        })();
        finished.store(true, Ordering::SeqCst);
        let _ = reporter.join();
        ended
    });
    if gone.load(Ordering::SeqCst) {
        return Ok("stopped, the server no longer waits for it".into());
    }
    let (ended, how) = match ended {
        Ok(Outcome::Exited(Some(0))) => (Ended::Exited(Some(0)), "passed".to_string()),
        Ok(Outcome::Exited(code)) => (Ended::Exited(code), "failed".into()),
        Ok(Outcome::TimedOut) => (Ended::TimedOut, "timed out".into()),
        Ok(Outcome::Cancelled) => (Ended::Failed("it was stopped there".into()), "stopped".into()),
        Err(e) => {
            let why = format!("{e:#}");
            (Ended::Failed(why.clone()), format!("could not run it: {why}"))
        }
    };
    let body = serde_json::to_vec(&ended)?;
    for attempt in 0..5 {
        match client.post(&format!("jobs/{}/done", order.id), &body, Duration::from_secs(10)) {
            Ok(_) => return Ok(how),
            Err(e) if e.is::<Removed>() => return Err(e),
            Err(e) if attempt == 4 => return Err(e.context("could not report the result")),
            Err(_) => std::thread::sleep(Duration::from_secs(1)),
        }
    }
    Ok(how)
}

/// Send what the check prints, which also tells the server that this helper is alive, until it is over
/// and all of it was sent. Sets `gone` when there is no use in going on.
fn report(client: &Client, order: &Order, log: &Path, begun: &AtomicBool, finished: &AtomicBool, gone: &AtomicBool) {
    let mut sent = 0u64;
    let mut heard = Instant::now();
    loop {
        let last = finished.load(Ordering::SeqCst);
        let mut bytes = vec![];
        if let Ok(mut f) = std::fs::File::open(log)
            && f.seek(SeekFrom::Start(sent)).is_ok()
        {
            let _ = f.take(LOG_CHUNK as u64).read_to_end(&mut bytes);
        }
        let full = bytes.len() == LOG_CHUNK;
        let path = format!("jobs/{}/log?offset={sent}&begun={}", order.id, begun.load(Ordering::SeqCst));
        let answer = client.post(&path, &bytes, Duration::from_secs(15)).map(|(code, body, _)| {
            let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            (code, v["received"].as_u64())
        });
        match answer {
            Ok((200, Some(received))) => {
                sent = received;
                heard = Instant::now();
                if last && !full {
                    return;
                }
                if full {
                    continue;
                }
            }
            Ok((410, _)) => return gone.store(true, Ordering::SeqCst),
            Err(e) if e.is::<Removed>() => return gone.store(true, Ordering::SeqCst),
            _ if heard.elapsed() > LOST => return gone.store(true, Ordering::SeqCst),
            _ => {}
        }
        let until = Instant::now() + REPORT_EVERY;
        while Instant::now() < until && (last || !finished.load(Ordering::SeqCst)) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// The worktree of this slot at the commit to check. What git ignores there, such as build output, is
/// kept from one check to the next.
fn checkout(client: &Client, slot: usize, order: &Order, base: &Path, halt: &dyn Fn() -> bool) -> Result<PathBuf> {
    /// Slots share the repository.
    static REPO: Mutex<()> = Mutex::new(());
    let _one = REPO.lock().unwrap_or_else(|e| e.into_inner());
    let (repo, ws) = (base.join("repo.git"), base.join(format!("slot-{slot}")));
    if !repo.join("HEAD").exists() {
        gitops::git(base, &["init", "--bare", "-q", "repo.git"])?;
    }
    let commit = order.commit.as_str();
    let seen = |count: &str| -> Result<Vec<String>> {
        let args = ["for-each-ref", "--sort=-creatordate", count, "--format=%(objectname)", "refs/seen/"];
        Ok(gitops::git(&repo, &args)?.lines().map(str::to_string).collect())
    };
    if !gitops::git_ok(&repo, &["rev-parse", "--verify", "-q", &format!("refs/seen/{commit}")]) {
        let have = seen("--count=30")?;
        let pack = base.join("incoming.pack");
        fetch(client, order, &have, &pack, halt)?;
        let added = gitops::unpack(&repo, &pack);
        let _ = std::fs::remove_file(&pack);
        added?;
        gitops::git(&repo, &["update-ref", &format!("refs/seen/{commit}"), commit])?;
        for old in seen("--count=0")?.iter().skip(KEPT).filter(|c| *c != commit) {
            let _ = gitops::git(&repo, &["update-ref", "-d", &format!("refs/seen/{old}")]);
        }
    }
    let reused = gitops::is_worktree(&ws)
        && gitops::git_ok(&ws, &["checkout", "-q", "--force", "--detach", commit])
        && gitops::git_ok(&ws, &["clean", "-ffdq"]);
    if !reused {
        gitops::add_detached_worktree(&repo, &ws, commit)?;
    }
    Ok(ws)
}

fn fetch(client: &Client, order: &Order, have: &[String], to: &Path, halt: &dyn Fn() -> bool) -> Result<()> {
    let mut file = std::fs::File::create(to)?;
    let (mut got, mut failures) = (0u64, 0);
    let body = serde_json::to_vec(&json!({ "have": have }))?;
    loop {
        if halt() {
            bail!("stopped");
        }
        // The first answer waits for the pack to be made.
        let path = format!("jobs/{}/source?offset={got}", order.id);
        match client.post(&path, &body, Duration::from_secs(900)) {
            Ok((200, bytes, Some(size))) => {
                file.write_all(&bytes)?;
                got += bytes.len() as u64;
                failures = 0;
                if got >= size {
                    return Ok(());
                }
                if bytes.is_empty() {
                    bail!("the server sent less than it said");
                }
            }
            Ok((code, body, _)) => bail!("{}", refusal(code, &body)),
            Err(e) if e.is::<Removed>() || failures >= 5 => return Err(e),
            Err(_) => {
                failures += 1;
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_choose_the_checks_helpers_may_run() {
        let may = |p: &str, c: &str| may_run(&[p.to_string()], c);
        assert!(may("*", "cargo test"));
        assert!(may("cargo test*", "cargo test --workspace"));
        assert!(may("cargo * --lib", "cargo test -p a --lib"));
        assert!(may(" cargo test ", "cargo test"));
        assert!(!may("cargo test", "cargo test --all"));
        assert!(!may("cargo *", "npm test"));
        assert!(!may("a*a", "a"));
        assert!(!may_run(&[], "cargo test"));
    }

    #[test]
    fn names_are_short_and_printable() {
        assert_eq!(clean_name("  my\u{1b}[31m pc\n"), "my[31m pc");
        assert_eq!(clean_name("\n"), "helper");
        assert_eq!(clean_name(&"x".repeat(99)).len(), 40);
    }
}
