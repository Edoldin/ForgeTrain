//! Having hidden scenarios written (by a read-only agent, for the user to accept) and trying them on
//! finished work (see [`crate::scenarios`]).

use super::flow::{Job, PutOff};
use super::*;
use crate::flow::{self, StepConfig, StepState};
use crate::scenarios::{self, IMAGE_DIR, Report};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};

/// How long the program of a step may take to answer before the agent is told that it does not.
const START_WAIT: Duration = Duration::from_secs(180);
/// Last lines of the program's output the agent and the step's log get.
const APP_LINES: usize = 60;

/// Ports given to steps that run now, so that two of them never get the same one.
static PORTS: Mutex<Vec<u16>> = Mutex::new(Vec::new());

/// A free port of this machine, kept from other steps until dropped.
struct Port(u16);

impl Port {
    fn pick() -> Result<Self> {
        let mut taken = PORTS.lock().unwrap();
        for _ in 0..50 {
            let port =
                TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).context("looking for a port")?.port();
            if !taken.contains(&port) {
                taken.push(port);
                return Ok(Self(port));
            }
        }
        bail!("no free port found")
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        PORTS.lock().unwrap().retain(|p| *p != self.0);
    }
}

/// Ends what waits for it, also when the thread that holds it panics.
struct Over<'a>(&'a AtomicBool);

impl Drop for Over<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn answers(url: &str) -> bool {
    let Ok(uri) = url.parse::<axum::http::Uri>() else { return false };
    let port = uri.port_u16().unwrap_or(if uri.scheme_str() == Some("https") { 443 } else { 80 });
    let Some(host) = uri.host() else { return false };
    let Ok(all) = (host.trim_matches(['[', ']']), port).to_socket_addrs() else { return false };
    all.into_iter().any(|a| TcpStream::connect_timeout(&a, Duration::from_secs(2)).is_ok())
}

/// End every process that works in the throwaway worktree `ws`: what an agent leaves in the
/// background is often in no process group of ours any more.
fn end_leftovers(ws: &Path) -> usize {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let ws = std::fs::canonicalize(ws).unwrap_or_else(|_| ws.to_path_buf());
    let mut system = System::new();
    let mut ended = 0;
    // Again until none is left: one may just have started another.
    for _ in 0..5 {
        let what = ProcessRefreshKind::nothing().with_cwd(UpdateKind::Always).without_tasks();
        system.refresh_processes_specifics(ProcessesToUpdate::All, true, what);
        let found: Vec<_> = system
            .processes()
            .values()
            .filter(|p| p.pid().as_u32() != std::process::id() && p.cwd().is_some_and(|d| d.starts_with(&ws)))
            .filter(|p| p.kill())
            .collect();
        if found.is_empty() {
            break;
        }
        ended += found.len();
        std::thread::sleep(Duration::from_millis(100));
    }
    ended
}

impl Engine {
    /// Where the pictures of a task's latest try are.
    pub fn scenario_images(&self, id: &str) -> PathBuf {
        state_dir(&self.root).join("scenarios").join(id)
    }

    /// Have a read-only agent propose scenarios for a task; the user decides on them.
    pub fn propose_scenarios(&self, id: &str) -> Result<Task> {
        self.scenarios_run(self.scenarios_begin(id)?)
    }

    /// Check that scenarios can be written for a task now and lock it.
    pub fn scenarios_begin(&self, id: &str) -> Result<RefineJob> {
        let id = self.store.task(id)?.id;
        let locks = self.store.scenarios_lock(&id)?;
        let task = self.store.task(&id)?;
        self.check_triage(&task, "given scenarios by an agent")?;
        Ok(RefineJob { task, _locks: locks })
    }

    pub fn scenarios_run(&self, job: RefineJob) -> Result<Task> {
        let task = &job.task;
        let id = &task.id;
        let known = self.store.update_scenarios(id, |s| s.error = None)?;
        let propose = || -> Result<()> {
            let limits = self.mid_limits(task, self.cfg.integration.review_budget_usd)?;
            let tip = {
                let _g = self.git_lock.lock().unwrap();
                self.integration_tip()?.0
            };
            let prompt = scenarios::proposal_prompt(task, &known.list, &self.prompt_extra());
            let said = self.ask(&self.agent_for(task), task, "scenarios", &tip, &prompt, limits, &mut 0.0);
            // It has those the user wrote.
            let _ = std::fs::remove_file(self.log_path(id).with_file_name(format!("{id}.scenarios.prompt.md")));
            let said = said?;
            let mut proposed = scenarios::parse_proposal(&said)?;
            proposed.retain(|s| !known.list.contains(s));
            if proposed.is_empty() {
                bail!("the agent found nothing to add to yours");
            }
            if !crate::refine::STATUSES.contains(&self.store.task(id)?.status.as_str()) {
                bail!("the task was closed meanwhile");
            }
            let count = proposed.len();
            self.store.update_scenarios(id, |s| s.proposed = proposed)?;
            self.store.event(Some(id), None, "scenarios_proposed", &format!("{count} to review"))
        };
        if let Err(e) = propose() {
            let why = format!("{e:#}");
            self.store.event(Some(id), None, "scenarios_failed", &why)?;
            self.store.update_scenarios(id, |s| s.error = Some(why))?;
            return Err(e);
        }
        self.store.task(id)
    }

