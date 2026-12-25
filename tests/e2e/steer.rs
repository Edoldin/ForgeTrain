//! Messages to working agents (`forgetrain task message`), with the fake Claude of `fake-steer`.

use super::*;

/// How the fake agent takes messages.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// On its stdin while it works, as Claude does.
    Live,
    /// Its run is stopped and its session resumed (Claude behind a script, or Codex).
    Resumed,
    /// Neither: a run gets them only in its prompt.
    Deaf,
}

struct Lab {
    r: Repo,
}

/// `validation` and `extra` as in [`write_config`].
fn lab(kind: Kind, validation: &str, extra: &str) -> Lab {
    let r = setup(2, "");
    let bin = r.root.parent().unwrap().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fixtures = fixture_agent().parent().unwrap().to_path_buf();
    // Only a program called claude is taken for the real one.
    let name = if kind == Kind::Live { "claude" } else { "wrapper" };
    let (from, to) = match cfg!(windows) {
        true => ("fake-steer.cmd", format!("{name}.cmd")),
        false => ("fake-steer.sh", name.to_string()),
    };
    std::fs::copy(fixtures.join(from), bin.join(&to)).unwrap();
    if cfg!(windows) {
        std::fs::copy(fixtures.join("fake-steer.ps1"), bin.join("fake-steer.ps1")).unwrap();
    }
    write_config(&r.root, 2, validation, extra);
    let provider = if kind == Kind::Deaf { "custom" } else { "claude" };
    let toml = std::fs::read_to_string(r.root.join("ForgeTrain.toml")).unwrap();
    let toml = toml
        .replace("provider = \"custom\"", &format!("provider = {provider:?}"))
        .replace(&toml_str(&fixture_agent()), &toml_str(&bin.join(&to)));
    std::fs::write(r.root.join("ForgeTrain.toml"), toml).unwrap();
    Lab { r }
}

impl Lab {
    fn log(&self, id: &str) -> String {
        std::fs::read_to_string(self.r.root.join(format!(".forgetrain/logs/{id}.log"))).unwrap_or_default()
    }

    /// Runs of the queue until nothing is left to run, while `meanwhile` acts.
    fn run(&self, id: &str, meanwhile: impl FnOnce()) -> Value {
        std::thread::scope(|scope| {
            let runs = scope.spawn(|| {
                for _ in 0..5 {
                    ft(&self.r.root, &["run"]);
                    if status_of(&self.r.root, id) != "ready" {
                        break;
                    }
                }
            });
            meanwhile();
            runs.join().unwrap();
        });
        task_of(&self.r.root, id)
    }

    fn wait_log(&self, name: &str, what: &str) {
        wait_for(what, Duration::from_secs(30), || self.log(name).contains(what));
    }

    fn send(&self, id: &str, text: &str) -> bool {
        ft(&self.r.root, &["task", "message", id, text]).status.success()
    }

    /// How often an agent doing the work was told `text`.
    fn told(&self, id: &str, text: &str) -> usize {
        self.log(id).lines().filter(|l| l.starts_with("GOT") && l.contains(text)).count()
    }

    fn events(&self, id: &str, kind: &str) -> usize {
        events_of(&self.r.root, id, kind).len()
    }

    fn work(&self, id: &str) -> String {
        git(&self.r.root, &["show", &format!("forgetrain/task-{id}:work.txt")])
    }
}

/// Stops the server of a repository when dropped.
struct Guard(PathBuf);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = ft(&self.0, &["stop"]);
    }
}

const SERVER: &str = "[server]\nbind = \"127.0.0.1:0\"\npoll_seconds = 1\n";
const WORKING: &str = "make fake work";

