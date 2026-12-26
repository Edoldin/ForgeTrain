//! What a project runs at this moment and on which computer: agents and checks, each noted for as
//! long as it takes. Nothing is stored: it is for the people who look.

use serde::Serialize;
use std::sync::{Mutex, MutexGuard};

/// Where something runs, besides the name of a helper.
pub const HERE: &str = "here";
pub const CLOUD: &str = "cloud";
pub const HELPER: &str = "helper";

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Doing {
    /// The task or the train it is for.
    pub task: Option<String>,
    pub train: Option<String>,
    /// "check" for a check; otherwise what an agent is for: "work", "review", "judge", "step-<id>"...
    pub what: String,
    /// The command of a check.
    pub command: Option<String>,
    /// [`HERE`], [`CLOUD`] or [`HELPER`].
    pub place: &'static str,
    /// The name of the helper.
    pub helper: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub account: Option<String>,
    pub since: String,
}

#[derive(Default)]
pub struct Board(Mutex<(u64, Vec<(u64, Doing)>)>);

/// Takes its entry off the board when dropped, however the work ended.
pub struct Entry<'a>(&'a Board, u64);

impl Board {
    fn lock(&self) -> MutexGuard<'_, (u64, Vec<(u64, Doing)>)> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Note `doing` from now until the entry is dropped.
    #[must_use]
    pub fn start(&self, doing: Doing) -> Entry<'_> {
        let since = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut board = self.lock();
        board.0 += 1;
        let id = board.0;
        board.1.push((id, Doing { since, ..doing }));
        Entry(self, id)
    }

    /// The oldest first.
    pub fn now(&self) -> Vec<Doing> {
        self.lock().1.iter().map(|(_, d)| d.clone()).collect()
    }
}

impl Drop for Entry<'_> {
    fn drop(&mut self) {
        self.0.lock().1.retain(|(id, _)| *id != self.1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_lasts_as_long_as_the_work() {
        let board = Board::default();
        let doing = |what: &str| Doing { what: what.into(), place: HERE, ..Default::default() };
        let first = board.start(doing("work"));
        let second = board.start(doing("check"));
        assert_eq!(board.now().iter().map(|d| d.what.as_str()).collect::<Vec<_>>(), ["work", "check"]);
        assert!(!board.now()[0].since.is_empty());
        drop(first);
        assert_eq!(board.now()[0].what, "check");
        // Also when the work panics.
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _third = board.start(doing("judge"));
            panic!("on purpose");
        }));
        assert!(panicked.is_err() && board.now().len() == 1);
        drop(second);
        assert!(board.now().is_empty());
    }
}
