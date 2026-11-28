//! Ticket and delivery connectors.
//!
//! A connector is a program that reads one JSON request on stdin and writes one JSON response on
//! stdout (protocol described in docs/connectors.md). Built-in connectors are served by this same
//! binary (`forgetrain connector builtin <name>`), so they go through exactly the same protocol.

use crate::config::ConnectorConfig;
use crate::procs;
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const PROTOCOL: u64 = 1;
pub const OPS: &[&str] = &["capabilities", "list", "update", "deliver"];

#[derive(Debug, Clone, PartialEq)]
pub struct Ticket {
    pub id: String,
    pub title: String,
    pub body: String,
    pub url: Option<String>,
    pub labels: Vec<String>,
    /// When the ticket was created (RFC 3339), used to import oldest first.
    pub created_at: Option<String>,
    /// Id of the ticket (an epic) this one is part of.
    pub parent: Option<String>,
}

pub struct Connector<'a> {
    pub cfg: &'a ConnectorConfig,
    root: PathBuf,
}

impl<'a> Connector<'a> {
    pub fn new(cfg: &'a ConnectorConfig, root: &Path) -> Self {
        Self { cfg, root: root.to_path_buf() }
    }

    fn program(&self) -> Result<(PathBuf, Vec<OsString>)> {
        if !self.cfg.builtin.trim().is_empty() {
            let exe = crate::update::self_exe()?;
            return Ok((exe, vec!["connector".into(), "builtin".into(), self.cfg.builtin.trim().into()]));
        }
        let (first, rest) = self.cfg.command.split_first().ok_or_else(|| anyhow!("connector has no command"))?;
        let p = Path::new(first);
        let program = if p.components().count() > 1 {
            let full = if p.is_absolute() { p.to_path_buf() } else { self.root.join(p) };
            which::which(&full).unwrap_or(full)
        } else {
            which::which(first).map_err(|_| anyhow!("connector '{}': '{first}' not found on PATH", self.cfg.name))?
        };
        Ok((program, rest.iter().map(OsString::from).collect()))
    }

    /// Send one request and return the response object (errors reported by the connector become Err).
    pub fn call(&self, op: &str, mut payload: Value) -> Result<Value> {
        let (program, args) = self.program()?;
        let obj = payload.as_object_mut().ok_or_else(|| anyhow!("payload must be an object"))?;
        obj.insert("protocol".into(), json!(PROTOCOL));
        obj.insert("op".into(), json!(op));
        obj.insert("name".into(), json!(self.cfg.name));
        obj.insert("repo".into(), json!(self.root.to_string_lossy()));
        obj.insert("options".into(), serde_json::to_value(&self.cfg.options)?);
        let env = vec![("FORGETRAIN_REPO".to_string(), self.root.to_string_lossy().into_owned())];
        let out = procs::capture(
            &program,
            &args,
            &self.root,
            &env,
            &payload.to_string(),
            Duration::from_secs(self.cfg.timeout_seconds.max(1)),
        )
        .with_context(|| format!("connector '{}' ({op})", self.cfg.name))?;
        let stderr = out.stderr.trim();
        let response: Value = match serde_json::from_str(out.stdout.trim()) {
            Ok(v) => v,
            Err(_) => {
                let shown = if out.stdout.trim().is_empty() { stderr } else { out.stdout.trim() };
                bail!(
                    "connector '{}' ({op}) {} without a JSON response on stdout: {}",
                    self.cfg.name,
                    exit_text(out.code),
                    truncate(shown, 400)
                );
            }
        };
        if let Some(err) = response.get("error").filter(|e| !e.is_null()) {
            let msg = err.as_str().map(str::to_string).unwrap_or_else(|| err.to_string());
            bail!("connector '{}' ({op}): {msg}", self.cfg.name);
        }
        if out.code != Some(0) {
            bail!("connector '{}' ({op}) {}: {}", self.cfg.name, exit_text(out.code), truncate(stderr, 400));
        }
        if !response.is_object() {
            bail!("connector '{}' ({op}) must answer with a JSON object", self.cfg.name);
        }
        Ok(response)
    }

    pub fn capabilities(&self) -> Result<Vec<String>> {
        let r = self.call("capabilities", json!({}))?;
        parse_capabilities(&r)
    }

    pub fn list(&self) -> Result<Vec<Ticket>> {
        parse_tickets(&self.call("list", json!({}))?)
    }

    /// Returns the connector's response.
    pub fn update(&self, ticket: &Value, event: &str, message: &str, task: Value, dry_run: bool) -> Result<Value> {
        self.call(
            "update",
            json!({ "ticket": ticket, "event": event, "message": message, "task": task, "dry_run": dry_run }),
        )
    }

    pub fn deliver(&self, request: Value) -> Result<Option<String>> {
        let r = self.call("deliver", request)?;
        Ok(r.get("url").and_then(Value::as_str).map(str::to_string))
    }
}

