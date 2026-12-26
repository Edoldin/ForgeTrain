//! The computers that work for a server, itself and its helpers: how each is doing, as helpers report
//! it, and how much each was used, day by day. The use is kept in the per-user ForgeTrain directory.

use crate::remote::write_private;
use crate::server::hub_dir;
use anyhow::{Context, Result};
use chrono::{Days, Local, NaiveDate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;

/// The computer of the server, among the ids of its helpers.
pub const SERVER: &str = "server";
/// Days kept, today included.
const DAYS: u64 = 30;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Cpu {
    count: u32,
    usage_percent: f32,
    load_average: Option<[f64; 3]>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Memory {
    total: u64,
    used: u64,
    available: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Swap {
    total: u64,
    used: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Disk {
    mount: String,
    total: u64,
    free: u64,
}

/// What a helper says of its computer, in the shape of `Monitor::machine_json`. Only this much of it
/// is taken, as it goes on to the dashboard.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Machine {
    hostname: Option<String>,
    os: Option<String>,
    cpu: Cpu,
    memory: Memory,
    swap: Swap,
    disk: Option<Disk>,
    /// Since the helper started.
    #[serde(default)]
    uptime_seconds: u64,
    #[serde(default)]
    build: String,
}

impl Machine {
    /// Texts of a sensible length.
    pub fn tidy(mut self) -> Self {
        let cut = |s: &mut String| *s = s.chars().filter(|c| !c.is_control()).take(120).collect();
        self.hostname.iter_mut().chain(self.os.iter_mut()).for_each(cut);
        self.disk.iter_mut().for_each(|d| cut(&mut d.mount));
        cut(&mut self.build);
        self
    }
}

/// Something a computer did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Did {
    Passed,
    Failed,
    /// The helper was lost, or could not run it.
    Lost,
    /// Stopped on request: only its time counts.
    Stopped,
    Agent,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct Use {
    passed: u64,
    failed: u64,
    lost: u64,
    check_seconds: f64,
    agents: u64,
    agent_seconds: f64,
}

impl Use {
    fn add(&mut self, did: Did, time: Duration) {
        match did {
            Did::Passed => self.passed += 1,
            Did::Failed => self.failed += 1,
            Did::Lost => self.lost += 1,
            Did::Agent => self.agents += 1,
            Did::Stopped => {}
        }
        *(if did == Did::Agent { &mut self.agent_seconds } else { &mut self.check_seconds }) += time.as_secs_f64();
    }

    fn sum(&mut self, o: &Use) {
        self.passed += o.passed;
        self.failed += o.failed;
        self.lost += o.lost;
        self.check_seconds += o.check_seconds;
        self.agents += o.agents;
        self.agent_seconds += o.agent_seconds;
    }
}

/// The use of each computer on each day.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Usage(BTreeMap<String, BTreeMap<NaiveDate, Use>>);

impl Usage {
    /// Nothing, when it cannot be read: it is no reason to fail anything.
    pub fn load() -> Self {
        read().unwrap_or_default()
    }

    fn add(&mut self, who: &str, today: NaiveDate, did: Did, time: Duration) {
        let days = self.0.entry(who.into()).or_default();
        days.entry(today).or_default().add(did, time);
        days.retain(|day, _| *day + Days::new(DAYS) > today);
    }

    /// The use of `who` today and in the last 7 and 30 days.
    pub fn of(&self, who: &str) -> Value {
        self.on(who, Local::now().date_naive())
    }

    fn on(&self, who: &str, today: NaiveDate) -> Value {
        let last = |days: u64| {
            let mut total = Use::default();
            let all = self.0.get(who).into_iter().flatten();
            all.filter(|(day, _)| **day + Days::new(days) > today).for_each(|(_, u)| total.sum(u));
            total
        };
        json!({ "today": last(1), "week": last(7), "month": last(DAYS) })
    }
}

fn read() -> Result<Usage> {
    match std::fs::read_to_string(hub_dir().join("machine-usage.json")) {
        Ok(text) => Ok(serde_json::from_str(&text)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Usage::default()),
        Err(e) => Err(e.into()),
    }
}

/// Change the stored use. A server and `forgetrain run` may do so at the same time.
fn change(f: impl FnOnce(&mut Usage)) {
    // The unit tests run in the directory of the user.
    if cfg!(test) {
        return;
    }
    let done = (|| -> Result<()> {
        std::fs::create_dir_all(hub_dir())?;
        let lock = hub_dir().join("machine-usage.lock");
        let lock = std::fs::File::options().create(true).truncate(false).write(true).open(lock)?;
        lock.lock()?;
        let mut usage = read().context("reading machine-usage.json")?;
        f(&mut usage);
        write_private(&hub_dir().join("machine-usage.json"), &serde_json::to_string(&usage)?)
    })();
    if let Err(e) = done {
        eprintln!("[forgetrain] could not record the use of a computer: {e:#}");
    }
}

pub fn record(who: &str, did: Did, time: Duration) {
    change(|u| u.add(who, Local::now().date_naive(), did, time));
}

/// Forget a computer that was removed.
pub fn forget(who: &str) {
    change(|u| {
        u.0.remove(who);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn use_is_added_up_by_computer_and_period() {
        let day = |d: u32| NaiveDate::from_ymd_opt(2026, 3, d).unwrap();
        let mut u = Usage::default();
        let secs = Duration::from_secs;
        u.add("a", day(1), Did::Passed, secs(10));
        u.add("a", day(20), Did::Failed, secs(5));
        u.add("a", day(26), Did::Lost, secs(2));
        u.add("a", day(26), Did::Stopped, secs(1));
        u.add(SERVER, day(26), Did::Agent, secs(60));
        let a = u.on("a", day(26));
        assert_eq!((a["today"]["lost"].as_u64(), a["today"]["failed"].as_u64()), (Some(1), Some(0)));
        assert_eq!(a["today"]["check_seconds"], 3.0);
        assert_eq!((a["week"]["failed"].as_u64(), a["week"]["passed"].as_u64()), (Some(1), Some(0)));
        assert_eq!((a["month"]["passed"].as_u64(), a["month"]["check_seconds"].as_f64()), (Some(1), Some(18.0)));
        assert_eq!(a["month"]["agents"], 0);
        assert_eq!(u.on(SERVER, day(26))["today"]["agent_seconds"], 60.0);
        assert_eq!(u.on("new", day(26))["month"]["passed"], 0);
        // Old days go.
        u.add("a", day(31), Did::Passed, secs(1));
        assert!(!u.0["a"].contains_key(&day(1)) && u.0["a"].contains_key(&day(20)));
        let text = serde_json::to_string(&u).unwrap();
        assert_eq!(serde_json::from_str::<Usage>(&text).unwrap().0, u.0);
    }

    #[test]
    fn a_report_of_a_helper_has_the_shape_of_the_servers_own() {
        let mut monitor = crate::sysmon::Monitor::default();
        monitor.refresh_machine();
        let m: Machine = serde_json::from_value(monitor.machine_json()).unwrap();
        assert!(m.cpu.count > 0 && m.memory.total > 0);
        let mut long = m.clone();
        long.hostname = Some(format!("a\u{1b}{}", "x".repeat(500)));
        assert_eq!(long.tidy().hostname.unwrap().len(), 120);
    }
}
