//! Reviewing a failed task before paying for it again: the prompt of the read-only reviewer and the
//! parsing of the decision it answers with (see [`crate::engine::Engine::review`]).

use crate::automodel::Tier;
use crate::gitops;
use crate::store::Task;
use serde_json::Value;
use std::path::Path;

/// Reviews one task can get until the user retries it, so that recovering from failures always ends.
pub const REVIEW_LIMIT: u32 = 2;

/// Limits of what the reviewer is shown, to keep it cheap.
const OUTPUT_LINES: usize = 120;
const OUTPUT_CHARS: usize = 12000;
const PORT_DIFF_CHARS: usize = 30000;
const FILE_LINES: usize = 40;
const DIFF_CHARS: usize = 12000;
const LINE_CHARS: usize = 300;
const LIST_LINES: usize = 40;

/// A failure of a task that a review can act on.
#[derive(Debug, Clone, Default)]
pub struct Failure {
    /// Why it failed, as recorded on the task.
    pub why: String,
    /// The check command that failed, if a check did.
    pub check: Option<String>,
    /// Last relevant lines of output.
    pub output: String,
    /// Files with merge conflicts.
    pub conflicts: Vec<String>,
    /// The work has a merge conflict: without a decision, the task is redone while retries allow.
    pub conflict: bool,
    /// Commit holding the task's work, if it produced any.
    pub work: Option<String>,
    /// The failed check can be run again on exactly what it failed on.
    pub rerun: bool,
    /// It is a conflict repair that failed: a redo ports the work instead of starting over.
    pub repair_failed: bool,
    /// A train check failed that the task passes alone: only the combination with other work fails.
    pub combined: bool,
}

