//! Epics: tasks with subtasks (`parent_id`) and dependencies between tasks (`depends_on`).
//!
//! A task with children is a *container*. No agent runs for it: its stored status stays where the
//! user put it (normally `backlog` or `ready`) and what it is really doing is *derived* from its
//! children (see [`derived_status`]). A dependency is satisfied once the task depended on is
//! `integrable`, `merged` or `no_change`; for a container that means its derived status.
//!
//! Both relations form one "waits for" graph (a task waits for its dependencies, a container for its
//! children) which must have no cycles. Everything here is pure; [`crate::store::Store`] loads it.

use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

/// Derived status of a container that cannot make progress. It is never stored in `tasks.status`.
pub const BLOCKED: &str = "blocked";

/// Counts over the direct children of a container.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Progress {
    pub total: usize,
    /// `integrable`, `merged` or `no_change`.
    pub done: usize,
    /// `failed`, `cancelled` or (child containers) `blocked`.
    pub failed: usize,
    pub running: usize,
    /// Children per status (derived status for child containers).
    pub by_status: BTreeMap<String, usize>,
}

/// The work is finished and validated: dependencies on such a task are satisfied.
pub fn is_done(status: &str) -> bool {
    matches!(status, "integrable" | "merged" | "no_change")
}

fn is_bad(status: &str) -> bool {
    matches!(status, "failed" | "cancelled" | BLOCKED)
}

/// A child of a container, as seen by [`derived_status`].
#[derive(Debug, Clone)]
pub struct Child {
    /// Stored status, or the derived status of a child container.
    pub status: String,
    /// Queued or in the backlog behind a failed or cancelled dependency: it cannot start.
    pub stuck: bool,
}

/// Status of a container with stored status `own`:
///
/// 1. `cancelled` if the user cancelled the container itself;
/// 2. `merged` if every child is `merged` or `no_change`;
/// 3. `integrable` if every child is `integrable`, `merged` or `no_change`;
/// 4. while any child is open (`backlog`, `ready`, `running`, `completed`, and able to progress):
///    `running` if one is running, otherwise `backlog` or `ready` like the container;
/// 5. otherwise `blocked`: what is left failed, was cancelled, or waits for something that did.
pub fn derived_status(own: &str, children: &[Child]) -> &'static str {
    if own == "cancelled" {
        return "cancelled";
    }
    if children.iter().all(|c| matches!(c.status.as_str(), "merged" | "no_change")) {
        return "merged";
    }
    if children.iter().all(|c| is_done(&c.status)) {
        return "integrable";
    }
    let open = |c: &Child| !c.stuck && !is_done(&c.status) && !is_bad(&c.status);
    if !children.iter().any(open) {
        return BLOCKED;
    }
    if children.iter().any(|c| c.status == "running") {
        "running"
    } else if own == "ready" {
        "ready"
    } else {
        "backlog"
    }
}

/// Ticket report sent for a container that reaches this derived status.
pub fn report_event(derived: &str) -> Option<&'static str> {
    match derived {
        "running" => Some("started"),
        "integrable" => Some("integrable"),
        "merged" => Some("merged"),
        BLOCKED => Some("failed"),
        "cancelled" => Some("cancelled"),
        _ => None,
    }
}

/// One task of the graph.
#[derive(Debug, Clone, Default)]
pub struct Node {
    pub id: String,
    pub status: String,
    pub parent_id: Option<String>,
    pub depends_on: Vec<String>,
    /// Part of a train that has not finished yet: its candidate cannot be built on.
    pub integrating: bool,
}

/// Snapshot of all tasks and their relations.
pub struct Graph {
    nodes: HashMap<String, Node>,
    children: HashMap<String, Vec<String>>,
    /// Container ids, in the order their first child appears.
    containers: Vec<String>,
    /// Memo: id -> (effective status, stuck).
    memo: HashMap<String, (String, bool)>,
}

impl Graph {
    /// `nodes` in creation order (children keep that order).
    pub fn new(nodes: Vec<Node>) -> Self {
        let mut children: HashMap<String, Vec<String>> = HashMap::new();
        let mut containers = vec![];
        for n in &nodes {
            if let Some(p) = &n.parent_id {
                let list = children.entry(p.clone()).or_default();
                if list.is_empty() {
                    containers.push(p.clone());
                }
                list.push(n.id.clone());
            }
        }
        let nodes = nodes.into_iter().map(|n| (n.id.clone(), n)).collect();
        Self { nodes, children, containers, memo: HashMap::new() }
    }

    pub fn containers(&self) -> Vec<String> {
        self.containers.clone()
    }

    pub fn is_container(&self, id: &str) -> bool {
        self.children.contains_key(id)
    }

    /// Effective status: derived for containers, stored for other tasks.
    pub fn status(&mut self, id: &str) -> String {
        self.eval(id).0
    }

    fn eval(&mut self, id: &str) -> (String, bool) {
        if let Some(known) = self.memo.get(id) {
            return known.clone();
        }
        let Some(node) = self.nodes.get(id).cloned() else { return (String::new(), false) };
        // Placeholder so that a (rejected, hence unexpected) cycle cannot recurse forever.
        self.memo.insert(id.to_string(), (node.status.clone(), false));
        let result = match self.children.get(id).cloned() {
            Some(ids) => {
                let children: Vec<Child> = ids
                    .iter()
                    .map(|c| {
                        let (status, stuck) = self.eval(c);
                        Child { status, stuck }
                    })
                    .collect();
                (derived_status(&node.status, &children).to_string(), false)
            }
            None => {
                let stuck = matches!(node.status.as_str(), "backlog" | "ready")
                    && node.depends_on.iter().any(|d| {
                        let (status, stuck) = self.eval(d);
                        stuck || is_bad(&status)
                    });
                (node.status, stuck)
            }
        };
        self.memo.insert(id.to_string(), result.clone());
        result
    }

