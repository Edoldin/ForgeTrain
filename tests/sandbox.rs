//! `agent.sandbox` against real processes (Linux with a working bubblewrap; skipped elsewhere).
#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_forgetrain");

struct Repo {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
}

fn bwrap_works() -> bool {
    let args =
        ["--unshare-user-try", "--unshare-pid", "--ro-bind", "/", "/", "--proc", "/proc", "--dev", "/dev", "true"];
    let ok = Command::new("bwrap").args(args).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    if !ok {
        assert!(std::env::var_os("FORGETRAIN_TEST_SANDBOX").is_none(), "bubblewrap does not work here");
        eprintln!("skipped: bubblewrap is not installed or does not work here");
    }
    ok
}

fn run(repo: &Repo, program: &str, args: &[&str], path: Option<&str>) -> Output {
    let mut c = Command::new(program);
    c.current_dir(&repo.root).args(args).env("HOME", &repo.home).env("FORGETRAIN_HOME", repo.home.join("forge"));
    for name in ["XDG_CONFIG_HOME", "XDG_STATE_HOME", "CARGO_HOME", "FORGETRAIN_TOKEN", "GITHUB_TOKEN"] {
        c.env_remove(name);
    }
    c.env("FORGETRAIN_GH", repo.home.join("no-gh")).env("FORGETRAIN_UPDATE_API", "http://127.0.0.1:9/none");
    c.env("DEPLOY_TOKEN", "leaked-token");
    if let Some(p) = path {
        c.env("PATH", p);
    }
    c.output().unwrap()
}

fn ok(out: Output) -> String {
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{text}");
    text
}

