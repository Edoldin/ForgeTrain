//! Splitting a task into subtasks: the prompt of the read-only triage agent and the parsing of the
//! JSON array it answers with (see [`crate::engine::Engine::split`]).

use crate::store::Task;
use anyhow::{Result, anyhow, bail};
use serde::Deserialize;
use serde_json::Value;

/// One element of the agent's answer.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Point {
    pub title: String,
    pub description: Option<String>,
    pub priority: Option<i64>,
    /// 0-based positions in the array of the points that must be done first.
    pub depends_on: Option<Vec<usize>>,
    /// Commit that already did this point on the base; such points create no subtask.
    pub done_in: Option<String>,
    /// The subtask needs this machine (see [`crate::cloud::NEEDS_LOCAL_RULE`]), and why.
    pub needs_local: Option<bool>,
    pub local_reason: Option<String>,
    /// simple | standard | hard, for `agent.model = "auto"`.
    pub complexity: Option<String>,
}

impl Point {
    pub fn done_in(&self) -> Option<&str> {
        self.done_in.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }
}

pub fn prompt(task: &Task, sha: &str, provider: &str, extra: &str) -> String {
    let desc = if task.description.trim().is_empty() { "(no further description)" } else { task.description.trim() };
    let mut p = format!(
        "You are a triage agent for ForgeTrain. Split the task below into subtasks; a separate coding agent will \
         implement each of them later.\n\n\
         This is READ-ONLY work: do not create, modify or delete any file and do not commit. Any change you make \
         is discarded.\n\n\
         Task {id}: {title}\n\n{desc}\n\n\
         You are in a worktree of the code at commit {sha}.\n\n\
         Rules:\n\
         - {guidance}\n\
         - One small point per subtask, sized for one agent; group tiny points of the same family into one.\n\
         - Check every point against the current code and docs. Report a point that is already done with \
         \"done_in\" set to the commit that did it (see git log and git blame).\n\
         - \"depends_on\" holds the 0-based positions, in your array, of the subtasks that must be finished \
         first. No cycles.\n\
         - \"priority\" is an optional integer, 0 or more; lower runs first.\n\
         - Set \"needs_local\" on every subtask, with a short \"local_reason\" when true. {rule}\n\
         - Set \"complexity\" on every subtask. {complexity}\n\
         - Each description is self-contained and follows this template:\n\
         Context: <why this point exists>\n\
         Where (files): <paths>\n\
         What to do: <the change and its acceptance criteria>\n\
         Verification: <focused test command>\n\
         Still open at {sha}: <evidence line from the code or docs>\n\n\
         Your final message must be ONLY a JSON array (do not write a plan file or ask for approval), with one \
         object per point:\n\
         [{{\"title\": <string>, \"description\": <string>, \"priority\": <optional integer>, \
         \"depends_on\": [<positions>], \"done_in\": <commit, only for points already done>, \
         \"needs_local\": <true or false>, \"local_reason\": <string, when true>, \
         \"complexity\": <\"simple\", \"standard\" or \"hard\">}}]\n",
        id = task.id,
        title = task.title,
        guidance = crate::agent::guidance_rule(provider),
        rule = crate::cloud::NEEDS_LOCAL_RULE,
        complexity = crate::cloud::COMPLEXITY_RULE,
    );
    if !extra.trim().is_empty() {
        p.push_str(&format!(
            "\nProject instructions (for context; the read-only rule above takes precedence):\n{}\n",
            extra.trim()
        ));
    }
    p
}

/// The agent's final message when its CLI wraps it in a JSON object (Gemini's `response`, or a
/// `text` / `result` field), found in the raw output.
pub fn unwrap_message(output: &str) -> Option<String> {
    let starts = std::iter::once(0).chain(output.match_indices('\n').map(|(i, _)| i + 1));
    starts
        .filter(|&i| output[i..].starts_with('{'))
        .filter_map(|i| serde_json::Deserializer::from_str(&output[i..]).into_iter::<Value>().next()?.ok())
        .filter_map(|v| ["response", "text", "result"].iter().find_map(|k| v[*k].as_str().map(str::to_string)))
        .next_back()
}

/// The last top-level JSON array of objects in `text` (code fences and prose around it are ignored),
/// or why the last thing that looked like one is not valid JSON.
fn last_array(text: &str) -> std::result::Result<Vec<Value>, Option<serde_json::Error>> {
    let mut found = Err(None);
    let mut from = 0;
    while let Some(at) = text[from..].find('[').map(|i| from + i) {
        from = at + 1;
        if !text[from..].trim_start().starts_with('{') {
            continue;
        }
        let mut stream = serde_json::Deserializer::from_str(&text[at..]).into_iter::<Value>();
        match stream.next() {
            Some(Ok(Value::Array(a))) => {
                from = at + stream.byte_offset();
                found = Ok(a);
            }
            // A broken array after a valid one: the agent's latest answer is the broken one.
            Some(Err(e)) => found = Err(Some(e)),
            _ => {}
        }
    }
    found
}