#[test]
fn a_message_reaches_the_agent_while_it_works() {
    for kind in [Kind::Live, Kind::Resumed, Kind::Deaf] {
        let l = lab(kind, "commands = []\njudge = \"report\"", "");
        let id = add(&l.r.root, "LONG work");
        let t = l.run(&id, || {
            l.wait_log(&id, WORKING);
            // Two in a row.
            assert!(l.send(&id, "FIRST-MSG use the helper"));
            assert!(l.send(&id, "SECOND-MSG \"quotes\"\nand lines; $(touch no) `no`"));
        });
        assert_eq!((&t["status"], &t["attempts"]), (&"completed".into(), &1.into()), "{}", l.log(&id));
        assert_eq!((l.told(&id, "FIRST-MSG"), l.told(&id, "SECOND-MSG")), (1, 1), "{}", l.log(&id));
        assert_eq!((l.events(&id, "message_sent"), l.events(&id, "message_read")), (2, 2));
        let log = l.log(&id);
        let runs = log.matches("--- agent: ").count();
        match kind {
            Kind::Live => {
                assert_eq!(runs, 1, "{log}");
                assert!(log.contains("--replay-user-messages"), "{log}");
            }
            Kind::Resumed => {
                assert!(log.contains("--- continuing session sess-1: you sent the agent a message"), "{log}");
                assert!(!log.contains("--input-format") && log.contains("resumed=sess-1"), "{log}");
                assert_eq!(l.events(&id, "warm_retry"), 0, "it is no fix");
            }
            // Its work was kept, and the next run went on from there.
            Kind::Deaf => assert_eq!((runs, l.work(&id).as_str()), (2, "run\nrun"), "{log}"),
        }
        let judged = prompt_of(&l.r.root, &format!("{id}.judge"));
        assert!(judged.contains("- FIRST-MSG use the helper\n- SECOND-MSG \"quotes\"\nand lines"), "{judged}");
        assert_eq!(l.events(&id, "judged"), 1, "only the finished work is judged");
        let shown = ft_ok(&l.r.root, &["task", "show", &id]);
        assert!(shown.contains("Message:   FIRST-MSG use the helper (read "), "{shown}");
        // Too late now, and the user is told so.
        assert!(!l.send(&id, "late"));
    }
}

#[test]
fn a_message_during_the_checks_or_the_judge_is_followed_first() {
    let slow = if cfg!(windows) { "ping -n 4 127.0.0.1 >NUL" } else { "sleep 3" };
    for kind in [Kind::Live, Kind::Deaf] {
        let l = lab(kind, &format!("commands = [{slow:?}]\njudge = \"report\""), "");
        let id = add(&l.r.root, "work");
        let t = l.run(&id, || {
            l.wait_log(&id, "--- task check:");
            assert!(l.send(&id, "DURING-CHECKS"));
            let judge = format!("judge-{id}");
            l.wait_log(&judge, WORKING);
            assert!(l.send(&id, "DURING-JUDGE"));
        });
        let log = l.log(&id);
        assert_eq!((&t["status"], &t["attempts"]), (&"completed".into(), &1.into()), "{log}");
        assert_eq!(
            (l.told(&id, "DURING-CHECKS"), l.events(&id, "message_read")),
            (if kind == Kind::Live { 1 } else { 2 }, 2),
            "{log}"
        );
        assert_eq!(l.told(&id, "DURING-JUDGE"), 1, "{log}");
        assert!(prompt_of(&l.r.root, &format!("{id}.judge")).contains("- DURING-CHECKS\n- DURING-JUDGE\n"));
        assert_eq!((l.events(&id, "judged"), l.events(&id, "judge_failed")), (1, 0), "{log}");
        if kind == Kind::Live {
            // In the same run after the checks, in the next one after the judge.
            assert_eq!(log.matches(" started 2").count(), 2, "{log}");
            assert_eq!(l.told(&id, "autonomous coding agent"), 1, "the session goes on: {log}");
        }
    }
}