fn exit_text(code: Option<i32>) -> String {
    match code {
        Some(0) => "exited successfully".into(),
        Some(c) => format!("exited with code {c}"),
        None => "was killed by a signal".into(),
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &s[..cut])
}

pub fn parse_capabilities(r: &Value) -> Result<Vec<String>> {
    let protocol = r.get("protocol").and_then(Value::as_u64).ok_or_else(|| anyhow!("missing numeric 'protocol'"))?;
    if protocol != PROTOCOL {
        bail!("connector speaks protocol {protocol}, ForgeTrain speaks {PROTOCOL}");
    }
    let ops: Vec<String> = r
        .get("ops")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("missing 'ops' array"))?
        .iter()
        .map(|o| o.as_str().map(str::to_string).ok_or_else(|| anyhow!("'ops' must contain strings")))
        .collect::<Result<_>>()?;
    if let Some(bad) = ops.iter().find(|o| !OPS.contains(&o.as_str())) {
        bail!("unknown op '{bad}' in capabilities (known: {})", OPS.join(", "));
    }
    Ok(ops)
}

pub fn parse_tickets(r: &Value) -> Result<Vec<Ticket>> {
    let arr = r.get("tickets").and_then(Value::as_array).ok_or_else(|| anyhow!("missing 'tickets' array"))?;
    arr.iter()
        .enumerate()
        .map(|(i, t)| {
            let id = match t.get("id") {
                Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
                Some(Value::Number(n)) => n.to_string(),
                _ => bail!("ticket #{i}: 'id' must be a non-empty string or a number"),
            };
            let title = t
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("ticket {id}: 'title' must be a non-empty string"))?
                .to_string();
            let labels = match t.get("labels") {
                None | Some(Value::Null) => vec![],
                Some(Value::Array(a)) => a.iter().filter_map(|l| l.as_str().map(str::to_string)).collect(),
                _ => bail!("ticket {id}: 'labels' must be an array of strings"),
            };
            let parent = match t.get("parent") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.trim().to_string()).filter(|s| !s.is_empty()),
                Some(Value::Number(n)) => Some(n.to_string()),
                _ => bail!("ticket {id}: 'parent' must be a ticket id (string or number)"),
            };
            Ok(Ticket {
                parent: parent.filter(|p| *p != id),
                id,
                title,
                body: t.get("body").and_then(Value::as_str).unwrap_or("").to_string(),
                url: t.get("url").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string),
                labels,
                created_at: t.get("created_at").and_then(Value::as_str).map(str::to_string),
            })
        })
        .collect()
}

// ------------------------------------------------------------------ built-in connectors

/// Entry point for `forgetrain connector builtin <name>`: one request on stdin, one response on stdout.
pub fn serve_builtin(name: &str) -> Result<()> {
    use std::io::Read;
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    let response = match serde_json::from_str::<Value>(&input) {
        Ok(req) => match handle_builtin(name, &req) {
            Ok(v) => v,
            Err(e) => json!({ "error": format!("{e:#}") }),
        },
        Err(e) => json!({ "error": format!("invalid request JSON: {e}") }),
    };
    println!("{response}");
    Ok(())
}

fn handle_builtin(name: &str, req: &Value) -> Result<Value> {
    let op = req.get("op").and_then(Value::as_str).unwrap_or("");
    let opts = req.get("options").cloned().unwrap_or(json!({}));
    let repo = PathBuf::from(req.get("repo").and_then(Value::as_str).unwrap_or("."));
    match name {
        "github" => github::handle(op, req, &opts, &repo),
        "files" => files::handle(op, req, &opts, &repo),
        other => bail!("unknown built-in connector '{other}'"),
    }
}

fn opt_str<'v>(opts: &'v Value, key: &str) -> Option<&'v str> {
    opts.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn dry_run(req: &Value) -> bool {
    req.get("dry_run").and_then(Value::as_bool).unwrap_or(false)
}

fn ticket_id(req: &Value) -> Result<String> {
    match req.get("ticket").and_then(|t| t.get("id")) {
        Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
        Some(Value::Number(n)) => Ok(n.to_string()),
        _ => bail!("request has no ticket.id"),
    }
}

/// GitHub Issues (source) and pull requests (delivery) through the GitHub CLI, so authentication,
/// enterprise hosts and proxies are whatever `gh` is configured with.
mod github {
    use super::*;
    use crate::github as account;
    use std::collections::{HashMap, HashSet};
    use std::process::{Command, Stdio};

