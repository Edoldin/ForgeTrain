//! End-to-end tests: real git repositories, the real binary and a scripted fake agent.
//! They run unchanged on Linux and Windows.

use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_forgetrain");

fn fixture_agent() -> PathBuf {
    let name = if cfg!(windows) { "fake-agent.cmd" } else { "fake-agent.sh" };
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join(name)
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").current_dir(dir).args(args).output().expect("git");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn ft(dir: &Path, args: &[&str]) -> Output {
    Command::new(BIN).current_dir(dir).args(args).env_remove("FORGETRAIN_TOKEN").output().expect("run forgetrain")
}

fn ft_ok(dir: &Path, args: &[&str]) -> String {
    let out = ft(dir, args);
    assert!(
        out.status.success(),
        "forgetrain {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

fn toml_str(p: &Path) -> String {
    format!("{:?}", p.to_string_lossy().replace('\\', "/"))
}

/// Validation fails only when both a.flag and b.flag exist (each alone passes).
fn flag_check() -> &'static str {
    if cfg!(windows) { "if exist a.flag if exist b.flag exit 1" } else { "test ! -f a.flag || test ! -f b.flag" }
}

struct Repo {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

fn setup(max_parallel: usize, extra: &str) -> Repo {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "Test"]);
    git(&root, &["config", "user.email", "test@example.com"]);
    git(&root, &["config", "core.autocrlf", "false"]);
    std::fs::write(root.join("README.md"), "test project\n").unwrap();
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "init"]);
    let out = ft_ok(&root, &["init"]);
    assert!(out.contains("Created"), "{out}");
    let cfg = format!(
        "[project]\ntarget_branch = \"main\"\nmax_parallel = {max_parallel}\n\n\
         [agent]\nprovider = \"custom\"\nexecutable = {}\ntimeout_minutes = 5\n\n\
         [validation]\ncommands = [{:?}]\n\n{extra}",
        toml_str(&fixture_agent()),
        flag_check()
    );
    std::fs::write(root.join("ForgeTrain.toml"), cfg).unwrap();
    Repo { _dir: dir, root }
}

fn add(root: &Path, title: &str) -> String {
    let out = ft_ok(root, &["task", "add", title, "--ready"]);
    out.split_whitespace().nth(2).unwrap().to_string()
}

fn tasks(root: &Path) -> Vec<Value> {
    serde_json::from_str::<Value>(&ft_ok(root, &["task", "list", "--json"])).unwrap().as_array().unwrap().clone()
}

fn status_of(root: &Path, id: &str) -> String {
    tasks(root).iter().find(|t| t["id"] == id).unwrap()["status"].as_str().unwrap().to_string()
}

fn wait_for(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn init_detects_and_doctor_passes() {
    let r = setup(1, "");
    let out = ft_ok(&r.root, &["doctor"]);
    assert!(out.contains("Everything looks good"), "{out}");
    let exclude = std::fs::read_to_string(r.root.join(".git/info/exclude")).unwrap();
    assert!(exclude.contains("/.forgetrain/"));
    assert!(git(&r.root, &["status", "--porcelain"]).lines().all(|l| !l.contains(".forgetrain")));
}

#[test]
fn run_then_train_isolates_failing_task() {
    let r = setup(3, "[integration]\nbatch_size = 10\n");
    let normal = add(&r.root, "Normal change");
    let fa = add(&r.root, "FLAG-A change");
    let fb = add(&r.root, "FLAG-B change");
    let fail = add(&r.root, "FAIL on purpose");
    let noop = add(&r.root, "NOOP change");

    let out = ft(&r.root, &["run", "--limit", "10"]);
    assert_eq!(out.status.code(), Some(2), "run must report failed tasks: {}", String::from_utf8_lossy(&out.stdout));
    for id in [&normal, &fa, &fb] {
        assert_eq!(status_of(&r.root, id), "completed", "task {id}");
    }
    assert_eq!(status_of(&r.root, &fail), "failed");
    assert_eq!(status_of(&r.root, &noop), "failed");
    let t = tasks(&r.root);
    let failed = t.iter().find(|x| x["id"] == fail.as_str()).unwrap();
    let err = failed["last_error"].as_str().unwrap();
    assert!(err.contains("exit code 4") && err.contains("fake agent failing on purpose"), "{err}");
    let log = ft_ok(&r.root, &["task", "log", &fail]);
    assert!(log.contains("fake agent failing on purpose"), "{log}");

    // The prompt reached the agent on stdin and the result was auto-committed.
    let branch = format!("forgetrain/task-{normal}");
    let file = git(&r.root, &["show", &format!("{branch}:task-{normal}.txt")]);
    assert!(file.contains(&format!("Task {normal}: Normal change")), "{file}");

    let main_before = git(&r.root, &["rev-parse", "main"]);
    let out = ft_ok(&r.root, &["train"]);
    assert!(out.contains("partial"), "{out}");
    assert_eq!(status_of(&r.root, &normal), "integrable");
    assert_eq!(status_of(&r.root, &fa), "integrable");
    assert_eq!(status_of(&r.root, &fb), "failed");
    let fb_err =
        tasks(&r.root).iter().find(|x| x["id"] == fb.as_str()).unwrap()["last_error"].as_str().unwrap().to_string();
    assert!(fb_err.contains("rejected by train"), "{fb_err}");
    assert_eq!(git(&r.root, &["rev-parse", "main"]), main_before, "target branch must never change");

    let trains: Vec<&str> = out.lines().filter(|l| l.starts_with("Candidate branch:")).collect();
    let cand = trains[0].split_whitespace().nth(2).unwrap();
    let files = git(&r.root, &["ls-tree", "--name-only", cand]);
    assert!(
        files.contains("a.flag") && !files.contains("b.flag") && files.contains(&format!("task-{normal}.txt")),
        "{files}"
    );

    // Retry from scratch, clean up integrated worktrees.
    ft_ok(&r.root, &["task", "retry", &fail, "--fresh"]);
    assert_eq!(status_of(&r.root, &fail), "ready");
    let out = ft_ok(&r.root, &["clean"]);
    assert!(out.contains("Removed 2"), "{out}");
}

#[test]
fn train_rejects_conflicting_task() {
    let r = setup(2, "");
    let a = add(&r.root, "CONFLICT one");
    let b = add(&r.root, "CONFLICT two");
    ft_ok(&r.root, &["run", "--limit", "5"]);
    ft_ok(&r.root, &["train"]);
    let statuses = [status_of(&r.root, &a), status_of(&r.root, &b)];
    assert!(statuses.contains(&"integrable".to_string()) && statuses.contains(&"failed".to_string()), "{statuses:?}");
}

fn http(url: &str, method: &str, path: &str, host: Option<&str>, body: Option<&str>) -> (u16, String) {
    let hostport = url.trim_start_matches("http://");
    let mut s = std::net::TcpStream::connect(hostport).unwrap();
    let body = body.unwrap_or("");
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        host.unwrap_or(hostport),
        body.len()
    );
    s.write_all(req.as_bytes()).unwrap();
    let mut resp = String::new();
    s.read_to_string(&mut resp).unwrap();
    let code = resp.split_whitespace().nth(1).unwrap().parse().unwrap();
    (code, resp.split_once("\r\n\r\n").map(|x| x.1.to_string()).unwrap_or_default())
}