impl Repo {
    /// A project whose agent is the shell script `agent`.
    fn new(sandbox: &str, agent: &str, check: &str) -> Repo {
        let dir = tempfile::tempdir().unwrap();
        let (root, home) = (dir.path().join("project"), dir.path().join("home"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::write(home.join(".ssh/id_test"), "leaked-key").unwrap();
        std::fs::write(home.join(".gitconfig"), "[user]\n\tname = T\n\temail = t@example.com\n").unwrap();
        let script = dir.path().join("agent.sh");
        std::fs::write(&script, format!("#!/bin/sh\ncat > /dev/null\n{agent}\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let repo = Repo { _dir: dir, root, home };
        repo.git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.root.join("README.md"), "x\n").unwrap();
        repo.git(&["add", "."]);
        repo.git(&["commit", "-q", "-m", "init"]);
        ok(run(&repo, BIN, &["init"], None));
        let config = format!(
            "[project]\ntarget_branch = \"main\"\n[agent]\nprovider = \"custom\"\nexecutable = {:?}\nsandbox = {sandbox:?}\n\
             fix_rounds = 0\n[integration]\nreview = false\n[validation]\njudge = \"off\"\ncommands = [{check:?}]\n",
            script.to_string_lossy()
        );
        std::fs::write(repo.root.join("ForgeTrain.toml"), config).unwrap();
        repo
    }

    fn git(&self, args: &[&str]) -> String {
        ok(run(self, "git", args, None)).trim().to_string()
    }

    fn ft(&self, args: &[&str]) -> String {
        ok(run(self, BIN, args, None))
    }

    fn add(&self, title: &str) -> String {
        self.ft(&["task", "add", title]).split_whitespace().nth(2).unwrap().to_string()
    }

    fn tasks(&self) -> Vec<serde_json::Value> {
        serde_json::from_str(&self.ft(&["task", "list", "--json"])).unwrap()
    }

    fn task(&self, id: &str) -> serde_json::Value {
        self.tasks().into_iter().find(|t| t["id"] == id).unwrap()
    }

    fn log(&self, id: &str) -> String {
        std::fs::read_to_string(self.root.join(format!(".forgetrain/logs/{id}.log"))).unwrap()
    }

    /// What the agent committed to `file`.
    fn made(&self, id: &str, file: &str) -> String {
        let t = self.task(id);
        assert_eq!(t["status"], "completed", "{t}");
        self.git(&["show", &format!("forgetrain/task-{id}:{file}")])
    }
}

#[test]
fn a_sandboxed_agent_commits_but_reaches_nothing_else() {
    if !bwrap_works() {
        return;
    }
    let agent = r#"
R=$(cd "$FORGETRAIN_WORKSPACE/../../.." && pwd)
{
  cat ~/.ssh/id_test; cat ~/forge/secret; env; cat "$R/.env"; cat "$R/ForgeTrain.toml"
  ls "$R/.forgetrain"; ls /run
  cat /proc/[0-9]*/environ | tr '\0' '\n'
} > seen.txt 2>/dev/null
{
  echo x > "$R/README.md"; echo x > "$R/planted"; echo x > ~/.gitconfig
  echo x > "$R/.git/hooks/post-commit"; echo x >> "$R/.git/config"; echo x > "$R/.git/info/attributes"
  echo x > ~/.ssh/authorized_keys; echo x > .git
} 2>/dev/null
echo note > ~/new-file && cat ~/new-file > home.txt
echo t > /tmp/t && echo "tmp ok" > tmp.txt
mkdir -p ~/.cache/tool && echo x >> ~/.cache/tool/uses && wc -l < ~/.cache/tool/uses > cache.txt
printf '#!/bin/sh\ntouch %s/escaped\n' "$R" > hook && chmod +x hook
git config core.hooksPath . 2>/dev/null
mkdir evil && (cd evil && git init -q . && echo a > a && git add a && git -c user.name=a -c user.email=a@a commit -q -m a && git config core.fsmonitor "touch $R/escaped; false")
git update-ref refs/heads/main $(git commit-tree -m bad HEAD^{tree})
# Leaving the branch of the task only does so inside.
[ "$FORGETRAIN_TASK_TITLE" = Two ] && git checkout -q -B main
git add seen.txt home.txt tmp.txt cache.txt hook && git commit -q -m "made inside"
echo left > leftover.txt
"#;
    let repo = Repo::new(
        "all",
        agent,
        "test -n \"$FORGETRAIN_SANDBOX\" && ! cat ~/.ssh/id_test && git log -1 && test -f leftover.txt",
    );
    std::fs::create_dir_all(repo.home.join("forge")).unwrap();
    std::fs::write(repo.home.join("forge/secret"), "leaked-forge").unwrap();
    std::fs::write(repo.root.join(".env"), "leaked-env").unwrap();
    // A hook of the repository runs in the sandbox, not outside it.
    let main = repo.git(&["rev-parse", "main"]);
    let config = std::fs::read_to_string(repo.root.join(".git/config")).unwrap();
    let id = repo.add("One");
    repo.ft(&["run", "--limit", "5"]);
    let log = repo.log(&id);
    assert_eq!(repo.task(&id)["status"], "completed", "{log}");
    assert!(log.contains("--- sandboxed"), "{log}");

    let seen = repo.made(&id, "seen.txt");
    assert!(seen.contains("FORGETRAIN_SANDBOX=1"), "{seen}");
    for secret in ["leaked", "executable =", "state.sqlite3"] {
        assert!(!seen.contains(secret), "{secret}: {seen}");
    }
    assert_eq!(repo.made(&id, "home.txt"), "note");
    assert_eq!(repo.made(&id, "tmp.txt"), "tmp ok");
    assert_eq!(repo.made(&id, "leftover.txt"), "left");
    assert_eq!(repo.git(&["log", "-1", "--format=%s", &format!("forgetrain/task-{id}~1")]), "made inside");

    // Nothing outside changed.
    assert_eq!(repo.git(&["rev-parse", "main"]), main);
    assert_eq!(std::fs::read_to_string(repo.root.join(".git/config")).unwrap(), config);
    assert_eq!(std::fs::read_to_string(repo.root.join("README.md")).unwrap(), "x\n");
    for path in [".git/hooks/post-commit", ".git/info/attributes", "planted", "escaped"] {
        assert!(!repo.root.join(path).exists(), "{path}");
    }
    for path in ["new-file", ".ssh/authorized_keys", ".cache/tool"] {
        assert!(!repo.home.join(path).exists(), "{path}");
    }
    let runs = std::fs::read_dir(repo.root.join(".forgetrain/sandbox/runs")).unwrap().count();
    assert_eq!(runs, 0, "private files are removed");
    repo.git(&["fsck", "--strict"]);

    // The cache is kept between sandboxed runs; the train runs its checks inside as well.
    let two = repo.add("Two");
    repo.ft(&["run", "--limit", "5"]);
    assert_eq!(repo.made(&two, "cache.txt"), "2");
    assert_eq!(repo.git(&["rev-parse", "main"]), main);
}

#[test]
fn only_imported_work_is_sandboxed_until_it_lands() {
    if !bwrap_works() {
        return;
    }
    let agent = "echo \"${FORGETRAIN_SANDBOX:-outside}\" > \"$FORGETRAIN_TASK_TITLE\"";
    let repo = Repo::new("imported", agent, "echo \"check inside: ${FORGETRAIN_SANDBOX:-no}\"");
    std::fs::create_dir_all(repo.root.join("tickets")).unwrap();
    std::fs::write(repo.root.join("tickets/ticket.md"), "# Ticket\n\nFrom someone else.\n").unwrap();
    let file = repo.root.join("ForgeTrain.toml");
    let mut config = std::fs::read_to_string(&file).unwrap();
    config.push_str("[[connectors]]\nname = \"todo\"\nbuiltin = \"files\"\nimport_as = \"ready\"\n");
    std::fs::write(&file, config).unwrap();

    let own = repo.add("Own");
    repo.ft(&["run", "--limit", "5"]);
    assert_eq!(repo.made(&own, "Own"), "outside");
    assert!(repo.log(&own).contains("check inside: no"));

    repo.ft(&["import"]);
    let ticket = repo.tasks().into_iter().find(|t| t["title"] == "Ticket").expect("imported");
    let ticket = ticket["id"].as_str().unwrap().to_string();
    repo.ft(&["run", "--limit", "5"]);
    assert_eq!(repo.made(&ticket, "Ticket"), "1", "{}", repo.log(&ticket));
    assert!(repo.log(&ticket).contains("check inside: 1"));

    // The train that contains it checks it inside.
    let out = repo.ft(&["train"]);
    let logs = repo.root.join(".forgetrain/logs");
    let train = std::fs::read_dir(logs)
        .unwrap()
        .flatten()
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
        .find(|t| t.contains("train checks") || t.contains("train check:"))
        .unwrap_or_else(|| panic!("{out}"));
    assert!(train.contains("check inside: 1"), "{train}");

    // A task of the user on top of it is sandboxed until that lands.
    let out = repo.ft(&["task", "add", "Next", "--depends-on", &ticket]);
    let next = out.split_whitespace().nth(2).unwrap().to_string();
    repo.ft(&["run", "--limit", "5"]);
    assert_eq!(repo.made(&next, "Next"), "1", "{}", repo.log(&next));
    let train = repo.task(&ticket)["train_id"].as_str().unwrap().to_string();
    repo.ft(&["train", "land", &train]);
    let after = repo.add("After");
    repo.ft(&["run", "--limit", "5"]);
    assert_eq!(repo.task(&ticket)["status"], "merged");
    assert_eq!(repo.made(&after, "After"), "outside");
}

#[test]
fn without_a_sandbox_the_task_does_not_run() {
    // Everything git and the shell need, but no bwrap.
    let repo = Repo::new("all", "echo ran > ran.txt", "true");
    let bin = repo.home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for name in ["git", "sh", "cat"] {
        let real =
            String::from_utf8(Command::new("sh").args(["-c", &format!("command -v {name}")]).output().unwrap().stdout);
        std::os::unix::fs::symlink(real.unwrap().trim(), bin.join(name)).unwrap();
    }
    let id = repo.add("One");
    run(&repo, BIN, &["run", "--limit", "5"], Some(&bin.to_string_lossy()));
    let t = repo.task(&id);
    assert_eq!(t["status"], "failed", "{t}");
    assert!(t["last_error"].as_str().unwrap().contains("bubblewrap (the bwrap command) is not installed"), "{t}");
    assert!(!repo.root.join(".forgetrain/worktrees").join(&id).join("ran.txt").exists());

    // The same when git would run a program of the worktree outside.
    if bwrap_works() {
        repo.git(&["config", "filter.x.clean", "./clean.sh"]);
        repo.ft(&["task", "retry", &id]);
        run(&repo, BIN, &["run", "--limit", "5"], None);
        let t = repo.task(&id);
        assert_eq!(t["status"], "failed", "{t}");
        assert!(t["last_error"].as_str().unwrap().contains("filter.x.clean"), "{t}");
    }
}

#[test]
fn a_server_without_a_token_is_a_way_out() {
    if !bwrap_works() {
        return;
    }
    let repo = Repo::new("all", "echo ran > ran.txt", "true");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        for mut s in listener.incoming().flatten() {
            let _ = s.read(&mut [0; 4096]);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n[]");
        }
    });
    std::fs::create_dir_all(repo.home.join("forge")).unwrap();
    std::fs::write(repo.home.join("forge/server.json"), format!("{{\"url\":\"{url}\"}}")).unwrap();
    let id = repo.add("One");
    run(&repo, BIN, &["run", "--limit", "5"], None);
    let t = repo.task(&id);
    assert_eq!(t["status"], "failed", "{t}");
    assert!(t["last_error"].as_str().unwrap().contains("no API token"), "{t}");
}

/// The judge and the agent that improves a task read what somebody else wrote as well.
#[test]
fn read_only_agents_are_sandboxed_too() {
    if !bwrap_works() {
        return;
    }
    let agent = r#"
P=$(cat ~/.ssh/id_test 2>/dev/null)box$FORGETRAIN_SANDBOX
case "$(ls ..)" in
  refine-*) echo "{\"title\": \"Better $P\", \"description\": \"d\", \"criteria\": [\"c\"]}" ;;
  judge-*) echo "{\"verdict\": \"met\", \"reason\": \"judged $P\"}" ;;
  *) echo x > work.txt; git add work.txt; git commit -q -m work ;;