    /// A task list line pointing at an issue (`- [ ] #12 ...`): the number, whether it is ticked and
    /// the byte offset of the mark between the brackets.
    fn checklist_line(line: &str) -> Option<(u64, bool, usize)> {
        let item = line.trim_start().strip_prefix(['-', '*', '+'])?;
        let boxed = item.strip_prefix(' ')?.trim_start().strip_prefix('[')?;
        let mark = line.len() - boxed.len();
        let ticked = match boxed.chars().next()? {
            ' ' => false,
            'x' | 'X' => true,
            _ => return None,
        };
        let rest = boxed[1..].strip_prefix("] ")?.trim_start().strip_prefix('#')?;
        let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        if rest[end..].starts_with(char::is_alphanumeric) {
            return None;
        }
        Some((rest[..end].parse().ok()?, ticked, mark))
    }

    /// The lines of `body`, with their checklist entry; lines in fenced code blocks have none.
    fn lines(body: &str) -> impl Iterator<Item = (&str, Option<(u64, bool, usize)>)> {
        let mut fence: Option<&str> = None;
        body.split_inclusive('\n').map(move |line| {
            let start = line.trim_start();
            let marker = ["```", "~~~"].into_iter().find(|m| start.starts_with(m));
            let entry = match (fence, marker) {
                (None, Some(m)) => {
                    fence = Some(m);
                    None
                }
                (Some(open), m) => {
                    if m == Some(open) {
                        fence = None;
                    }
                    None
                }
                (None, None) => checklist_line(line),
            };
            (line, entry)
        })
    }

    /// Issues listed in the checklist of `body`, as (number, ticked).
    pub fn checklist(body: &str) -> Vec<(u64, bool)> {
        lines(body).filter_map(|(_, e)| e.map(|(n, ticked, _)| (n, ticked))).collect()
    }

    /// `body` with the boxes of issue `number` ticked; None if there is nothing to change.
    pub fn tick(body: &str, number: u64) -> Option<String> {
        let mut changed = false;
        let out = lines(body)
            .map(|(line, entry)| match entry {
                Some((n, false, mark)) if n == number => {
                    changed = true;
                    format!("{}x{}", &line[..mark], &line[mark + 1..])
                }
                _ => line.to_string(),
            })
            .collect();
        changed.then_some(out)
    }

    /// An issue's place in the hierarchy.
    #[derive(Debug, Default)]
    pub struct Issue {
        pub open: bool,
        pub body: String,
        /// Native parent issue, if in the same repository.
        pub parent: Option<u64>,
        /// Native sub-issues of the same repository, as (number, open).
        pub subs: Vec<(u64, bool)>,
        /// Native sub-issues in other repositories: (any, any of them open).
        pub foreign: (bool, bool),
    }

    const RELATIONS: &str = "state body parent { number repository { nameWithOwner } } \
        subIssues(first: 100) { nodes { number state repository { nameWithOwner } } }";

    fn parse_issue(v: &Value, repository: &Value) -> Issue {
        let local = |i: &Value| i["repository"]["nameWithOwner"] == *repository;
        let mut issue = Issue {
            open: v["state"] == "OPEN",
            body: v["body"].as_str().unwrap_or("").to_string(),
            parent: Some(&v["parent"]).filter(|p| local(p)).and_then(|p| p["number"].as_u64()),
            ..Default::default()
        };
        for s in v["subIssues"]["nodes"].as_array().into_iter().flatten() {
            let open = s["state"] == "OPEN";
            match s["number"].as_u64() {
                Some(n) if local(s) => issue.subs.push((n, open)),
                _ => issue.foreign = (true, issue.foreign.1 || open),
            }
        }
        issue
    }

    /// Parent of each listed issue (native sub-issues first, then epics' checklists), and the epics
    /// to leave out: those with no listed subtask, which would otherwise be handed to an agent.
    pub fn hierarchy(listed: &[(u64, String)], native: &HashMap<u64, Issue>) -> (HashMap<u64, u64>, HashSet<u64>) {
        let numbers: HashSet<u64> = listed.iter().map(|(n, _)| *n).collect();
        let mut parents: HashMap<u64, u64> =
            listed.iter().filter_map(|(n, _)| Some((*n, native.get(n)?.parent?))).collect();
        let mut epics = vec![];
        for (n, body) in listed {
            let items: Vec<u64> = checklist(body).into_iter().map(|(i, _)| i).filter(|i| i != n).collect();
            if !items.is_empty() || native.get(n).is_some_and(|i| !i.subs.is_empty() || i.foreign.0) {
                epics.push(*n);
            }
            for i in items.into_iter().filter(|i| numbers.contains(i)) {
                parents.entry(i).or_insert(*n);
            }
        }
        let mut skip = HashSet::new();
        // Leaving out a nested epic may leave its own epic without subtasks.
        loop {
            let empty = epics
                .iter()
                .find(|e| !skip.contains(*e) && !parents.iter().any(|(child, p)| p == *e && !skip.contains(child)));
            let Some(&e) = empty else { break };
            skip.insert(e);
        }
        (parents, skip)
    }

