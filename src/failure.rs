//! Failures and events in words: what kind of failure a task has, its cause in one line and what to
//! do about it; and human labels for the activity feed.

use crate::engine::RetryAdvice;
use crate::store::{Event, Task};
use serde::Serialize;
use serde_json::{Value, json};

/// Lines of a failing check's output shown with a failure.
const OUTPUT_LINES: usize = 20;

#[derive(Debug, Clone, Serialize)]
pub struct Explanation {
    /// agent | judge | task_check | train_check | combined | conflict | budget | timeout | usage_limit
    pub kind: &'static str,
    pub label: &'static str,
    /// The cause, in one line.
    pub cause: String,
    /// Last lines of the failing check (empty when no check failed).
    pub output: String,
    /// Recommended task action: `reintegrate`, `retry`, `retry-keep-branch`, `retry-fresh` or
    /// `budget` (raise the task's budget, then retry).
    pub action: &'static str,
    pub action_label: &'static str,
}

/// The first clause of a recorded failure: what happened, without what was decided about it.
fn head(error: &str) -> &str {
    let line = error.lines().next().unwrap_or_default();
    // "budget exhausted: ...; raise it with ..." is one clause for our purposes too.
    line.split("; ").next().unwrap_or(line)
}

fn kind(head: &str, combined: bool) -> (&'static str, &'static str) {
    let h = head.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| h.contains(w));
    if h.starts_with("the work does not do what was asked") {
        ("judge", "Falls short of the task")
    } else if h.starts_with(crate::flow::TURNED_DOWN) {
        ("judge", "Turned down in review")
    } else if has(&["usage limit"]) {
        ("usage_limit", "Usage limit")
    } else if has(&["budget exhausted", "budget is exhausted", "spending limit", "max_budget"])
        || has(&["over the"]) && has(&["budget"])
    {
        ("budget", "Budget spent")
    } else if has(&["merge conflict", "conflict markers", "conflicts without markers"]) {
        ("conflict", "Merge conflict")
    } else if combined {
        ("combined", "Fails combined with other work")
    } else if h.starts_with("rejected by train") {
        ("train_check", "Broke the train checks")
    } else if has(&["timed out", "time limit"]) {
        ("timeout", "Timed out")
    } else if h.starts_with("check '") {
        ("task_check", "Task check failed")
    } else if h.starts_with("step '") {
        ("agent", "A step could not run")
    } else {
        ("agent", "Agent error")
    }
}

/// Why failed task `t` failed and what to do about it; None unless it is failed.
pub fn explain(t: &Task, advice: Option<&RetryAdvice>) -> Option<Explanation> {
    if t.status != "failed" {
        return None;
    }
    let error = t.last_error.as_deref().unwrap_or("failed without a recorded reason");
    let head = head(error);
    let combined = t.recovery.combined || t.recovery.fix.as_ref().is_some_and(|f| f.check.is_some());
    // A CLI that stops at its spending limit may only say that it failed.
    let out_of_money =
        head.starts_with("agent ") && t.recovery.session.as_ref().is_some_and(|s| s.stopped.contains("spending limit"));
    let (kind, label) = if out_of_money { ("budget", "Budget spent") } else { kind(head, combined) };
    let mut cause: String = head.chars().take(200).collect();
    if cause.len() < head.len() {
        cause.push('…');
    }
    let lines: Vec<&str> = t.recovery.output.trim_end().lines().collect();
    let output = lines[lines.len().saturating_sub(OUTPUT_LINES)..].join("\n");
    let action = match kind {
        // "over the repair budget" is about a setting of one kind of run, not the task's budget.
        "budget" if !head.contains("over the") => "budget",
        _ => advice.map_or("retry", |a| a.action),
    };
    let action_label = match action {
        "budget" => "Raise budget",
        "reintegrate" => "Re-validate without agent",
        "retry-keep-branch" => "Retry keeping the branch",
        "retry-fresh" => "Retry from scratch",
        _ => "Retry",
    };
    Some(Explanation { kind, label, cause, output, action, action_label })
}