    /// Server: have scenarios written in the background, using one of the parallel slots.
    pub fn spawn_scenarios(self: &Arc<Self>, job: RefineJob, finished: impl FnOnce() + Send + 'static) {
        let me = Arc::clone(self);
        let id = job.task.id.clone();
        self.active.lock().unwrap().insert(id.clone());
        std::thread::spawn(move || {
            if let Err(e) = me.scenarios_run(job) {
                eprintln!("[forgetrain] scenarios of task {id}: {e:#}");
            }
            me.active.lock().unwrap().remove(&id);
            finished();
        });
    }

    /// The step that tries the scenarios of `task` on the finished work. What it records on the task
    /// quotes none of them.
    pub(super) fn scenarios_step(
        &self,
        task: &Task,
        step: &StepConfig,
        job: &Job,
        among: usize,
        spent: &mut f64,
    ) -> Result<Option<StepState>> {
        let id = &task.id;
        let known = self.store.scenarios(id)?;
        let new = |state| StepState { scenarios: known.version, ..StepState::new(step, job.head, state) };
        if known.list.is_empty() {
            return Ok(Some(StepState {
                note: "nothing to try: the task has no scenarios".into(),
                ..new(flow::State::Passed)
            }));
        }
        let (cfg, limits) = self.step_agent(task, step, among)?;
        let cfg = agent::may_run(cfg);
        let name = format!("step-{}", step.id);
        let log = self.log_path(&format!("{name}-{id}"));
        procs::log_line(&log, &format!("\n=== forgetrain: {name} started {} ===", crate::store::now()));
        let ws = self.cfg.work_root(&self.root).join(format!("{name}-{id}"));
        {
            let _g = self.git_lock.lock().unwrap();
            gitops::remove_worktree(&self.root, &ws)?;
            gitops::add_detached_worktree(&self.root, &ws, job.at).context("creating a worktree for the scenarios")?;
        }
        let mut report = Report { head: job.head.into(), at: crate::store::now(), ..Default::default() };
        let tried = self.try_scenarios(task, step, &cfg, limits, &known.list, &ws, &log, spent).and_then(|results| {
            report.results = results;
            let kept = scenarios::keep_images(&mut report, &ws.join(IMAGE_DIR), &self.scenario_images(id));
            if let Err(e) = kept {
                procs::log_line(&log, &format!("--- forgetrain: could not keep the pictures: {e:#}"));
            }
            self.store.update_scenarios(id, |s| s.report = Some(report.clone()))
        });
        {
            let _g = self.git_lock.lock().unwrap();
            if let Err(e) = gitops::remove_worktree(&self.root, &ws) {
                procs::log_line(&log, &format!("--- forgetrain: could not remove its worktree: {e:#}"));
            }
        }
        tried?;
        if report.count(scenarios::Outcome::Untried) == report.results.len() {
            bail!("none of the scenarios could be tried: see why in the task's scenarios");
        }
        let j = report.judgement();
        Ok(Some(StepState { note: j.reason.clone(), judgement: Some(j.clone()), ..new(flow::outcome(step, &j)) }))
    }

