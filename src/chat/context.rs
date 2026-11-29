//! What the agent of a conversation is told: the project's state, and the earlier messages when
//! there is no session to continue.

use super::provider::{self, MCP_NAME};
use super::store::{Conversation, Message};
use crate::engine::Engine;
use crate::store::status_label;
use anyhow::Result;
use std::fmt::Write;

/// Most open tasks and trains listed.
const TASKS_LISTED: usize = 40;
const TRAINS_LISTED: usize = 5;
const ACTIONS_LISTED: usize = 20;
/// Longest transcript replayed to a new session, in characters; the oldest messages go first.
const TRANSCRIPT_MAX: usize = 60_000;

fn one_line(text: &str, max: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(max) {
        Some((at, _)) => format!("{}...", &line[..at]),
        None => line,
    }
}

impl Engine {
    /// The actions proposed in a conversation and what became of them.
    pub(super) fn chat_decisions(&self, conversation: &str) -> Result<String> {
        let actions = self.store.chat_actions(conversation)?;
        if actions.is_empty() {
            return Ok(String::new());
        }
        let mut out = String::from("\n## Actions of this conversation\n");
        for a in actions.iter().skip(actions.len().saturating_sub(ACTIONS_LISTED)) {
            let how = a.result.as_deref().or(a.error.as_deref()).unwrap_or_default();
            let _ = writeln!(out, "- [{}] {} {}", a.status, one_line(&a.summary, 160), one_line(how, 200));
        }
        out.push('\n');
        Ok(out)
    }

    /// The project context given to the agent of `conversation`.
    pub(super) fn chat_context(&self, conversation: &Conversation) -> Result<String> {
        let cfg = &*self.cfg;
        let name = self.root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut out = format!(
            "You are the chat assistant of ForgeTrain for the project \"{name}\" (repository {}). ForgeTrain runs \
             coding agents on queued tasks in isolated git worktrees, validates their work and integrates what \
             passes into candidate branches. Answer the user's questions about the project and help them manage \
             its work.\n\n",
            self.root.display()
        );
        if conversation.allow_edits {
            let _ = writeln!(
                out,
                "You may change files. You are in a git worktree of this conversation, on branch {}: ForgeTrain \
                 commits what you leave there. Never switch branches, merge, push or change the target branch.",
                conversation.branch.as_deref().unwrap_or("(its own)")
            );
        } else {
            out.push_str(
                "This conversation is READ-ONLY: do not create, modify or delete any file and do not commit. To get \
                 something changed, create a task for it, or ask the user to allow edits in this conversation.\n",
            );
        }
        if provider::has_tools(&cfg.agent.provider) {
            let _ = writeln!(
                out,
                "Use the tools of the \"{MCP_NAME}\" MCP server to create, edit, split and queue tasks and epics, \
                 change settings, start trains and read task logs and trains; they are allowed also while read-only. \
                 Change the project only when the user asks for it. In this chat such tools only PROPOSE an action: \
                 the user confirms or rejects it in the UI, so never say it happened before it is listed as applied. \
                 Write documents, plans, specs, HTML previews, Mermaid or SVG diagrams and longer code snippets \
                 with artifact_write (the same title makes a new version)."
            );
        }
        let artifacts = self.store.artifacts(&conversation.id)?;
        if !artifacts.is_empty() {
            out.push_str("\n## Artifacts of this conversation (read them with artifact_read)\n");
            for a in artifacts {
                let _ = writeln!(out, "- {} [{}, version {}] {}", a.id, a.kind, a.versions.len(), a.title);
            }
        }
        out.push_str(&self.chat_decisions(&conversation.id)?);

        out.push_str("\n## Configuration (ForgeTrain.toml)\n");
        let or_default = |s: &str| if s.trim().is_empty() { "(default)".to_string() } else { s.trim().to_string() };
        let checks = |list: &[String]| if list.is_empty() { "(none)".to_string() } else { list.join(" ; ") };
        let _ = writeln!(
            out,
            "- agent: {} (model {}, permissions {})\n- target branch: {} (base {})\n- parallel tasks: {}\n\
             - task checks: {}\n- train checks: {}\n- trains: automatic {}, landing {}",
            cfg.agent.provider,
            or_default(&cfg.agent.model),
            cfg.agent.permissions,
            cfg.project.target_branch,
            cfg.project.base_ref(),
            cfg.project.max_parallel,
            checks(cfg.validation.task_checks()),
            checks(cfg.validation.train_checks()),
            cfg.integration.auto_train,
            cfg.integration.land,
        );
        if !cfg.connectors.is_empty() {
            let names: Vec<&str> = cfg.connectors.iter().map(|c| c.name.as_str()).collect();
            let _ = writeln!(out, "- ticket connectors: {}", names.join(", "));
        }

        out.push_str("\n## Open tasks and epics (when this was written)\n");
        let open: Vec<_> = self
            .store
            .tasks(None)?
            .into_iter()
            .filter(|t| !matches!(t.effective_status(), "merged" | "cancelled" | "no_change"))
            .collect();
        if open.is_empty() {
            out.push_str("(none)\n");
        }
        for t in open.iter().take(TASKS_LISTED) {
            let epic = t.progress.as_ref().map(|_| ", epic").unwrap_or_default();
            let parent = t.parent_id.as_ref().map(|p| format!(", subtask of {p}")).unwrap_or_default();
            let _ = writeln!(
                out,
                "- {} [{}{epic}{parent}] {}",
                t.id,
                status_label(t.effective_status()),
                one_line(&t.title, 120)
            );
        }
        if open.len() > TASKS_LISTED {
            let _ = writeln!(out, "({} more)", open.len() - TASKS_LISTED);
        }

        out.push_str("\n## Recent integration trains\n");
        let trains = self.store.trains(TRAINS_LISTED)?;
        if trains.is_empty() {
            out.push_str("(none)\n");
        }
        for t in trains {
            let _ = writeln!(
                out,
                "- {} [{}] branch {}, tasks accepted: {}, rejected: {}",
                t.id,
                t.status_label(),
                t.branch,
                t.accepted.len(),
                t.rejected.len()
            );
        }

        let extra = self.prompt_extra();
        if !extra.trim().is_empty() {
            let _ = writeln!(out, "\n## Project instructions\n{}", extra.trim());
        }
        Ok(out)
    }
}