fn server_url(root: &Path) -> String {
    let v: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join(".forgetrain/server.json")).unwrap()).unwrap();
    v["url"].as_str().unwrap().to_string()
}

#[test]
fn server_schedules_trains_cancels_and_recovers() {
    let r = setup(
        2,
        "[integration]\nbatch_size = 1\nauto_train = true\n\n[server]\nbind = \"127.0.0.1:0\"\npoll_seconds = 1\n",
    );
    let out = ft_ok(&r.root, &["serve", "--detach"]);
    assert!(out.contains("running in the background"), "{out}");
    struct Guard(PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = ft(&self.0, &["stop"]);
        }
    }
    let _guard = Guard(r.root.clone());
    let url = server_url(&r.root);

    // Dashboard and security checks.
    let (code, html) = http(&url, "GET", "/", None, None);
    assert_eq!(code, 200);
    assert!(html.contains("ForgeTrain"));
    assert_eq!(http(&url, "GET", "/api/status", Some("evil.example:80"), None).0, 403);
    let out = ft(&r.root, &["run"]);
    assert!(!out.status.success(), "a second runner must be refused while the server runs");

    // Task added through the API runs, then the auto train integrates it.
    let (code, body) = http(&url, "POST", "/api/tasks", None, Some(r#"{"title":"Server task","ready":true}"#));
    assert_eq!(code, 200, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"].as_str().unwrap().to_string();
    wait_for("auto train", Duration::from_secs(60), || status_of(&r.root, &id) == "integrable");
    let (_, trains) = http(&url, "GET", "/api/trains", None, None);
    assert!(trains.contains("passed"), "{trains}");

    // Cancel a running task.
    let sleeper = add(&r.root, "SLEEP cancel me");
    wait_for("sleeper running", Duration::from_secs(30), || status_of(&r.root, &sleeper) == "running");
    ft_ok(&r.root, &["task", "cancel", &sleeper]);
    wait_for("cancel", Duration::from_secs(30), || status_of(&r.root, &sleeper) == "cancelled");

    // Shutdown while a task runs: it is requeued, not failed.
    let sleeper2 = add(&r.root, "SLEEP shutdown");
    wait_for("sleeper2 running", Duration::from_secs(30), || status_of(&r.root, &sleeper2) == "running");
    let started = Instant::now();
    let out = ft_ok(&r.root, &["stop"]);
    assert!(out.contains("Stopped"), "{out}");
    assert!(started.elapsed() < Duration::from_secs(30), "shutdown must kill the agent promptly");
    assert_eq!(status_of(&r.root, &sleeper2), "ready");
    assert!(!r.root.join(".forgetrain/server.json").exists());
}

#[test]
fn mcp_server_speaks_json_rpc() {
    let r = setup(1, "");
    let mut child =
        Command::new(BIN).current_dir(&r.root).arg("mcp").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut rpc = |msg: &str| -> Value {
        writeln!(stdin, "{msg}").unwrap();
        serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap()
    };
    let init = rpc(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#,
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "forgetrain");
    let list = rpc(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
    assert!(list["result"]["tools"].as_array().unwrap().len() >= 6);
    let add = rpc(
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"forgetrain_add_task","arguments":{"title":"From MCP","description":"x"}}}"#,
    );
    assert_eq!(add["result"]["isError"], false);
    assert!(add["result"]["content"][0]["text"].as_str().unwrap().contains("[ready]"));
    let bad = rpc(
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"forgetrain_show_task","arguments":{"id":"zzzz"}}}"#,
    );
    assert_eq!(bad["result"]["isError"], true);
    drop(stdin);
    let _ = child.wait();
    assert_eq!(tasks(&r.root).len(), 1);
}