#[test]
fn a_message_as_the_run_ends_is_delivered_once_or_refused() {
    // The work takes a good second: some come before it is under way, some as it ends, some after.
    for kind in [Kind::Live, Kind::Resumed] {
        let l = lab(kind, "commands = []\njudge = \"off\"", &format!("{SERVER}\n[integration]\nauto_train = false\n"));
        let root = &l.r.root;
        ft_ok(root, &["serve", "--detach"]);
        let _guard = Guard(root.clone());
        std::thread::scope(|scope| {
            for (i, wait) in [0, 900, 1200, 1300, 1400, 1500, 1600, 1800, 2500].into_iter().enumerate() {
                let l = &l;
                scope.spawn(move || {
                    let id = add(root, &format!("work {i}"));
                    wait_for("the run", Duration::from_secs(90), || l.log(&id).contains("resumed="));
                    std::thread::sleep(Duration::from_millis(wait));
                    let sent: Vec<String> =
                        (0..3).map(|n| format!("MSG-{i}-{n}.")).filter(|text| l.send(&id, text)).collect();
                    let end = Instant::now() + Duration::from_secs(60);
                    while status_of(root, &id) != "completed" {
                        assert!(Instant::now() < end, "{wait}: {}\n{}", task_of(root, &id), l.log(&id));
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    let log = l.log(&id);
                    assert_eq!(field(root, &id, "attempts"), 1, "{log}");
                    for text in &sent {
                        assert_eq!(l.told(&id, text), 1, "{text}: {log}");
                    }
                    let events = (l.events(&id, "message_sent"), l.events(&id, "message_read"));
                    assert_eq!(events, (sent.len(), sent.len()), "{log}");
                    println!("sent after {wait} ms: {} of 3 accepted", sent.len());
                });
            }
        });
    }
}

#[test]
fn messages_reach_planners_and_reviewers_of_a_process() {
    let steps = [
        ("plan", "plan", "", ""),
        ("work", "work", "\"plan\"", ""),
        ("look", "review", "\"work\"", "focus = \"quality\""),
    ];
    let steps: String = steps
        .iter()
        .map(|(id, kind, after, more)| {
            format!("[[agent.process.step]]\nid = {id:?}\nkind = {kind:?}\nafter = [{after}]\n{more}\n")
        })
        .collect();
    let l = lab(Kind::Live, "commands = []", &format!("[[agent.process]]\nname = \"p\"\ndefault = true\n{steps}"));
    let id = add(&l.r.root, "work");
    let t = l.run(&id, || {
        l.wait_log(&format!("plan-plan-{id}"), WORKING);
        assert!(l.send(&id, "FOR-THE-PLAN"));
        l.wait_log(&format!("step-look-{id}"), WORKING);
        assert!(l.send(&id, "FOR-THE-WORK"));
    });
    let log = l.log(&id);
    assert_eq!((&t["status"], &t["attempts"]), (&"completed".into(), &1.into()), "{log}");
    // Planned again with it; the second one is for the agent that did the work, and is reviewed.
    let plans = l.log(&format!("plan-plan-{id}"));
    assert_eq!((plans.matches(" started 2").count(), plans.contains("GOT - FOR-THE-PLAN")), (2, true), "{plans}");
    assert!(!plans.contains("FOR-THE-WORK"), "{plans}");
    assert_eq!((l.told(&id, "FOR-THE-PLAN"), l.told(&id, "FOR-THE-WORK")), (1, 1), "{log}");
    assert!(l.log(&format!("step-look-{id}")).contains("GOT - FOR-THE-WORK"));
    assert_eq!((l.events(&id, "step_failed"), l.events(&id, "message_read")), (0, 2), "{log}");
}

#[test]
fn a_message_reaches_the_repair_of_a_conflict() {
    for kind in [Kind::Live, Kind::Resumed] {
        let l = lab(kind, "commands = []\njudge = \"off\"", "");
        let (_, id) = conflict_with_the_candidate(&l.r.root, " LONG");
        let t = l.run(&id, || {
            wait_for("the repair", Duration::from_secs(30), || l.log(&id).matches(WORKING).count() == 2);
            assert!(l.send(&id, "REPAIR-MSG"));
        });
        let log = l.log(&id);
        assert_eq!((&t["status"], &t["attempts"]), (&"completed".into(), &2.into()), "only the repair counts: {log}");
        assert_eq!((l.told(&id, "REPAIR-MSG"), l.events(&id, "message_read")), (1, 1), "{log}");
        assert_eq!(l.work(&id), id, "the conflict is resolved: {log}");
        assert!(ft_ok(&l.r.root, &["train"]).contains("passed"));
    }
}

#[test]
fn a_message_that_cannot_be_delivered_is_refused_or_waits() {
    let l = lab(Kind::Deaf, "commands = []", "");
    let root = &l.r.root;
    let id = add(root, "LONG work");
    let refused = |id: &str, text: &str, why: &str| {
        let out = ft(root, &["task", "message", id, text]);
        assert!(!out.status.success() && self::text(&out).contains(why), "{why}: {}", self::text(&out));
    };
    refused(&id, "hello", "no agent works on it now");
    let t = l.run(&id, || {
        l.wait_log(&id, WORKING);
        refused(&id, "  ", "empty");
        refused(&id, &"x".repeat(10_001), "too long");
        let out = ft_ok(root, &["task", "message", &id, "KEPT-MSG"]);
        assert!(out.contains("cannot be interrupted"), "{out}");
        ft_ok(root, &["task", "cancel", &id]);
        refused(&id, "again", "being cancelled");
    });
    // It waits, visibly, for a retry; and nothing brings the work back without an agent.
    assert_eq!(t["status"], "cancelled");
    assert_eq!((l.told(&id, "KEPT-MSG"), l.events(&id, "message_read")), (0, 0));
    assert!(ft_ok(root, &["task", "show", &id]).contains("KEPT-MSG (not read: "));
    assert!(!ft(root, &["task", "reintegrate", &id]).status.success());
    ft_ok(root, &["task", "retry", &id]);
    let t = l.run(&id, || ());
    assert_eq!((&t["status"], l.told(&id, "KEPT-MSG")), (&"completed".into(), 1), "{}", l.log(&id));
}

#[test]
fn a_message_survives_a_server_that_stops() {
    let l = lab(Kind::Deaf, "commands = []", SERVER);
    let root = &l.r.root;
    let id = add(root, "LONG work");
    ft_ok(root, &["serve", "--detach"]);
    let _guard = Guard(root.clone());
    l.wait_log(&id, WORKING);
    let url = server_url(root);
    let post = |body: Value| http(&url, "POST", &format!("/api/tasks/{id}/message"), None, Some(&body.to_string()));
    assert_eq!(post(json!({})).0, 400);
    let (code, body) = post(json!({ "message": "STOP-MSG" }));
    assert_eq!(code, 200, "{body}");
    let (_, body) = http(&url, "GET", &format!("/api/tasks/{id}/messages"), None, None);
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        (&v["messages"][0]["text"], &v["doing"]),
        (&"STOP-MSG".into(), &format!("Bash {WORKING}").into()),
        "{v}"
    );
    assert!(v["note"].as_str().unwrap().contains("cannot be interrupted"), "{v}");
    ft_ok(root, &["stop"]);
    assert_eq!((status_of(root, &id).as_str(), l.told(&id, "STOP-MSG")), ("ready", 0));
    ft_ok(root, &["serve", "--detach"]);
    wait_for("the task", Duration::from_secs(60), || status_of(root, &id) == "completed");
    assert_eq!(l.told(&id, "STOP-MSG"), 1, "{}", l.log(&id));
    assert_eq!(field(root, &id, "attempts"), 1);
}