    /// Run a GraphQL request with `fields` as variables; `$owner` and `$name` are the repository.
    fn graphql(repo: &Path, opts: &Value, query: &str, fields: &[(&str, &str)]) -> Result<Value> {
        let mut args: Vec<String> = vec!["api".into(), "graphql".into()];
        let mut field = |flag: &str, k: &str, v: &str| args.extend([flag.to_string(), format!("{k}={v}")]);
        match opt_str(opts, "repo") {
            Some(r) => {
                let mut parts = r.rsplit('/');
                let (name, owner) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
                field("-f", "owner", owner);
                field("-f", "name", name);
                if let Some(host) = parts.next() {
                    args.extend(["--hostname".into(), host.into()]);
                }
            }
            // Placeholders gh fills in from the current repository.
            None => {
                field("-F", "owner", "{owner}");
                field("-F", "name", "{repo}");
            }
        }
        for (k, v) in fields.iter().chain(&[("query", query)]) {
            args.extend(["-f".into(), format!("{k}={v}")]);
        }
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        // `gh api` takes no -R: the repository is part of the variables.
        let out = run_gh(repo, &argv)?;
        let mut response: Value = serde_json::from_str(&out).context("parsing gh output")?;
        Ok(response["data"].take())
    }

    /// Native relations of the issues; None where the server has no sub-issues (older Enterprise).
    fn relations(repo: &Path, opts: &Value, numbers: &[u64]) -> Result<Option<HashMap<u64, Issue>>> {
        let mut found = HashMap::new();
        for chunk in numbers.chunks(50) {
            let issues: String = chunk.iter().map(|n| format!(" i{n}: issue(number: {n}) {{ {RELATIONS} }}")).collect();
            let query = format!(
                "query($owner: String!, $name: String!) {{ repository(owner: $owner, name: $name) \
                 {{ nameWithOwner{issues} }} }}"
            );
            let data = match graphql(repo, opts, &query, &[]) {
                Ok(d) => d,
                Err(e) if e.to_string().contains("doesn't exist on type") => return Ok(None),
                Err(e) => return Err(e),
            };
            let r = &data["repository"];
            for n in chunk {
                found.insert(*n, parse_issue(&r[format!("i{n}")], &r["nameWithOwner"]));
            }
        }
        Ok(Some(found))
    }

    fn view(repo: &Path, opts: &Value, number: u64) -> Result<Issue> {
        let out = gh(repo, opts, &["issue", "view", &number.to_string(), "--json", "state,body"])?;
        Ok(parse_issue(&serde_json::from_str(&out).context("parsing gh output")?, &Value::Null))
    }

    fn issue_info(repo: &Path, opts: &Value, number: u64) -> Result<Issue> {
        match relations(repo, opts, &[number])?.and_then(|mut m| m.remove(&number)) {
            Some(i) => Ok(i),
            None => view(repo, opts, number),
        }
    }

    /// Whether every sub-issue and checklist entry of epic `number` is closed (true without any).
    fn children_closed(repo: &Path, opts: &Value, number: u64, epic: &Issue) -> bool {
        !epic.foreign.1
            && epic.subs.iter().all(|(_, open)| !open)
            && checklist(&epic.body)
                .into_iter()
                .filter(|(n, _)| *n != number && !epic.subs.iter().any(|(s, _)| s == n))
                // An entry that cannot be looked up does not count as closed.
                .all(|(n, _)| view(repo, opts, n).is_ok_and(|i| !i.open))
    }

    /// Comment on an issue, closing it if asked to.
    fn post(repo: &Path, opts: &Value, id: &str, message: &str, close: bool) -> Result<()> {
        if close {
            gh(repo, opts, &["issue", "close", id, "--comment", message])?;
        } else {
            gh(repo, opts, &["issue", "comment", id, "--body", message])?;
        }
        Ok(())
    }

    /// Subtask `child` landed or needs no change: tick it in its epic and tell the epic.
    fn child_landed(repo: &Path, opts: &Value, req: &Value, child: u64, event: &str) -> Result<()> {
        let given = match &req["ticket"]["parent"] {
            Value::String(s) => s.parse().ok(),
            v => v.as_u64(),
        };
        let Some(parent) = (match given {
            Some(p) => Some(p),
            None => issue_info(repo, opts, child)?.parent,
        }) else {
            return Ok(());
        };
        let mut epic = issue_info(repo, opts, parent)?;
        let id = parent.to_string();
        if let Some(body) = tick(&epic.body, child) {
            gh(repo, opts, &["issue", "edit", &id, "--body", &body])?;
            epic.body = body;
        }
        let what = if event == "merged" { "landed" } else { "needs no change" };
        let close = opts.get("close_on_merged").and_then(Value::as_bool).unwrap_or(false)
            && epic.open
            // A parent without children on GitHub (linked only in ForgeTrain) is never closed from here.
            && (!epic.subs.is_empty() || epic.foreign.0 || !checklist(&epic.body).is_empty())
            && children_closed(repo, opts, parent, &epic);
        post(repo, opts, &id, &format!("ForgeTrain: subtask #{child} {what}."), close)
    }