    fn integrating(&self, id: &str) -> bool {
        self.nodes.get(id).is_some_and(|n| n.integrating)
            || self.children.get(id).is_some_and(|c| c.iter().any(|c| self.integrating(c)))
    }

    /// Every dependency of `id` is done, and no train is still assembling it.
    pub fn dependencies_satisfied(&mut self, id: &str) -> bool {
        let deps = self.nodes.get(id).map(|n| n.depends_on.clone()).unwrap_or_default();
        deps.iter().all(|d| is_done(&self.status(d)) && !self.integrating(d))
    }

    /// The dependencies of `id` that cannot get done as things are: failed, cancelled, blocked, or
    /// waiting for something that is.
    pub fn blocking_dependencies(&mut self, id: &str) -> Vec<String> {
        let deps = self.nodes.get(id).map(|n| n.depends_on.clone()).unwrap_or_default();
        deps.into_iter()
            .filter(|d| {
                let (status, stuck) = self.eval(d);
                stuck || is_bad(&status)
            })
            .collect()
    }

    /// Progress of a container; None for other tasks.
    pub fn progress(&mut self, id: &str) -> Option<Progress> {
        let ids = self.children.get(id)?.clone();
        let mut p = Progress { total: ids.len(), ..Default::default() };
        for c in ids {
            let status = self.status(&c);
            p.done += usize::from(is_done(&status));
            p.failed += usize::from(is_bad(&status));
            p.running += usize::from(status == "running");
            *p.by_status.entry(status).or_default() += 1;
        }
        Some(p)
    }

    /// A cycle in the "waits for" graph going through `id`, as the ids along it (`id` first and last).
    pub fn cycle_through(&self, id: &str) -> Option<Vec<String>> {
        let mut from: HashMap<&str, &str> = HashMap::new();
        let mut seen = HashSet::new();
        let mut queue = VecDeque::from([id]);
        while let Some(at) = queue.pop_front() {
            let deps = self.nodes.get(at).map(|n| n.depends_on.as_slice()).unwrap_or_default();
            let children = self.children.get(at).map(Vec::as_slice).unwrap_or_default();
            for next in deps.iter().chain(children).map(String::as_str) {
                if next == id {
                    let mut path = vec![id.to_string()];
                    let mut back = at;
                    while back != id {
                        path.push(back.to_string());
                        back = from[back];
                    }
                    path.push(id.to_string());
                    path.reverse();
                    return Some(path);
                }
                if seen.insert(next) {
                    from.insert(next, at);
                    queue.push_back(next);
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn derived(own: &str, children: &[&str]) -> &'static str {
        let children: Vec<Child> = children.iter().map(|s| Child { status: s.to_string(), stuck: false }).collect();
        derived_status(own, &children)
    }

    #[test]
    fn container_status_follows_its_children() {
        assert_eq!(derived("backlog", &["merged", "no_change"]), "merged");
        assert_eq!(derived("ready", &["integrable", "merged", "no_change"]), "integrable");
        assert_eq!(derived("ready", &["merged", "completed"]), "ready");
        assert_eq!(derived("backlog", &["merged", "backlog"]), "backlog");
        assert_eq!(derived("backlog", &["failed", "running"]), "running");
        assert_eq!(derived("ready", &["failed", "ready"]), "ready", "open work left");
        assert_eq!(derived("ready", &["failed", "merged"]), BLOCKED);
        assert_eq!(derived("ready", &["cancelled", "integrable"]), BLOCKED);
        assert_eq!(derived("ready", &[BLOCKED, "no_change"]), BLOCKED);
        assert_eq!(derived("cancelled", &["merged"]), "cancelled");
    }

    fn node(id: &str, status: &str, parent: Option<&str>, deps: &[&str]) -> Node {
        Node {
            id: id.into(),
            status: status.into(),
            parent_id: parent.map(Into::into),
            depends_on: deps.iter().map(|d| d.to_string()).collect(),
            integrating: false,
        }
    }

    #[test]
    fn work_waiting_for_a_failure_is_not_open() {
        let mut g = Graph::new(vec![
            node("epic", "backlog", None, &[]),
            node("a", "failed", Some("epic"), &[]),
            node("b", "ready", Some("epic"), &["a"]),
            node("c", "backlog", Some("epic"), &["b"]),
        ]);
        assert_eq!(g.status("epic"), BLOCKED);
        assert!(!g.dependencies_satisfied("b"));
        let p = g.progress("epic").unwrap();
        assert_eq!((p.total, p.done, p.failed, p.running), (3, 0, 1, 0));
        assert!(g.progress("a").is_none());
    }

    #[test]
    fn cycles_span_dependencies_and_subtasks() {
        let g = Graph::new(vec![node("a", "ready", None, &["b"]), node("b", "ready", None, &["a"])]);
        assert_eq!(g.cycle_through("a").unwrap(), ["a", "b", "a"]);
        // A subtask depending on its own epic would wait forever.
        let g = Graph::new(vec![node("e", "ready", None, &[]), node("c", "ready", Some("e"), &["e"])]);
        assert!(g.cycle_through("c").is_some());
        let g = Graph::new(vec![node("e", "ready", None, &["c"]), node("c", "ready", Some("e"), &[])]);
        assert!(g.cycle_through("e").is_none());
    }
}