/// `message` preceded by the earlier ones, for a session that does not have them.
pub(super) fn replay(history: &[Message], message: &str) -> String {
    let mut parts = vec![];
    let mut size = 0;
    for m in history.iter().rev() {
        let tools: Vec<&str> = m.tool_events.iter().map(|t| t.name.as_str()).collect();
        if m.content.trim().is_empty() && tools.is_empty() {
            continue;
        }
        let who = if m.role == "user" { "User" } else { "Assistant" };
        let mut part = format!("{who}: {}", m.content.trim());
        if !tools.is_empty() {
            let _ = write!(part, "\n[tools used: {}]", tools.join(", "));
        }
        size += part.chars().count();
        if size > TRANSCRIPT_MAX && !parts.is_empty() {
            parts.push("[earlier messages left out]".to_string());
            break;
        }
        parts.push(part);
    }
    if parts.is_empty() {
        return message.to_string();
    }
    parts.reverse();
    format!(
        "This conversation continues from earlier messages, which your session does not have. Transcript:\n\
         <transcript>\n{}\n</transcript>\n\nNew message of the user:\n{message}",
        parts.join("\n\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replays_the_latest_messages_that_fit() {
        let m = |role: &str, content: String| Message { role: role.into(), content, ..Default::default() };
        assert_eq!(replay(&[], "hi"), "hi");
        let history =
            [m("user", "x".repeat(TRANSCRIPT_MAX)), m("assistant", "an answer".into()), m("assistant", String::new())];
        let p = replay(&history, "next");
        assert!(p.contains("[earlier messages left out]\n\nAssistant: an answer"), "{p}");
        assert!(p.ends_with("New message of the user:\nnext") && !p.contains("xxx"), "{p}");
    }
}