    /// Create an issue for a subtask of epic `parent` and link both; returns the new ticket.
    fn create_subissue(repo: &Path, opts: &Value, req: &Value, parent: u64) -> Result<Value> {
        let text = |k: &str| req["task"][k].as_str().unwrap_or("").trim().to_string();
        let body = format!("Part of #{parent}\n\n{}", text("description"));
        let out = gh(repo, opts, &["issue", "create", "--title", &text("title"), "--body", body.trim()])?;
        let url = out.lines().last().unwrap_or("").trim().to_string();
        let number: u64 = url
            .rsplit('/')
            .next()
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| anyhow!("gh issue create did not print the new issue's URL: '{url}'"))?;
        // The issue exists now: failing from here on would create it again on retry.
        if let Err(e) = link_subissue(repo, opts, parent, number) {
            eprintln!("could not link #{number} to #{parent}: {e:#}");
        }
        Ok(json!({ "id": number.to_string(), "url": url }))
    }

    /// Native sub-issue link, or a checklist entry in the epic where that is not possible.
    fn link_subissue(repo: &Path, opts: &Value, parent: u64, child: u64) -> Result<()> {
        let query = format!(
            "query($owner: String!, $name: String!) {{ repository(owner: $owner, name: $name) \
             {{ parent: issue(number: {parent}) {{ id }} child: issue(number: {child}) {{ id }} }} }}"
        );
        let native = graphql(repo, opts, &query, &[]).and_then(|d| {
            let id = |k: &str| {
                d["repository"][k]["id"].as_str().map(str::to_string).ok_or_else(|| anyhow!("no id for the {k}"))
            };
            let mutation = "mutation($parent: ID!, $child: ID!) { \
                 addSubIssue(input: {issueId: $parent, subIssueId: $child}) { issue { number } } }";
            graphql(repo, opts, mutation, &[("parent", &id("parent")?), ("child", &id("child")?)])
        });
        // An epic that uses a checklist gets the entry too.
        let body = view(repo, opts, parent)?.body;
        let listed = checklist(&body);
        if (native.is_err() || !listed.is_empty()) && !listed.iter().any(|(n, _)| *n == child) {
            let body = format!("{}\n- [ ] #{child}", body.trim_end()).trim_start().to_string();
            gh(repo, opts, &["issue", "edit", &parent.to_string(), "--body", &body])?;
        }
        Ok(())
    }

    fn gh(repo: &Path, opts: &Value, args: &[&str]) -> Result<String> {
        let mut args = args.to_vec();
        if let Some(r) = opt_str(opts, "repo") {
            args.extend(["-R", r]);
        }
        run_gh(repo, &args)
    }

    fn run_gh(repo: &Path, args: &[&str]) -> Result<String> {
        let gh = account::program().ok_or_else(|| {
            anyhow!(
                "GitHub is not linked: the GitHub CLI 'gh' is not installed ({}); {}",
                account::install_hint(),
                account::LINK_HINT
            )
        })?;
        let mut cmd = Command::new(gh);
        cmd.current_dir(repo).args(args).stdin(Stdio::null()).envs(account::child_env());
        let out = cmd.output().context("running gh")?;
        if !out.status.success() {
            let what = args.first().unwrap_or(&"");
            let stderr = String::from_utf8_lossy(&out.stderr);
            if account::is_auth_error(out.status.code(), &stderr) {
                bail!("GitHub is not linked: {} (gh {what} needs a valid login)", account::LINK_HINT);
            }
            bail!("gh {what} failed: {}", stderr.trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    pub fn handle(op: &str, req: &Value, opts: &Value, repo: &Path) -> Result<Value> {
        match op {
            "capabilities" => Ok(json!({ "protocol": PROTOCOL, "ops": ["list", "update", "deliver"] })),
            "list" => {
                let state = opt_str(opts, "state").unwrap_or("open").to_string();
                let limit = opts.get("limit").and_then(Value::as_u64).unwrap_or(50).to_string();
                let mut args: Vec<String> = vec![
                    "issue".into(),
                    "list".into(),
                    "--state".into(),
                    state,
                    "--limit".into(),
                    limit,
                    "--json".into(),
                    "number,title,body,url,labels,createdAt".into(),
                ];
                for l in opts.get("labels").and_then(Value::as_array).into_iter().flatten() {
                    if let Some(l) = l.as_str() {
                        args.extend(["--label".into(), l.to_string()]);
                    }
                }
                if let Some(s) = opt_str(opts, "search") {
                    args.extend(["--search".into(), s.to_string()]);
                }
                let argv: Vec<&str> = args.iter().map(String::as_str).collect();
                let issues: Value = serde_json::from_str(&gh(repo, opts, &argv)?).context("parsing gh output")?;
                let listed: Vec<(u64, String)> = issues
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|i| Some((i["number"].as_u64()?, i["body"].as_str().unwrap_or("").to_string())))
                    .collect();
                let numbers: Vec<u64> = listed.iter().map(|(n, _)| *n).collect();
                let native = relations(repo, opts, &numbers)?.unwrap_or_default();
                let (parents, skip) = hierarchy(&listed, &native);
                let tickets: Vec<Value> = issues
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|i| !i["number"].as_u64().is_some_and(|n| skip.contains(&n)))
                    .map(|i| {
                        json!({
                            "id": i["number"].to_string(),
                            "parent": i["number"].as_u64().and_then(|n| parents.get(&n)).map(u64::to_string),
                            "title": i["title"],
                            "body": i["body"],
                            "url": i["url"],
                            "created_at": i["createdAt"],
                            "labels": i["labels"].as_array().into_iter().flatten().map(|l| l["name"].clone()).collect::<Vec<_>>(),
                        })
                    })
                    .collect();
                Ok(json!({ "tickets": tickets }))
            }
            "update" => {
                let id = ticket_id(req)?;
                if !id.chars().all(|c| c.is_ascii_digit()) {
                    bail!("GitHub issue ids are numbers (got '{id}')");
                }
                if dry_run(req) {
                    return Ok(json!({ "ok": true, "dry_run": true }));
                }
                let message = req.get("message").and_then(Value::as_str).unwrap_or("");
                let event = req.get("event").and_then(Value::as_str).unwrap_or("");
                let number: u64 = id.parse().context("GitHub issue number")?;
                if event == "split" {
                    let ticket = create_subissue(repo, opts, req, number)?;
                    return Ok(json!({ "ok": true, "ticket": ticket }));
                }
                let mut close =
                    event == "merged" && opts.get("close_on_merged").and_then(Value::as_bool).unwrap_or(false);
                if close {
                    // An epic stays open while any of its sub-issues is.
                    close = children_closed(repo, opts, number, &issue_info(repo, opts, number)?);
                }
                post(repo, opts, &id, message, close)?;
                if matches!(event, "merged" | "no_change") {
                    child_landed(repo, opts, req, number, event)?;
                }
                Ok(json!({ "ok": true }))
            }
            "deliver" => {
                let s = |k: &str| req.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                let (branch, base, title) = (s("branch"), s("base"), s("title"));
                if branch.is_empty() || base.is_empty() || title.is_empty() {
                    bail!("deliver needs branch, base and title");
                }
                let mut body = s("body");
                // Link the PR to the issues it implements, so merging it closes them.
                let me = s("name");
                for t in req.get("tasks").and_then(Value::as_array).into_iter().flatten() {
                    let tk = &t["ticket"];
                    if tk["connector"].as_str() == Some(me.as_str())
                        && let Some(id) = tk["id"].as_str()
                    {
                        body.push_str(&format!("\nCloses #{id}"));
                    }
                }
                if dry_run(req) {
                    return Ok(json!({ "url": null, "dry_run": true }));
                }
                let mut args =
                    vec!["pr", "create", "--base", &base, "--head", &branch, "--title", &title, "--body", &body];
                if opts.get("draft").and_then(Value::as_bool).unwrap_or(false) {
                    args.push("--draft");
                }
                let url = gh(repo, opts, &args)?;
                Ok(json!({ "url": url.lines().last().unwrap_or("") }))
            }
            other => bail!("unsupported op '{other}'"),
        }
    }
}