impl Failure {
    /// The reason followed by the output, as a fix prompt gets it.
    pub fn describe(&self) -> String {
        match self.output.is_empty() {
            true => self.why.clone(),
            false => format!("{}\nLast lines of output:\n{}", self.why, self.output),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Fix,
    RepairConflict,
    IntegrationRepair,
    Redo,
    Flaky,
    GiveUp,
    NoChange,
}

impl Action {
    pub const ALL: [Action; 7] = [
        Action::Fix,
        Action::RepairConflict,
        Action::IntegrationRepair,
        Action::Redo,
        Action::Flaky,
        Action::GiveUp,
        Action::NoChange,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Action::Fix => "fix",
            Action::RepairConflict => "repair_conflict",
            Action::IntegrationRepair => "integration_repair",
            Action::Redo => "redo",
            Action::Flaky => "flaky",
            Action::GiveUp => "give_up",
            Action::NoChange => "no_change",
        }
    }

    fn meaning(self) -> &'static str {
        match self {
            Action::Fix => {
                "the work is mostly right: a cheap agent applies your short, concrete \"instruction\" on top of it"
            }
            Action::RepairConflict => "only the merge conflict is wrong: a cheap agent resolves the conflict markers",
            Action::IntegrationRepair => {
                "a cheap agent gets the work merged into the current code and the failing check, and makes them \
                 work together (your \"instruction\" helps it)"
            }
            Action::Redo => {
                "the approach is wrong or the base changed too much: the task is done again from scratch, and the \
                 agent reads your \"instruction\""
            }
            Action::Flaky => "the work is fine and the check failed by chance: it is run again without changes",
            Action::GiveUp => "the task cannot be done as it is: it fails with your \"reason\"",
            Action::NoChange => "the base already does what the task asks: nothing needs to change",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Decision {
    pub action: Action,
    pub reason: String,
    /// What to change (fix), or notes for the agent that does it again (redo).
    pub instruction: String,
    /// Tier of model recommended for doing the task again (`agent.model = "auto"`).
    pub tier: Option<Tier>,
}

/// Added to the prompt when the next attempt's model is chosen automatically.
pub const TIER_HINT: &str = "With \"redo\" you may add \"tier\": \"simple\", \"standard\" or \"hard\" to the \
    object, the class of model the new attempt needs (without it, one tier up from the last).\n";

/// The decision in the reviewer's answer: its last JSON object with an `action`. None if there is
/// none, the action is unknown, or a fix comes without an instruction.
pub fn parse(text: &str) -> Option<Decision> {
    let v = text
        .match_indices('{')
        .filter_map(|(i, _)| serde_json::Deserializer::from_str(&text[i..]).into_iter::<Value>().next()?.ok())
        .rfind(|v| v["action"].is_string())?;
    let action = Action::ALL.into_iter().find(|a| v["action"] == a.name())?;
    let field = |k: &str| v[k].as_str().unwrap_or_default().trim().to_string();
    let (reason, mut instruction) = (field("reason"), field("instruction"));
    if instruction.is_empty() {
        instruction = field("notes");
    }
    if action == Action::Fix && instruction.is_empty() {
        return None;
    }
    let tier = Tier::parse(&field("tier"));
    Some(Decision { action, reason, instruction, tier })
}

/// Everything the reviewer is told.
pub struct Case<'a> {
    pub task: &'a Task,
    pub failure: &'a Failure,
    /// The actions that are possible for this failure.
    pub actions: &'a [Action],
    /// Name and commit of the current base; the reviewer's worktree is at that commit.
    pub base_ref: &'a str,
    pub base: &'a str,
    /// Summary of the task's work, see [`diff_summary`].
    pub diff: &'a str,
    /// Other tasks integrated in the same train, one per line.
    pub others: &'a str,
}

pub fn prompt(case: &Case) -> String {
    let f = case.failure;
    let mut p = format!(
        "You are reviewing a failed ForgeTrain task. Decide the cheapest way to get it done.\n\n\
         This is READ-ONLY work: do not create, modify or delete any file and do not commit. Look at no more \
         of the repository than you need.\n\n\
         Task {id}: {title}\n\n\
         Failure:\n{why}\n",
        id = case.task.id,
        title = case.task.title,
        why = f.why,
    );
    if let Some(check) = &f.check {
        p.push_str(&format!("\nFailing check: {check}\n"));
    }
    if !f.conflicts.is_empty() {
        p.push_str(&format!("\nConflicted files:\n{}\n", f.conflicts.join("\n")));
    }
    if !f.output.is_empty() {
        p.push_str(&format!("\nLast lines of its output:\n{}\n", f.output));
    }
    if f.combined {
        p.push_str(
            "\nThis check passes on the task's work alone: it fails only combined with other work, so the \
             task's branch alone cannot reproduce it. Choose \"integration_repair\" unless the task has to be \
             done again or given up.\n",
        );
    }
    p.push_str(&crate::agent::messages(case.task));
    if !case.others.is_empty() {
        p.push_str(&format!("\nOther tasks integrated in the same train:\n{}\n", case.others));
    }
    p.push_str(&format!(
        "\nCurrent base: {} (commit {}); you are in a worktree of it.\n\n{}\n\nChoose one action:\n",
        case.base_ref, case.base, case.diff
    ));
    for a in case.actions {
        p.push_str(&format!("- \"{}\": {}.\n", a.name(), a.meaning()));
    }
    p.push_str(
        "\nYour final message must be ONLY this JSON object:\n\
         {\"action\": \"<one of the actions above>\", \"reason\": \"<one short sentence>\", \
         \"instruction\": \"<for fix and redo>\"}\n",
    );
    p
}

/// The last lines of `text`, within the limits of what a reviewer is shown. Each line is quoted, so
/// that an agent CLI echoing its prompt does not pass an earlier run's JSON result off as its own.
pub fn tail(text: &str) -> String {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    let kept = lines[lines.len().saturating_sub(OUTPUT_LINES)..].join("\n");
    let skip = kept.chars().count().saturating_sub(OUTPUT_CHARS);
    let kept: String = kept.chars().skip(skip).collect();
    kept.lines().map(|l| format!("| {l}")).collect::<Vec<_>>().join("\n")
}

/// The first lines of `text`, saying how many were left out.
pub(crate) fn head(text: &str, max: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let cut = |l: &&str| l.chars().take(LINE_CHARS).collect::<String>();
    let mut out = lines.iter().take(max).map(cut).collect::<Vec<_>>().join("\n");
    if lines.len() > max {
        out.push_str(&format!("\n[... {} more line(s)]", lines.len() - max));
    }
    out
}

/// The task's work (what `work` changes since it left `base`: files, stat and truncated hunks) and the
/// files the base changed since then.
pub fn diff_summary(repo: &Path, base: &str, work: Option<&str>) -> String {
    let Some(work) = work else { return "The task produced no change.".to_string() };
    let git = |args: &[&str]| gitops::git(repo, args).unwrap_or_else(|e| format!("(unavailable: {e:#})"));
    let Ok(fork) = gitops::git(repo, &["merge-base", base, work]) else {
        return format!("Work of the task: commit {work} (unrelated to the current base).");
    };
    let range = format!("{fork}..{work}");
    let stat = git(&["diff", "--stat", &range]);
    let mut out = format!("Work of the task (commit {work}):\n{}", head(&stat, LIST_LINES));
    let patch = git(&["diff", "--no-color", "--no-ext-diff", "-U2", &range]);
    out.push_str("\n\nChanges (truncated):\n");
    let mut used = 0;
    for file in patch.split("\ndiff --git ") {
        let part = head(file, FILE_LINES);
        used += part.len();
        if used > DIFF_CHARS {
            out.push_str("[... the rest of the diff is left out]\n");
            break;
        }
        if !part.starts_with("diff --git ") {
            out.push_str("diff --git ");
        }
        out.push_str(&part);
        out.push('\n');
    }
    let moved = git(&["diff", "--stat", &format!("{fork}..{base}")]);
    if !moved.is_empty() {
        out.push_str(&format!("\nChanged on the base since the task branched:\n{}", head(&moved, LIST_LINES)));
    }
    out
}

/// What an agent porting `work` (finished work of task `id`) onto `start` is told: its diff, cut to
/// a limit. None if the work cannot be read.
pub fn port_notes(repo: &Path, id: &str, start: &str, work: &str) -> Option<String> {
    let fork = gitops::git(repo, &["merge-base", start, work]).ok()?;
    let diff = gitops::git(repo, &["diff", "--no-color", "--no-ext-diff", &fork, work]).ok()?;
    if diff.is_empty() {
        return None;
    }
    let mut shown: String = diff.chars().take(PORT_DIFF_CHARS).collect();
    if shown.len() < diff.len() {
        shown.push_str(&format!("\n[... cut; see the rest with `git diff {fork} {work} -- <file>`]"));
    }
    Some(format!(
        "Port the previous work: an earlier run already did this task (commit {work}, branch \
         forgetrain/prev-{id}), but it no longer applies to the current code. Do not design it again: re-apply \
         its change on the current code, adapting it to what changed since and keeping the intent of both.\n\n\
         Diff of the previous work (`git diff {fork} {work}`):\n{shown}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_last_decision() {
        let d = parse("Let me see {x}.\n```json\n{\"action\": \"fix\", \"instruction\": \" add it \"}\n```").unwrap();
        assert_eq!((d.action, d.instruction.as_str(), d.reason.as_str()), (Action::Fix, "add it", ""));
        let d = parse("{\"action\":\"fix\",\"instruction\":\"a\"} no: {\"action\":\"redo\",\"notes\":\"n\"}").unwrap();
        assert_eq!((d.action, d.instruction.as_str()), (Action::Redo, "n"));
        for a in Action::ALL {
            let text = format!("{{\"action\":\"{}\",\"reason\":\"r\",\"instruction\":\"i\"}}", a.name());
            assert_eq!(parse(&text).unwrap().action, a);
        }
    }

    #[test]
    fn rejects_unusable_answers() {
        for text in [
            "I could not decide.",
            "{\"reason\": \"r\"}",
            "{\"action\": \"explode\"}",
            "{\"action\": \"fix\", \"reason\": \"r\"}",
            "{\"action\": \"redo\"} then {\"action\": \"<one of the actions above>\"}",
        ] {
            assert!(parse(text).is_none(), "{text}");
        }
    }

    #[test]
    fn an_echoed_prompt_is_not_a_decision() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(&dir.path().join("s.sqlite3")).unwrap();
        let task = store.add_task("t", "", false).unwrap();
        let failure = Failure { why: "check failed".into(), ..Default::default() };
        let case = Case {
            task: &task,
            failure: &failure,
            actions: &Action::ALL,
            base_ref: "main",
            base: "abc",
            diff: "",
            others: "",
        };
        assert!(parse(&prompt(&case)).is_none());
    }

    #[test]
    fn output_is_cut_to_its_end() {
        let long: String = (0..200).map(|i| format!("line {i}\n")).collect();
        let kept = tail(&long);
        assert!(kept.starts_with("| line 80\n") && kept.ends_with("| line 199"), "{kept}");
        assert_eq!(tail(&"é".repeat(OUTPUT_CHARS + 5)).chars().count(), OUTPUT_CHARS + 2);
        let result = r#"{"total_cost_usd": 1, "result": "earlier run"}"#;
        assert!(crate::agent::parse_result(&tail(result)).is_none());
        assert_eq!(head("a\nb\nc", 2), "a\nb\n[... 1 more line(s)]");
    }
}