    /// Start the program if the step says how, and have an agent try `list` in the worktree `ws`.
    /// Nothing that was started is left when it returns.
    #[allow(clippy::too_many_arguments)]
    fn try_scenarios(
        &self,
        task: &Task,
        step: &StepConfig,
        cfg: &AgentConfig,
        limits: agent::RunLimits,
        list: &[String],
        ws: &Path,
        log: &Path,
        spent: &mut f64,
    ) -> Result<Vec<scenarios::Tried>> {
        let id = &task.id;
        let images = ws.join(IMAGE_DIR);
        if images.symlink_metadata().is_err() {
            std::fs::create_dir(&images)?;
        }
        let port = Port::pick()?;
        let own = port.0;
        // As the agent's other ports, one for what it starts itself while the program has the first.
        let spare = if step.start.trim().is_empty() { None } else { Some(Port::pick()?) };
        let url = match step.url.trim() {
            "" => format!("http://127.0.0.1:{own}"),
            url => url.replace("${PORT}", &own.to_string()).replace("$PORT", &own.to_string()),
        };
        // Two sandboxes cannot share a worktree there.
        let by_agent = cfg!(target_os = "macos") && self.must_sandbox(Some(id), ws)?;
        // What the user just told the agent also makes trying the old work pointless.
        let stopped = || self.interrupted(id);
        let over = AtomicBool::new(false);
        let app_log = self.log_path(&format!("app-{}-{id}", step.id));
        let run = std::thread::scope(|scope| -> Result<AgentRun> {
            let end = Over(&over);
            let app = match step.start.trim() {
                "" if step.url.trim().is_empty() => String::new(),
                "" => format!("The program is running at {url}.\n\n"),
                start if by_agent => {
                    format!("Start the program with `PORT={own} {start}` (in the background): it answers at {url}.\n\n")
                }
                start => {
                    procs::log_line(log, &format!("--- starting the program on port {own}: {start}"));
                    let _ = std::fs::remove_file(&app_log);
                    let mut spec = procs::shell_spec(&self.cfg.validation.shell, start, ws, &app_log);
                    spec.env.extend(self.cfg.project.env.iter().map(|(k, v)| (k.clone(), v.clone())));
                    spec.env.push(("PORT".into(), own.to_string()));
                    let over = &over;
                    let stop = move || over.load(Ordering::SeqCst) || stopped();
                    let running = scope.spawn(move || {
                        self.run_spec(spec, Some(id), &sandbox::Needs::default(), &stop, &mut || procs::Say::End)
                    });
                    let since = Instant::now();
                    let up = loop {
                        // Its own end decides first: something else may answer at a fixed port.
                        if running.is_finished() || stopped() || since.elapsed() > START_WAIT {
                            break false;
                        }
                        if answers(&url) {
                            break true;
                        }
                        std::thread::sleep(Duration::from_millis(250));
                    };
                    let how = match running.is_finished().then(|| running.join()) {
                        None => String::new(),
                        Some(Ok(Err(e))) => bail!("starting the program: {e:#}"),
                        Some(_) => " It has ended.".to_string(),
                    };
                    if up {
                        format!("The program was started with `{start}` and answers at {url}.\n\n")
                    } else {
                        let said = review::tail(&last_lines(&app_log));
                        procs::log_line(log, &format!("--- the program does not answer at {url}.{how}"));
                        format!(
                            "The program was started with `{start}` but does not answer at {url}.{how} The end of its \
                             output:\n{said}\nFind out why. If the work itself is at fault, the scenarios that need it \
                             failed; if something is missing on this machine, they are untried unless you can start it \
                             another way.\n\n"
                        )
                    }
                }
            };
            if stopped() {
                bail!("stopped");
            }
            let port = spare.as_ref().map_or(own, |p| p.0);
            let prompt = scenarios::trying_prompt(task, list, &app, port, &step.prompt, &self.prompt_extra_for(task));
            let prompt_file = state_dir(&self.root).join("logs").join(format!("{id}.step-{}.prompt.md", step.id));
            std::fs::write(&prompt_file, &prompt)?;
            let run = self.run_agent(cfg, task, ws, &prompt, &prompt_file, log, limits, None, &stopped);
            // The agents that correct the work are not to come across it.
            let _ = std::fs::remove_file(&prompt_file);
            drop(end);
            run
        });
        let left = end_leftovers(ws);
        if left > 0 {
            procs::log_line(log, &format!("--- ended {left} process(es) left running"));
        }
        if app_log.is_file() {
            procs::log_line(log, &format!("--- the end of the program's output:\n{}", last_lines(&app_log)));
            let _ = std::fs::remove_file(&app_log);
        }
        let run = match run? {
            AgentRun::Deferred(why) | AgentRun::LimitHit(why) => return Err(PutOff(why).into()),
            AgentRun::Ran(run) => run,
        };
        *spent += run.result.as_ref().and_then(|r| r.cost_usd).unwrap_or(0.0).max(0.0);
        if !run.check(log, cfg.timeout_minutes)? {
            bail!("it was stopped");
        }
        let said = run.result.and_then(|r| r.text).unwrap_or_else(|| {
            let output = read_from(log, run.offset);
            split::unwrap_message(&output).unwrap_or(output)
        });
        scenarios::parse_results(&said, list)
    }
}

fn last_lines(log: &Path) -> String {
    let text = procs::tail(log, 16 * 1024);
    let lines: Vec<&str> = text.trim_end().lines().collect();
    lines[lines.len().saturating_sub(APP_LINES)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_running_together_get_different_free_ports() {
        let ports: Vec<Port> = (0..20).map(|_| Port::pick().unwrap()).collect();
        let distinct: HashSet<u16> = ports.iter().map(|p| p.0).collect();
        assert_eq!(distinct.len(), 20);
        let port = ports[0].0;
        assert!(!answers(&format!("http://127.0.0.1:{port}")));
        let _l = TcpListener::bind(("127.0.0.1", port)).unwrap();
        assert!(answers(&format!("http://127.0.0.1:{port}/path")) && !answers("nonsense"));
        drop(ports);
        assert!(!PORTS.lock().unwrap().contains(&port));
    }

    #[cfg(unix)]
    #[test]
    fn what_left_its_process_group_is_ended_too() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        let spawn = |at: &Path| {
            use std::os::unix::process::CommandExt;
            std::process::Command::new("sleep").arg("60").current_dir(at).process_group(0).spawn().unwrap()
        };
        let (mut inside, mut outside) = (spawn(&ws), spawn(dir.path()));
        assert!(end_leftovers(&ws) >= 1);
        inside.wait().unwrap();
        assert!(outside.try_wait().unwrap().is_none());
        outside.kill().unwrap();
        outside.wait().unwrap();
    }
}