/// Tickets as Markdown files in a folder: `<dir>/<id>.md`, first `# ` line is the title.
/// Progress is recorded in `<dir>/.forgetrain-status.json`; merged tickets move to `<dir>/done/`.
mod files {
    use super::*;

    fn dir(opts: &Value, repo: &Path) -> PathBuf {
        let d = PathBuf::from(opt_str(opts, "dir").unwrap_or("tickets"));
        if d.is_absolute() { d } else { repo.join(d) }
    }

    pub fn parse(id: &str, text: &str) -> Value {
        let text = text.trim_start_matches('\u{feff}');
        let mut title = None;
        let mut body = Vec::new();
        for line in text.lines() {
            if title.is_none() {
                if let Some(t) = line.trim().strip_prefix("# ") {
                    title = Some(t.trim().to_string());
                    continue;
                }
                if line.trim().is_empty() {
                    continue;
                }
            }
            body.push(line);
        }
        let title = title.unwrap_or_else(|| id.replace(['-', '_'], " "));
        json!({ "id": id, "title": title, "body": body.join("\n").trim() })
    }

    pub fn handle(op: &str, req: &Value, opts: &Value, repo: &Path) -> Result<Value> {
        let d = dir(opts, repo);
        match op {
            "capabilities" => Ok(json!({ "protocol": PROTOCOL, "ops": ["list", "update"] })),
            "list" => {
                if !d.is_dir() {
                    bail!("tickets folder {} does not exist", d.display());
                }
                let mut entries: Vec<PathBuf> = std::fs::read_dir(&d)?
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| p.is_file() && p.extension().is_some_and(|x| x.eq_ignore_ascii_case("md")))
                    .collect();
                entries.sort();
                let mut tickets = vec![];
                for p in entries {
                    let id = p.file_stem().unwrap_or_default().to_string_lossy().to_string();
                    let mut t = parse(&id, &std::fs::read_to_string(&p)?);
                    let rel = p.strip_prefix(repo).unwrap_or(&p).to_string_lossy().replace('\\', "/");
                    t["url"] = json!(rel);
                    tickets.push(t);
                }
                Ok(json!({ "tickets": tickets }))
            }
            "update" => {
                let id = ticket_id(req)?;
                let file = d.join(format!("{id}.md"));
                if !file.is_file() {
                    bail!("ticket file {} not found", file.display());
                }
                if dry_run(req) {
                    return Ok(json!({ "ok": true, "dry_run": true }));
                }
                let event = req.get("event").and_then(Value::as_str).unwrap_or("").to_string();
                let status_file = d.join(".forgetrain-status.json");
                let mut status: Value = std::fs::read_to_string(&status_file)
                    .ok()
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or(json!({}));
                status[&id] = json!({
                    "event": event,
                    "message": req.get("message").cloned().unwrap_or(Value::Null),
                    "task": req.get("task").and_then(|t| t.get("id")).cloned().unwrap_or(Value::Null),
                    "at": crate::store::now(),
                });
                std::fs::write(&status_file, serde_json::to_string_pretty(&status)?)?;
                if event == "merged" {
                    let done = d.join("done");
                    std::fs::create_dir_all(&done)?;
                    std::fs::rename(&file, done.join(format!("{id}.md")))?;
                }
                Ok(json!({ "ok": true }))
            }
            other => bail!("unsupported op '{other}'"),
        }
    }
}