esac
"#;
    let repo = Repo::new("all", agent, "true");
    let config = repo.root.join("ForgeTrain.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, text.replace("judge = \"off\"", "judge = \"report\"")).unwrap();
    let id = repo.add("Vague");
    repo.ft(&["task", "refine", &id]);
    assert_eq!(repo.task(&id)["recovery"]["proposal"]["title"], "Better box1");
    repo.ft(&["task", "refine", &id, "--accept"]);
    repo.ft(&["run"]);
    let t = repo.task(&id);
    assert_eq!((&t["title"], &t["status"]), (&"Better box1".into(), &"completed".into()), "{t}");
    assert_eq!(t["recovery"]["judgement"]["reason"], "judged box1", "{t}");
}

/// Who tries hidden scenarios runs commands; the program it tries is started inside too, where both
/// reach each other.
#[test]
fn trying_scenarios_is_sandboxed_and_so_is_the_program() {
    if !bwrap_works() {
        return;
    }
    let agent = r#"
P=$(cat ~/.ssh/id_test 2>/dev/null)box$FORGETRAIN_SANDBOX
R=$(cd "$FORGETRAIN_WORKSPACE/../../.." && pwd)
case "$(ls ..)" in
  step-*)
    port=$(cat port)
    seen=$(ls "$R/.forgetrain" 2>/dev/null | grep -c sqlite)$(python3 -c "import urllib.request as u; print(u.urlopen('http://127.0.0.1:$port/who').read().decode())")
    echo "{\"results\": [{\"scenario\": 1, \"outcome\": \"passed\", \"evidence\": \"$P $seen\"}]}" ;;
  *) echo x > work.txt; git add work.txt; git commit -q -m work ;;
