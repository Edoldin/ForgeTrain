//! What the user tells an agent while it works on a task (see [`crate::store::Store::tell_agent`]).
//!
//! Claude reads it in the middle of its run, from its stdin. Other runs whose session can be resumed are
//! stopped, and the session goes on with the message. For the rest, and whenever nothing of that is
//! possible, the run ends as usual and the task goes back to the queue instead of being done: its next run
//! gets the message. A run never completes a task while a message waits (see [`Store::hang_up`]).

use super::*;
use crate::agent::Heard;
use crate::procs::Say;
use serde_json::json;

/// Why a session goes on, or a task runs again, for a message.
pub(super) const MESSAGED: &str = "you sent the agent a message";
/// How long Claude may take to pick up a message once it is done with everything before.
const PICKUP: Duration = Duration::from_secs(20);

/// The messages of a run that takes them on its stdin.
struct Live<'a> {
    store: &'a Store,
    id: &'a str,
    log: &'a Path,
    /// How far its output was looked at, and a line not complete yet.
    offset: u64,
    rest: String,
    /// Written to its stdin, but not read yet as far as known.
    sent: Vec<String>,
    /// Since when it is done with what it read.
    idle: Option<Instant>,
    failed: bool,
}

impl Live<'_> {
    /// Note what the agent said it read or finished.
    fn listen(&mut self) {
        let chunk = procs::read_from(self.log, self.offset, u64::MAX);
        self.offset = chunk.next;
        self.rest.push_str(&chunk.text);
        let Some(end) = self.rest.rfind('\n') else { return };
        let lines: String = self.rest.drain(..=end).collect();
        for heard in lines.lines().filter_map(agent::heard) {
            match heard {
                Heard::Read(id) => {
                    self.idle = None;
                    if self.sent.contains(&id) {
                        self.sent.retain(|s| *s != id);
                        if let Err(e) = self.store.read_messages(self.id, &[id], true) {
                            eprintln!("[forgetrain] task {}: {e:#}", self.id);
                        }
                    }
                }
                Heard::Done { failed } => (self.idle, self.failed) = (Some(Instant::now()), failed),
            }
        }
    }

    fn say(&mut self) -> Say {
        self.listen();
        if self.failed {
            return Say::End;
        }
        // Asked again if it fails: what is not sent waits.
        if self.store.has_messages(self.id)
            && let Ok(task) = self.store.task(self.id)
            && let Some(m) = task.recovery.unread().find(|m| !self.sent.contains(&m.id))
        {
            self.sent.push(m.id.clone());
            return Say::Text(agent::live_message(Some(&m.id), &agent::message_prompt(&[&m.text])));
        }
        match self.idle {
            Some(since) if self.sent.is_empty() || since.elapsed() > PICKUP => Say::End,
            _ => Say::Nothing,
        }
    }
}

impl Engine {
    /// The current step of task `id` must end: it is cancelled, the server stops, or a message waits.
    pub(super) fn interrupted(&self, id: &str) -> bool {
        self.stopping() || self.store.cancel_requested(id) || self.store.has_messages(id)
    }

    /// Run the process of an agent working on task `id`, which `prompt` told the messages `told`. What
    /// the user writes meanwhile reaches it, or stops it if its session can go on with that.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_open(
        &self,
        spec: procs::Spec,
        cfg: &AgentConfig,
        account: Option<&str>,
        id: &str,
        told: &[String],
        needs: &sandbox::Needs,
        stop: &dyn Fn() -> bool,
    ) -> Result<procs::Outcome> {
        let (log, live, start) = (spec.log.clone(), spec.live, Instant::now());
        let offset = log_len(&log);
        self.store.read_messages(id, told, true)?;
        let mut talk = Live {
            store: &self.store,
            id,
            log: &log,
            offset,
            rest: String::new(),
            sent: vec![],
            idle: None,
            failed: false,
        };
        let resumable = || {
            let output = read_from(&log, offset);
            let session =
                Session { provider: cfg.provider.clone(), account: account.map(str::to_string), ..Default::default() };
            agent::under_way(&cfg.provider, &output, start.elapsed())
                && self.can_resume(cfg, &session).unwrap_or(false)
                && self.daily_budget_reached().is_ok_and(|why| why.is_none())
        };
        let stop = || stop() || (!live && self.store.has_messages(id) && resumable());
        let outcome = self.run_spec(spec, Some(id), needs, &stop, &mut || talk.say());
        if live {
            talk.listen();
        }
        if outcome.is_err() {
            self.store.read_messages(id, told, false)?;
        }
        outcome
    }

    /// Go on with the session of `w` for the messages that wait. None if there are none, or that is not
    /// possible: they wait for the next run.
    pub(super) fn message_round(&self, w: &mut Warm) -> Result<Option<Box<AgentOutput>>> {
        let waiting = self.store.task(&w.task.id)?.recovery.unread_ids();
        if waiting.is_empty() {
            return Ok(None);
        }
        let Some(run) = self.resume_round(w, "", MESSAGED, false)? else { return Ok(None) };
        if run.never_started(w.cfg.timeout_minutes) {
            procs::log_line(w.log, "--- could not resume the session: the message waits for the next run");
            self.store.read_messages(&w.task.id, &waiting, false)?;
            w.session = None;
            return Ok(None);
        }
        Ok(Some(run))
    }

    /// What the user can see and do about the agent of task `id`: what it is doing, the messages sent to
    /// it, and how one gets to it.
    pub fn conversation(&self, id: &str) -> Result<Value> {
        let t = self.store.task(id)?;
        let running = t.status == "running";
        let steps = t.recovery.flow.iter().flat_map(|f| &f.steps);
        let step = steps.filter(|(_, s)| s.state == crate::flow::State::Running).map(|(id, _)| id).next();
        let doing = match step {
            _ if !running => None,
            Some(step) => Some(format!("step {step} of its process")),
            // Whole lines, some of them long.
            None => agent::doing(&procs::tail(&self.log_path(&t.id), 256 * 1024)),
        };
        let note = if running { agent::message_note(&self.agent_for(&t)) } else { "" };
        Ok(json!({ "status": t.status, "doing": doing, "messages": t.recovery.messages, "note": note }))
    }

    /// Before task `id` is done, or waits for the user: whether it has to go on for a message instead.
    pub(super) fn settle_messages(&self, id: &str, end: End) -> Result<End> {
        let over = matches!(end, End::Completed(_) | End::NoChange(_) | End::Asked(_) | End::Approval(..));
        if !over || self.store.hang_up(id)? {
            return Ok(end);
        }
        // Reviews of the work without the message say nothing about what comes next.
        self.store.update_recovery(id, |r| {
            if let Some(f) = &mut r.flow {
                f.steps.retain(|_, s| s.head.is_empty());
            }
        })?;
        Ok(End::Messaged)
    }
}