// ------------------------------------------------------------------ conformance test

/// `forgetrain connector test`: exercise a connector without side effects. Returns failures.
pub fn conformance(c: &Connector) -> Vec<String> {
    let mut failures = vec![];
    let mut report = |ok: bool, what: &str, detail: String| {
        println!("[{}] {what}: {detail}", if ok { " ok " } else { "FAIL" });
        if !ok {
            failures.push(format!("{what}: {detail}"));
        }
    };
    let ops = match c.capabilities() {
        Ok(ops) => {
            report(true, "capabilities", ops.join(", "));
            ops
        }
        Err(e) => {
            report(false, "capabilities", format!("{e:#}"));
            return failures;
        }
    };
    let mut sample = json!({ "id": "1", "url": null });
    if ops.iter().any(|o| o == "list") {
        match c.list() {
            Ok(tickets) => {
                let preview: Vec<String> =
                    tickets.iter().take(3).map(|t| format!("{} \"{}\"", t.id, t.title)).collect();
                report(
                    true,
                    "list",
                    format!(
                        "{} ticket(s){}",
                        tickets.len(),
                        if preview.is_empty() { String::new() } else { format!(": {}", preview.join(", ")) }
                    ),
                );
                if let Some(t) = tickets.first() {
                    sample = json!({ "id": t.id, "url": t.url });
                }
            }
            Err(e) => report(false, "list", format!("{e:#}")),
        }
    }
    if ops.iter().any(|o| o == "update") {
        let task = json!({ "id": "conformance", "title": "connector test", "status": "running" });
        match c.update(&sample, "started", "ForgeTrain connector test (dry run)", task, true) {
            Ok(_) => report(true, "update (dry run)", format!("ticket {}", sample["id"])),
            Err(e) => report(false, "update (dry run)", format!("{e:#}")),
        }
    }
    if ops.iter().any(|o| o == "deliver") {
        let req = json!({
            "branch": "forgetrain/train-conformance", "base": "main", "title": "ForgeTrain connector test",
            "body": "dry run", "tasks": [], "dry_run": true
        });
        match c.deliver(req) {
            Ok(_) => report(true, "deliver (dry run)", "accepted".into()),
            Err(e) => report(false, "deliver (dry run)", format!("{e:#}")),
        }
    }
    failures
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tickets_are_validated() {
        let ok = json!({ "tickets": [
            { "id": 12, "title": "Fix it", "body": "x", "labels": ["a"] },
            { "id": "ABC-1", "title": " Spaces ", "url": "https://x/1" }
        ]});
        let t = parse_tickets(&ok).unwrap();
        assert_eq!(t[0].id, "12");
        assert_eq!(t[1].title, "Spaces");
        assert_eq!(t[1].url.as_deref(), Some("https://x/1"));
        for bad in [
            json!({}),
            json!({ "tickets": [{ "title": "no id" }] }),
            json!({ "tickets": [{ "id": "1", "title": "" }] }),
            json!({ "tickets": [{ "id": "1", "title": "t", "labels": "x" }] }),
        ] {
            assert!(parse_tickets(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn capabilities_are_validated() {
        assert_eq!(parse_capabilities(&json!({ "protocol": 1, "ops": ["list"] })).unwrap(), ["list"]);
        assert!(parse_capabilities(&json!({ "protocol": 2, "ops": [] })).is_err());
        assert!(parse_capabilities(&json!({ "protocol": 1, "ops": ["explode"] })).is_err());
        assert!(parse_capabilities(&json!({ "ops": [] })).is_err());
    }

    #[test]
    fn ticket_parent_is_optional() {
        let t = parse_tickets(&json!({ "tickets": [
            { "id": 1, "title": "epic", "parent": null },
            { "id": 2, "title": "child", "parent": 1 },
            { "id": "3", "title": "own parent", "parent": "3" }
        ]}))
        .unwrap();
        let parents: Vec<Option<&str>> = t.iter().map(|t| t.parent.as_deref()).collect();
        assert_eq!(parents, [None, Some("1"), None]);
        assert!(parse_tickets(&json!({ "tickets": [{ "id": 1, "title": "t", "parent": [] }] })).is_err());
    }

    #[test]
    fn checklists_parse() {
        let body = "Plan:\r\n- [ ] #12 first\r\n  * [x] #13\r\n- [X] #14: done\r\n- [ ] write docs\r\n\
                    - [] #15\r\n- [ ] #16abc\r\nSee #17\r\n```\r\n- [ ] #18\r\n```\r\n+ [ ] #19";
        assert_eq!(github::checklist(body), [(12, false), (13, true), (14, true), (19, false)]);
    }

    #[test]
    fn checklists_tick() {
        let body = "- [ ] #1\r\n- [ ] #12 keep\r\n```\n- [ ] #1\n```\n  - [ ] #1 again\n";
        let ticked = github::tick(body, 1).unwrap();
        assert_eq!(ticked, "- [x] #1\r\n- [ ] #12 keep\r\n```\n- [ ] #1\n```\n  - [x] #1 again\n");
        assert!(github::tick(&ticked, 1).is_none(), "already ticked");
        assert!(github::tick(body, 2).is_none());
    }

    #[test]
    fn github_hierarchy() {
        let listed: Vec<(u64, String)> =
            [(1, "- [ ] #2\n- [ ] #3"), (2, ""), (3, ""), (4, "- [x] #99"), (5, "- [ ] #4"), (6, "")]
                .map(|(n, b)| (n, b.to_string()))
                .into();
        let native = [(3, github::Issue { parent: Some(6), ..Default::default() })].into();
        let (parents, skip) = github::hierarchy(&listed, &native);
        assert_eq!(parents[&2], 1);
        assert_eq!(parents[&3], 6, "native sub-issues win over checklists");
        assert_eq!(skip, [4, 5].into(), "epics without listed subtasks, nested ones too");
    }

    #[test]
    fn markdown_tickets_parse() {
        let t = files::parse("add-login", "\u{feff}\n# Add login page\n\nUse OAuth.\n\n- [ ] tests\n");
        assert_eq!(t["title"], "Add login page");
        assert_eq!(t["body"], "Use OAuth.\n\n- [ ] tests");
        let untitled = files::parse("fix_typo", "Just fix it.");
        assert_eq!(untitled["title"], "fix typo");
        assert_eq!(untitled["body"], "Just fix it.");
    }

    #[test]
    fn files_connector_roundtrip() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("tickets")).unwrap();
        std::fs::write(d.path().join("tickets/one.md"), "# One\nbody").unwrap();
        let opts = json!({});
        let list = files::handle("list", &json!({}), &opts, d.path()).unwrap();
        assert_eq!(list["tickets"][0]["url"], "tickets/one.md");
        let upd = |event: &str, dry: bool| {
            files::handle(
                "update",
                &json!({ "ticket": { "id": "one" }, "event": event, "message": "m", "dry_run": dry }),
                &opts,
                d.path(),
            )
        };
        upd("started", true).unwrap();
        assert!(!d.path().join("tickets/.forgetrain-status.json").exists(), "dry run writes nothing");
        upd("integrable", false).unwrap();
        upd("merged", false).unwrap();
        assert!(d.path().join("tickets/done/one.md").exists());
        assert!(upd("started", true).is_err(), "moved ticket is gone");
    }
}