#[test]
fn a_message_does_not_wait_for_work_on_the_same_files() {
    let l = lab(Kind::Deaf, "commands = []\njudge = \"off\"", "");
    // Finished, but not landed: a new task on work.txt would be held.
    let other = add(&l.r.root, "work");
    assert_eq!(l.run(&other, || ())["status"], "completed");
    let id = add(&l.r.root, "LONG work");
    let t = l.run(&id, || {
        l.wait_log(&id, WORKING);
        assert!(l.send(&id, "NOW-MSG"));
    });
    assert_eq!((&t["status"], l.told(&id, "NOW-MSG")), (&"completed".into(), 1), "{}", l.log(&id));
}

#[test]
fn messages_do_not_get_past_the_budget() {
    // One run costs 0.25.
    let l = lab(Kind::Deaf, "commands = []", "");
    let out = ft_ok(&l.r.root, &["task", "add", "LONG work", "--ready", "--budget", "0.2"]);
    let id = out.split_whitespace().nth(2).unwrap().to_string();
    let t = l.run(&id, || {
        l.wait_log(&id, WORKING);
        assert!(l.send(&id, "COSTLY-MSG"));
    });
    assert_eq!(t["status"], "failed", "{}", l.log(&id));
    assert!(t["last_error"].as_str().unwrap().contains("budget exhausted"), "{t}");
    assert_eq!((&t["cost_usd"], l.told(&id, "COSTLY-MSG")), (&0.25.into(), 0));
}