/// Parse and validate the agent's answer. Nothing should be created unless this succeeds.
pub fn parse(text: &str) -> Result<Vec<Point>> {
    let array = last_array(text).map_err(|e| match e {
        Some(e) => anyhow!("the agent's JSON array of subtasks is invalid: {e}"),
        None => anyhow!("no JSON array of subtasks found in the agent's final message"),
    })?;
    let mut points = Vec::with_capacity(array.len());
    for (i, v) in array.into_iter().enumerate() {
        let mut p: Point = serde_json::from_value(v).map_err(|e| anyhow!("subtask {i}: {e}"))?;
        p.title = p.title.trim().to_string();
        if p.title.is_empty() {
            bail!("subtask {i} has no title");
        }
        if p.done_in().is_none() && p.description.as_deref().is_none_or(|d| d.trim().is_empty()) {
            bail!("subtask {i} ('{}') has no description", p.title);
        }
        if p.priority.is_some_and(|n| n < 0) {
            bail!("subtask {i} ('{}') has a negative priority", p.title);
        }
        points.push(p);
    }
    let deps = |p: &Point| p.depends_on.clone().unwrap_or_default();
    for (i, p) in points.iter().enumerate() {
        if let Some(d) = deps(p).into_iter().find(|&d| d >= points.len() || d == i) {
            bail!("subtask {i} ('{}') has an invalid depends_on index {d}", p.title);
        }
    }
    // Every point must become startable once the ones before it are done.
    let mut ordered = vec![false; points.len()];
    while let Some(i) = (0..points.len()).find(|&i| !ordered[i] && deps(&points[i]).iter().all(|&d| ordered[d])) {
        ordered[i] = true;
    }
    if let Some(i) = ordered.iter().position(|o| !o) {
        bail!("depends_on has a cycle involving subtask {i} ('{}')", points[i].title);
    }
    Ok(points)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fenced_json_and_takes_the_last_array() {
        let text = "Example: [{\"title\":\"old\",\"description\":\"d\"}]\nHere it is:\n```json\n[\n \
                    {\"title\": \" A \", \"description\": \"see [x]\"},\n \
                    {\"title\": \"B\", \"description\": \"d\", \"depends_on\": [0], \"priority\": 1, \"done_in\": null},\n \
                    {\"title\": \"C\", \"done_in\": \"abc123\"}\n]\n```\nDone [1].";
        let p = parse(text).unwrap();
        assert_eq!(p.iter().map(|p| p.title.as_str()).collect::<Vec<_>>(), ["A", "B", "C"]);
        assert_eq!(p[1].depends_on.as_deref(), Some(&[0][..]));
        assert_eq!((p[1].priority, p[1].done_in(), p[2].done_in()), (Some(1), None, Some("abc123")));
    }

    #[test]
    fn parses_whether_a_subtask_needs_this_machine() {
        let p = parse(
            "[{\"title\":\"A\",\"description\":\"d\",\"needs_local\":true,\"local_reason\":\"GPU\"},\
                       {\"title\":\"B\",\"description\":\"d\"}]",
        )
        .unwrap();
        assert_eq!((p[0].needs_local, p[0].local_reason.as_deref(), p[1].needs_local), (Some(true), Some("GPU"), None));
    }

    #[test]
    fn unwraps_a_message_inside_json_output() {
        let out = "loading\n{\n  \"response\": \"[{\\\"title\\\": \\\"A\\\", \\\"description\\\": \\\"d\\\"}]\",\n  \"stats\": {}\n}\n";
        assert_eq!(parse(&unwrap_message(out).unwrap()).unwrap()[0].title, "A");
        assert_eq!(unwrap_message("[{\"title\": \"A\"}]"), None);
    }

    #[test]
    fn rejects_invalid_answers() {
        let err = |t: &str| parse(t).unwrap_err().to_string();
        assert!(err("I could not do it.").contains("no JSON array"));
        assert!(err("[]").contains("no JSON array"));
        assert!(err("[{\"title\": \"A\",}]").contains("invalid"));
        assert!(err("[{\"title\":\"x\",\"description\":\"d\"}] then [{\"title\": ").contains("invalid"));
        assert!(err("[{\"description\": \"d\"}]").contains("no title"));
        assert!(err("[{\"title\": \"A\"}]").contains("no description"));
        assert!(err("[{\"title\":\"A\",\"description\":\"d\",\"depends_on\":[1]}]").contains("invalid depends_on"));
        assert!(err("[{\"title\":\"A\",\"description\":\"d\",\"depends_on\":[\"B\"]}]").contains("subtask 0"));
        let cycle = "[{\"title\":\"A\",\"description\":\"d\",\"depends_on\":[1]},\
                     {\"title\":\"B\",\"description\":\"d\",\"depends_on\":[0]}]";
        assert!(err(cycle).contains("cycle"));
    }

    #[test]
    fn an_echoed_prompt_is_not_an_answer() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(&dir.path().join("s.sqlite3")).unwrap();
        let task = store.add_task("t", "see [{the docs}]", false).unwrap();
        assert!(parse(&prompt(&task, "abc", "claude", "")).is_err());
    }
}