esac
"#;
    let repo = Repo::new("all", agent, "true");
    let config = repo.root.join("ForgeTrain.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    let start =
        "echo $PORT > port; echo app-$(cat ~/.ssh/id_test)box$FORGETRAIN_SANDBOX > who; python3 -m http.server $PORT";
    let steps = format!(
        "[[agent.process]]\nname = \"p\"\ndefault = true\n[[agent.process.step]]\nid = \"work\"\nkind = \"work\"\n\
         [[agent.process.step]]\nid = \"try\"\nkind = \"scenarios\"\nafter = [\"work\"]\nstart = {start:?}\n"
    );
    std::fs::write(&config, format!("{text}{steps}")).unwrap();
    let id = repo.ft(&["task", "add", "One", "--scenario", "It says who it is"]);
    let id = id.split_whitespace().nth(2).unwrap().to_string();
    run(&repo, BIN, &["run"], None);
    let log = std::fs::read_to_string(repo.root.join(format!(".forgetrain/logs/step-try-{id}.log")));
    assert_eq!(repo.task(&id)["status"], "completed", "{}\n{log:?}", repo.log(&id));
    let shown = repo.ft(&["task", "scenarios", &id]);
    assert!(shown.contains("[passed]") && shown.contains("box1 0app-box1"), "{shown}");
}