/// What an event of the activity feed means, for people.
pub fn event_label(kind: &str) -> &str {
    match kind {
        "created" => "Task added",
        "state" => "Status changed",
        "linked" => "Links changed",
        "edited" => "Task edited",
        "requeued" => "Queued again",
        "recovered" => "Recovered after a restart",
        "deferred" => "Postponed",
        "asked" => "The agent asks you",
        "answered" => "Question answered",
        "message_sent" => "You wrote to the agent",
        "message_read" => "The agent got your message",
        "message_unread" => "The agent did not get your message",
        "waiting" => "Waiting",
        "skipped" => "Moved to the backlog",
        "merged" => "Landed",
        "reset" => "Branch reset",
        "rebased" => "Branch rebased",
        "fresh_start" => "Starting from scratch",
        "kept_work" => "Previous work kept",
        "reintegrated" => "Re-validated without an agent",
        "reintegrate_failed" => "Could not re-validate",
        "auto_reintegrate_failed" => "Automatic re-validation failed",
        "warm_retry" => "Agent resumed to fix it",
        "resumed" => "Agent session resumed",
        "review" => "Failure reviewed",
        "review_failed" => "Review unavailable",
        "tests_weakened" => "Tests may be weaker",
        "judged" => "Work judged",
        "judged_unmet" => "Work falls short",
        "approved" => "You approved it",
        "sent_back" => "You sent it back",
        "changes_asked" => "You asked for changes",
        "step_passed" => "Step passed",
        "step_rejected" => "Step turned the work down",
        "step_noted" => "Step found something",
        "step_skipped" => "Step skipped",
        "step_failed" => "Step could not run",
        "rule_proposed" => "Rule proposed",
        "rule_accepted" => "Rule in force",
        "rule_rejected" => "Rule refused or removed",
        "judge_failed" | "judge_skipped" => "Work not judged",
        "flaky_check" => "Flaky check",
        "cancel_requested" => "Cancellation requested",
        "classified" => "Placement decided",
        "rated" => "Complexity estimated",
        "auto_model" => "Model chosen automatically",
        "classify_failed" => "Could not decide the placement",
        "cloud_started" => "Cloud session started",
        "cloud_fallback" => "Running locally instead",
        "cloud_abandoned" => "Cloud session abandoned",
        "split" => "Split into subtasks",
        "split_done" => "Already done, no subtask",
        "split_failed" => "Split failed",
        "improve_proposed" => "Better text proposed",
        "improve_failed" => "Could not improve the text",
        "improve_discarded" => "Proposed text discarded",
        "improved" => "Text improved",
        "scenarios_set" => "Scenarios changed",
        "scenarios_proposed" => "Scenarios proposed",
        "scenarios_failed" => "Could not write scenarios",
        "epic" => "Epic progress",
        "train_started" => "Train started",
        "train_rebuilt" => "Train rebuilt",
        "land_failed" => "Landing failed",
        "land_held" => "Waits for your approval to land",
        "delicate" => "Delicate changes",
        "pr_requested" => "Pull request opened",
        "pr_closed" => "Pull request closed",
        "pr_checks_failed" => "Checks of the pull request failed",
        "pr_comment" | "pr_comment_waits" => "Comment on the pull request",
        "pr_fix_queued" => "Fixing the pull request",
        "pr_updated" => "Pull request updated",
        "pr_needs_you" => "The pull request needs you",
        "pr_follow_failed" => "Could not follow the pull request",
        "auto_merge" => "Auto-merge requested",
        "auto_merge_failed" => "Auto-merge failed",
        "branch_deleted" => "Branch deleted",
        "rebase_failed" => "Rebase failed",
        "fetch_failed" => "Fetch failed",
        "budget_paused" => "Paused: daily budget reached",
        "accounts_exhausted" => "Paused: no account has usage left",
        "unlanded_paused" => "Paused: too much work waiting to land",
        "imported" => "Ticket imported",
        "import_failed" => "Ticket import failed",
        "ticket_created" => "Ticket created",
        "ticket_conflict" => "Ticket conflict",
        "link_failed" => "Could not link tickets",
        "report_failed" => "Ticket report failed",
        other => other,
    }
}

/// Events as JSON, each with its human `label`.
pub fn labelled(events: &[Event]) -> Vec<Value> {
    events
        .iter()
        .map(|e| {
            let mut v = json!(e);
            v["label"] = json!(event_label(&e.kind));
            v
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failures_are_classified_by_their_cause() {
        let of = |error: &str| kind(head(error), false).0;
        for (error, want) in [
            ("check 'cargo test' failed with exit code 101", "task_check"),
            ("check 'cargo test' failed with exit code 1; by review: give up, the budget is exhausted", "task_check"),
            ("check 'cargo test' timed out after 30 minutes", "timeout"),
            ("agent timed out after 60 minutes", "timeout"),
            ("the work does not do what was asked: no budget exhausted message; missing: it", "judge"),
            ("agent exited with exit code 1: boom", "agent"),
            ("the agent changed nothing", "agent"),
            ("rejected by train ab12: check 'make' failed with exit code 2", "train_check"),
            ("rejected by train ab12: merge conflict with the base in: a.rs", "conflict"),
            ("conflict markers left in: a.rs", "conflict"),
            ("budget exhausted: $1.00 of $1.00 spent over 2 attempt(s); raise it with ...", "budget"),
            ("the agent spent $0.60, over the repair budget of $0.50", "budget"),
            ("the task's budget is exhausted", "budget"),
            ("account 'a' hit its usage limit (try later)", "usage_limit"),
        ] {
            assert_eq!(of(error), want, "{error}");
        }
        assert_eq!(kind("rejected by train ab12: check 'make' failed with exit code 2", true).0, "combined");
    }

    #[test]
    fn unknown_events_keep_their_name() {
        assert_eq!(event_label("fresh_start"), "Starting from scratch");
        assert_eq!(event_label("something_new"), "something_new");
    }
}
